//! Measure a single managed input channel on the existing resident source.
//! The calibration worker owns exclusive capture admission until its window
//! ends. It never writes recording data or changes device settings while measuring.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
use crate::develop_native_binding::{NativeBinding, NativeBindingStore};
use crate::develop_resident_actor::{ResidentEnd, ResidentFleet, ResidentWindow};

const READ_POLL: Duration = Duration::from_millis(100);
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const WINDOW_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(PartialEq, Eq)]
pub(super) struct Revisions {
    pub(super) hardware: u64,
    pub(super) calibration: u64,
    pub(super) binding: u64,
}

pub(super) fn parse(params: &Value) -> Result<Request, RpcError> {
    let hardware = decimal(&params["hardware_id"], false, "受管输入 ID 无效")?;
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
            "本机 CPAL 绑定版本无效",
        )?,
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
    binding_path: PathBuf,
    _database: File,
    hardware_id: i64,
    calibration_revision: u64,
    channel_index: u16,
    binding: NativeBinding,
}

impl SaveTarget {
    pub(super) fn save(&self, correction_db: f64) -> Result<(), RpcError> {
        let request = SaveCalibration {
            hardware_id: self.hardware_id,
            expected_hardware_revision: self.binding.hardware_revision,
            expected_calibration_revision: self.calibration_revision,
            channel_index: self.channel_index,
            correction_db,
        };
        let store = NativeBindingStore::new(&self.binding_path);
        develop_managed_input_write::save_measured_calibration(
            &self.path,
            &request,
            &store,
            &self.binding,
        )
        .map(|_| ())
    }
}

pub(super) struct Correction {
    pub(super) correction_db: f64,
    pub(super) measured_dbfs: f64,
}

impl Correction {
    fn from_rms(rms: f64, reference_db: u16) -> Result<Self, MeasureError> {
        let measured_dbfs = 20.0 * rms.log10();
        let correction_db = f64::from(reference_db) - measured_dbfs;
        if !measured_dbfs.is_finite() || !(-400.0..=400.0).contains(&correction_db) {
            return Err(MeasureError::Signal(
                "校准修正值超出范围，请检查校准声源和输入增益".into(),
            ));
        }
        Ok(Self {
            correction_db,
            measured_dbfs,
        })
    }
}

pub(super) fn measure(job: &Job, path: &Path, data: &Path, fleet: &ResidentFleet) -> Outcome {
    if job.cancel.load(Ordering::Acquire) {
        return Outcome::Cancelled;
    }
    let target = match prepare(path, data.join("develop_cpal_bindings.db"), &job.request) {
        Ok(target) => target,
        Err(error) => return Outcome::Failed(error),
    };
    let measured = measure_resident(job, data, fleet, &target.binding).and_then(|measurement| {
        let value = Correction::from_rms(measurement.rms, job.request.reference_db())?;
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

fn prepare(path: &Path, binding_path: PathBuf, request: &Request) -> Result<SaveTarget, RpcError> {
    let RequestTarget::Managed(revisions) = &request.target else {
        return Err(("CALIBRATION_CHANGED", "校准目标已变化".into()));
    };
    let (path, database) = pin_database(path)?;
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
    let binding = NativeBindingStore::new(&binding_path)
        .current(&transaction, request.hardware_id)?
        .filter(|binding| binding.binding_revision == revisions.binding)
        .ok_or((
            "NATIVE_BINDING_STALE",
            "请刷新并确认该受管输入的本机 CPAL 绑定后再测量".into(),
        ))?;
    Ok(SaveTarget {
        path,
        binding_path,
        _database: database,
        hardware_id: request.hardware_id,
        calibration_revision: revisions.calibration,
        channel_index: request.channel_index,
        binding,
    })
}

fn measure_resident(
    job: &Job,
    data: &Path,
    fleet: &ResidentFleet,
    binding: &NativeBinding,
) -> Result<Measurement, MeasureError> {
    let mut measure = Window::mono(binding.sample_rate_hz)?;
    let opening = measure.progress(Phase::Opening);
    job.lock().progress = Some(opening);
    let source_error = |(_, detail): RpcError| {
        if job.cancel.load(Ordering::Acquire) {
            MeasureError::Cancelled
        } else {
            MeasureError::Capture(detail)
        }
    };
    let input = input_config(binding).map_err(source_error)?;
    let source_request = format!("calibration-{}", new_uuid().map_err(source_error)?);
    let source = fleet
        .source(
            data,
            &input,
            &binding.sample_formats,
            &source_request,
            &job.cancel,
        )
        .map_err(source_error)?;
    let (generation, full_scale) = source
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
            Arc::clone(&job.cancel),
            Arc::clone(&abort),
        )
        .map_err(source_error)?;
    let collected = if resident.source_start == first_frame {
        collect(job, &resident, &mut measure, full_scale)
    } else {
        Err(MeasureError::Capture("校准采样起点与驻留源不一致".into()))
    };
    job.lock().progress = Some(measure.progress(Phase::Closing));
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
    full_scale: f32,
) -> Result<(), MeasureError> {
    let started = Instant::now();
    let mut last_packet = started;
    let mut last_progress = started;
    job.lock().progress = Some(measure.progress(Phase::Capturing));
    loop {
        if job.cancel.load(Ordering::Acquire) {
            return Err(MeasureError::Cancelled);
        }
        if started.elapsed() >= WINDOW_TIMEOUT || last_packet.elapsed() >= FRAME_TIMEOUT {
            return Err(MeasureError::Capture(
                "未及时收到已确认的完整校准采样，请检查输入设备".into(),
            ));
        }
        match resident.receive(Some(READ_POLL)) {
            Ok(block) => {
                push(measure, resident.source_start, full_scale, &block)?;
                last_packet = Instant::now();
                let progress = measure.progress(Phase::Capturing);
                if progress.received_frames == progress.target_frames {
                    job.lock().progress = Some(measure.progress(Phase::Closing));
                } else if last_progress.elapsed() >= READ_POLL {
                    job.lock().progress = Some(progress);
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
    full_scale: f32,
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
    measure.push_pcm(offset, &block.samples, full_scale)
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
    fn exact_one_second_ac_level_yields_nominal_managed_db_correction() {
        let window = synthesized_window([0.25, 0.75]).unwrap();
        let measured = finish(window, Some(terminal(40)), 40, Reference::Db94).unwrap();
        assert_eq!(measured.received_frames, 40);
        assert_eq!(
            (measured.window_start_frame, measured.window_end_frame),
            (20, 28)
        );
        assert!((measured.rms - 0.25).abs() < 1e-12);
        let db94 = Correction::from_rms(measured.rms, 94).unwrap();
        let db114 = Correction::from_rms(measured.rms, 114).unwrap();
        assert!((db94.measured_dbfs + 12.041199826559).abs() < 1e-12);
        assert!((db94.correction_db - 106.041199826559).abs() < 1e-12);
        assert_eq!(db114.correction_db - db94.correction_db, 20.0);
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
                value: ReadingValue::Correction(Correction::from_rms(measurement.rms, 94).unwrap()),
            })),
            progress: None,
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
