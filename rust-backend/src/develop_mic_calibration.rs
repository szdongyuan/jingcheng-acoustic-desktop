//! Measure a single managed input channel on the existing resident source.
//! The calibration worker owns exclusive capture admission until its window
//! ends. It never writes recording data or changes device settings while measuring.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jingchen_backend::cpal_input::InputConfig;
use jingchen_backend::develop_capture_source::{ProjectedBlock, SourceOutcome};
use jingchen_backend::mic_calibration::{MeasureError, Measurement, Phase, Reference, Window};
use serde_json::Value;

use super::{
    measurement_failed, pin_database, Job, Outcome, Reading, ReadingValue, Request, RequestTarget,
    RpcError,
};
use crate::database;
use crate::develop_capture_rpc::{input_config, new_uuid};
use crate::develop_managed_input_write::{self, SaveCalibration};
use crate::develop_managed_inputs::read_by_hardware_id;
use crate::develop_native_binding::NativeBinding;
use crate::develop_resident_actor::{ResidentEnd, ResidentFleet, ResidentWindow};

const READ_POLL: Duration = Duration::from_millis(100);
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const WINDOW_TIMEOUT: Duration = Duration::from_secs(8);
const ENVELOPE_BINS: usize = 256;

#[derive(Clone, Default)]
pub(in crate::mic_calibration_rpc) struct CalibrationDisplay {
    pub(in crate::mic_calibration_rpc) envelope: Vec<Option<[f32; 2]>>,
    pub(in crate::mic_calibration_rpc) live_rms: Option<f64>,
}

struct DisplayTracker {
    target_frames: u64,
    bins: Vec<(f32, f32)>,
    has_samples: bool,
    live_rms: Option<f64>,
}

impl DisplayTracker {
    fn new(target_frames: u64) -> Self {
        Self {
            target_frames: target_frames.max(1),
            bins: vec![(f32::INFINITY, f32::NEG_INFINITY); ENVELOPE_BINS],
            has_samples: false,
            live_rms: None,
        }
    }

    fn record(&mut self, offset: u64, samples: &[f32], v_peak: f64) {
        let mut count = 0_u64;
        let mut mean = 0.0_f64;
        let mut m2 = 0.0_f64;
        for (idx, &raw) in samples.iter().enumerate() {
            if !raw.is_finite() {
                continue;
            }
            let normalized = (f64::from(raw) / v_peak).clamp(-1.0, 1.0) as f32;
            let frame = offset.saturating_add(idx as u64);
            let bin = (((u128::from(frame) * ENVELOPE_BINS as u128)
                / u128::from(self.target_frames)) as usize)
                .min(ENVELOPE_BINS - 1);
            let slot = &mut self.bins[bin];
            if normalized < slot.0 {
                slot.0 = normalized;
            }
            if normalized > slot.1 {
                slot.1 = normalized;
            }
            self.has_samples = true;
            let sample = f64::from(raw);
            count += 1;
            let delta = sample - mean;
            mean += delta / count as f64;
            m2 += delta * (sample - mean);
        }
        if count >= 2 {
            let rms = (m2 / count as f64).sqrt();
            if rms.is_finite() {
                self.live_rms = Some(rms);
            }
        }
    }

