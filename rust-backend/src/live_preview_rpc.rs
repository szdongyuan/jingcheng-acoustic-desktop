//! Lossy graphs from the capture tap. This worker owns its memory and does
//! not take recording, driver or storage resources.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jingchen_backend::capture_worker::LivePreviewReceiver;
use jingchen_backend::legacy_channel::DEFAULT_SPL_TIME_CONSTANT;
use jingchen_backend::legacy_config::parse_config_channel_roles;
use jingchen_backend::live_spl::LiveSpl;
use jingchen_backend::record_analysis::stft_color_scale;
use serde::Serialize;
use serde_json::{json, Value};

use crate::test_run_plan::ChannelPlan;

mod graphs;
mod latest;
mod loudness_preview;

const REFRESH: Duration = Duration::from_millis(125);
const IDLE_WAIT: Duration = Duration::from_millis(12);
const MAX_PCM_FRAMES: usize = 24_576;
const MAX_STFT_WINDOW: usize = 8192;
const MAX_WAVEFORM_POINTS: usize = 160;
const MAX_FREQUENCIES: usize = 72;
const MAX_TIMES: usize = 64;

#[derive(Default)]
pub(crate) struct LiveView {
    requested: AtomicBool,
    finished: AtomicBool,
    generation: AtomicU64,
    latest: Mutex<Option<Arc<Snapshot>>>,
    loudness: loudness_preview::View,
}

impl LiveView {
    pub(crate) fn finish(&self) {
        self.finished.store(true, Ordering::Release);
    }

    fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn accepts(&self, generation: u64) -> bool {
        self.generation() == generation && !self.finished()
    }

    pub(crate) fn read(
        &self,
        job_id: &str,
        config_id: i64,
        active: bool,
        after: Option<u64>,
    ) -> Value {
        self.read_at(job_id, config_id, active, after, Instant::now())
    }

    fn read_at(
        &self,
        job_id: &str,
        config_id: i64,
        active: bool,
        after: Option<u64>,
        now: Instant,
    ) -> Value {
        if !active || self.finished() {
            return json!({"job_id":job_id,"config_id":config_id.to_string(),
                "phase":if active { "unavailable" } else { "ended" },"revision":null,"snapshot":null});
        }
        self.requested.store(true, Ordering::Relaxed);
        let latest = self.latest.try_lock().ok().map(|snapshot| snapshot.clone());
        let generation = self.generation();
        let loudness = self.loudness.read(now, generation);
        let Some(latest) = latest else {
            return json!({"job_id":job_id,"config_id":config_id.to_string(),
                "phase":"capturing","revision":after.map(|value| value.to_string()),
                "snapshot":null,"loudness":loudness});
        };
        let revision = latest
            .as_ref()
            .map(|snapshot| snapshot.revision.to_string());
        let stale = latest.as_ref().is_some_and(|snapshot| {
            snapshot.generation != generation
                || snapshot.pcm_at.is_some_and(|pcm_at| {
                    now.duration_since(pcm_at) > loudness_preview::MAX_PCM_AGE
                })
        });
        let snapshot = latest
            .as_deref()
            .filter(|snapshot| !stale && Some(snapshot.revision) != after);
        let mut response = json!({"job_id":job_id,"config_id":config_id.to_string(),
            "phase":"capturing","revision":revision,"snapshot":snapshot,"loudness":loudness});
        if stale {
            response["audio_stale"] = Value::Bool(true);
        }
        response
    }
}

pub(crate) struct Settings {
    source_channel: usize,
    stft: StftSettings,
    spl: Option<Result<SplSettings, SplUnavailable>>,
    loudness: Option<Result<loudness_preview::Settings, loudness_preview::Unavailable>>,
}

#[derive(Clone, Copy)]
struct StftSettings {
    nfft: usize,
    overlap: f64,
    color_scale_db: Option<[f64; 2]>,
}

struct SplSettings {
    weighting: &'static str,
    time_constant: f64,
    sensitivity_pa_per_v: f64,
}

