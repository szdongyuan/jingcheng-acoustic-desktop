//! Windows WAV playback on a resolved audio output device.
//!
//! File parsing, decoding, device setup and stream destruction run on a worker,
//! never on the output callback. The caller must open a stable file outside its
//! RPC/capture thread and keep the storage/device resource lease until
//! `try_join()` confirms this worker has exited. Dropping the handle only asks
//! it to stop: an in-progress filesystem or driver call may still be blocked.
//!
//! `Submitted` means the final samples reached an output callback, a later
//! callback was observed, and the stream closed after a short drain interval.
//! It is not evidence that the listener heard them or that the device consumed
//! every sample. CPAL does not provide the necessary completion evidence here.

use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(feature = "asio")]
use cpal::capture_integrity::{CaptureIntegrityHandle, RESET};
use cpal::output_diagnostics::{OutputDiagnosticsHandle, OutputDiagnosticsSnapshot};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
#[cfg(feature = "asio")]
use crossbeam_queue::ArrayQueue;
use serde::Serialize;

use crate::audio_output::{OutputEndpoint, OutputHost, OutputRoute};
use crate::audio_process_lease::{AudioLeaseError, AudioProcessLease};
use crate::audio_resample::MonoResampler;
use crate::cpal_input::{asio_owner, HostKind};
#[cfg(feature = "asio")]
use crate::playback_buffer::PlaybackFaultHandle;
use crate::playback_buffer::{
    self, FillReport, PlaybackConsumer, PlaybackControl, PlaybackError, PlaybackProducer,
    PlaybackSpec,
};
use crate::playback_wav::WavStream;
use crate::record_analysis::imported::ImportedSource;

const BLOCK_FRAMES: usize = 512;
const POOL_SLOTS: usize = 64;
const PREFILL_FRAMES: usize = 8192;
const MAX_CALLBACK_FRAMES: usize = 8192;
#[cfg(feature = "asio")]
const ASIO_MAX_CALLBACK_FRAMES: u32 = 4096;
const WAV_READER_BUFFER_BYTES: usize = 64 * 1024;
pub(crate) const WASAPI_REPLAY_BUFFER_MS: u32 = 80;
#[allow(dead_code)] // Used by the live monitor in Task 3.
pub(crate) const WASAPI_MONITOR_BUFFER_MS: u32 = 60;
const WASAPI_LEASE_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const WASAPI_LEASE_RETRY_BUDGET: Duration = Duration::from_millis(350);
const MAX_CHANNELS: usize = 32;
const DEVICE_PROGRESS_TIMEOUT: Duration = Duration::from_secs(3);
const DRAIN_INTERVAL: Duration = Duration::from_millis(150);
const MAX_PREDICTED_DRAIN: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(2);
const MAX_ERROR_BYTES: usize = 4096;

