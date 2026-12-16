//! A temporary review source bound to a witnessed recording and its WAV.

use std::ops::Range;
use std::path::Path;

use serde_json::Value;

use crate::anchored_wav::AnchoredReadWav;
use crate::audio_output::FrozenOutput;
use crate::capture_manifest::{CaptureManifest, ManifestPhase, VerifiedPartialRecording};

use super::super::{
    analysis_window_frames, open_acoustic_window, open_partial_source, open_reserved_source,
    partial_analysis_window, verify_judgment_wav, verify_manifest_channels, VerifiedCommittedRecording,
};
use super::{check_cancelled, AnalysisError, ChannelAssignment, ImportRequest, ImportedSource};

/// A recording whose original pinned WAV has passed verification for review.
pub struct RecordedReview(RecordedReviewParts);

pub struct RecordedReviewParts {
    pub source: ImportedSource,
    pub file_name: String,
    pub config: Value,
    pub calibration: Value,
    pub frozen_output: Option<FrozenOutput>,
    pub default_range: Range<u64>,
    pub assignments: Vec<ChannelAssignment>,
    pub ai_rerun_supported: bool,
}

/// A committed AI source keeps the original verified WAV open for the runner.
pub type VerifiedAiRecording = VerifiedCommittedRecording;

pub(super) struct FrozenReview {
    config: Value,
    calibration: Value,
    assignments: Vec<ChannelAssignment>,
    ai_required: Option<bool>,
}

impl FrozenReview {
    pub(super) fn ai_requirement(
        &self,
        config: &Value,
        calibration: &Value,
        request: &ImportRequest,
    ) -> Result<Option<bool>, AnalysisError> {
        if config != &self.config
            || calibration != &self.calibration
            || request.assignments != self.assignments
            || !request.use_calibration
        {
            return Err(AnalysisError::Unavailable(
                "录音复核须沿用录音时冻结的配置、校准及通道映射",
            ));
        }
        if request.frame_range.is_none() {
            return Err(AnalysisError::Unavailable("录音复核须指定分析帧范围"));
        }
        Ok(self.ai_required)
    }
}