pub(crate) fn try_settings_for(
    config: &Value,
    channels: &[ChannelPlan],
) -> Result<Vec<Settings>, &'static str> {
    let roles = parse_config_channel_roles(config)?;
    Ok(channels
        .iter()
        .map(|channel| {
            let source_channel = channel.physical_index;
            let row = config["channels"].as_array().and_then(|rows| {
                rows.iter()
                    .find(|row| row["channel_index"].as_u64() == Some(source_channel as u64))
            });
            let nfft = row
                .and_then(|value| value["stft_nfft"].as_u64())
                .unwrap_or(1024);
            let overlap = row
                .and_then(|value| value["stft_overlap"].as_f64())
                .unwrap_or(0.5);
            let sound = !roles.vibration_channels.contains(&(source_channel as u16));
            Settings {
                source_channel,
                stft: StftSettings {
                    nfft: nfft.clamp(64, MAX_STFT_WINDOW as u64) as usize,
                    overlap: overlap.clamp(0.0, 0.875),
                    color_scale_db: stft_color_scale(row),
                },
                spl: sound.then(|| spl_settings(row, channel.sensitivity_pa_per_v)),
                loudness: sound
                    .then(|| loudness_preview::settings(row, channel.sensitivity_pa_per_v)),
            }
        })
        .collect())
}

// Some preview fixtures use Null as shorthand for a config with no settings.
#[cfg(test)]
fn settings_for(config: &Value, channels: &[ChannelPlan]) -> Vec<Settings> {
    let defaults = json!({});
    try_settings_for(if config.is_null() { &defaults } else { config }, channels).unwrap()
}

fn spl_settings(
    row: Option<&Value>,
    sensitivity_pa_per_v: f64,
) -> Result<SplSettings, SplUnavailable> {
    let field = |key| row.and_then(|row| row.get(key));
    let weighting = match field("spl_weighting").map(Value::as_str) {
        None | Some(Some("A")) => "A",
        Some(Some("C")) => "C",
        Some(Some("Z")) => "Z",
        _ => return Err(SplUnavailable::InvalidSettings),
    };
    let time_constant = match field("spl_time_constant") {
        None => DEFAULT_SPL_TIME_CONSTANT,
        Some(value) => value
            .as_f64()
            .filter(|&tau| tau.is_finite() && tau > 0.0)
            .ok_or(SplUnavailable::InvalidSettings)?,
    };
    if sensitivity_pa_per_v == 0.0 || !sensitivity_pa_per_v.is_finite() {
        return Err(SplUnavailable::Uncalibrated);
    }
    Ok(SplSettings {
        weighting,
        time_constant,
        sensitivity_pa_per_v,
    })
}

struct Source {
    receiver: LivePreviewReceiver,
    settings: Vec<Settings>,
    view: Arc<LiveView>,
}

#[derive(Clone)]
pub(crate) struct Submitter(mpsc::SyncSender<Source>);

impl Submitter {
    pub(crate) fn submit(
        &self,
        receiver: LivePreviewReceiver,
        settings: Vec<Settings>,
        view: Arc<LiveView>,
    ) -> bool {
        self.0
            .try_send(Source {
                receiver,
                settings,
                view,
            })
            .is_ok()
    }
}

pub(crate) struct PreviewWorker {
    submitter: Submitter,
    thread: JoinHandle<()>,
}

impl PreviewWorker {
    pub(crate) fn start() -> std::io::Result<Self> {
        let (sender, sources) = mpsc::sync_channel::<Source>(1);
        let thread = thread::Builder::new()
            .name("live-preview".into())
            .spawn(move || {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                };
                // SAFETY: the pseudo-handle is for the calling thread only.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                let loudness = loudness_preview::worker().ok();
                let graphs = graphs::worker().ok();
                for source in sources {
                    let view = Arc::clone(&source.view);
                    // A graph failure closes only its preview. Capture owns its
                    // buffers and completion independently of this worker.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(source, graphs.as_ref(), loudness.as_ref())
                    }));
                    view.finish();
                }
            })?;
        Ok(Self {
            submitter: Submitter(sender),
            thread,
        })
    }

    pub(crate) fn submitter(&self) -> Submitter {
        self.submitter.clone()
    }

    pub(crate) fn shutdown(self) {
        drop(self.submitter);
        let _ = self.thread.join();
    }
}

