use super::*;
use crate::develop_analysis_rpc::publication_tests::{install_passing_ai, steady_samples, RATE};
use jingchen_backend::audio::{CaptureBounds, TimingQuality};
use jingchen_backend::capture_manifest::{
    CaptureManifest, ClockEvidence, ClockEvidenceSource, LegacyMetadata, ManifestPhase,
};
use jingchen_backend::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
use jingchen_backend::wav_store::{FinishMode, WavSpec, WavStore};
use rusqlite::{named_params, params, Connection};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::fs;

const REQUEST: &str = "steady-request";

fn register_committed(root: &Path, db_path: &Path, package: &Path, segmented: bool) {
    let mut db = Connection::open(db_path).unwrap();
    install_passing_ai(&db, package);
    db.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE NOT NULL,
        product_model TEXT NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT NOT NULL,
        labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT);
        CREATE TABLE ai_execution_table (
            request_id TEXT PRIMARY KEY, test_run_id TEXT, config_id INTEGER, toolchain_id TEXT,
            module_status TEXT, started_time TEXT, finished_time TEXT, duration_ms INTEGER,
            exit_code INTEGER, error_summary TEXT, stdout_excerpt TEXT, stderr_excerpt TEXT,
            toolchain_name TEXT, toolchain_version TEXT, protocol_version INTEGER, window_overridden INTEGER,
            default_window_offset_ms INTEGER, default_window_duration_ms INTEGER,
            final_window_offset_ms INTEGER, final_window_duration_ms INTEGER, is_current_effective INTEGER,
            ai_label TEXT, score REAL, summary TEXT, confidence REAL, extra_json TEXT, artifacts_json TEXT,
            raw_response_json TEXT, request_json_path TEXT, response_json_path TEXT, artifacts_dir TEXT);").unwrap();
    let samples = steady_samples(segmented);
    let frames = samples.len() as u64;
    let mut prepared = CaptureManifest::new(
        "steady-run".into(), "steady-audio".into(), root.join("STEADY.WAV"), RATE, vec![0], frames,
        LegacyMetadata { product_model:"fixture".into(),record_date:"2026-11-30T00:00:00+08:00".into(),
            barcode:None,analyse_config:None },
        json!({"config_id":1,"selected_channels":[0],"analysis_duration":8.0,"analysis_window_offset_ms":0,
            "channels":[{"channel_index":0,"steady_segment_config":{"enabled":true},"stft_score_enabled":false,
                "fft_golden_mode":"delta", "fft_band_limits":[{"kind":"upper","points":[
                    {"freq":100.0,"limit":120.0},{"freq":3000.0,"limit":120.0}]}]}]}),
        json!({}), json!({"In1":{"deviation_value":1.0}}),
    ).unwrap();
    prepared.judgment_ai_required = Some(true);
    prepared.frozen_ai_tool = crate::ai_settings::frozen_tool(&db, 1).unwrap();
    let mut registry = CaptureRegistryV2::open(db_path).unwrap();
    let ReserveV2Outcome::New(permit) = registry
        .reserve(REQUEST, &serde_json::to_vec(&prepared).unwrap())
        .unwrap()
    else {
        panic!("expected a fresh capture reservation");
    };
    let (reservation, file) = permit.create_empty().unwrap();
    let binding = json!({"request_id":REQUEST,"reservation_sha256":<[u8;32]>::from(Sha256::digest(&reservation.manifest_json)),
        "logical_wav_path":reservation.manifest.wav_path,"volume_serial":file.file_identity().volume_serial(),
        "directory_file_id":reservation.directory_identity.file_id(),"wav_file_id":file.file_identity().file_id()});
    let mut manifest = reservation.manifest;
    manifest.wav_path = file.resolved_guid_path().to_owned();
    let mut writer = WavStore::from_anchored(
        file,
        WavSpec {
            sample_rate: RATE,
            channels: 1,
            expected_frames: frames,
        },
    )
    .unwrap();
    writer.append(&samples).unwrap();
    let report = writer.finish(FinishMode::Complete);
    assert_eq!(report.durable_frames, frames);
    manifest.phase = ManifestPhase::MetadataCommitted;
    manifest.received_frames = report.received_frames;
    manifest.written_frames = report.written_frames;
    manifest.durable_frames = report.durable_frames;
    manifest.header_durable = report.header_durable;
    manifest.audio_complete = true;
    manifest.payload_digest = writer.durable_payload_digest();
    drop(writer);
    let rate = f64::from(RATE);
    let warmup = u64::from(RATE) / 20;
    manifest.timing = Some(
        serde_json::from_value(json!({
            "bounds": CaptureBounds {
                requested_monotonic_seconds: 1.0,
                attach_sample: 0,
                attach_monotonic_seconds: 1.0 + 0.5 / rate,
                timing_quality: TimingQuality::EstimatedCaptureClock,
                warmup_frames: warmup,
                target_frames: frames,
                retained_start: warmup,
                retained_end: warmup + frames,
            },
            "approved": true,
            "clock_evidence": ClockEvidence {
                version: 1,
                source: ClockEvidenceSource::CalibratedWasapiQpc,
                calibration_revision: 1,
                max_error_seconds: 0.1 / rate,
            },
        }))
        .unwrap(),
    );
    let bound_date = "2026-11-30T00:00:00.000000+08:00";

    // Seed the same committed journal/SQLite witness a previous capture left.
    // The worker must reopen it under the real reservation, Windows file ID,
    // metadata-witness and WAV-digest checks; no analysis authority is mocked.
    let row = json!({"audio_data_id":manifest.audio_data_id,"file_path":manifest.wav_path,
        "product_model":manifest.legacy.product_model,"sample_rate":RATE,"record_date":bound_date,
        "barcode":manifest.legacy.barcode,"analyse_config":manifest.legacy.analyse_config,
        "config_content":manifest.config_snapshot.to_string()});
    let witness = Sha256::digest(
        serde_json::to_vec(&(
            "jingchen-capture-metadata-commit-v2",
            &binding,
            &row,
            manifest.payload_digest.unwrap(),
            manifest.timing,
        ))
        .unwrap(),
    );
    let mut committed = serde_json::to_value(manifest).unwrap();
    committed["bound_record_date"] = json!(bound_date);
    let bound = json!({"version":1,"binding":binding,"manifest":committed}).to_string();
    let checksum = format!("{:x}", Sha256::digest(bound.as_bytes()));
    let journal = RawValue::from_string(bound).unwrap();
    fs::write(
        root.join("steady-audio.capture.json"),
        format!(
            r#"{{"bound_capture":{},"checksum_sha256":"{}"}}"#,
            journal.get(),
            checksum
        ),
    )
    .unwrap();
    let tx = db.transaction().unwrap();
    tx.execute(
        "INSERT INTO capture_metadata_commits_v2 VALUES (?1,?2)",
        params![REQUEST, &witness[..]],
    )
    .unwrap();
    tx.execute("INSERT INTO audio_data_table(audio_data_id,file_path,product_model,sample_rate,record_date,config_content)
        VALUES (:id,:path,:model,:rate,:date,:config)", named_params! {
            ":id":row["audio_data_id"].as_str(), ":path":row["file_path"].as_str(), ":model":row["product_model"].as_str(),
            ":rate":RATE, ":date":row["record_date"].as_str(), ":config":row["config_content"].as_str(),
        }).unwrap();
    tx.commit().unwrap();
    jingchen_backend::record_identity::install(&mut db).unwrap();
}