    fn snapshot(&self) -> CalibrationDisplay {
        if !self.has_samples {
            return CalibrationDisplay {
                envelope: Vec::new(),
                live_rms: self.live_rms,
            };
        }
        CalibrationDisplay {
            envelope: self
                .bins
                .iter()
                .map(|&(min, max)| (min <= max).then_some([min, max]))
                .collect(),
            live_rms: self.live_rms,
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Revisions {
    pub(super) hardware: u64,
    pub(super) calibration: u64,
    pub(super) binding: u64,
    pub(super) duration_s: Option<u8>,
    pub(super) level_correction_db_bits: u64,
    pub(super) frequency_hz_bits: Option<u64>,
    pub(super) test_only: bool,
}

impl Revisions {
    pub(super) fn level_correction_db(&self) -> f64 {
        f64::from_bits(self.level_correction_db_bits)
    }

    pub(super) fn frequency_hz(&self) -> Option<f64> {
        self.frequency_hz_bits.map(f64::from_bits)
    }
}

pub(super) fn parse(params: &Value) -> Result<Request, RpcError> {
    let hardware = decimal(&params["hardware_id"], false, "受管输入 ID 无效")?;
    let duration_s = match params.get("duration_s") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let secs = value
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .filter(|v| (2..=30).contains(v))
                .ok_or(("INVALID_ARGUMENT", "有效录制时长须为 2 至 30 秒整数".into()))?;
            Some(secs)
        }
    };
    let level_correction_db = match params.get("level_correction_db") {
        None | Some(Value::Null) => 0.0,
        Some(value) => {
            let db = value
                .as_f64()
                .filter(|v| v.is_finite() && (-20.0..=20.0).contains(v))
                .ok_or(("INVALID_ARGUMENT", "级别修正须在 -20 至 20 dB 内".into()))?;
            db
        }
    };
    let frequency_hz = match params.get("frequency_hz") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let hz = value
                .as_f64()
                .filter(|v| v.is_finite() && (100.0..=10_000.0).contains(v))
                .ok_or(("INVALID_ARGUMENT", "校准频率须在 100 至 10000 Hz 内".into()))?;
            Some(hz)
        }
    };
    let test_only = match params.get("purpose") {
        None | Some(Value::Null) => false,
        Some(value) => match value.as_str() {
            Some("calibration") => false,
            Some("test") => true,
            _ => return Err(("INVALID_ARGUMENT", "校准模式无效".into())),
        },
    };
    let revisions = Revisions {
        hardware: decimal(
            &params["expected_hardware_revision"],
            false,
            "受管输入硬件版本无效",
        )?,
        calibration: decimal(
            &params["expected_calibration_revision"],
            true,
            "受管输入校准版本无效",
        )?,
        binding: decimal(
            &params["expected_binding_revision"],
            false,
            "本机设备绑定版本无效",
        )?,
        duration_s,
        level_correction_db_bits: level_correction_db.to_bits(),
        frequency_hz_bits: frequency_hz.map(f64::to_bits),
        test_only,
    };
    Request::parse_target(params, hardware as i64, RequestTarget::Managed(revisions))
}

fn decimal(value: &Value, allow_zero: bool, detail: &str) -> Result<u64, RpcError> {
    let Some(text) = value.as_str() else {
        return Err(("INVALID_ARGUMENT", detail.into()));
    };
    if allow_zero && text == "0" {
        return Ok(0);
    }
    crate::positive_config_id(value)
        .map(|id| id as u64)
        .map_err(|_| ("INVALID_ARGUMENT", detail.into()))
}

pub(super) struct SaveTarget {
    path: PathBuf,
    data: PathBuf,
    input: InputConfig,
    v_peak: f64,
    _database: File,
    hardware_id: i64,
    calibration_revision: u64,
    channel_index: u16,
    reference_db: u16,
    binding: NativeBinding,
    test_only: bool,
}

impl SaveTarget {
    pub(super) fn save(&self, correction_db: f64) -> Result<Value, RpcError> {
        if self.test_only {
            return Err((
                "CALIBRATION_NOT_READY",
                "测试录制结果仅供电平验证，不可保存为校准值".into(),
            ));
        }
        let request = SaveCalibration {
            hardware_id: self.hardware_id,
            expected_hardware_revision: self.binding.hardware_revision,
            expected_calibration_revision: self.calibration_revision,
            channel_index: self.channel_index,
            trusted: true,
            correction_db: Some(correction_db),
            standard_spl: Some(f64::from(self.reference_db)),
            dyblue_full_scale_v_peak: None,
            full_scale_v_peak: None,
            range_only: false,
        };
        develop_managed_input_write::save_measured_calibration(&self.path, &self.data, &request, &self.binding)
    }
}

pub(super) struct Correction {
    pub(super) correction_db: f64,
    pub(super) measured_dbfs: f64,
}