impl RecordedReview {
    /// Open and verify the record off the capture path. Its snapshot is taken
    /// from the original journal and its PCM remains on the verified handle.
    pub fn open(
        database_path: &Path,
        request_id: &str,
        audio_data_id: &str,
        config_id: i64,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Self, AnalysisError> {
        let (manifest, file) = committed_source(
            database_path,
            request_id,
            audio_data_id,
            config_id,
            &cancelled,
        )?;
        let ai_required = manifest.judgment_ai_required;
        Self::verify_and_bind(file, manifest, None, ai_required, &cancelled)
    }

    pub fn open_for_ai(
        database_path: &Path,
        request_id: &str,
        audio_data_id: &str,
        config_id: i64,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<VerifiedAiRecording, AnalysisError> {
        let (manifest, mut file) = committed_source(
            database_path,
            request_id,
            audio_data_id,
            config_id,
            &cancelled,
        )?;
        if !ai_rerun_supported(&manifest) {
            return Err(AnalysisError::Unavailable("该录音没有冻结可用的 AI 工具链"));
        }
        let (_, configured_frames) = open_acoustic_window(&mut file, &manifest, &cancelled)?;
        VerifiedCommittedRecording::verify(manifest, file, configured_frames, &cancelled)
    }

    /// Open an eligible early-stop prefix from its process-local terminal
    /// proof. This grants temporary acoustic analysis and clip reading only.
    pub fn open_partial(
        database_path: &Path,
        proof: &VerifiedPartialRecording,
        config_id: i64,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Self, AnalysisError> {
        check_cancelled(&cancelled)?;
        let manifest = proof.manifest();
        if manifest.config_snapshot["config_id"].as_i64() != Some(config_id) {
            return Err(AnalysisError::Unavailable("早停录音与本次复核的身份不一致"));
        }
        let range = partial_analysis_window(manifest)?;
        let file = open_partial_source(database_path, proof, &cancelled)?;
        Self::verify_and_bind(file, manifest.clone(), Some(range), Some(false), &cancelled)
    }

    fn verify_and_bind(
        mut file: AnchoredReadWav,
        manifest: CaptureManifest,
        default_range: Option<Range<u64>>,
        ai_required: Option<bool>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AnalysisError> {
        let channels = &manifest.source_channels;
        verify_manifest_channels(&manifest)?;
        let default_range = match default_range {
            Some(range) => range,
            None => analysis_window_frames(
                &manifest.config_snapshot,
                manifest.sample_rate,
                manifest.durable_frames,
            )?,
        };
        if default_range.is_empty() {
            return Err(AnalysisError::Unavailable(
                "冻结的分析窗口没有完整的 WAV 帧",
            ));
        }
        let file_name = manifest
            .wav_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(AnalysisError::Unavailable("录音的 WAV 文件名无效"))?
            .to_owned();

        verify_judgment_wav(&manifest, &mut file, cancelled)?;
        let mut source = ImportedSource::from_anchored(file)?;
        check_cancelled(cancelled)?;
        let info = source.info();
        if usize::from(info.channels) != channels.len()
            || info.sample_rate != manifest.sample_rate
            || info.frames != manifest.durable_frames
        {
            return Err(AnalysisError::Unavailable(
                "WAV 与录音清单的帧数或通道不一致",
            ));
        }
        let assignments: Vec<_> = channels
            .iter()
            .enumerate()
            .map(|(column, &config_channel)| ChannelAssignment::Config {
                wav_channel: column as u16,
                config_channel,
            })
            .collect();
        let ai_rerun_supported = ai_rerun_supported(&manifest);
        let config = manifest.config_snapshot;
        let calibration = manifest.calibration_snapshot;
        source.recorded = Some(FrozenReview {
            config: config.clone(),
            calibration: calibration.clone(),
            assignments: assignments.clone(),
            ai_required,
        });
        Ok(Self(RecordedReviewParts {
            source,
            file_name,
            config,
            calibration,
            frozen_output: manifest.frozen_output,
            default_range,
            assignments,
            ai_rerun_supported,
        }))
    }

    pub fn into_parts(self) -> RecordedReviewParts {
        self.0
    }
}

fn committed_source(
    database_path: &Path,
    request_id: &str,
    audio_data_id: &str,
    config_id: i64,
    cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
) -> Result<(CaptureManifest, AnchoredReadWav), AnalysisError> {
    let (manifest, file) = open_reserved_source(database_path, request_id, cancelled)?;
    if manifest.audio_data_id != audio_data_id
        || manifest.config_snapshot["config_id"].as_i64() != Some(config_id)
    {
        return Err(AnalysisError::Unavailable("入库录音与本次复核的身份不一致"));
    }
    if manifest.phase != ManifestPhase::MetadataCommitted || !manifest.audio_complete {
        return Err(AnalysisError::Unavailable("录音尚未完整入库"));
    }
    Ok((manifest, file))
}

fn ai_rerun_supported(manifest: &CaptureManifest) -> bool {
    manifest.phase == ManifestPhase::MetadataCommitted
        && manifest.audio_complete
        && manifest.judgment_ai_required == Some(true)
        && manifest.frozen_ai_tool.is_some()
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::path::PathBuf;

    use rusqlite::Connection;
    use serde_json::json;

    use crate::audio::{CaptureBounds, TimingQuality};
    use crate::capture_manifest::{
        CaptureManifest, ClockEvidence, ClockEvidenceSource, FrozenAiTool, LegacyMetadata,
        ManifestStore, MetadataCommit,
    };
    use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
    use crate::record_analysis::{CheckStatus, JudgmentMetric, JudgmentStatus};
    use crate::wav_store::{FinishMode, WavSpec, WavStore};

    use super::super::ImportFrameRange;
    use super::*;

    const REQUEST_ID: &str = "recorded-review-request";
    const AUDIO_ID: &str = "recorded-review-audio";
    const CONFIG_ID: i64 = 9_007_199_254_740_993;
    const RATE: u32 = 8_000;
    const FRAMES: u64 = 1_024;
    const GOLDEN_FRAMES: u64 = 400;

    struct FixtureWindow {
        target_frames: u64,
        offset_ms: u64,
        duration: f64,
        ai: Option<FrozenAiTool>,
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        db: PathBuf,
        wav: PathBuf,
        journal: PathBuf,
        golden_root: PathBuf,
        partial: Option<VerifiedPartialRecording>,
    }

    impl Fixture {
        fn new(complete: bool, selected: [u16; 2]) -> Self {
            Self::with_prefix(complete, selected, FRAMES / 2, !complete)
        }

        fn with_prefix(
            complete: bool,
            selected: [u16; 2],
            frames: u64,
            allow_partial: bool,
        ) -> Self {
            Self::with_window(
                complete,
                selected,
                frames,
                allow_partial,
                FixtureWindow {
                    target_frames: FRAMES,
                    offset_ms: 20,
                    duration: 0.05,
                    ai: None,
                },
            )
        }

        fn with_window(
            complete: bool,
            selected: [u16; 2],
            frames: u64,
            allow_partial: bool,
            window: FixtureWindow,
        ) -> Self {
            Self::with_channels(complete, &selected, &[5, 0], None, frames, allow_partial, window)
        }

        fn with_channels(
            complete: bool,
            selected: &[u16],
            source_channels: &[u16],
            vibration: Option<&[u16]>,
            frames: u64,
            allow_partial: bool,
            window: FixtureWindow,
        ) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let db = root.join("legacy.db");
            let wav = root.join("REVIEW.WAV");
            let golden_root = root.join("golden_samples");
            fs::create_dir(&golden_root).unwrap();
            let golden = golden_root.join("REFERENCE.WAV");
            let mut reference = WavStore::create_new(
                &golden,
                WavSpec {
                    sample_rate: RATE,
                    channels: 1,
                    expected_frames: GOLDEN_FRAMES,
                },
            )
            .unwrap();
            let reference_samples: Vec<_> = (0..GOLDEN_FRAMES)
                .map(|frame| (0.05 * (std::f64::consts::TAU * frame as f64 / 8.0).sin()) as f32)
                .collect();
            reference.append(&reference_samples).unwrap();
            assert_eq!(
                reference.finish(FinishMode::Complete).durable_frames,
                GOLDEN_FRAMES
            );
            drop(reference);
            Connection::open(&db)
                .unwrap()
                .execute_batch(
                    "CREATE TABLE audio_data_table (
                        audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE NOT NULL,
                        product_model TEXT NOT NULL, sample_rate INTEGER NOT NULL,
                        record_date TEXT NOT NULL, labels TEXT, label_source TEXT,
                        barcode TEXT, analyse_config TEXT, config_content TEXT
                    )",
                )
                .unwrap();
            let mut manifest = CaptureManifest::new(
                "recorded-review-run".into(),
                AUDIO_ID.into(),
                wav.clone(),
                RATE,
                source_channels.to_vec(),
                window.target_frames,
                LegacyMetadata {
                    product_model: "M1".into(),
                    record_date: "2026-11-16T12:00:00+08:00".into(),
                    barcode: None,
                    analyse_config: Some("Frozen".into()),
                },
                json!({
                    "config_id": CONFIG_ID, "config_name": "Frozen",
                    "record_duration": window.target_frames as f64 / f64::from(RATE),
                    "analysis_duration": window.duration,
                    "analysis_window_offset_ms": window.offset_ms, "input_device_samplerate":RATE,
                    "allow_incomplete_recording_analysis":allow_partial,
                    "selected_channels":selected, "vibration_view_channel_index":0,
                    "channels":[{
                        "channel_index":5, "fft_nfft":64, "stft_nfft":256, "spl_weighting":"Z",
                        "spl_average_upper_enabled":true, "spl_average_upper_limit":200.0,
                        "fft_golden_mode":"delta", "golden_sample_path":golden,
                        "golden_sample_source_channel":0, "golden_sample_start_sample":0,
                        "golden_sample_start_ms":0, "golden_sample_duration_ms":50,
                        "golden_sample_num_samples":GOLDEN_FRAMES, "golden_sample_sample_rate":RATE
                    }]
                }),
                json!({}),
                json!({"In6":{"deviation_value":2.0}}),
            )
            .unwrap();
            if let Some(vibration) = vibration {
                manifest.config_snapshot["vibration_channel_indices"] = json!(vibration);
                manifest.config_snapshot["vibration_view_channel_index"] = json!(3);
            }
            manifest.judgment_ai_required = Some(true);
            manifest.frozen_ai_tool = window.ai;
            if !complete {
                manifest.frozen_output = Some(FrozenOutput::RebindRequired);
            }
            let mut registry = CaptureRegistryV2::open(&db).unwrap();
            let ReserveV2Outcome::New(permit) = registry
                .reserve(REQUEST_ID, &serde_json::to_vec(&manifest).unwrap())
                .unwrap()
            else {
                panic!("fresh recording did not receive a permit");
            };
            let (receipt, file, origin) = permit.create_empty_paired().unwrap().into_bound_parts();
            let mut writer = WavStore::from_anchored(
                file,
                WavSpec {
                    sample_rate: RATE,
                    channels: source_channels.len() as u16,
                    expected_frames: window.target_frames,
                },
            )
            .unwrap();
            let mut store =
                ManifestStore::create_bound(&receipt, origin, writer.anchored_file()).unwrap();
            let frame_sec = 1.0 / f64::from(RATE);
            // Synthetic evidence exercises the same witnessed commit as a recording.
            store
                .record_timing_with_evidence(
                    CaptureBounds {
                        requested_monotonic_seconds: 1.0,
                        attach_sample: 0,
                        attach_monotonic_seconds: 1.0 + 0.5 * frame_sec,
                        timing_quality: TimingQuality::EstimatedCaptureClock,
                        warmup_frames: 400,
                        target_frames: window.target_frames,
                        retained_start: 400,
                        retained_end: 400 + window.target_frames,
                    },
                    ClockEvidence {
                        version: 1,
                        source: ClockEvidenceSource::CalibratedWasapiQpc,
                        calibration_revision: 1,
                        max_error_seconds: 0.1 * frame_sec,
                    },
                )
                .unwrap();
            let input: Vec<f32> = (0..window.target_frames)
                .flat_map(|frame| {
                    let angle = std::f64::consts::TAU * frame as f64 / f64::from(RATE);
                    source_channels.iter().enumerate().map(move |(column, _)| {
                        if column == 0 { (0.05 * (1000.0 * angle).sin()) as f32 }
                        else { (0.1 * (125.0 * angle).sin()) as f32 }
                    })
                })
                .collect();
            let partial = if complete {
                writer.append(&input).unwrap();
                let report = writer.finish(FinishMode::Complete);
                store
                    .mark_audio_durable_with_digest(
                        &report,
                        writer.durable_payload_digest().unwrap(),
                    )
                    .unwrap();
                store.approve_timing().unwrap();
                assert_eq!(
                    store
                        .commit_bound_metadata(writer.anchored_file(), &mut registry)
                        .unwrap(),
                    MetadataCommit::Inserted
                );
                None
            } else {
                writer.append(&input[..frames as usize * 2]).unwrap();
                let report = writer.finish(FinishMode::Partial);
                store
                    .mark_partial_with_digest(
                        &report,
                        "recording stopped before completion".into(),
                        writer.durable_payload_digest().unwrap(),
                    )
                    .unwrap();
                store
                    .verify_bound_partial_for_review(writer.anchored_file())
                    .unwrap()
            };
            Self {
                _directory: directory,
                db,
                wav,
                journal: store.path().to_owned(),
                golden_root,
                partial,
            }
        }

        fn open(&self) -> Result<RecordedReview, AnalysisError> {
            RecordedReview::open(&self.db, REQUEST_ID, AUDIO_ID, CONFIG_ID, || false)
        }

        fn open_partial(&self) -> Result<RecordedReview, AnalysisError> {
            RecordedReview::open_partial(
                &self.db,
                self.partial.as_ref().unwrap(),
                CONFIG_ID,
                || false,
            )
        }
    }

    #[test]
    fn task4_recorded_review_and_record_analysis_keep_six_frozen_slots() {
        let order = [7,3,6,2,1,0];
        let fixture = Fixture::with_channels(true, &order, &order, Some(&[2,3]), FRAMES, false,
            FixtureWindow { target_frames:FRAMES, offset_ms:20, duration:0.05, ai:None });
        let captured = crate::record_analysis::analyze_reserved_recording(&fixture.db, REQUEST_ID, || false).unwrap();
        let captured = serde_json::to_value(captured).unwrap();
        let mut parts = fixture.open().unwrap().into_parts();
        let result = parts.source.analyze(&parts.config, &parts.calibration, &ImportRequest {
            start_seconds:0.0,duration_seconds:0.0,
            frame_range:Some(ImportFrameRange { start_frame:160, end_frame:560 }),
            use_calibration:true,assignments:parts.assignments.clone(),
        }, None, || false).unwrap();
        let review = serde_json::to_value(result).unwrap();
        let expected = order.map(|id| json!({"source_channel":id,
            "kind":if [2,3].contains(&id) {"vibration"} else {"acoustic"},"primary_vibration":id == 3}));
        assert_eq!(captured["dashboard_channels"], json!(expected));
        let imported: Vec<_> = expected.into_iter().enumerate().map(|(column, mut meta)| {
            meta["chart_channel"] = json!(column);
            meta
        }).collect();
        assert_eq!(review["dashboard_channels"], json!(imported));
        for column in [1,3] {
            assert!(captured["channels"][column]["vibration"]["overall_rms"].as_f64().unwrap() > 0.0);
            assert!(review["channels"][column]["vibration"]["overall_rms"].as_f64().unwrap() > 0.0);
        }
    }

    #[test]
    fn recorded_review_retains_identity_mapping_calibration_and_ai_gate() {
        let fixture = Fixture::new(true, [5, 0]);
        let db = Connection::open(&fixture.db).unwrap();
        db.execute(
            "UPDATE audio_data_table SET labels='OK',label_source='manual'",
            [],
        )
        .unwrap();
        let wav_before = fs::read(&fixture.wav).unwrap();
        let journal_before = fs::read(&fixture.journal).unwrap();

        let mut parts = fixture.open().unwrap().into_parts();
        assert_eq!(parts.file_name, "REVIEW.WAV");
        assert_eq!(parts.config["config_id"].as_i64(), Some(CONFIG_ID));
        assert_eq!(parts.default_range, 160..560);
        assert!(OpenOptions::new().write(true).open(&fixture.wav).is_err());
        assert_eq!(
            parts.assignments,
            [
                ChannelAssignment::Config {
                    wav_channel: 0,
                    config_channel: 5
                },
                ChannelAssignment::Config {
                    wav_channel: 1,
                    config_channel: 0
                },
            ]
        );
        let mut request = ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 0.0,
            frame_range: Some(ImportFrameRange {
                start_frame: 517,
                end_frame: 913,
            }),
            use_calibration: true,
            assignments: parts.assignments.clone(),
        };
        let result = parts
            .source
            .analyze(
                &parts.config,
                &parts.calibration,
                &request,
                Some(&fixture.golden_root),
                || false,
            )
            .unwrap();
        assert_eq!((result.start_frame, result.end_frame), (517, 913));
        // The frozen 400-frame golden remains valid for a different-length review.
        assert_eq!(
            result.channels[0].fft.as_ref().unwrap().golden_mode,
            Some("delta")
        );
        assert!(!result
            .warnings
            .iter()
            .any(|warning| warning.code == "golden_unavailable"));
        assert_eq!(result.assignments, parts.assignments);
        assert!(result.channels[0].calibrated);
        assert_eq!(
            result.channels[1].role,
            crate::record_analysis::ChannelRole::Vibration
        );
        assert_eq!(result.overview.len(), 2);
        assert_eq!(result.judgment.status, JudgmentStatus::Unavailable);
        assert!(result
            .judgment
            .checks
            .iter()
            .any(|check| check.metric == JudgmentMetric::Ai
                && check.status == CheckStatus::Unavailable));
        assert!(!result.ai_run);

        request.frame_range = Some(ImportFrameRange {
            start_frame: 123,
            end_frame: 678,
        });
        let second = parts
            .source
            .analyze(
                &parts.config,
                &parts.calibration,
                &request,
                Some(&fixture.golden_root),
                || false,
            )
            .unwrap();
        assert_eq!((second.start_frame, second.end_frame), (123, 678));
        assert_eq!(
            second.channels[0].fft.as_ref().unwrap().golden_mode,
            Some("delta")
        );
        assert_eq!(
            serde_json::to_value(second.overview).unwrap(),
            serde_json::to_value(result.overview).unwrap()
        );

        request.assignments.swap(0, 1);
        assert!(parts
            .source
            .analyze(&parts.config, &parts.calibration, &request, None, || false)
            .is_err());
        assert_eq!(fs::read(&fixture.wav).unwrap(), wav_before);
        assert_eq!(fs::read(&fixture.journal).unwrap(), journal_before);
        assert_eq!(
            db.query_row("SELECT labels FROM audio_data_table", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "OK"
        );
    }

    #[test]
    fn recorded_review_rejects_wrong_identity_tampered_audio_and_partial_recording() {
        let fixture = Fixture::new(true, [5, 0]);
        assert!(
            RecordedReview::open(&fixture.db, REQUEST_ID, AUDIO_ID, CONFIG_ID - 1, || false)
                .is_err()
        );
        assert!(RecordedReview::open(
            &fixture.db,
            REQUEST_ID,
            "different-audio",
            CONFIG_ID,
            || false
        )
        .is_err());
        assert!(RecordedReview::open(
            &fixture.db,
            "different-request",
            AUDIO_ID,
            CONFIG_ID,
            || false
        )
        .is_err());
        assert!(matches!(
            RecordedReview::open(&fixture.db, REQUEST_ID, AUDIO_ID, CONFIG_ID, || true),
            Err(AnalysisError::Cancelled)
        ));
        let original = fs::read(&fixture.wav).unwrap();
        let mut file = OpenOptions::new().write(true).open(&fixture.wav).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(&[original[original.len() - 1] ^ 1]).unwrap();
        drop(file);
        assert_eq!(
            fs::metadata(&fixture.wav).unwrap().len(),
            original.len() as u64
        );
        assert!(matches!(fixture.open(), Err(AnalysisError::Manifest(_))));

        assert!(Fixture::new(false, [5, 0]).open().is_err());
        assert!(Fixture::new(true, [0, 5]).open().is_err());
    }

    #[test]
    fn committed_long_analysis_keeps_the_verified_original_and_exact_configured_window() {
        use crate::record_analysis::{
            analyze_reserved_recording_for_execution_with_golden, CheckStatus, CommittedAnalysis,
            JudgmentMetric,
        };

        // Two columns by 1,024,000 analyzed frames requires the streaming path.
        // The extra frames leave the final file byte outside that window.
        let fixture = Fixture::with_window(
            true,
            [5, 0],
            FRAMES / 2,
            false,
            FixtureWindow {
                target_frames: 1_025_016,
                offset_ms: 125,
                duration: 128.0,
                ai: Some(FrozenAiTool {
                    toolchain_id: "fixture-ai".into(),
                    revision: "9".repeat(64),
                    timeout_ms: 1_000,
                }),
            },
        );
        let execution = || {
            analyze_reserved_recording_for_execution_with_golden(
                &fixture.db,
                REQUEST_ID,
                &fixture.golden_root,
                || false,
            )
        };
        let CommittedAnalysis::Complete(analysis) = execution().unwrap() else {
            panic!("the supported window must produce acoustic results");
        };
        let recording = analysis
            .ai_recording()
            .expect("configured AI has verified audio");
        assert_eq!(recording.configured_frames(), 1_000..1_025_000);
        assert_eq!(recording.manifest().audio_data_id, AUDIO_ID);
        assert!(OpenOptions::new().write(true).open(&fixture.wav).is_err());
        let result = analysis.result();
        assert_eq!((result.start_frame, result.end_frame), (1_000, 1_025_000));
        assert_eq!(
            result
                .channels
                .iter()
                .map(|lane| lane.source_channel)
                .collect::<Vec<_>>(),
            [5, 0]
        );
        assert!(result
            .judgment
            .checks
            .iter()
            .any(|check| check.metric == JudgmentMetric::SplAverage
                && check.status == CheckStatus::Ok
                && check.source_channel == Some(5)));
        let expected_leq = 20.0 * (0.1 / 2.0_f64.sqrt() / 2e-5).log10();
        assert!((result.channels[0].spl_leq_db.unwrap() - expected_leq).abs() < 1e-5);
        assert!(result.channels[0].fft.is_some() && result.channels[0].stft_score.is_none());
        let vibration = result.channels[1].vibration.as_ref().unwrap();
        assert!((vibration.overall_rms - 0.1 / 2.0_f64.sqrt()).abs() < 1e-6);
        assert!(vibration.dominant_frequency_hz.is_some());
        drop(analysis);
        let review =
            RecordedReview::open_for_ai(&fixture.db, REQUEST_ID, AUDIO_ID, CONFIG_ID, || false)
                .unwrap();
        assert_eq!(review.configured_frames(), 1_000..1_025_000);
        drop(review);

        let mut wav = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fixture.wav)
            .unwrap();
        wav.seek(SeekFrom::End(-1)).unwrap();
        let mut last_byte = [0];
        std::io::Read::read_exact(&mut wav, &mut last_byte).unwrap();
        wav.seek(SeekFrom::End(-1)).unwrap();
        wav.write_all(&[last_byte[0] ^ 1]).unwrap();
        drop(wav);
        assert!(matches!(
            RecordedReview::open_for_ai(&fixture.db, REQUEST_ID, AUDIO_ID, CONFIG_ID, || false),
            Err(AnalysisError::Manifest(_))
        ));
        assert!(matches!(
            analyze_reserved_recording_for_execution_with_golden(
                &fixture.db,
                REQUEST_ID,
                &fixture.golden_root,
                || true,
            ),
            Err(AnalysisError::Cancelled)
        ));
    }

    #[test]
    fn partial_window_review_uses_frozen_route_and_stays_within_the_durable_prefix() {
        let fixture = Fixture::with_prefix(false, [5, 0], 760, true);
        let mut parts = fixture.open_partial().unwrap().into_parts();
        assert_eq!(parts.file_name, "REVIEW.WAV");
        assert_eq!(parts.default_range, 160..560);
        assert_eq!(parts.source.info().frames, 760);
        assert_eq!(parts.frozen_output, Some(FrozenOutput::RebindRequired));
        assert_eq!(
            parts.assignments[0],
            ChannelAssignment::Config {
                wav_channel: 0,
                config_channel: 5
            }
        );
        assert_eq!(
            parts.assignments[1],
            ChannelAssignment::Config {
                wav_channel: 1,
                config_channel: 0
            }
        );
        assert!(OpenOptions::new().write(true).open(&fixture.wav).is_err());
        let mut request = ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 0.0,
            frame_range: Some(ImportFrameRange {
                start_frame: 201,
                end_frame: 760,
            }),
            use_calibration: true,
            assignments: parts.assignments.clone(),
        };
        let result = parts
            .source
            .analyze(
                &parts.config,
                &parts.calibration,
                &request,
                Some(&fixture.golden_root),
                || false,
            )
            .unwrap();
        assert_eq!((result.start_frame, result.end_frame), (201, 760));
        assert!(result.channels[0].calibrated && result.channels[0].stft_score.is_none());
        assert_eq!(result.overview.len(), 2);
        assert!(result
            .judgment
            .checks
            .iter()
            .all(|check| check.metric != JudgmentMetric::Ai));

        request.frame_range.as_mut().unwrap().end_frame = 761;
        assert!(parts
            .source
            .analyze(&parts.config, &parts.calibration, &request, None, || false)
            .is_err());
        request.frame_range.as_mut().unwrap().end_frame = 760;
        request.use_calibration = false;
        assert!(parts
            .source
            .analyze(&parts.config, &parts.calibration, &request, None, || false)
            .is_err());
        assert!(fixture.open().is_err());
        let db = Connection::open(&fixture.db).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn partial_window_review_rejects_ineligible_or_stale_authority() {
        assert!(Fixture::with_prefix(false, [5, 0], 559, true)
            .open_partial()
            .is_err());
        assert!(Fixture::with_prefix(false, [5, 0], 560, false)
            .open_partial()
            .is_err());
        let fixture = Fixture::with_prefix(false, [5, 0], 560, true);
        assert!(fixture.open_partial().is_ok());
        let proof = fixture.partial.as_ref().unwrap();
        assert!(RecordedReview::open_partial(&fixture.db, proof, CONFIG_ID - 1, || false).is_err());
        assert!(matches!(
            RecordedReview::open_partial(&fixture.db, proof, CONFIG_ID, || true),
            Err(AnalysisError::Cancelled)
        ));

        let original = fs::read(&fixture.wav).unwrap();
        let mut file = OpenOptions::new().write(true).open(&fixture.wav).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(&[original[original.len() - 1] ^ 1]).unwrap();
        drop(file);
        assert!(matches!(
            fixture.open_partial(),
            Err(AnalysisError::Manifest(_))
        ));
        fs::write(&fixture.wav, original).unwrap();

        let db = Connection::open(&fixture.db).unwrap();
        db.execute(
            "INSERT INTO audio_data_table (audio_data_id,file_path,product_model,sample_rate,record_date)
             VALUES (?1,?2,'fixture',8000,'2026-11-16')",
            [AUDIO_ID, proof.manifest().wav_path.to_str().unwrap()],
        ).unwrap();
        assert!(matches!(
            fixture.open_partial(),
            Err(AnalysisError::Manifest(_))
        ));
    }
}