#[derive(Serialize)]
struct Snapshot {
    #[serde(skip)]
    revision: u64,
    #[serde(skip)]
    generation: u64,
    #[serde(skip)]
    pcm_at: Option<Instant>,
    sample_rate: u32,
    channels: Vec<Channel>,
}

#[derive(Serialize)]
struct Channel {
    source_channel: usize,
    waveform: Vec<WavePoint>,
    stft: Option<Heatmap>,
    spl: Option<SplSnapshot>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum SplSnapshot {
    Measured {
        weighting: &'static str,
        level_db: f64,
        end_frame: String,
    },
    Unavailable {
        reason: SplUnavailable,
    },
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum SplUnavailable {
    Uncalibrated,
    InvalidSettings,
    NoSignal,
    AwaitingSamples,
}

#[derive(Serialize)]
struct WavePoint {
    time_sec: f64,
    min: f64,
    max: f64,
}

#[derive(Serialize)]
struct Heatmap {
    times_sec: Vec<f64>,
    frequencies_hz: Vec<f64>,
    levels_db: Vec<Vec<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    color_scale_db: Option<[f64; 2]>,
}

fn run(
    source: Source,
    graph_worker: Option<&latest::Worker<graphs::Task>>,
    loudness_worker: Option<&latest::Worker<loudness_preview::Task>>,
) {
    let sample_rate = source.receiver.sample_rate();
    let configured_channels = source
        .settings
        .iter()
        .map(|settings| settings.source_channel);
    if !source
        .receiver
        .source_channels()
        .iter()
        .copied()
        .eq(configured_channels)
    {
        return;
    }
    let mut loudness = loudness_preview::Plan::configure(
        sample_rate,
        &source.settings,
        &source.view,
        loudness_worker.is_some(),
    );
    let chart_frames = chart_frames(sample_rate, &source.settings);
    let loudness_frames = loudness.as_ref().map_or(0, loudness_preview::Plan::frames);
    let mut rolling =
        RollingInput::new(sample_rate, source.settings, chart_frames, loudness_frames);
    // At high rates two packets arrive well before the regular idle wait.
    // Keep draining the same fixed tap pool as that interval gets shorter.
    let idle_wait = IDLE_WAIT.min(Duration::from_secs_f64(
        (2 * source.receiver.packet_frames()) as f64 / f64::from(sample_rate),
    ));
    let mut next_snapshot = Instant::now();
    let mut revision = 0u64;
    let mut changed = true;
    while !source.view.finished() {
        for _ in 0..8 {
            let Some(chunk) = source.receiver.try_recv() else {
                break;
            };
            let pcm_at = chunk.published_at();
            if pcm_at.elapsed() > loudness_preview::MAX_PCM_AGE {
                continue;
            }
            if rolling
                .end_frame
                .is_some_and(|end| end != chunk.start_frame())
            {
                source.view.generation.fetch_add(1, Ordering::Release);
                if let Some(loudness) = &mut loudness {
                    loudness.gap();
                }
            }
            rolling.push(chunk.start_frame(), chunk.samples(), pcm_at);
            changed = true;
        }
        if let Some((plan, worker)) = loudness.as_mut().zip(loudness_worker) {
            plan.submit_due(&source.view, &rolling, Instant::now(), |task| {
                worker.offer(task)
            });
        }
        if let Some(worker) = graph_worker {
            if changed
                && Instant::now() >= next_snapshot
                && source.view.requested.swap(false, Ordering::Relaxed)
            {
                revision = revision.saturating_add(1);
                let accepted = worker.offer(graphs::Task {
                    view: Arc::clone(&source.view),
                    revision,
                    generation: source.view.generation(),
                    input: rolling.graph_input(),
                });
                next_snapshot = Instant::now() + REFRESH;
                changed = !accepted;
                if changed {
                    source.view.requested.store(true, Ordering::Relaxed);
                }
            }
        }
        thread::sleep(idle_wait);
    }
}

fn chart_frames(sample_rate: u32, settings: &[Settings]) -> usize {
    let longest_fft = settings
        .iter()
        .map(|lane| lane.stft.nfft)
        .max()
        .unwrap_or(0);
    (sample_rate as usize / 2).clamp(longest_fft.max(4096), MAX_PCM_FRAMES)
}

struct RollingInput {
    samples: VecDeque<f32>,
    sample_rate: u32,
    channels: Vec<PreviewChannel>,
    chart_frames: usize,
    retained_frames: usize,
    end_frame: Option<u64>,
    pcm_at: Option<Instant>,
}

struct PreviewChannel {
    source_channel: usize,
    stft: StftSettings,
    spl: Option<Result<SplMonitor, SplUnavailable>>,
}

struct SplMonitor {
    weighting: &'static str,
    detector: LiveSpl,
}

impl SplMonitor {
    fn start(rate: u32, config: SplSettings) -> Result<Self, SplUnavailable> {
        let detector = LiveSpl::new(
            rate,
            config.weighting,
            config.time_constant,
            config.sensitivity_pa_per_v,
        )
        .map_err(|_| SplUnavailable::InvalidSettings)?;
        Ok(Self {
            weighting: config.weighting,
            detector,
        })
    }

    fn snapshot(&self, end_frame: Option<u64>) -> SplSnapshot {
        if let Some((end_frame, level_db)) = end_frame.zip(self.detector.level_db()) {
            return SplSnapshot::Measured {
                weighting: self.weighting,
                level_db,
                end_frame: end_frame.to_string(),
            };
        }
        SplSnapshot::Unavailable {
            reason: if self.detector.has_observation() {
                SplUnavailable::NoSignal
            } else {
                SplUnavailable::AwaitingSamples
            },
        }
    }
}

impl RollingInput {
    fn new(
        sample_rate: u32,
        settings: Vec<Settings>,
        chart_frames: usize,
        loudness_frames: usize,
    ) -> Self {
        let retained_frames = chart_frames.max(loudness_frames);
        Self {
            samples: VecDeque::with_capacity(settings.len() * retained_frames),
            sample_rate,
            channels: settings
                .into_iter()
                .map(|settings| PreviewChannel {
                    source_channel: settings.source_channel,
                    stft: settings.stft,
                    spl: settings.spl.map(|config| {
                        config.and_then(|config| SplMonitor::start(sample_rate, config))
                    }),
                })
                .collect(),
            chart_frames,
            retained_frames,
            end_frame: None,
            pcm_at: None,
        }
    }

    fn push(&mut self, start_frame: u64, samples: &[f32], pcm_at: Instant) {
        let channel_count = self.channels.len();
        let frames = samples.len() / channel_count;
        let Some(end_frame) = start_frame.checked_add(frames as u64) else {
            return;
        };
        let gap = self.end_frame != Some(start_frame);
        if gap {
            // A saturated preview queue may drop a block. Do not draw over
            // that discontinuity or put both sides into one FFT window.
            self.samples.clear();
        }
        // The meter sees every contiguous tap sample, even when the older
        // part of the packet falls outside the bounded waveform window.
        for (column, channel) in self.channels.iter_mut().enumerate() {
            if let Some(Ok(monitor)) = &mut channel.spl {
                if gap {
                    monitor.detector.reset();
                }
                for &sample in samples.iter().skip(column).step_by(channel_count) {
                    monitor.detector.push(sample);
                }
            }
        }
        let kept = frames.min(self.retained_frames);
        let remove =
            (self.samples.len() / channel_count + kept).saturating_sub(self.retained_frames);
        self.samples.drain(..remove * channel_count);
        self.samples
            .extend(&samples[(frames - kept) * channel_count..]);
        self.end_frame = Some(end_frame);
        self.pcm_at = Some(pcm_at);
    }

    fn graph_input(&self) -> graphs::Input {
        let channel_count = self.channels.len();
        let frame_count = (self.samples.len() / channel_count).min(self.chart_frames);
        let chart_start = self.samples.len() - frame_count * channel_count;
        let first_frame = self.end_frame.unwrap_or(0) - frame_count as u64;
        let lanes = self
            .channels
            .iter()
            .map(|channel| graphs::Lane {
                source_channel: channel.source_channel,
                stft: channel.stft,
                spl: channel.spl.as_ref().map(|spl| match spl {
                    Ok(monitor) => monitor.snapshot(self.end_frame),
                    Err(reason) => SplSnapshot::Unavailable { reason: *reason },
                }),
            })
            .collect();
        graphs::Input {
            first_frame,
            pcm_at: self.pcm_at,
            sample_rate: self.sample_rate,
            samples: self.samples.range(chart_start..).copied().collect(),
            lanes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::dsp::DspEngine;

    fn plan(channels: &[(usize, f64)]) -> Vec<ChannelPlan> {
        channels
            .iter()
            .enumerate()
            .map(
                |(output_column, &(physical_index, sensitivity_pa_per_v))| ChannelPlan {
                    physical_index,
                    output_column,
                    sensitivity_pa_per_v,
                },
            )
            .collect()
    }

    #[test]
    fn a_preview_gap_discards_only_the_old_display_and_keeps_source_order() {
        let settings = settings_for(&Value::Null, &plan(&[(5, 0.0), (0, 0.0)]));
        let mut rolling = RollingInput::new(48_000, settings, 4096, 0);
        let now = Instant::now();
        rolling.push(0, &[-9.0, 9.0, -7.0, 7.0], now);
        rolling.push(1024, &[1.0, -2.0, 3.0, -4.0], now);
        let snapshot = rolling.graph_input().compute(1, 0, &mut DspEngine::new());
        assert_eq!(snapshot.channels[0].source_channel, 5);
        assert_eq!(snapshot.channels[1].source_channel, 0);
        assert_eq!(snapshot.channels[0].waveform[0].time_sec, 1024.0 / 48_000.0);
        assert_eq!(snapshot.channels[0].waveform[0].min, 1.0);
        assert_eq!(snapshot.channels[1].waveform[1].max, -4.0);

        let view = LiveView::default();
        assert!(view.read("capture", 9, true, None)["snapshot"].is_null());
        assert!(view.requested.load(Ordering::Relaxed));
        *view.latest.lock().unwrap() = Some(Arc::new(snapshot));
        let current = view.read("capture", 9, true, None);
        assert_eq!(current["revision"], "1");
        assert_eq!(current["snapshot"]["channels"][0]["source_channel"], 5);
        assert!(view.read("capture", 9, true, Some(1))["snapshot"].is_null());
        let publishing = view.latest.lock().unwrap();
        let contended = view.read("capture", 9, true, Some(1));
        assert_eq!(contended["revision"], "1");
        assert!(contended["snapshot"].is_null());
        drop(publishing);

        let stale_at = now + loudness_preview::MAX_PCM_AGE + Duration::from_millis(1);
        let stale = view.read_at("capture", 9, true, Some(1), stale_at);
        assert_eq!(stale["revision"], "1");
        assert_eq!(stale["audio_stale"], true);
        assert!(stale["snapshot"].is_null());
        rolling.push(1026, &[2.0, 3.0], stale_at);
        let resumed = rolling.graph_input().compute(2, 0, &mut DspEngine::new());
        *view.latest.lock().unwrap() = Some(Arc::new(resumed));
        let fresh = view.read_at("capture", 9, true, Some(1), stale_at);
        assert_eq!(fresh["revision"], "2");
        assert!(fresh.get("audio_stale").is_none());
        assert_eq!(fresh["snapshot"]["channels"][0]["source_channel"], 5);

        view.finish();
        assert_eq!(view.read("capture", 9, true, None)["phase"], "unavailable");
        assert_eq!(view.read("capture", 9, false, None)["phase"], "ended");
    }

    #[test]
    fn live_spl_uses_contiguous_frames_in_projected_physical_order() {
        let rate = 8_000;
        let origin = 9_007_199_254_740_991_u64;
        let config = json!({"channels":[
            {"channel_index":0,"spl_weighting":"Z"},
            {"channel_index":5,"spl_weighting":"Z"},
        ]});
        let settings = settings_for(&config, &plan(&[(5, -2.0), (0, 1.0)]));
        let mut rolling = RollingInput::new(rate, settings, 4, 0);
        let now = Instant::now();
        let sound = [0.25_f32, -0.125].repeat(400);
        let read = |rolling: &RollingInput| {
            serde_json::to_value(rolling.graph_input().compute(1, 0, &mut DspEngine::new()))
                .unwrap()
        };
        let awaiting = json!({"status":"unavailable","reason":"awaiting_samples"});
        let silent = json!({"status":"unavailable","reason":"no_signal"});
        assert_eq!(read(&rolling)["channels"][0]["spl"], awaiting);
        rolling.push(origin, &sound[..480], now);
        assert_eq!(read(&rolling)["channels"][0]["spl"], awaiting);
        rolling.push(origin + 240, &sound[480..], now);
        let measured = read(&rolling);
        let channels = measured["channels"].as_array().unwrap();
        assert_eq!(channels[0]["source_channel"], 5);
        assert_eq!(channels[1]["source_channel"], 0);
        for channel in channels {
            assert_eq!(channel["waveform"].as_array().unwrap().len(), 4);
            assert_eq!(channel["spl"]["status"], "measured");
            assert_eq!(channel["spl"]["weighting"], "Z");
            assert_eq!(channel["spl"]["end_frame"], (origin + 400).to_string());
        }
        let level_db = |channel: &Value| channel["spl"]["level_db"].as_f64().unwrap();
        assert!(
            (level_db(&channels[0]) - level_db(&channels[1]) - 20.0 * 4.0_f64.log10()).abs() < 1e-8
        );

        rolling.push(origin + 500, &[0.0; 798], now);
        assert_eq!(read(&rolling)["channels"][0]["spl"], awaiting);
        rolling.push(origin + 899, &[0.0; 2], now);
        assert_eq!(read(&rolling)["channels"][0]["spl"], silent);

        let mut contaminated = sound;
        contaminated[0] = f32::NAN;
        rolling.push(origin + 900, &contaminated, now);
        let partial = read(&rolling);
        assert_eq!(partial["channels"][0]["spl"], awaiting);
        assert_eq!(
            partial["channels"][1]["spl"]["end_frame"],
            (origin + 1300).to_string()
        );
        rolling.push(origin + 1300, &[0.25, -0.125], now);
        assert_eq!(
            read(&rolling)["channels"][0]["spl"]["end_frame"],
            (origin + 1301).to_string()
        );
    }

    #[test]
    fn capture_rpc_preview_renders_six_lanes_without_acoustic_meters_on_either_vibration_lane() {
        let ordered = [7, 3, 6, 2, 1, 0];
        let mut config = json!({"vibration_channel_indices":[3,2], "vibration_view_channel_index":2});
        let channels = plan(&ordered.map(|channel| (channel, 1.0)));
        let settings = try_settings_for(&config, &channels).unwrap();
        let loudness_sources: Vec<_> = settings.iter().filter(|lane| lane.loudness.is_some())
            .map(|lane| lane.source_channel).collect();
        assert_eq!(loudness_sources, [7, 6, 1, 0]);
        let mut rolling = RollingInput::new(48_000, settings, 1024, 0);
        let expected = ordered.map(|channel| (channel + 1) as f32 / 16.0);
        rolling.push(0, &expected.repeat(2048), Instant::now());
        let snapshot = serde_json::to_value(rolling.graph_input().compute(1, 0, &mut DspEngine::new())).unwrap();
        let lanes = snapshot["channels"].as_array().unwrap();
        assert_eq!(lanes.len(), ordered.len());
        for ((lane, source), amplitude) in lanes.iter().zip(ordered).zip(expected) {
            assert_eq!(lane["source_channel"], source);
            assert_eq!(lane["waveform"][0]["min"], amplitude);
            assert_eq!(lane["spl"].is_null(), [2, 3].contains(&source));
        }
        config["vibration_channel_indices"] = json!("malformed");
        // A malformed list must not be treated as a scalar-only vibration configuration.
        assert!(try_settings_for(&config, &channels).is_err());
    }

    #[test]
    fn only_calibrated_sound_with_valid_frozen_settings_gets_a_meter() {
        for (row, sensitivity_pa_per_v, reason) in [
            (json!({"channel_index":0}), 0.0, "uncalibrated"),
            (
                json!({"channel_index":0,"spl_weighting":"dBA"}),
                1.0,
                "invalid_settings",
            ),
            (
                json!({"channel_index":0,"spl_time_constant":null}),
                1.0,
                "invalid_settings",
            ),
            (
                json!({"channel_index":0,"spl_time_constant":0}),
                1.0,
                "invalid_settings",
            ),
        ] {
            let channels = plan(&[(5, 1.0), (0, sensitivity_pa_per_v)]);
            let config = json!({"vibration_view_channel_index":5,"channels":[row]});
            let settings = settings_for(&config, &channels);
            let mut rolling = RollingInput::new(48_000, settings, 16, 0);
            rolling.push(0, &[0.25; 4800], Instant::now());
            let snapshot =
                serde_json::to_value(rolling.graph_input().compute(1, 0, &mut DspEngine::new()))
                    .unwrap();
            assert!(snapshot["channels"][0]["spl"].is_null());
            assert_eq!(
                snapshot["channels"][1]["spl"],
                json!({"status":"unavailable","reason":reason})
            );
        }
        let defaults = settings_for(&Value::Null, &plan(&[(5, 1.0)]))
            .pop()
            .unwrap();
        let Some(Ok(defaults)) = defaults.spl else {
            panic!("missing default SPL settings");
        };
        assert_eq!(defaults.weighting, "A");
        assert_eq!(defaults.time_constant, 0.035);
    }

    #[test]
    fn live_stft_keeps_native_frequency_and_a_bounded_matrix() {
        let samples: Vec<f32> = (0..24_000)
            .map(|index| (std::f32::consts::TAU * 1500.0 * index as f32 / 48_000.0).sin())
            .collect();
        let config = json!({"channels":[{
            "channel_index":0,"stft_nfft":8192,"stft_overlap":0.75,
            "stft_color_scale_enabled":true,"stft_color_scale_min_db":-90.0,"stft_color_scale_max_db":-5.0
        }]});
        let settings = settings_for(&config, &plan(&[(0, 0.0)]));
        assert_eq!(settings[0].stft.nfft, 8192);
        assert_eq!(chart_frames(8_000, &settings), 8192);
        let mut rolling = RollingInput::new(48_000, settings, 24_000, 0);
        rolling.push(48_000, &samples, Instant::now());
        let snapshot = rolling.graph_input().compute(3, 0, &mut DspEngine::new());
        let plot = &snapshot.channels[0];
        let stft = plot.stft.as_ref().unwrap();
        assert_eq!(stft.color_scale_db, Some([-90.0, -5.0]));
        assert!(plot.waveform.len() <= MAX_WAVEFORM_POINTS);
        assert!(stft.frequencies_hz.len() <= MAX_FREQUENCIES);
        assert!(stft.times_sec.len() <= MAX_TIMES);
        assert!(stft.times_sec[0] > 1.0);
        assert!(stft.times_sec.last().unwrap() < &1.5);
        let peak = stft
            .levels_db
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a[0].total_cmp(&b[0]))
            .unwrap()
            .0;
        assert!((stft.frequencies_hz[peak] - 1500.0).abs() < 350.0);
    }
}