impl Correction {
    fn from_rms(
        rms_v: f64,
        reference_db: u16,
        level_correction_db: f64,
    ) -> Result<Self, MeasureError> {
        let measured_dbv = 20.0 * rms_v.log10();
        let correction_db = f64::from(reference_db) + level_correction_db - measured_dbv;
        if !measured_dbv.is_finite() || !(-400.0..=400.0).contains(&correction_db) {
            return Err(MeasureError::Signal(
                "校准修正值超出范围，请检查校准声源和输入增益".into(),
            ));
        }
        Ok(Self {
            correction_db,
            // Keep the RPC field name for existing callers; the reference is now 1 Vrms.
            measured_dbfs: measured_dbv,
        })
    }
}

pub(super) fn measure(job: &Job, path: &Path, data: &Path, fleet: &ResidentFleet) -> Outcome {
    if job.cancel.load(Ordering::Acquire) {
        return Outcome::Cancelled;
    }
    let RequestTarget::Managed(options) = &job.request.target else {
        return Outcome::Failed(("CALIBRATION_CHANGED", "校准目标已变化".into()));
    };
    let target = match prepare(path, data, &job.request) {
        Ok(target) => target,
        Err(error) => return Outcome::Failed(error),
    };
    let measured = measure_resident(job, fleet, &target, options).and_then(|measurement| {
        let value = Correction::from_rms(
            measurement.rms,
            job.request.reference_db(),
            options.level_correction_db(),
        )?;
        Ok(Reading {
            measurement,
            value: ReadingValue::Correction(value),
        })
    });
    match measured {
        Ok(reading) => Outcome::Measured(reading, Box::new(super::SaveTarget::Managed(target))),
        Err(error) => measurement_failed(error),
    }
}

fn prepare(path: &Path, data: &Path, request: &Request) -> Result<SaveTarget, RpcError> {
    let RequestTarget::Managed(revisions) = &request.target else {
        return Err(("CALIBRATION_CHANGED", "校准目标已变化".into()));
    };
    let files = crate::develop_channel_workbench::lock(data)?;
    let (path, database) = pin_database(path)?;
    files.ensure_v2_migrated(&path)?;
    let mut configuration =
        database::open_device_settings(&path, true).map_err(|detail| ("DATABASE_ERROR", detail))?;
    let transaction = configuration
        .transaction()
        .map_err(|error| ("DATABASE_ERROR", error.to_string()))?;
    let asset = read_by_hardware_id(&transaction, request.hardware_id)?.ok_or((
        "STALE_CALIBRATION_TARGET",
        "受管输入设备已不存在，请刷新设备列表".into(),
    ))?;
    if asset.hardware_revision != revisions.hardware
        || asset.calibration_revision != revisions.calibration
    {
        return Err((
            "STALE_CALIBRATION_TARGET",
            "受管输入硬件或校准版本已变化，请刷新设备列表".into(),
        ));
    }
    let channel = asset
        .calibration
        .channels
        .get(usize::from(request.channel_index))
        .ok_or(("INVALID_ARGUMENT", "校准物理通道超出输入设备范围".into()))?;
    if [
        revisions.hardware,
        revisions.calibration,
        channel.channel_calibration_revision,
    ]
    .contains(&(i64::MAX as u64))
    {
        return Err((
            "MANAGED_INPUT_REVISION_LIMIT",
            "受管输入校准版本已达上限".into(),
        ));
    }
    let (binding, ranges) = files.binding_and_ranges(&transaction, request.hardware_id)?;
    let binding = binding.filter(|binding| binding.binding_revision == revisions.binding)
        .ok_or((
            "NATIVE_BINDING_STALE",
            "请先刷新并确认输入设备绑定后再开始校准".into(),
        ))?;
    let v_peak = ranges.as_ref().expect("managed asset ranges")[usize::from(request.channel_index)];
    Ok(SaveTarget {
        path,
        data: data.to_owned(),
        input: input_config(data, &binding, ranges)?,
        v_peak,
        _database: database,
        hardware_id: request.hardware_id,
        calibration_revision: revisions.calibration,
        channel_index: request.channel_index,
        reference_db: request.reference_db(),
        binding,
        test_only: revisions.test_only,
    })
}