#[test]
fn production_run_persists_judgment_before_committed_wav_hd_stft() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::{io::Read, time::Instant};

    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    let database_path = root.join("legacy.db");
    let package = root.join("ai_pkg");
    // Verified steady-segment failure takes the existing production AI path
    // and produces a durable NG even without a frozen golden reference.
    register_committed(&root, &database_path, &package, false);
    fs::write(package.join("release"), "pass").unwrap();
    let (entered, wait_for_hd) = mpsc::channel();
    let (release, resume_hd) = mpsc::channel();
    let progress = Arc::new(Progress {
        before_display_stft: Mutex::new(Some(Box::new(move || {
            entered.send(()).unwrap();
            resume_hd.recv_timeout(Duration::from_secs(10)).unwrap();
        }))),
        ..Progress::default()
    });
    run(
        Task { database_path: database_path.clone(), request_id: REQUEST.into(),
            progress: Arc::clone(&progress), epoch: 0, receipt_revision: 0 },
        &Arc::default(), &root.join("golden_samples"), &root.join("ai_runs"),
        &Arc::default(), &mut ai_runtime::Supervisor::default(),
    );
    wait_for_hd.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|error| {
        panic!("production run did not reach HD handoff ({error}): {}", progress.snapshot("job", 1, "steady-audio"));
    });
    let db = Connection::open(&database_path).unwrap();
    let persisted: (String, String) = db.query_row(
        "SELECT labels,label_source FROM audio_data_table WHERE audio_data_id='steady-audio'",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(persisted, ("NG".into(), JudgmentSource::Auto.as_str().into()));
    assert!(matches!(progress.factory_judgment(), FactoryJudgment::Persisted {label: JudgmentLabel::Ng, ..}));
    let status = || {
        let wire = crate::encode_analysis_status(json!({"id":1,"result":progress.snapshot("job", 1, "steady-audio")})).unwrap();
        assert!(wire.len() < HD_REPLY_LIMIT);
        serde_json::from_slice::<Value>(&wire).unwrap()["result"].clone()
    };
    let loading = status();
    assert_eq!(loading["phase"], "complete");
    assert_eq!(loading["stft_state"], "loading");
    assert!(loading.get("stft").is_none());
    assert!(progress.completed_result().unwrap().channels.iter().all(|lane| lane.stft.is_none()));
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let ready = loop {
        let reply = status();
        if reply["stft_state"] == "ready" { break reply; }
        assert_eq!(reply["stft_state"], "loading");
        assert!(Instant::now() < deadline, "HD STFT did not finish");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(ready["phase"], "complete");
    assert_eq!(ready["stft"]["0"]["unit"], "dB");
    let tile = &ready["stft"]["0"]["tile"];
    assert_eq!(tile["col_offset"], 0);
    assert!(tile["next_col_offset"].is_null());
    let compressed = STANDARD.decode(tile["levels_u8_zlib_b64"].as_str().unwrap()).unwrap();
    let mut bytes = Vec::new();
    flate2::read::ZlibDecoder::new(&compressed[..]).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes.len() as u64, tile["rows"].as_u64().unwrap() * tile["cols"].as_u64().unwrap());
    assert!(!bytes.is_empty());
}