#[derive(Debug, Clone, Serialize)]
pub struct OutputDevice {
    pub host: OutputHost,
    pub id: String,
    pub name: String,
    pub formats: Vec<OutputFormat>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutputFormat {
    pub channels: u16,
    pub min_sample_rate: u32,
    pub max_sample_rate: u32,
    pub sample_format: String,
}

/// Enumerate system output endpoints without opening any playback stream.
/// Call from a worker holding the application's device-scan lease.
pub fn enumerate_outputs(host: OutputHost) -> Result<Vec<OutputDevice>, String> {
    let host_id = output_host_id(host)?;
    let lease = AudioProcessLease::try_acquire().map_err(|error| error.to_string())?;
    let enumerate = move || {
        let backend = cpal::host_from_id(host_id).map_err(|error| error.to_string())?;
        let mut output = Vec::new();
        for device in backend
            .output_devices()
            .map_err(|error| error.to_string())?
        {
            let formats: Vec<_> = device
                .supported_output_configs()
                .map_err(|error| error.to_string())?
                .filter(|config| {
                    supports_output_format(host, config.sample_format())
                        && (1..=MAX_CHANNELS).contains(&usize::from(config.channels()))
                })
                .filter_map(|config| {
                    let (min_sample_rate, max_sample_rate) = output_rate_range(
                        host,
                        config.min_sample_rate(),
                        config.max_sample_rate(),
                    )?;
                    Some(OutputFormat {
                        channels: config.channels(),
                        min_sample_rate,
                        max_sample_rate,
                        sample_format: format!("{:?}", config.sample_format()),
                    })
                })
                .collect();
            if !formats.is_empty() {
                output.push(OutputDevice {
                    host,
                    id: device.id().map_err(|error| error.to_string())?.to_string(),
                    name: device
                        .description()
                        .map_err(|error| error.to_string())?
                        .name()
                        .to_owned(),
                    formats,
                });
            }
        }
        Ok(output)
    };
    match host {
        OutputHost::Wasapi => {
            let _lease = lease;
            enumerate()
        }
        OutputHost::Asio => asio_owner::run(move || {
            asio_owner::guard_setup(
                &Arc::new(lease),
                "ASIO 输出枚举异常终止，无法确认驱动已释放",
                enumerate,
            )
        }),
    }
}

/// Resolve the exact output ID and validate the saved capability against a
/// fresh native enumeration. The endpoint name comes from the device.
pub fn verify_output(
    host: OutputHost,
    device_id: &str,
    sample_rate: u32,
) -> Result<OutputEndpoint, String> {
    if !(8_000..=384_000).contains(&sample_rate) {
        return Err("所选输出采样率无效".into());
    }
    let device = unique_output(
        enumerate_outputs(host)?
            .into_iter()
            .filter(|device| device.id == device_id)
            .map(Ok),
    )?;
    if !device
        .formats
        .iter()
        .any(|format| (format.min_sample_rate..=format.max_sample_rate).contains(&sample_rate))
    {
        return Err("所选输出设备不支持指定采样率".into());
    }
    Ok(OutputEndpoint {
        host,
        device_id: device.id,
        device_name: device.name,
        sample_rate,
    })
}

fn output_host_id(host: OutputHost) -> Result<cpal::HostId, String> {
    match host {
        OutputHost::Wasapi => HostKind::Wasapi.cpal_id(),
        OutputHost::Asio => HostKind::Asio.cpal_id(),
    }
}

fn supports_output_format(host: OutputHost, format: SampleFormat) -> bool {
    match host {
        OutputHost::Wasapi => format == SampleFormat::F32,
        OutputHost::Asio => matches!(
            format,
            SampleFormat::F32 | SampleFormat::I16 | SampleFormat::I24 | SampleFormat::I32
        ),
    }
}

fn output_rate_range(host: OutputHost, min: u32, max: u32) -> Option<(u32, u32)> {
    if host == OutputHost::Asio && min != max {
        return None;
    }
    let min = min.max(8_000);
    let max = max.min(384_000);
    (min <= max).then_some((min, max))
}

enum Selector<'a> {
    Default,
    Id(&'a str),
    Name(&'a str),
}

fn output_selector(route: &OutputRoute) -> Result<(OutputHost, Selector<'_>), String> {
    match route {
        OutputRoute::DefaultWasapi => Ok((OutputHost::Wasapi, Selector::Default)),
        OutputRoute::Bound(endpoint) => Ok((endpoint.host, Selector::Id(&endpoint.device_id))),
        OutputRoute::Legacy {
            host, device_name, ..
        } => Ok((*host, Selector::Name(device_name))),
        OutputRoute::Unavailable(reason) => Err(reason.clone()),
    }
}

fn open_output_device(host: OutputHost, selector: Selector<'_>) -> Result<cpal::Device, String> {
    let backend = cpal::host_from_id(output_host_id(host)?).map_err(|error| error.to_string())?;
    if matches!(selector, Selector::Default) {
        return backend
            .default_output_device()
            .ok_or_else(|| "系统没有默认 WASAPI 输出设备".into());
    }
    let devices = backend
        .output_devices()
        .map_err(|error| error.to_string())?;
    unique_output(devices.filter_map(|device| {
        let matched = match selector {
            Selector::Id(expected) => device.id().map(|id| id.to_string() == expected),
            Selector::Name(expected) => device
                .description()
                .map(|description| description.name() == expected),
            Selector::Default => unreachable!("default output handled before enumeration"),
        };
        match matched {
            Ok(true) => Some(Ok(device)),
            Ok(false) => None,
            Err(error) => Some(Err(format!("无法核对系统输出设备：{error}"))),
        }
    }))
}

fn unique_output<T>(mut matches: impl Iterator<Item = Result<T, String>>) -> Result<T, String> {
    let selected = matches
        .next()
        .transpose()?
        .ok_or_else(|| "配置的输出设备未连接".to_owned())?;
    if matches.next().transpose()?.is_some() {
        return Err("存在多个匹配的输出设备，请重新选择确切端点".into());
    }
    Ok(selected)
}

pub(crate) fn wasapi_fixed_buffer_frames(rate: u32, target_ms: u32) -> u32 {
    (u64::from(rate) * u64::from(target_ms))
        .div_ceil(1000)
        .clamp(1024, 4096) as u32
}

pub(crate) fn prepare_wasapi_output(
    route: &OutputRoute,
    client_rate: u32,
) -> Result<(cpal::Device, cpal::StreamConfig), String> {
    let (device, config, _) =
        prepare_wasapi_output_for_rate(route, Some(client_rate), WASAPI_REPLAY_BUFFER_MS)?;
    Ok((device, config))
}

/// Use the endpoint's shared-mode mix rate unless the caller requires a specific rate.
pub(crate) fn prepare_wasapi_output_for_rate(
    route: &OutputRoute,
    desired_rate: Option<u32>,
    buffer_ms: u32,
) -> Result<(cpal::Device, cpal::StreamConfig, u32), String> {
    let (host, selector) = output_selector(route)?;
    if host != OutputHost::Wasapi {
        return Err("当前播放需要 WASAPI 输出设备".into());
    }
    let validate_rate = |rate| {
        output_rate_range(host, rate, rate)
            .map(|_| rate)
            .ok_or("WASAPI 输出采样率超出支持范围")
    };
    let desired_rate = desired_rate.map(validate_rate).transpose()?;
    let device = open_output_device(host, selector)?;
    let mix = device
        .default_output_config()
        .map_err(|error| format!("cannot inspect output device: {error}"))?;
    let channels = mix.channels();
    if !(1..=MAX_CHANNELS).contains(&usize::from(channels)) {
        return Err(format!("WASAPI 输出设备的通道数超出支持范围：{channels}"));
    }
    let rate = match desired_rate {
        Some(rate) => rate,
        None => validate_rate(mix.sample_rate())?,
    };
    let config = cpal::StreamConfig {
        channels,
        sample_rate: rate,
        buffer_size: cpal::BufferSize::Fixed(wasapi_fixed_buffer_frames(rate, buffer_ms)),
    };
    Ok((device, config, rate))
}

fn acquire_wasapi_output_lease<T>(
    mut acquire: impl FnMut() -> Result<T, AudioLeaseError>,
    is_stopping: impl Fn() -> bool,
    budget: Duration,
) -> Result<Option<T>, AudioLeaseError> {
    if is_stopping() {
        return Ok(None);
    }
    let started = Instant::now();
    loop {
        match acquire() {
            Ok(lease) => return Ok((!is_stopping()).then_some(lease)),
            Err(AudioLeaseError::Busy) => {}
            Err(error) => return Err(error),
        }
        if is_stopping() {
            return Ok(None);
        }
        let remaining = budget.saturating_sub(started.elapsed());
        thread::sleep(WASAPI_LEASE_RETRY_INTERVAL.min(remaining));
        if is_stopping() {
            return Ok(None);
        }
        if started.elapsed() >= budget {
            return Err(AudioLeaseError::Busy);
        }
    }
}

fn is_nonfatal_wasapi_priority_notice(error: &cpal::Error) -> bool {
    error.kind() == cpal::ErrorKind::RealtimeDenied
        || error.message().is_some_and(|message| {
            message.contains("Failed to promote audio thread to real-time priority: ")
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackPhase {
    Starting,
    Playing,
    Draining,
    Stopping,
    Submitted,
    Stopped,
    Failed,
}

impl PlaybackPhase {
    fn terminal(self) -> bool {
        matches!(self, Self::Submitted | Self::Stopped | Self::Failed)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WasapiPlaybackDiagnostics {
    pub granted_buffer_frames: u32,
    pub period_frames: u32,
    pub mix_sample_rate: u32,
    pub client_sample_rate: u32,
    pub autoconvert_used: bool,
    pub callbacks: u64,
    pub render_glitches: u64,
    pub max_frames_requested: u32,
    pub priority_fallback_warned: bool,
}

impl From<OutputDiagnosticsSnapshot> for WasapiPlaybackDiagnostics {
    fn from(snapshot: OutputDiagnosticsSnapshot) -> Self {
        Self {
            granted_buffer_frames: snapshot.granted_buffer_frames,
            period_frames: snapshot.period_frames,
            mix_sample_rate: snapshot.mix_sample_rate,
            client_sample_rate: snapshot.client_sample_rate,
            autoconvert_used: snapshot.autoconvert_used,
            callbacks: snapshot.callbacks,
            render_glitches: snapshot.render_glitches,
            max_frames_requested: snapshot.max_frames_requested,
            priority_fallback_warned: snapshot.priority_fallback_warned,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    pub phase: PlaybackPhase,
    pub error: Option<String>,
    /// Number of source frames to play, or zero while opening the WAV.
    pub source_frames: u64,
    pub source_sample_rate: u32,
    pub device_sample_rate: u32,
    pub device_frames: u64,
    /// Frames copied into device-rate callbacks, before native consumption.
    pub copied_device_frames: u64,
    /// Render telemetry retained after an opened WASAPI stream closes.
    pub diagnostics: Option<WasapiPlaybackDiagnostics>,
}

#[derive(Clone, Copy, Default)]
struct PlaybackTiming {
    source_sample_rate: u32,
    source_frames: u64,
    device_sample_rate: u32,
    device_frames: u64,
}

struct Shared {
    stop_requested: Arc<AtomicBool>,
    source_revoked: Option<Arc<AtomicBool>>,
    timing: OnceLock<PlaybackTiming>,
    copied_device_frames: AtomicU64,
    callbacks: AtomicU64,
    callbacks_after_end: AtomicU64,
    predicted_tail_nanos: AtomicU64,
    // Retain telemetry after the native stream and its callback have exited.
    wasapi_diagnostics: OnceLock<OutputDiagnosticsHandle>,
    #[cfg(feature = "asio")]
    asio_integrity: OnceLock<CaptureIntegrityHandle>,
    state: Mutex<(PlaybackPhase, Option<String>)>,
}

impl Shared {
    fn new(stop_requested: Arc<AtomicBool>, source_revoked: Option<Arc<AtomicBool>>) -> Self {
        Self {
            stop_requested,
            source_revoked,
            timing: OnceLock::new(),
            copied_device_frames: AtomicU64::new(0),
            callbacks: AtomicU64::new(0),
            callbacks_after_end: AtomicU64::new(0),
            predicted_tail_nanos: AtomicU64::new(u64::MAX),
            wasapi_diagnostics: OnceLock::new(),
            #[cfg(feature = "asio")]
            asio_integrity: OnceLock::new(),
            state: Mutex::new((PlaybackPhase::Starting, None)),
        }
    }

    fn is_stopping(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
            || self
                .source_revoked
                .as_ref()
                .is_some_and(|revoked| revoked.load(Ordering::Acquire))
    }

    fn set_phase(&self, phase: PlaybackPhase, error: Option<String>) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.0.terminal() {
            *state = (phase, error.map(bounded_error));
        }
    }

    fn snapshot(&self) -> PlaybackSnapshot {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let phase = if self.is_stopping() && !state.0.terminal() {
            PlaybackPhase::Stopping
        } else {
            state.0
        };
        let timing = self.timing.get().copied().unwrap_or_default();
        PlaybackSnapshot {
            phase,
            error: state.1.clone(),
            source_frames: timing.source_frames,
            source_sample_rate: timing.source_sample_rate,
            device_sample_rate: timing.device_sample_rate,
            device_frames: timing.device_frames,
            copied_device_frames: self.copied_device_frames.load(Ordering::Acquire),
            diagnostics: self
                .wasapi_diagnostics
                .get()
                .map(|handle| handle.snapshot().into()),
        }
    }
}

fn bounded_error(mut message: String) -> String {
    if message.len() > MAX_ERROR_BYTES {
        let mut end = MAX_ERROR_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str(" [truncated]");
    }
    message
}

fn predicted_tail_nanos(
    timestamp: cpal::OutputStreamTimestamp,
    copied_frames: usize,
    sample_rate: u32,
) -> Option<u64> {
    if sample_rate == 0 {
        return None;
    }
    let delay = timestamp
        .playback
        .checked_duration_since(timestamp.callback)?
        .as_nanos();
    let frames = (copied_frames as u128 * 1_000_000_000_u128 + u128::from(sample_rate) - 1)
        / u128::from(sample_rate);
    let duration = delay
        .checked_add(frames)?
        .checked_add(DRAIN_INTERVAL.as_nanos())?;
    (duration <= MAX_PREDICTED_DRAIN.as_nanos())
        .then(|| u64::try_from(duration).ok())
        .flatten()
}

/// Nonblocking controller for one worker and one output stream.
pub struct PlaybackHandle {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl PlaybackHandle {
    /// Move an already-open, stable source into a dedicated playback thread.
    /// Successful return means the thread was created, not that playback began.
    pub fn start_file(file: File) -> Result<Self, String> {
        Self::start_file_with_stop(file, Arc::default())
    }

    /// Share the supervisor's stop flag with the native worker and callback.
    pub fn start_file_with_stop(
        file: File,
        stop_requested: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        Self::start_source(
            OutputRoute::DefaultWasapi,
            stop_requested,
            None,
            move || {
                let reader = BufReader::with_capacity(WAV_READER_BUFFER_BYTES, file);
                let wav = WavStream::open(reader)
                    .map_err(|error| format!("cannot inspect playback WAV: {error}"))?;
                Ok(PlaybackSource::whole(wav))
            },
        )
    }

    /// Reopen the selected WAV by the identity pinned by its analysis reader.
    /// Call this on a worker because opening the independent cursor can block.
    pub fn start_import_clip(
        source: &ImportedSource,
        channel: u16,
        range: Range<u64>,
        gain_db: f64,
        route: OutputRoute,
        stop_requested: Arc<AtomicBool>,
        source_revoked: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let held = source.wav_for_clip();
        let file = held
            .get_ref()
            .reopen()
            .map_err(|error| format!("无法打开所选 WAV 片段（{error}）"))?;
        let original_info = held.info();
        Self::start_source(route, stop_requested, Some(source_revoked), move || {
            let wav = WavStream::open(BufReader::with_capacity(WAV_READER_BUFFER_BYTES, file))
                .map_err(|error| format!("无法读取所选 WAV 片段（{error}）"))?;
            if wav.info() != original_info {
                return Err("所选 WAV 的格式已变化".into());
            }
            PlaybackSource::clip(wav, channel, range, gain_db)
        })
    }

    /// Play a verified run from the caller's original pinned reader. The
    /// reader, directory anchors and any file evidence remain owned by this
    /// output worker until device teardown.
    pub fn start_run_with_stop<R: Read + Seek + Send + 'static>(
        reader: R,
        columns: Vec<u16>,
        range: Range<u64>,
        gain_db: f64,
        route: OutputRoute,
        stop_requested: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        Self::start_source(route, stop_requested, None, move || {
            let wav = WavStream::open(BufReader::with_capacity(WAV_READER_BUFFER_BYTES, reader))
                .map_err(|error| format!("无法读取本次运行的录音（{error}）"))?;
            PlaybackSource::mixed_clip(wav, columns, range, gain_db)
        })
    }

    fn start_source<R: Read + Seek>(
        route: OutputRoute,
        stop_requested: Arc<AtomicBool>,
        source_revoked: Option<Arc<AtomicBool>>,
        open: impl FnOnce() -> Result<PlaybackSource<R>, String> + Send + 'static,
    ) -> Result<Self, String> {
        let shared = Arc::new(Shared::new(stop_requested, source_revoked));
        let owner = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("wav-playback".into())
            .spawn(move || {
                crate::audio_output::elevate_audio_worker_thread();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if owner.is_stopping() {
                        return Ok(Outcome::Stopped);
                    }
                    run_playback(open()?, route, &owner)
                }));
                match result {
                    Ok(Ok(Outcome::Submitted)) => owner.set_phase(PlaybackPhase::Submitted, None),
                    Ok(Ok(Outcome::Stopped)) => owner.set_phase(PlaybackPhase::Stopped, None),
                    Ok(Err(error)) => owner.set_phase(PlaybackPhase::Failed, Some(error)),
                    Err(_) => owner.set_phase(
                        PlaybackPhase::Failed,
                        Some("playback worker panicked".into()),
                    ),
                }
            })
            .map_err(|error| format!("cannot start playback worker: {error}"))?;
        Ok(Self {
            shared,
            thread: Some(worker),
        })
    }

    /// Request cancellation without waiting for file I/O, callbacks, or driver teardown.
    pub fn request_stop(&self) {
        if self.thread.is_some() {
            self.shared.stop_requested.store(true, Ordering::Release);
        }
    }

    pub fn status(&self) -> PlaybackSnapshot {
        self.shared.snapshot()
    }

    /// Return true only after the worker has exited and its thread was joined.
    /// This never waits for a worker that is still running.
    pub fn try_join(&mut self) -> bool {
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            return false;
        }
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                self.shared.set_phase(
                    PlaybackPhase::Failed,
                    Some("playback worker panicked during teardown".into()),
                );
            }
        }
        true
    }
}

impl Drop for PlaybackHandle {
    fn drop(&mut self) {
        self.request_stop();
    }
}

enum Outcome {
    Submitted,
    Stopped,
}

struct PlaybackSource<R> {
    wav: WavStream<R>,
    range: Range<u64>,
    mono: Option<MonoClip>,
    resampler: Option<MonoResampler>,
}

struct MonoClip {
    columns: Vec<u16>,
    gain: f64,
    scratch: Vec<f64>,
}

impl<R: Read + Seek> PlaybackSource<R> {
    fn whole(wav: WavStream<R>) -> Self {
        let range = 0..wav.info().frames;
        Self {
            wav,
            range,
            mono: None,
            resampler: None,
        }
    }

    fn clip(
        wav: WavStream<R>,
        channel: u16,
        range: Range<u64>,
        gain_db: f64,
    ) -> Result<Self, String> {
        if !(-60.0..=35.0).contains(&gain_db) {
            return Err("配置中的监听增益无效".into());
        }
        Self::mixed_clip(wav, vec![channel], range, gain_db)
    }

    fn mixed_clip(
        mut wav: WavStream<R>,
        columns: Vec<u16>,
        range: Range<u64>,
        gain_db: f64,
    ) -> Result<Self, String> {
        let info = wav.info();
        let mut unique = std::collections::HashSet::new();
        if columns.is_empty()
            || range.is_empty()
            || range.end > info.frames
            || columns
                .iter()
                .any(|&channel| channel >= info.channels || !unique.insert(channel))
        {
            return Err("请选择 WAV 内的有效通道和片段".into());
        }
        if !(-60.0..=35.0).contains(&gain_db) {
            return Err("配置中的监听增益无效".into());
        }
        wav.seek_frame(range.start)
            .map_err(|error| format!("无法定位 WAV 片段（{error}）"))?;
        let mut scratch = Vec::new();
        if columns.len() > 1 {
            let input_channels = usize::from(info.channels);
            let sample_bytes = usize::from(info.bytes_per_sample);
            // Keep decoding and mixing inside the existing streaming WAV
            // read budget, including high-channel-count import data.
            let frames =
                (crate::playback_wav::MAX_READ_BYTES / (input_channels * sample_bytes)).max(1);
            let samples = frames * input_channels;
            scratch
                .try_reserve_exact(samples)
                .map_err(|error| error.to_string())?;
            scratch.resize(samples, 0.0);
        }
        Ok(Self {
            wav,
            range,
            mono: Some(MonoClip {
                columns,
                gain: 10.0_f64.powf(gain_db / 20.0),
                scratch,
            }),
            resampler: None,
        })
    }

    fn input_channels(&self) -> usize {
        if self.mono.is_some() {
            1
        } else {
            usize::from(self.wav.info().channels)
        }
    }

    fn source_frames(&self) -> u64 {
        self.range.end - self.range.start
    }

    fn frames(&self) -> u64 {
        self.resampler
            .as_ref()
            .map_or_else(|| self.source_frames(), MonoResampler::output_frames)
    }

    fn frames_read(&self) -> u64 {
        self.resampler.as_ref().map_or_else(
            || self.wav.frames_read() - self.range.start,
            MonoResampler::produced_frames,
        )
    }

    fn set_output_rate(&mut self, rate: u32, cancelled: &impl Fn() -> bool) -> Result<(), String> {
        let source_rate = self.wav.info().sample_rate;
        if source_rate != rate {
            if self.mono.is_none() {
                return Err("此播放转换需要单声道片段".into());
            }
            let converter = MonoResampler::new(source_rate, rate, self.source_frames(), cancelled)
                .map_err(|error| error.to_string())?;
            self.resampler = Some(converter);
        }
        Ok(())
    }

    fn read_block(
        &mut self,
        samples: &mut [f64],
        cancelled: &impl Fn() -> bool,
    ) -> Result<usize, String> {
        let Self {
            wav,
            range,
            mono,
            resampler,
        } = self;
        let mut read_source =
            |target: &mut [f64]| read_source_frames(wav, range.end, mono.as_mut(), target);
        match resampler {
            Some(converter) => converter.read_frames(samples, read_source, cancelled),
            None => read_source(samples),
        }
    }

    fn render_block(
        &mut self,
        source: &mut [f64],
        output: &mut [f32],
        output_channels: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<usize, String> {
        let frames = self.read_block(source, cancelled)?;
        let input_channels = self.input_channels();
        render_block(
            &source[..frames * input_channels],
            input_channels,
            &mut output[..frames * output_channels],
            output_channels,
            frames,
            self.mono.as_ref().map(|mono| mono.gain),
        )?;
        Ok(frames)
    }
}

/// Render a saved clip as mono at its native rate without opening an output device.
/// Intended for headless callers that need to hold the rendered clip in memory.
pub fn render_clip_to_vec(
    reader: impl Read + Seek,
    columns: Vec<u16>,
    range: Range<u64>,
    gain_db: f64,
) -> Result<Vec<f32>, String> {
    let wav = WavStream::open(reader).map_err(|error| error.to_string())?;
    let mut clip = PlaybackSource::mixed_clip(wav, columns, range, gain_db)?;
    let mut source = [0.0; BLOCK_FRAMES];
    let mut output = [0.0; BLOCK_FRAMES];
    let mut rendered = Vec::new();
    while clip.frames_read() < clip.frames() {
        let frames = clip.render_block(&mut source, &mut output, 1, &|| false)?;
        if frames == 0 {
            return Err("playback WAV ended before its declared frame count".into());
        }
        rendered.try_reserve(frames).map_err(|error| error.to_string())?;
        rendered.extend_from_slice(&output[..frames]);
    }
    Ok(rendered)
}

fn read_source_frames<R: Read + Seek>(
    wav: &mut WavStream<R>,
    end: u64,
    mut mono: Option<&mut MonoClip>,
    source: &mut [f64],
) -> Result<usize, String> {
    let channels = mono
        .as_ref()
        .map_or(usize::from(wav.info().channels), |_| 1);
    let remaining = end - wav.frames_read();
    let expected = remaining.min((source.len() / channels) as u64) as usize;
    // A decoder call has a 64 KiB input budget. High-channel-count
    // imports can take several reads to fill one playback queue block.
    let mut read = 0;
    while read < expected {
        let target = &mut source[read * channels..expected * channels];
        let frames = match mono.as_deref_mut() {
            Some(clip) if clip.columns.len() == 1 => wav.read_channel(clip.columns[0], target),
            Some(clip) => {
                let input_channels = usize::from(wav.info().channels);
                let capacity = target.len().min(clip.scratch.len() / input_channels);
                let result = wav.read_frames(&mut clip.scratch[..capacity * input_channels]);
                if let Ok(frames) = result {
                    for (output, frame) in target
                        .iter_mut()
                        .zip(clip.scratch[..frames * input_channels].chunks_exact(input_channels))
                    {
                        *output = clip
                            .columns
                            .iter()
                            .map(|&channel| frame[usize::from(channel)])
                            .sum::<f64>()
                            / clip.columns.len() as f64;
                    }
                }
                result
            }
            None => wav.read_frames(target),
        }
        .map_err(|error| format!("cannot decode playback WAV: {error}"))?;
        if frames == 0 {
            return Err("playback WAV ended before its declared frame count".into());
        }
        read += frames;
    }
    Ok(read)
}

/// A block has exactly one source frame per output frame; this maps channels
/// and clips finite values for output without changing source playback speed.
fn render_block(
    source: &[f64],
    source_channels: usize,
    output: &mut [f32],
    output_channels: usize,
    frames: usize,
    mono_gain: Option<f64>,
) -> Result<(), String> {
    if source_channels == 0
        || output_channels == 0
        || source_channels > output_channels
        || source.len()
            != frames
                .checked_mul(source_channels)
                .ok_or("source sample overflow")?
        || output.len()
            != frames
                .checked_mul(output_channels)
                .ok_or("output sample overflow")?
    {
        return Err("audio channel mapping is invalid".into());
    }
    let render = |sample: f64| {
        let gained = sample * mono_gain.unwrap_or(1.0);
        if !sample.is_finite() || !gained.is_finite() {
            return Err("audio contains a non-finite sample".to_owned());
        }
        Ok(gained.clamp(-1.0, 1.0) as f32)
    };
    for (input, target) in source
        .chunks_exact(source_channels)
        .zip(output.chunks_exact_mut(output_channels))
    {
        if source_channels == 1 {
            target.fill(render(input[0])?);
        } else {
            target.fill(0.0);
            for (dest, &sample) in target.iter_mut().zip(input) {
                *dest = render(sample)?;
            }
        }
    }
    Ok(())
}

fn buffer_fault(control: &PlaybackControl) -> Option<String> {
    match control.status().phase {
        playback_buffer::PlaybackPhase::Failed(fault) => {
            Some(format!("playback buffer or device failed: {fault:?}"))
        }
        _ => None,
    }
}

fn decode_and_push<R: Read + Seek>(
    wav: &mut PlaybackSource<R>,
    producer: &mut PlaybackProducer,
    control: &PlaybackControl,
    shared: &Shared,
    source: &mut [f64],
    output: &mut [f32],
    output_channels: usize,
) -> Result<bool, String> {
    if !playback_progress(control, shared)? {
        return Ok(false);
    }
    let start = wav.frames_read();
    let frames = match wav.render_block(source, output, output_channels, &|| shared.is_stopping()) {
        Ok(frames) => frames,
        Err(_) if shared.is_stopping() => return Ok(false),
        Err(error) => {
            producer.source_error();
            return Err(error);
        }
    };
    if frames == 0 {
        return Err("playback WAV ended before its declared frame count".into());
    }
    let out_count = frames * output_channels;
    let mut last_callback = Instant::now();
    let mut last_count = shared.callbacks.load(Ordering::Acquire);
    loop {
        if !playback_progress(control, shared)? {
            return Ok(false);
        }
        match producer.push(start, &output[..out_count]) {
            Ok(()) => return Ok(true),
            Err(PlaybackError::WouldBlock) => {
                let count = shared.callbacks.load(Ordering::Acquire);
                if count != last_count {
                    last_count = count;
                    last_callback = Instant::now();
                }
                if last_callback.elapsed() >= DEVICE_PROGRESS_TIMEOUT {
                    return Err("output device stopped providing callbacks".into());
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => return Err(format!("cannot queue playback samples: {error:?}")),
        }
    }
}

fn playback_progress(control: &PlaybackControl, shared: &Shared) -> Result<bool, String> {
    #[cfg(feature = "asio")]
    if let Some(integrity) = shared.asio_integrity.get() {
        let faults = integrity.faults();
        if faults != 0 {
            return Err(format!("ASIO 输出流异常（驱动状态 {faults}）"));
        }
    }
    if let Some(error) = buffer_fault(control) {
        return Err(error);
    }
    Ok(!shared.is_stopping())
}

fn activate_output(
    control: &mut PlaybackControl,
    shared: &Shared,
    play: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if playback_progress(control, shared)? {
        control
            .start()
            .map_err(|error| format!("cannot start playback buffer: {error:?}"))?;
        if !shared.is_stopping() {
            let started = play();
            if !shared.is_stopping() {
                started?;
            }
        }
    }
    Ok(())
}

enum OutputStream {
    Wasapi(cpal::Stream),
    #[cfg(feature = "asio")]
    Asio(AsioPlayback),
}

enum PreparedOutput {
    Wasapi(cpal::Device, cpal::StreamConfig),
    #[cfg(feature = "asio")]
    Asio {
        stream: AsioPlayback,
        handoff: Arc<ArrayQueue<AsioCallback>>,
    },
}

impl PreparedOutput {
    fn close(self) -> Result<(), String> {
        match self {
            Self::Wasapi(..) => Ok(()),
            #[cfg(feature = "asio")]
            Self::Asio { mut stream, .. } => stream.close(),
        }
    }
}

struct OutputCallback {
    consumer: PlaybackConsumer,
    shared: Arc<Shared>,
    device_rate: u32,
}

impl OutputCallback {
    fn fill(&mut self, samples: &mut [f32], info: &cpal::OutputCallbackInfo) {
        let consumer = &mut self.consumer;
        Self::fill_if_active(&self.shared, samples, info, self.device_rate, |samples| {
            consumer.fill(samples)
        });
    }

    fn fill_if_active(
        shared: &Shared,
        samples: &mut [f32],
        info: &cpal::OutputCallbackInfo,
        device_rate: u32,
        fill: impl FnOnce(&mut [f32]) -> FillReport,
    ) {
        if shared.is_stopping() {
            samples.fill(0.0);
            return;
        }
        let report = fill(samples);
        // Revocation can race the consumer copy. Silence this buffer before
        // reporting any device frames or handing it back to the driver.
        if shared.is_stopping() {
            samples.fill(0.0);
            return;
        }
        if report.reached_end && report.copied_frames != 0 {
            let nanos = predicted_tail_nanos(info.timestamp(), report.copied_frames, device_rate)
                .unwrap_or(u64::MAX);
            shared.predicted_tail_nanos.store(nanos, Ordering::Release);
        }
        shared
            .copied_device_frames
            .fetch_add(report.copied_frames as u64, Ordering::Release);
        if report.reached_end && report.copied_frames == 0 {
            shared.callbacks_after_end.fetch_add(1, Ordering::Release);
        }
        shared.callbacks.fetch_add(1, Ordering::Release);
    }
}

#[cfg(feature = "asio")]
struct AsioCallback {
    output: OutputCallback,
    fault: PlaybackFaultHandle,
}

impl OutputStream {
    fn play(&self) -> Result<(), String> {
        match self {
            Self::Wasapi(stream) => stream
                .play()
                .map_err(|error| format!("cannot start WASAPI output: {error}")),
            #[cfg(feature = "asio")]
            Self::Asio(playback) => playback.0.as_ref().expect("open ASIO output").play(),
        }
    }

    fn close(self) -> Result<(), String> {
        match self {
            Self::Wasapi(stream) => {
                drop(stream);
                Ok(())
            }
            #[cfg(feature = "asio")]
            Self::Asio(mut playback) => playback.close(),
        }
    }
}

#[cfg(feature = "asio")]
struct AsioPlayback(Option<asio_owner::OwnedStream>);

#[cfg(feature = "asio")]
impl AsioPlayback {
    fn prime(&self, shared: &Arc<Shared>) -> Result<u32, String> {
        let shared = Arc::clone(shared);
        self.0
            .as_ref()
            .expect("open ASIO output")
            .prime_playback(move || shared.is_stopping())
    }

    fn close_priming(&mut self) -> Result<asio_owner::PlaybackPrimingClose, String> {
        self.0
            .take()
            .expect("open ASIO output")
            .close_priming_playback()
    }

    fn close(&mut self) -> Result<(), String> {
        let Some(stream) = self.0.take() else {
            return Ok(());
        };
        // This worker holds its Playback admission until the original owner
        // responds. A pending driver call must never certify a stopped clip.
        stream
            .close()
            .recv()
            .map_err(|_| "未收到 ASIO 输出关闭确认".to_owned())?
    }
}

#[cfg(feature = "asio")]
impl Drop for AsioPlayback {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(feature = "asio")]
fn open_asio_playback(
    route: OutputRoute,
    source_rate: u32,
    driver: Arc<AudioProcessLease>,
    handoff: Arc<ArrayQueue<AsioCallback>>,
) -> Result<(AsioPlayback, CaptureIntegrityHandle), String> {
    let (owner, integrity) = asio_owner::open_playback(driver, move || {
        let (host, selector) = output_selector(&route)?;
        let device = open_output_device(host, selector)?;
        let preferred_rate = match &route {
            OutputRoute::Bound(endpoint) => Some(endpoint.sample_rate),
            OutputRoute::Legacy { sample_rate, .. } => *sample_rate,
            _ => None,
        };
        let supported = device
            .supported_output_configs()
            .map_err(|error| error.to_string())?;
        let candidates = supported.filter_map(|range| {
            if range.channels() != 1 || !supports_output_format(host, range.sample_format()) {
                return None;
            }
            output_rate_range(host, range.min_sample_rate(), range.max_sample_rate())
                .map(|(rate, _)| (rate, range.sample_format()))
        });
        let (rate, format) = choose_asio_format(candidates, preferred_rate, source_rate)
            .ok_or("ASIO 输出没有可用的单通道原生格式和采样率")?;
        let config = cpal::StreamConfig {
            channels: 1,
            sample_rate: rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let cpal::platform::DeviceInner::Asio(device) = device.into_inner() else {
            return Err("未找到所选 ASIO 输出端点".into());
        };
        let stream = match format {
            SampleFormat::F32 => device.build_exclusive_output_stream_raw(
                config,
                format,
                ASIO_MAX_CALLBACK_FRAMES,
                convert_asio_callback(handoff, |value| value),
            ),
            SampleFormat::I16 => device.build_exclusive_output_stream_raw(
                config,
                format,
                ASIO_MAX_CALLBACK_FRAMES,
                convert_asio_callback(handoff, |value| (value * 32_768.0) as i16),
            ),
            SampleFormat::I24 => device.build_exclusive_output_stream_raw(
                config,
                format,
                ASIO_MAX_CALLBACK_FRAMES,
                convert_asio_callback(handoff, quantize_i24),
            ),
            SampleFormat::I32 => device.build_exclusive_output_stream_raw(
                config,
                format,
                ASIO_MAX_CALLBACK_FRAMES,
                convert_asio_callback(handoff, |value| (value * 2_147_483_648.0) as i32),
            ),
            _ => unreachable!("output format was checked"),
        }
        .map_err(|error| format!("无法打开 ASIO 输出：{error}"))?;
        let integrity = stream
            .exclusive_output_integrity()
            .expect("exclusive ASIO output has integrity evidence");
        Ok((
            cpal::Stream::from(cpal::platform::StreamInner::Asio(stream)),
            integrity,
        ))
    })?;
    Ok((AsioPlayback(Some(owner)), integrity))
}

#[cfg(feature = "asio")]
#[derive(Debug, PartialEq, Eq)]
enum AfterAsioPrimeFailure {
    Retry,
    Stopped,
}

#[cfg(feature = "asio")]
fn after_asio_prime_failure(
    error: String,
    closed: Result<asio_owner::PlaybackPrimingClose, String>,
    retry_available: bool,
    shared: &Shared,
) -> Result<AfterAsioPrimeFailure, String> {
    let closed = closed.map_err(|close| format!("{error}（ASIO 关闭异常：{close}）"))?;
    if shared.is_stopping() {
        return Ok(AfterAsioPrimeFailure::Stopped);
    }
    let released_after_reset = closed.reset_during_prime && closed.faults == RESET;
    if released_after_reset && retry_available && shared.timing.get().is_none() {
        return Ok(AfterAsioPrimeFailure::Retry);
    }
    if closed.faults != 0 && !released_after_reset {
        return Err(format!("{error}（ASIO 驱动状态 {}）", closed.faults));
    }
    Err(error)
}

#[cfg(feature = "asio")]
fn prepare_asio_output(
    route: &OutputRoute,
    source_rate: u32,
    driver: &Arc<AudioProcessLease>,
    shared: &Arc<Shared>,
) -> Result<Option<(PreparedOutput, u32)>, String> {
    // No callback can take the playback consumer before a stream is primed.
    let handoff = Arc::new(ArrayQueue::new(1));
    let mut retry_available = true;
    while !shared.is_stopping() {
        let (mut stream, integrity) = open_asio_playback(
            route.clone(),
            source_rate,
            Arc::clone(driver),
            Arc::clone(&handoff),
        )?;
        match stream.prime(shared) {
            Ok(rate) if !shared.is_stopping() => {
                shared
                    .asio_integrity
                    .set(integrity)
                    .map_err(|_| "ASIO 输出确认句柄重复".to_owned())?;
                return Ok(Some((PreparedOutput::Asio { stream, handoff }, rate)));
            }
            Ok(_) => {
                stream.close()?;
                return Ok(None);
            }
            Err(error) => {
                match after_asio_prime_failure(
                    error,
                    stream.close_priming(),
                    retry_available,
                    shared,
                )? {
                    AfterAsioPrimeFailure::Stopped => return Ok(None),
                    AfterAsioPrimeFailure::Retry => retry_available = false,
                }
            }
        }
    }
    Ok(None)
}

#[cfg(feature = "asio")]
fn choose_asio_format(
    candidates: impl Iterator<Item = (u32, SampleFormat)>,
    preferred_rate: Option<u32>,
    source_rate: u32,
) -> Option<(u32, SampleFormat)> {
    candidates.min_by_key(|&(rate, _)| {
        (
            Some(rate) != preferred_rate,
            rate.abs_diff(source_rate),
            rate,
        )
    })
}

#[cfg(feature = "asio")]
fn quantize_i24(value: f32) -> cpal::I24 {
    let code = (value * 8_388_608.0) as i32;
    // The generic f32-to-I24 conversion assumes input below +1.0. A
    // clipped +1.0 must reach I24::MAX, never wrap to the negative rail.
    cpal::I24::new(code.clamp(-8_388_608, 8_388_607)).expect("saturated 24-bit PCM")
}

#[cfg(feature = "asio")]
fn convert_asio_callback<T: cpal::SizedSample + 'static>(
    handoff: Arc<ArrayQueue<AsioCallback>>,
    convert: fn(f32) -> T,
) -> impl FnMut(&mut cpal::Data, &cpal::OutputCallbackInfo) + Send + 'static {
    // ASIO review is mono. Allocate the conversion buffer on the owner
    // before SDK start. No callback can enlarge it.
    let mut scratch = vec![0.0_f32; ASIO_MAX_CALLBACK_FRAMES as usize];
    let mut current = None;
    move |buffer, info| {
        if current.is_none() {
            current = handoff.pop();
        }
        let Some(callback) = current.as_mut() else {
            if let Some(output) = buffer.as_slice_mut::<T>() {
                output.fill(T::EQUILIBRIUM);
            }
            return;
        };
        let Some(output) = buffer.as_slice_mut::<T>() else {
            callback.fault.device_error();
            return;
        };
        let Some(input) = scratch.get_mut(..output.len()) else {
            output.fill(T::EQUILIBRIUM);
            callback.fault.device_error();
            return;
        };
        callback.output.fill(input, info);
        for (sample, &value) in output.iter_mut().zip(input.iter()) {
            *sample = convert(value);
        }
    }
}

fn run_playback<R: Read + Seek>(
    mut wav: PlaybackSource<R>,
    route: OutputRoute,
    shared: &Arc<Shared>,
) -> Result<Outcome, String> {
    if shared.is_stopping() {
        return Ok(Outcome::Stopped);
    }
    let info = wav.wav.info();
    let source_frames = wav.source_frames();
    if source_frames == 0 {
        return Err("playback WAV has no audio frames".into());
    }
    if !(8_000..=384_000).contains(&info.sample_rate) {
        return Err("WAV sample rate is outside the supported playback range".into());
    }
    if shared.is_stopping() {
        return Ok(Outcome::Stopped);
    }
    let (host, _) = output_selector(&route)?;
    output_host_id(host)?;
    let driver = match host {
        OutputHost::Wasapi => acquire_wasapi_output_lease(
            AudioProcessLease::try_acquire_wasapi_output,
            || shared.is_stopping(),
            WASAPI_LEASE_RETRY_BUDGET,
        ),
        OutputHost::Asio => AudioProcessLease::try_acquire().map(Some),
    };
    let Some(driver) = driver.map_err(|error| error.to_string())? else {
        return Ok(Outcome::Stopped);
    };
    let driver = Arc::new(driver);
    let (device, device_rate, channels) = match host {
        OutputHost::Wasapi => {
            // Keep the legacy whole-file rate; mono clips resample on this worker.
            let desired_rate = wav.mono.is_none().then_some(info.sample_rate);
            let (device, config, rate) =
                prepare_wasapi_output_for_rate(&route, desired_rate, WASAPI_REPLAY_BUFFER_MS)?;
            (
                PreparedOutput::Wasapi(device, config),
                rate,
                usize::from(config.channels),
            )
        }
        #[cfg(feature = "asio")]
        OutputHost::Asio => {
            // Match legacy mono replay on the driver's first native lane.
            let Some((device, rate)) =
                prepare_asio_output(&route, info.sample_rate, &driver, shared)?
            else {
                return Ok(Outcome::Stopped);
            };
            (device, rate, 1)
        }
        #[cfg(not(feature = "asio"))]
        OutputHost::Asio => return Err("此构建未启用 ASIO 输出".into()),
    };
    match wav.set_output_rate(device_rate, &|| shared.is_stopping()) {
        Err(_) if shared.is_stopping() => {
            device.close()?;
            return Ok(Outcome::Stopped);
        }
        Err(error) => return Err(error),
        Ok(()) => {}
    };
    let frames = wav.frames();
    shared
        .timing
        .set(PlaybackTiming {
            source_sample_rate: info.sample_rate,
            source_frames,
            device_sample_rate: device_rate,
            device_frames: frames,
        })
        .map_err(|_| "playback timing already published")?;
    let input_channels = wav.input_channels();
    if channels == 0 || channels > MAX_CHANNELS || input_channels > channels {
        return Err(format!(
            "output device has {channels} channels; playback needs {input_channels}"
        ));
    }
    let spec = PlaybackSpec {
        channels,
        expected_frames: frames,
        block_frames: BLOCK_FRAMES,
        slots: POOL_SLOTS,
        prefill_frames: PREFILL_FRAMES,
        max_callback_frames: MAX_CALLBACK_FRAMES,
    };
    let (mut producer, consumer, mut control) = playback_buffer::new(spec)
        .map_err(|error| format!("cannot allocate playback buffer: {error:?}"))?;
    let reporter = control
        .fault_handle()
        .map_err(|error| format!("cannot create output error reporter: {error:?}"))?;
    let mut source = vec![0.0_f64; BLOCK_FRAMES * input_channels];
    let mut output = vec![0.0_f32; BLOCK_FRAMES * channels];
    let required = (PREFILL_FRAMES as u64).min(frames);
    while wav.frames_read() < required {
        if !decode_and_push(
            &mut wav,
            &mut producer,
            &control,
            shared,
            &mut source,
            &mut output,
            channels,
        )? {
            let _ = control.request_stop();
            device.close()?;
            return Ok(Outcome::Stopped);
        }
    }
    let complete_source = wav.frames_read() == frames;
    if complete_source {
        producer
            .finish()
            .map_err(|error| format!("cannot finish playback source: {error:?}"))?;
    }
    if !playback_progress(&control, shared)? {
        let _ = control.request_stop();
        device.close()?;
        return Ok(Outcome::Stopped);
    }

    let mut callback = OutputCallback {
        consumer,
        shared: Arc::clone(shared),
        device_rate,
    };
    let stream = match device {
        PreparedOutput::Wasapi(device, config) => {
            let opened = driver.guard_native_setup(
                "WASAPI 打开输出流时异常终止，无法确认设备已释放",
                || {
                    device
                        .build_output_stream(
                            config,
                            move |samples, info| callback.fill(samples, info),
                            move |error| {
                                if !is_nonfatal_wasapi_priority_notice(&error) {
                                    reporter.device_error();
                                }
                            },
                            None,
                        )
                        .map_err(|error| format!("cannot create WASAPI output stream: {error}"))
                },
            );
            match opened {
                Ok(stream) => {
                    if let Some(diagnostics) = stream.output_diagnostics_handle() {
                        shared
                            .wasapi_diagnostics
                            .set(diagnostics)
                            .map_err(|_| "WASAPI output diagnostics already published")?;
                    }
                    OutputStream::Wasapi(stream)
                }
                Err(_) if shared.is_stopping() && AudioProcessLease::check_quarantine().is_ok() => {
                    return Ok(Outcome::Stopped);
                }
                Err(error) => return Err(error),
            }
        }
        #[cfg(feature = "asio")]
        PreparedOutput::Asio { stream, handoff } => {
            handoff
                .push(AsioCallback {
                    output: callback,
                    fault: reporter,
                })
                .map_err(|_| "ASIO 播放缓冲已交接")?;
            // The callback owns the final queue handle. Even if it never
            // takes the consumer, confirmed stream close retires it.
            drop(handoff);
            OutputStream::Asio(stream)
        }
    };
    // Native construction may block while capture, a stop request, or a
    // revoked import cancels the clip. Do not activate that stream.
    activate_output(&mut control, shared, || stream.play())?;

    let mut last_count = shared.callbacks.load(Ordering::Acquire);
    let mut last_callback = Instant::now();
    let mut playing = false;
    while wav.frames_read() < frames {
        if !playback_progress(&control, shared)? {
            break;
        }
        if !decode_and_push(
            &mut wav,
            &mut producer,
            &control,
            shared,
            &mut source,
            &mut output,
            channels,
        )? {
            break;
        }
        let count = shared.callbacks.load(Ordering::Acquire);
        note_playing(shared, &mut playing);
        if count != last_count {
            last_count = count;
            last_callback = Instant::now();
        }
        if last_callback.elapsed() >= DEVICE_PROGRESS_TIMEOUT {
            return Err("output device stopped providing callbacks".into());
        }
    }
    if shared.is_stopping() {
        let _ = control.request_stop();
        drop(producer);
        stream.close()?;
        if let Some(error) = buffer_fault(&control) {
            return Err(error);
        }
        control
            .finish_cancel()
            .map_err(|error| format!("cancelled playback did not quiesce: {error:?}"))?;
        return Ok(Outcome::Stopped);
    }
    if !complete_source {
        producer
            .finish()
            .map_err(|error| format!("cannot finish playback source: {error:?}"))?;
    }
    drop(producer);

    // CPAL's output callback runs before its backend releases that buffer.
    // A later callback proves the prior callback returned on this stream; a
    // bounded grace interval reduces tail truncation but is not a device clock.
    let mut drain_start = None;
    loop {
        if !playback_progress(&control, shared)? {
            let _ = control.request_stop();
            stream.close()?;
            if let Some(error) = buffer_fault(&control) {
                return Err(error);
            }
            control
                .finish_cancel()
                .map_err(|error| format!("cancelled playback did not quiesce: {error:?}"))?;
            return Ok(Outcome::Stopped);
        }
        let count = shared.callbacks.load(Ordering::Acquire);
        note_playing(shared, &mut playing);
        if count != last_count {
            last_count = count;
            last_callback = Instant::now();
        }
        if last_callback.elapsed() >= DEVICE_PROGRESS_TIMEOUT {
            return Err("output device stopped providing callbacks".into());
        }
        if shared.copied_device_frames.load(Ordering::Acquire) == frames {
            let start = *drain_start.get_or_insert_with(|| {
                shared.set_phase(PlaybackPhase::Draining, None);
                Instant::now()
            });
            let predicted_tail = shared.predicted_tail_nanos.load(Ordering::Acquire);
            if predicted_tail == u64::MAX {
                return Err(
                    "output device did not provide a usable final playback timestamp".into(),
                );
            }
            if shared.callbacks_after_end.load(Ordering::Acquire) > 0
                && start.elapsed() >= Duration::from_nanos(predicted_tail)
            {
                break;
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
    // Do not invent consumed acknowledgements. Closing the pool through its
    // cancellation path only releases resources; the outer outcome is the
    // more limited Submitted state described above.
    control
        .request_stop()
        .map_err(|error| format!("cannot close playback buffer: {error:?}"))?;
    stream.close()?;
    if let Some(error) = buffer_fault(&control) {
        return Err(error);
    }
    control
        .finish_cancel()
        .map_err(|error| format!("playback did not quiesce: {error:?}"))?;
    Ok(if shared.is_stopping() {
        Outcome::Stopped
    } else {
        Outcome::Submitted
    })
}

fn note_playing(shared: &Shared, playing: &mut bool) {
    if !*playing && shared.copied_device_frames.load(Ordering::Acquire) != 0 {
        shared.set_phase(PlaybackPhase::Playing, None);
        *playing = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_pool_supports_all_output_layouts() {
        assert_eq!((BLOCK_FRAMES, POOL_SLOTS), (512, 64));
        assert_eq!((PREFILL_FRAMES, MAX_CALLBACK_FRAMES), (8192, 8192));
        for channels in [1, 2, 6, MAX_CHANNELS] {
            for expected_frames in [3, 48_000] {
                assert!(playback_buffer::new(PlaybackSpec {
                    channels,
                    expected_frames,
                    block_frames: BLOCK_FRAMES,
                    slots: POOL_SLOTS,
                    prefill_frames: PREFILL_FRAMES,
                    max_callback_frames: MAX_CALLBACK_FRAMES,
                })
                .is_ok());
            }
        }
    }

    #[cfg(feature = "asio")]
    #[test]
    fn expanded_pool_does_not_expand_asio_admission() {
        assert_eq!(ASIO_MAX_CALLBACK_FRAMES, 4096);
    }

    #[test]
    fn wasapi_buffer_has_mode_specific_headroom_and_safe_bounds() {
        assert_eq!(
            wasapi_fixed_buffer_frames(48_000, WASAPI_REPLAY_BUFFER_MS),
            3840
        );
        assert_eq!(
            wasapi_fixed_buffer_frames(48_000, WASAPI_MONITOR_BUFFER_MS),
            2880
        );
        assert_eq!(
            wasapi_fixed_buffer_frames(48_001, WASAPI_REPLAY_BUFFER_MS),
            3841
        );
        for ms in [WASAPI_REPLAY_BUFFER_MS, WASAPI_MONITOR_BUFFER_MS] {
            for rate in 8_000..=384_000 {
                assert!((1024..=4096).contains(&wasapi_fixed_buffer_frames(rate, ms)));
            }
            assert_eq!(wasapi_fixed_buffer_frames(8_000, ms), 1024);
            assert_eq!(wasapi_fixed_buffer_frames(384_000, ms), 4096);
        }
        assert_eq!(wasapi_fixed_buffer_frames(u32::MAX, u32::MAX), 4096);
    }

    #[test]
    fn wasapi_lease_retries_busy_until_released() {
        let mut attempts = 0;
        let result = acquire_wasapi_output_lease(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(AudioLeaseError::Busy)
                } else {
                    Ok(42)
                }
            },
            || false,
            Duration::from_millis(350),
        );
        assert_eq!(result, Ok(Some(42)));
        assert_eq!(attempts, 3);
    }

    #[test]
    fn wasapi_lease_stops_without_another_attempt() {
        assert_eq!(
            acquire_wasapi_output_lease::<()>(
                || panic!("cancelled playback attempted to acquire a lease"),
                || true,
                Duration::from_millis(350),
            ),
            Ok(None)
        );
        // Stop racing an acquisition must neither retry nor retain a lease.
        for acquisition in [Err(AudioLeaseError::Busy), Ok(())] {
            let attempts = std::cell::Cell::new(0);
            let result = acquire_wasapi_output_lease(
                || {
                    attempts.set(attempts.get() + 1);
                    acquisition.clone()
                },
                || attempts.get() != 0,
                Duration::from_millis(350),
            );
            assert_eq!(result, Ok(None));
            assert_eq!(attempts.get(), 1);
        }
    }

    #[test]
    fn wasapi_lease_does_not_retry_nonbusy_errors() {
        for error in [
            AudioLeaseError::ShuttingDown,
            AudioLeaseError::Quarantined("driver did not close".into()),
            AudioLeaseError::Unavailable("event failed".into()),
        ] {
            let mut attempts = 0;
            let result = acquire_wasapi_output_lease::<()>(
                || {
                    attempts += 1;
                    Err(error.clone())
                },
                || false,
                Duration::from_millis(350),
            );
            assert_eq!(result, Err(error));
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn wasapi_lease_times_out_if_still_busy() {
        let budget = Duration::from_millis(25);
        let start = Instant::now();
        let result =
            acquire_wasapi_output_lease::<()>(|| Err(AudioLeaseError::Busy), || false, budget);
        assert_eq!(result, Err(AudioLeaseError::Busy));
        assert!(start.elapsed() >= budget);
    }

    #[test]
    fn wasapi_priority_warnings_are_not_fatal_device_errors() {
        use cpal::ErrorKind::{BackendError, RealtimeDenied, StreamInvalidated};

        assert!(is_nonfatal_wasapi_priority_notice(&cpal::Error::new(RealtimeDenied)));
        assert!(is_nonfatal_wasapi_priority_notice(&cpal::Error::with_message(
            BackendError,
            "WASAPI: Failed to promote audio thread to real-time priority: Access denied.",
        )));
        assert!(!is_nonfatal_wasapi_priority_notice(&cpal::Error::new(
            StreamInvalidated
        )));
        assert!(!is_nonfatal_wasapi_priority_notice(&cpal::Error::with_message(
            BackendError,
            "The output device stopped responding",
        )));
    }

    #[test]
    fn configured_output_selection_never_chooses_a_duplicate_or_default() {
        assert!(matches!(
            output_selector(&OutputRoute::DefaultWasapi),
            Ok((OutputHost::Wasapi, Selector::Default))
        ));
        let endpoint = OutputEndpoint {
            host: OutputHost::Wasapi,
            device_id: "wasapi:endpoint-2".into(),
            device_name: "Same display name".into(),
            sample_rate: 48_000,
        };
        assert!(matches!(
            output_selector(&OutputRoute::Bound(endpoint)),
            Ok((OutputHost::Wasapi, Selector::Id("wasapi:endpoint-2")))
        ));
        assert!(unique_output([Ok(1), Ok(2)].into_iter())
            .unwrap_err()
            .contains("多个"));
        assert!(unique_output(std::iter::empty::<Result<u8, String>>())
            .unwrap_err()
            .contains("未连接"));
        assert_eq!(unique_output([Ok(7)].into_iter()), Ok(7));
        assert_eq!(
            unique_output([Ok(7), Err("ambiguous metadata".into())].into_iter()),
            Err("ambiguous metadata".into())
        );
    }

    #[test]
    fn enumerated_rates_are_bounded_and_asio_rates_are_discrete() {
        assert_eq!(
            output_rate_range(OutputHost::Wasapi, 4_000, 768_000),
            Some((8_000, 384_000))
        );
        assert_eq!(output_rate_range(OutputHost::Wasapi, 1_000, 7_000), None);
        assert_eq!(output_rate_range(OutputHost::Asio, 44_100, 48_000), None);
        assert_eq!(
            output_rate_range(OutputHost::Asio, 48_000, 48_000),
            Some((48_000, 48_000))
        );
        assert_eq!(output_rate_range(OutputHost::Asio, 768_000, 768_000), None);
        assert!(!supports_output_format(OutputHost::Asio, SampleFormat::F64));
    }

    #[cfg(feature = "asio")]
    #[test]
    fn signed_24_bit_output_saturates_both_rails_without_wrapping() {
        for (value, expected) in [
            (-1.0, -8_388_608),
            (-0.5, -4_194_304),
            (0.0, 0),
            (0.5, 4_194_304),
            (1.0, 8_388_607),
        ] {
            assert_eq!(quantize_i24(value).inner(), expected);
        }
    }

    #[cfg(feature = "asio")]
    #[test]
    fn asio_uses_the_preferred_supported_rate_or_a_supported_nearby_rate() {
        let rates = [(44_100, SampleFormat::I32), (48_000, SampleFormat::I32)];
        assert_eq!(
            choose_asio_format(rates.into_iter(), Some(44_100), 48_000),
            Some(rates[0])
        );
        assert_eq!(
            choose_asio_format(rates.into_iter(), Some(96_000), 48_000),
            Some(rates[1])
        );
        assert_eq!(
            choose_asio_format(rates.into_iter(), None, 8_000),
            Some(rates[0])
        );
    }

    #[cfg(feature = "asio")]
    #[test]
    fn asio_retries_only_one_confirmed_pure_reset_before_pcm_preparation() {
        let shared = Shared::new(Arc::default(), None);
        let assess = |reset_during_prime, faults, retry_available| {
            after_asio_prime_failure(
                "startup failed".into(),
                Ok(asio_owner::PlaybackPrimingClose {
                    reset_during_prime,
                    faults,
                }),
                retry_available,
                &shared,
            )
        };
        assert_eq!(assess(true, RESET, true), Ok(AfterAsioPrimeFailure::Retry));
        assert!(assess(true, RESET, false).is_err());
        assert!(assess(false, RESET, true).is_err());
        assert!(assess(true, RESET | cpal::capture_integrity::OVERRUN, true).is_err());
        assert!(shared.timing.set(PlaybackTiming::default()).is_ok());
        assert!(assess(true, RESET, true).is_err());
    }

    #[cfg(feature = "asio")]
    #[test]
    fn silent_asio_stop_requires_release_and_never_retries_after_source_revocation() {
        for revoke_source in [false, true] {
            let stop = Arc::new(AtomicBool::new(false));
            let revoked = Arc::new(AtomicBool::new(false));
            let shared = Shared::new(Arc::clone(&stop), Some(Arc::clone(&revoked)));
            let cancelled = if revoke_source { &revoked } else { &stop };
            cancelled.store(true, Ordering::Release);
            let closed = asio_owner::PlaybackPrimingClose {
                reset_during_prime: true,
                faults: RESET,
            };
            assert_eq!(
                after_asio_prime_failure("startup failed".into(), Ok(closed), true, &shared),
                Ok(AfterAsioPrimeFailure::Stopped)
            );
            assert!(after_asio_prime_failure(
                "startup failed".into(),
                Err("unconfirmed".into()),
                true,
                &shared
            )
            .unwrap_err()
            .contains("unconfirmed"));
        }
    }

    use std::io::{Cursor, SeekFrom, Write};

    fn float_wav(channels: u16, samples: &[f32]) -> Vec<u8> {
        float_wav_at_rate(channels, 48_000, samples)
    }

    fn float_wav_at_rate(channels: u16, rate: u32, samples: &[f32]) -> Vec<u8> {
        let data_len = (samples.len() * 4) as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&3_u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * u32::from(channels) * 4).to_le_bytes());
        bytes.extend_from_slice(&(channels * 4).to_le_bytes());
        bytes.extend_from_slice(&32_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn channel_mapping_preserves_columns_and_bounds_output() {
        let mut out = [9.0; 8];
        render_block(&[0.25, -0.5, 2.0, -2.0], 2, &mut out, 4, 2, None).unwrap();
        assert_eq!(out, [0.25, -0.5, 0.0, 0.0, 1.0, -1.0, 0.0, 0.0]);
        let mut mono = [0.0; 6];
        render_block(&[0.2, -0.3], 1, &mut mono, 3, 2, None).unwrap();
        assert_eq!(mono, [0.2, 0.2, 0.2, -0.3, -0.3, -0.3]);
        assert!(render_block(&[0.0, 0.0], 2, &mut [0.0], 1, 1, None).is_err());
        assert!(render_block(&[f64::NAN], 1, &mut [0.0], 1, 1, None).is_err());
    }

    #[test]
    fn tail_wait_uses_predicted_start_and_final_frame_duration() {
        let callback = cpal::StreamInstant::new(10, 0);
        let normal = cpal::OutputStreamTimestamp {
            callback,
            playback: cpal::StreamInstant::new(10, 100_000_000),
        };
        assert_eq!(predicted_tail_nanos(normal, 480, 48_000), Some(260_000_000));
        assert_eq!(predicted_tail_nanos(normal, 480, 0), None);
        let reversed = cpal::OutputStreamTimestamp {
            callback,
            playback: cpal::StreamInstant::new(9, 0),
        };
        assert_eq!(predicted_tail_nanos(reversed, 480, 48_000), None);
        let excessive = cpal::OutputStreamTimestamp {
            callback,
            playback: cpal::StreamInstant::new(41, 0),
        };
        assert_eq!(predicted_tail_nanos(excessive, 480, 48_000), None);
    }

    fn await_join(handle: &mut PlaybackHandle) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.try_join() {
            assert!(
                Instant::now() < deadline,
                "playback test worker did not exit"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn run_reader_is_buffered_and_stop_during_read_prevents_device_setup() {
        struct StopOnRead {
            inner: Cursor<Vec<u8>>,
            stop: Arc<AtomicBool>,
            largest_read: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl Read for StopOnRead {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.largest_read.fetch_max(buf.len(), Ordering::Relaxed);
                self.stop.store(true, Ordering::Release);
                self.inner.read(buf)
            }
        }

        impl Seek for StopOnRead {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let largest_read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader = StopOnRead {
            inner: Cursor::new(float_wav(2, &[0.25, -0.5, 0.75, -1.0])),
            stop: Arc::clone(&stop),
            largest_read: Arc::clone(&largest_read),
        };
        let mut handle = PlaybackHandle::start_run_with_stop(
            reader,
            vec![1],
            0..2,
            0.0,
            OutputRoute::Unavailable("stopped reader reached device setup".into()),
            stop,
        )
        .unwrap();
        await_join(&mut handle);
        assert_eq!(handle.status().phase, PlaybackPhase::Stopped);
        assert_eq!(handle.status().copied_device_frames, 0);
        assert_eq!(largest_read.load(Ordering::Relaxed), 64 * 1024);
    }

    #[test]
    fn registered_clip_averages_only_selected_columns_in_a_half_open_window() {
        let wav = WavStream::open(std::io::Cursor::new(float_wav(
            3,
            &[
                0.0, 1.0, 0.0, 0.5, 1.0, -0.5, -0.5, -1.0, 0.0, 1.0, 0.0, 1.0,
            ],
        )))
        .unwrap();
        let mut clip = PlaybackSource::mixed_clip(wav, vec![2, 0], 1..3, 35.0).unwrap();
        let mut output = [42.0; 3];
        assert_eq!(clip.read_block(&mut output, &|| false).unwrap(), 2);
        assert_eq!(output, [0.0, -0.25, 42.0]);
        assert_eq!(clip.read_block(&mut output, &|| false).unwrap(), 0);
    }

    #[test]
    fn invalid_wav_reports_startup_failure_without_opening_an_output_device() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"not a WAV").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut handle = PlaybackHandle::start_file(file).unwrap();
        await_join(&mut handle);
        let snapshot = handle.status();
        assert_eq!(snapshot.phase, PlaybackPhase::Failed);
        assert!(snapshot
            .error
            .unwrap()
            .contains("cannot inspect playback WAV"));
        assert_eq!(snapshot.copied_device_frames, 0);
    }

    #[test]
    fn stop_is_nonblocking_and_join_waits_until_worker_really_exits() {
        let shared = Arc::new(Shared::new(Arc::default(), None));
        let owner = Arc::clone(&shared);
        let (send, receive) = std::sync::mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            receive.recv().unwrap();
            assert!(owner.is_stopping());
            owner.set_phase(PlaybackPhase::Stopped, None);
        });
        let mut handle = PlaybackHandle {
            shared,
            thread: Some(worker),
        };
        handle.request_stop();
        assert_eq!(handle.status().phase, PlaybackPhase::Stopping);
        assert!(!handle.try_join());
        send.send(()).unwrap();
        await_join(&mut handle);
        assert_eq!(handle.status().phase, PlaybackPhase::Stopped);
    }

    #[test]
    fn cancellation_during_stream_creation_skips_activation() {
        for revoke_source in [false, true] {
            let stop = Arc::new(AtomicBool::new(false));
            let revoked = Arc::new(AtomicBool::new(false));
            let shared = Shared::new(Arc::clone(&stop), Some(Arc::clone(&revoked)));
            let spec = PlaybackSpec {
                channels: 1,
                expected_frames: 1,
                block_frames: BLOCK_FRAMES,
                slots: POOL_SLOTS,
                prefill_frames: PREFILL_FRAMES,
                max_callback_frames: MAX_CALLBACK_FRAMES,
            };
            let (mut producer, consumer, mut control) = playback_buffer::new(spec).unwrap();
            let reporter = control.fault_handle().unwrap();
            producer.push(0, &[0.25]).unwrap();
            producer.finish().unwrap();
            assert!(playback_progress(&control, &shared).unwrap());
            let cancelled = if revoke_source { &revoked } else { &stop };
            cancelled.store(true, Ordering::Release);
            activate_output(&mut control, &shared, || {
                panic!("canceled output was activated")
            })
            .unwrap();
            assert_eq!(
                control.status().phase,
                playback_buffer::PlaybackPhase::Priming
            );
            control.request_stop().unwrap();
            drop(producer);
            drop(consumer);
            drop(reporter);
            control.finish_cancel().unwrap();
        }
    }

    #[test]
    fn cancellation_during_callback_discards_samples_and_progress() {
        let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::new(1, 0),
            playback: cpal::StreamInstant::new(1, 10_000_000),
        });
        for revoke_source in [false, true] {
            let stop = Arc::new(AtomicBool::new(false));
            let revoked = Arc::new(AtomicBool::new(false));
            let shared = Shared::new(Arc::clone(&stop), Some(Arc::clone(&revoked)));
            let cancelled = if revoke_source { &revoked } else { &stop };
            let mut device = [9.0; 4];
            OutputCallback::fill_if_active(&shared, &mut device, &info, 48_000, |samples| {
                samples.fill(0.25);
                cancelled.store(true, Ordering::Release);
                FillReport {
                    copied_frames: samples.len(),
                    reached_end: true,
                }
            });
            assert_eq!(device, [0.0; 4]);
            assert_eq!(shared.copied_device_frames.load(Ordering::Acquire), 0);
            assert_eq!(shared.callbacks.load(Ordering::Acquire), 0);
            assert_eq!(
                shared.predicted_tail_nanos.load(Ordering::Acquire),
                u64::MAX
            );
            OutputCallback::fill_if_active(&shared, &mut device, &info, 48_000, |_| {
                panic!("consumer called after cancellation");
            });
        }
    }

    #[test]
    fn clip_submits_only_selected_frames_and_column_with_monitor_gain() {
        let samples = [
            0.0,
            f32::NAN,
            0.8,
            0.125,
            f32::NAN,
            -0.25,
            -0.8,
            0.75,
            0.0,
            f32::NAN,
        ];
        let wav = WavStream::open(Cursor::new(float_wav(2, &samples))).unwrap();
        let mut clip = PlaybackSource::clip(wav, 1, 1..4, 20.0 * 2.0_f64.log10()).unwrap();
        let spec = PlaybackSpec {
            channels: 2,
            expected_frames: clip.frames(),
            block_frames: BLOCK_FRAMES,
            slots: POOL_SLOTS,
            prefill_frames: PREFILL_FRAMES,
            max_callback_frames: MAX_CALLBACK_FRAMES,
        };
        let (mut producer, mut consumer, mut control) = playback_buffer::new(spec).unwrap();
        let _reporter = control.fault_handle().unwrap();
        let shared = Shared::new(Arc::default(), None);
        assert!(decode_and_push(
            &mut clip,
            &mut producer,
            &control,
            &shared,
            &mut [0.0; BLOCK_FRAMES],
            &mut [0.0; BLOCK_FRAMES * 2],
            2,
        )
        .unwrap());
        assert_eq!(clip.frames_read(), 3);
        assert_eq!(clip.wav.frames_read(), 4);
        producer.finish().unwrap();
        drop(producer);
        activate_output(&mut control, &shared, || Ok(())).unwrap();
        let mut device = [9.0; 8];
        assert_eq!(consumer.fill(&mut device).copied_frames, 3);
        assert_eq!(device, [0.25, 0.25, -0.5, -0.5, 1.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn resampled_clip_queues_and_reports_exact_device_frames() {
        const SOURCE_FRAMES: usize = 1600;
        let mut samples = vec![f32::NAN; (SOURCE_FRAMES + 2) * 2];
        for frame in 1..=SOURCE_FRAMES {
            samples[frame * 2 + 1] = 0.2;
        }
        for (source_rate, device_rate, device_frames, tail_nanos) in [
            (51_200, 48_000, 1500_usize, 281_250_000),
            (48_000, 44_100, 1470_usize, 283_333_334),
        ] {
            let wav = WavStream::open(BufReader::with_capacity(
                WAV_READER_BUFFER_BYTES,
                Cursor::new(float_wav_at_rate(2, source_rate, &samples)),
            ))
            .unwrap();
            let end = (SOURCE_FRAMES + 1) as u64;
            let mut clip = PlaybackSource::clip(wav, 1, 1..end, 0.0).unwrap();
            clip.set_output_rate(device_rate, &|| false).unwrap();
            assert_eq!(clip.source_frames(), SOURCE_FRAMES as u64);
            assert_eq!(clip.frames(), device_frames as u64);

            let spec = PlaybackSpec {
                channels: 1,
                expected_frames: clip.frames(),
                block_frames: BLOCK_FRAMES,
                slots: POOL_SLOTS,
                prefill_frames: PREFILL_FRAMES,
                max_callback_frames: MAX_CALLBACK_FRAMES,
            };
            let (mut producer, consumer, mut control) = playback_buffer::new(spec).unwrap();
            let _reporter = control.fault_handle().unwrap();
            let shared = Arc::new(Shared::new(Arc::default(), None));
            assert!(shared
                .timing
                .set(PlaybackTiming {
                    source_sample_rate: source_rate,
                    source_frames: SOURCE_FRAMES as u64,
                    device_sample_rate: device_rate,
                    device_frames: device_frames as u64,
                })
                .is_ok());
            let mut source = [0.0; BLOCK_FRAMES];
            let mut output = [0.0; BLOCK_FRAMES];
            for through in [512, 1024, device_frames] {
                assert!(decode_and_push(
                    &mut clip,
                    &mut producer,
                    &control,
                    &shared,
                    &mut source,
                    &mut output,
                    1,
                )
                .unwrap());
                assert_eq!(clip.frames_read(), through as u64);
            }
            assert_eq!(clip.wav.frames_read(), end);
            producer.finish().unwrap();
            drop(producer);
            activate_output(&mut control, &shared, || Ok(())).unwrap();
            assert_eq!(shared.snapshot().phase, PlaybackPhase::Starting);

            let mut callback = OutputCallback {
                consumer,
                shared: Arc::clone(&shared),
                device_rate,
            };
            let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
                callback: cpal::StreamInstant::new(10, 0),
                playback: cpal::StreamInstant::new(10, 100_000_000),
            });
            let mut device = [9.0; 1536];
            callback.fill(&mut device, &info);
            assert!(device[..device_frames]
                .iter()
                .all(|sample| sample.is_finite()));
            assert!(device[20..device_frames - 20]
                .iter()
                .all(|sample| (*sample - 0.2).abs() < 0.001));
            assert!(device[device_frames..].iter().all(|&sample| sample == 0.0));
            assert_eq!(
                shared.predicted_tail_nanos.load(Ordering::Acquire),
                tail_nanos
            );
            let mut playing = false;
            note_playing(&shared, &mut playing);
            let status = shared.snapshot();
            assert_eq!(status.phase, PlaybackPhase::Playing);
            assert_eq!(status.source_frames, SOURCE_FRAMES as u64);
            assert_eq!(status.device_frames, device_frames as u64);
            assert_eq!(status.copied_device_frames, device_frames as u64);
            assert_eq!(
                (status.source_sample_rate, status.device_sample_rate),
                (source_rate, device_rate)
            );
        }
    }

    #[test]
    fn renderer_applies_mono_gain_and_rejects_nonfinite_input_or_gained_samples() {
        let mut output = [0.0; 6];
        render_block(&[0.125, 3.0, -3.0], 1, &mut output, 2, 3, Some(2.0)).unwrap();
        assert_eq!(output, [0.25, 0.25, 1.0, 1.0, -1.0, -1.0]);
        for gain in [Some(2.0), None] {
            for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert!(render_block(&[bad], 1, &mut output[..2], 2, 1, gain).is_err());
            }
        }
        assert!(render_block(&[f64::MAX], 1, &mut output[..2], 2, 1, Some(2.0)).is_err());
    }

    #[test]
    fn wide_clip_fills_queue_blocks_across_bounded_decoder_reads() {
        let channels = 256;
        let last_column = channels - 1;
        let frames = BLOCK_FRAMES + 4;
        let mut samples = vec![0.0; frames * channels];
        for (frame, row) in samples.chunks_exact_mut(channels).enumerate() {
            row[last_column] = frame as f32 / 1024.0;
        }
        let wav = WavStream::open(Cursor::new(float_wav(channels as u16, &samples))).unwrap();
        let mut clip = PlaybackSource::clip(wav, last_column as u16, 3..frames as u64, 0.0).unwrap();
        let mut source = [0.0; BLOCK_FRAMES];
        assert_eq!(
            clip.read_block(&mut source, &|| false).unwrap(),
            BLOCK_FRAMES
        );
        assert_eq!(source[0], 3.0 / 1024.0);
        assert_eq!(source[BLOCK_FRAMES - 1], (BLOCK_FRAMES + 2) as f64 / 1024.0);
        assert_eq!(clip.read_block(&mut source, &|| false).unwrap(), 1);
        assert_eq!(source[0], (BLOCK_FRAMES + 3) as f64 / 1024.0);
        assert_eq!(clip.read_block(&mut source, &|| false).unwrap(), 0);
    }

    #[test]
    fn bounded_decode_feeds_buffer_and_stop_is_visible_without_device() {
        let mut wav = PlaybackSource::whole(
            WavStream::open(BufReader::with_capacity(
                WAV_READER_BUFFER_BYTES,
                Cursor::new(float_wav(2, &[0.25, -0.5, 0.75, -1.0])),
            ))
            .unwrap(),
        );
        let spec = PlaybackSpec {
            channels: 2,
            expected_frames: 2,
            block_frames: BLOCK_FRAMES,
            slots: POOL_SLOTS,
            prefill_frames: PREFILL_FRAMES,
            max_callback_frames: MAX_CALLBACK_FRAMES,
        };
        let (mut producer, mut consumer, mut control) = playback_buffer::new(spec).unwrap();
        let reporter = control.fault_handle().unwrap();
        let shared = Shared::new(Arc::default(), None);
        let mut source = [0.0; BLOCK_FRAMES * 2];
        let mut output = [0.0; BLOCK_FRAMES * 2];
        assert!(decode_and_push(
            &mut wav,
            &mut producer,
            &control,
            &shared,
            &mut source,
            &mut output,
            2
        )
        .unwrap());
        producer.finish().unwrap();
        drop(producer);
        control.start().unwrap();
        let mut device = [0.0; 4];
        assert_eq!(consumer.fill(&mut device).copied_frames, 2);
        assert_eq!(device, [0.25, -0.5, 0.75, -1.0]);
        shared.stop_requested.store(true, Ordering::Release);
        assert_eq!(shared.snapshot().phase, PlaybackPhase::Stopping);
        control.request_stop().unwrap();
        drop(consumer);
        drop(reporter);
        control.finish_cancel().unwrap();
    }
}