fn measure_resident(
    job: &Job,
    fleet: &ResidentFleet,
    target: &SaveTarget,
    options: &Revisions,
) -> Result<Measurement, MeasureError> {
    let binding = &target.binding;
    if let Some(freq) = options.frequency_hz() {
        if freq >= f64::from(binding.sample_rate_hz) * 0.4 {
            return Err(MeasureError::Signal(
                "校准频率须小于采样率的 0.4 倍".into(),
            ));
        }
    }
    let mut measure = match options.duration_s {
        Some(secs) => Window::mono_with_duration(binding.sample_rate_hz, secs)?,
        None => Window::mono(binding.sample_rate_hz)?,
    };
    let window_timeout = options
        .duration_s
        .map_or(WINDOW_TIMEOUT, |secs| Duration::from_secs(u64::from(secs) + 6));
    let opening = measure.progress(Phase::Opening);
    let mut tracker = DisplayTracker::new(opening.target_frames);
    {
        let mut state = job.lock();
        state.progress = Some(opening);
        state.display = CalibrationDisplay::default();
    }
    let source_error = |(_, detail): RpcError| {
        if job.cancel.load(Ordering::Acquire) {
            MeasureError::Cancelled
        } else {
            MeasureError::Capture(detail)
        }
    };
    let source_request = format!("calibration-{}", new_uuid().map_err(source_error)?);
    let source = fleet
        .source(
            &target.data,
            &target.input,
            &binding.sample_formats,
            &source_request,
            &job.cancel,
        )
        .map_err(source_error)?;
    let (generation, clip_ratio) = source
        .wait_ready_with_full_scale(&job.cancel)
        .map_err(source_error)?;
    let ticket = source
        .cursor_observer()
        .map_err(source_error)?
        .observe()
        .map_err(|error| MeasureError::Capture(format!("无法取得校准源游标 ({error:?})")))?;
    let observation = ticket.observation();
    if observation.generation != generation {
        return Err(MeasureError::Capture("校准输入源已变化，请重新测量".into()));
    }
    let first_frame = observation.source_cursor;
    let abort = Arc::new(AtomicBool::new(false));
    let resident = source
        .attach(
            ticket,
            vec![job.request.channel_index],
            opening.target_frames,
            jingchen_backend::audio::CaptureFilterPolicy::disabled(),
            Arc::clone(&job.cancel),
            Arc::clone(&abort),
        )
        .map_err(source_error)?;
    let collected = if resident.source_start == first_frame {
        collect(job, &resident, &mut measure, &mut tracker, target.v_peak, clip_ratio, window_timeout)
    } else {
        Err(MeasureError::Capture("校准采样起点与驻留源不一致".into()))
    };
    {
        let mut state = job.lock();
        state.progress = Some(measure.progress(Phase::Closing));
        state.display = tracker.snapshot();
    }
    if collected.is_err() {
        abort.store(true, Ordering::Release);
        // The actor still owns the admitted window. Drain its unpersisted
        // buffers and keep the lease until it seals the window.
        while !matches!(
            resident.receive(Some(READ_POLL)),
            Err(RecvTimeoutError::Disconnected)
        ) {}
    }
    collected?;
    if job.cancel.load(Ordering::Acquire) {
        return Err(MeasureError::Cancelled);
    }
    finish(
        measure,
        resident.result(),
        resident.confirmed_prefix(),
        job.request.reference,
    )
}