#[test]
fn review_round1_legacy_ai_persists_verified_steady_failure_but_only_receipts_for_success() {
    for segmented in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let database_path = root.join("legacy.db");
        let package = root.join("ai_pkg");
        register_committed(&root, &database_path, &package, segmented);
        fs::write(package.join("release"), "pass").unwrap();
        let CommittedAnalysis::Complete(mut analysis) =
            analyze_reserved_recording_for_execution_with_golden(
                &database_path,
                REQUEST,
                &root.join("golden_samples"),
                || false,
            )
            .unwrap()
        else {
            panic!("expected a digest-verified acoustic analysis")
        };
        assert_eq!(
            analysis.verified_status(),
            Some(JudgmentStatus::Unavailable)
        );
        assert!(analysis.result().judgment.has_unavailable_acoustic_checks());
        assert_eq!(
            analysis.result().judgment.has_steady_segment_failure(),
            !segmented
        );
        let task = Task {
            database_path: database_path.clone(),
            request_id: REQUEST.into(),
            epoch: 0,
            progress: Arc::default(),
            receipt_revision: 0,
        };
        let resources = Arc::new(RuntimeResources::default());
        let control = Arc::new(WorkerControl::default());
        let mut supervisor = ai_runtime::Supervisor::default();
        let trial = execute_configured_ai(
            &task,
            &root.join("ai_runs"),
            analysis.ai_recording().unwrap(),
            &mut supervisor,
            || false,
        )
        .unwrap();
        assert_eq!(
            trial.check,
            CheckStatus::Ok,
            "AI process status: {}",
            trial.review.module_status
        );
        assert!(package.join("started").is_file());
        analysis.apply_ai_check(trial.check, trial.review.detail.clone());
        assert_eq!(
            analysis.verified_status(),
            Some(if segmented {
                JudgmentStatus::Unavailable
            } else {
                JudgmentStatus::Ng
            })
        );
        let saved = save_ai_judgment(&task, &resources, &control, &analysis, &trial).unwrap();
        assert_eq!(saved, (!segmented).then_some(JudgmentLabel::Ng));
        let db = Connection::open(&database_path).unwrap();
        let (label, source): (Option<String>, Option<String>) = db
            .query_row(
                "SELECT labels,label_source FROM audio_data_table",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(label.as_deref(), (!segmented).then_some("NG"));
        assert_eq!(
            source.as_deref(),
            (!segmented).then_some(JudgmentSource::Auto.as_str())
        );
        let receipt: (String, f64, bool) = db
            .query_row(
                "SELECT module_status,score,is_current_effective FROM ai_execution_table",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(receipt, ("success".into(), 0.95, true));
    }
}