fn collect(
    job: &Job,
    resident: &ResidentWindow,
    measure: &mut Window,
    tracker: &mut DisplayTracker,
    v_peak: f64,
    clip_ratio: f32,
    window_timeout: Duration,
) -> Result<(), MeasureError> {
    let started = Instant::now();
    let mut last_packet = started;
    let mut last_progress = started;
    job.lock().progress = Some(measure.progress(Phase::Capturing));
    loop {
        if job.cancel.load(Ordering::Acquire) {
            return Err(MeasureError::Cancelled);
        }
        if started.elapsed() >= window_timeout || last_packet.elapsed() >= FRAME_TIMEOUT {
            return Err(MeasureError::Capture(
                "未及时收到已确认的完整校准采样，请检查输入设备".into(),
            ));
        }
        match resident.receive(Some(READ_POLL)) {
            Ok(block) => {
                push(measure, resident.source_start, v_peak * f64::from(clip_ratio), &block)?;
                if let Some(offset) = block.start_frame.checked_sub(resident.source_start) {
                    tracker.record(offset, &block.samples, v_peak);
                }
                last_packet = Instant::now();
                let progress = measure.progress(Phase::Capturing);
                if progress.received_frames == progress.target_frames {
                    let mut state = job.lock();
                    state.progress = Some(measure.progress(Phase::Closing));
                    state.display = tracker.snapshot();
                } else if last_progress.elapsed() >= READ_POLL {
                    let mut state = job.lock();
                    state.progress = Some(progress);
                    state.display = tracker.snapshot();
                    last_progress = Instant::now();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn push(
    measure: &mut Window,
    first_frame: u64,
    clip_threshold_v: f64,
    block: &ProjectedBlock,
) -> Result<(), MeasureError> {
    let offset = block
        .start_frame
        .checked_sub(first_frame)
        .ok_or_else(|| MeasureError::Capture("校准采样早于本次测量起点".into()))?;
    let target = measure.progress(Phase::Capturing).target_frames;
    if block.frames != block.samples.len() as u64 || block.frames > target.saturating_sub(offset) {
        return Err(MeasureError::Capture(
            "校准采样的帧数或通道数据不匹配".into(),
        ));
    }
    measure.push_volts(offset, &block.samples, clip_threshold_v)
}

fn finish(
    measure: Window,
    result: Option<ResidentEnd>,
    confirmed_frames: u64,
    reference: Reference,
) -> Result<Measurement, MeasureError> {
    let incomplete = || MeasureError::Capture("驻留源未确认完整的校准采样范围".into());
    let terminal = result.ok_or_else(incomplete)?;
    match terminal.outcome {
        SourceOutcome::Complete => {}
        SourceOutcome::Failed(detail) => return Err(MeasureError::Capture(detail)),
        SourceOutcome::Canceled => return Err(incomplete()),
    }
    let target = measure.progress(Phase::Closing).target_frames;
    if terminal.accepted_frames != target
        || confirmed_frames != target
        || terminal.raw_tail.is_some()
    {
        return Err(incomplete());
    }
    measure.finish(reference)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn block(start_frame: u64, samples: &[f32]) -> ProjectedBlock {
        ProjectedBlock {
            start_frame,
            frames: samples.len() as u64,
            samples: Arc::from(samples),
        }
    }

    fn terminal(frames: u64) -> ResidentEnd {
        ResidentEnd {
            outcome: SourceOutcome::Complete,
            accepted_frames: frames,
            raw_tail: None,
            history: None,
        }
    }

    fn synthesized_window(center: [f32; 2]) -> Result<Window, MeasureError> {
        let mut window = Window::mono(8)?;
        let selected_lane: Vec<_> = (0..40)
            .map(|frame| {
                if (20..28).contains(&frame) {
                    center[frame % 2]
                } else {
                    0.0
                }
            })
            .collect();
        for (index, samples) in selected_lane.chunks(7).enumerate() {
            push(
                &mut window,
                101,
                1.0,
                &block(101 + index as u64 * 7, samples),
            )?;
        }
        Ok(window)
    }

    #[test]
    fn calibrator_correction_is_range_independent_while_envelope_is_normalized() {
        let vrms = 10_f64.powf(-26.0 / 20.0) as f32;
        let samples: Vec<_> = (0..24).map(|i| if i % 2 == 0 { vrms } else { -vrms }).collect();
        for v_peak in [0.1, 0.5, 1.0, 10.0] {
            let mut window = Window::mono_with_duration(8, 2).unwrap();
            push(&mut window, 101, v_peak, &block(101, &samples)).unwrap();
            let measurement = finish(window, Some(terminal(24)), 24, Reference::Db94).unwrap();
            let result = Correction::from_rms(measurement.rms, 94, 0.0).unwrap();
            assert!((result.correction_db - 120.0).abs() < 1e-6);
            let mut display = DisplayTracker::new(24);
            display.record(0, &samples, v_peak);
            let snapshot = display.snapshot();
            let normalized = (f64::from(vrms) / v_peak) as f32;
            assert_eq!(snapshot.envelope[0], Some([normalized; 2]));
            assert!((snapshot.live_rms.unwrap() - f64::from(vrms)).abs() < 1e-9);
        }
    }

    #[test]
    fn exact_one_second_ac_level_yields_nominal_managed_db_correction() {
        let window = synthesized_window([0.25, 0.75]).unwrap();
        let measured = finish(window, Some(terminal(40)), 40, Reference::Db94).unwrap();
        assert_eq!(measured.received_frames, 40);
        assert_eq!(
            (measured.window_start_frame, measured.window_end_frame),
            (20, 28)
        );
        assert!((measured.rms - 0.25).abs() < 1e-12);
        let db94 = Correction::from_rms(measured.rms, 94, 0.0).unwrap();
        let db114 = Correction::from_rms(measured.rms, 114, 0.0).unwrap();
        assert!((db94.measured_dbfs + 12.041199826559).abs() < 1e-12);
        assert!((db94.correction_db - 106.041199826559).abs() < 1e-12);
        assert_eq!(db114.correction_db - db94.correction_db, 20.0);
        let corrected = Correction::from_rms(measured.rms, 94, -0.5).unwrap();
        assert!((corrected.correction_db - (db94.correction_db - 0.5)).abs() < 1e-12);
    }

    #[test]
    fn refuses_unconfirmed_partial_nonfinite_overloaded_and_dc_only_measurements() {
        let complete = synthesized_window([0.25, 0.75]).unwrap();
        assert!(matches!(
            finish(complete, Some(terminal(40)), 39, Reference::Db94),
            Err(MeasureError::Capture(_))
        ));
        let dc = synthesized_window([0.25, 0.25]).unwrap();
        assert!(matches!(
            finish(dc, Some(terminal(40)), 40, Reference::Db94),
            Err(MeasureError::Signal(_))
        ));
        for samples in [[0.25, f32::NAN], [0.25, 1.0]] {
            assert!(matches!(
                synthesized_window(samples),
                Err(MeasureError::Signal(_))
            ));
        }
        let mut partial = Window::mono(8).unwrap();
        assert!(matches!(
            push(&mut partial, 101, 1.0, &block(102, &[0.25])),
            Err(MeasureError::Capture(_))
        ));
        let two_lanes = ProjectedBlock {
            frames: 1,
            ..block(101, &[0.25, 0.5])
        };
        assert!(matches!(
            push(&mut partial, 101, 1.0, &two_lanes),
            Err(MeasureError::Capture(_))
        ));
        assert!(matches!(
            finish(partial, Some(terminal(40)), 40, Reference::Db94),
            Err(MeasureError::Capture(_)),
        ));
    }

    #[test]
    fn exact_version_tokens_accept_high_ids_and_decline_imprecise_inputs() {
        let mut params = json!({
            "job_id": "9e13ad98c420446f9210a0af1b2a6307", "hardware_id":"9007199254740993",
            "expected_hardware_revision":"2", "expected_calibration_revision":"0",
            "expected_binding_revision":"4", "channel_index":1, "reference_db":94
        });
        let request = parse(&params).unwrap();
        assert_eq!(request.hardware_id, 9_007_199_254_740_993);
        assert_eq!(request.channel_index, 1);
        for (field, invalid) in [
            ("hardware_id", json!(1)),
            ("expected_hardware_revision", json!("02")),
            ("expected_calibration_revision", json!(0)),
            ("expected_binding_revision", json!("0")),
            ("channel_index", json!(null)),
        ] {
            let previous = std::mem::replace(&mut params[field], invalid);
            assert_eq!(parse(&params).err().unwrap().0, "INVALID_ARGUMENT");
            params[field] = previous;
        }
    }

    #[test]
    fn measured_save_persists_the_reference_for_each_supported_calibrator() {
        use crate::develop_native_binding::{BindNativeInput, NativeBindingStore};
        use jingchen_backend::cpal_input::{HostKind, InputDevice, InputFormat};
        use rusqlite::Connection;

        for reference_db in [94, 114] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("config.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(r#"
                CREATE TABLE managed_audio_input_table(
                    hardware_id INTEGER PRIMARY KEY, alias TEXT, hardware_revision INTEGER,
                    stable_backend_uid TEXT, descriptor_device_name TEXT, descriptor_hostapi_name TEXT,
                    descriptor_sample_rate_hz REAL, descriptor_input_channels INTEGER,
                    calibration_revision INTEGER, calibration_json TEXT, updated_time TEXT
                );
                CREATE TABLE test_config_table(input_hardware_device_id INTEGER);
                INSERT INTO managed_audio_input_table VALUES(1, 'Mic', 1, NULL, 'USB', 'Windows WASAPI',
                    48000, 1, 0, '{"version":1,"channels":[{"channel_index":0,"trusted":false,"channel_calibration_revision":0,"correction_db":null}]}', NULL);
            "#).unwrap();
            let binding_path = temp.path().join("develop_cpal_bindings.db");
            NativeBindingStore::new(&binding_path)
                .bind(
                    &conn,
                    &BindNativeInput {
                        hardware_id: 1,
                        expected_hardware_revision: 1,
                        expected_binding_revision: None,
                        host: HostKind::Wasapi,
                        device_id: "synthetic".into(),
                    },
                    &[InputDevice {
                        host: HostKind::Wasapi,
                        id: "synthetic".into(),
                        name: "USB".into(),
                        formats: vec![InputFormat {
                            channels: 1,
                            min_sample_rate: 48_000,
                            max_sample_rate: 48_000,
                            sample_format: "F32".into(),
                        }],
                    }],
                )
                .unwrap();
            drop(conn);
            let request = parse(&json!({
                "job_id": "9e13ad98c420446f9210a0af1b2a6307", "hardware_id": "1", "channel_index": 0,
                "expected_hardware_revision": "1", "expected_calibration_revision": "0",
                "expected_binding_revision": "1", "reference_db": reference_db,
            })).unwrap();
            let target = prepare(&path, temp.path(), &request).unwrap();
            let saved = target.save(101.0).unwrap();
            let asset = crate::develop_managed_inputs::get(&path, 1).unwrap().unwrap();
            let channel = &asset.calibration.channels[0];
            assert_eq!(channel.correction_db, Some(101.0));
            assert_eq!(channel.standard_spl, Some(f64::from(reference_db)));
            assert_eq!(
                saved["calibration"]["channels"][0]["standard_spl"],
                f64::from(reference_db),
            );
        }
    }

    #[test]
    fn managed_result_preserves_string_identity_and_labels_the_units() {
        let params = json!({
            "job_id":"9e13ad98c420446f9210a0af1b2a6307", "hardware_id":"9007199254740993",
            "expected_hardware_revision":"2", "expected_calibration_revision":"0",
            "expected_binding_revision":"4", "channel_index":1, "reference_db":94
        });
        let request = parse(&params).unwrap();
        let measurement = finish(
            synthesized_window([0.25, 0.75]).unwrap(),
            Some(terminal(40)),
            40,
            request.reference,
        )
        .unwrap();
        let state = super::super::State {
            outcome: Some(Outcome::Saved(Reading {
                measurement,
                value: ReadingValue::Correction(
                    Correction::from_rms(measurement.rms, 94, 0.0).unwrap(),
                ),
            }, None)),
            ..Default::default()
        };
        let snapshot = state.snapshot(&request, false);
        assert_eq!(snapshot["hardware_id"], params["hardware_id"]);
        assert_eq!(snapshot["channel_index"], 1);
        assert_eq!(snapshot["phase"], "saved");
        for token in [
            "expected_hardware_revision",
            "expected_calibration_revision",
            "expected_binding_revision",
        ] {
            assert_eq!(snapshot[token], params[token]);
        }
        assert!(snapshot["deviation_pa_per_v"].is_null());
        assert!(snapshot["correction_db"].as_f64().unwrap() > 100.0);
        assert!(snapshot["measured_dbfs"].as_f64().unwrap() < 0.0);
    }
}
