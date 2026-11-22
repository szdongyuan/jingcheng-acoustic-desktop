use super::*;

use crate::anchored_wav::AnchoredRecovery;
use crate::capture_manifest::LegacyMetadata;
use crate::capture_registry_v2::ReserveV2Outcome;
use crate::stream_generation_registry::GenerationReserveOutcome;
use rusqlite::Connection;
use serde_json::json;

struct Fixture {
    _temp: tempfile::TempDir,
    db: PathBuf,
    manifest: CaptureManifest,
    generation: GenerationReservation,
    reservation: ReservationV2,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let directory = fs::canonicalize(temp.path()).unwrap();
    let db = directory.join("recordings.db");
    Connection::open(&db).unwrap().execute_batch(
        "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT);",
    ).unwrap();
    let manifest = CaptureManifest::new(
        "run-1".into(),
        "audio-1".into(),
        directory.join("SOURCE01.WAV"),
        48_000,
        vec![0, 1],
        4,
        LegacyMetadata {
            product_model: "model".into(),
            record_date: "2026-01-01T00:00:00+08:00".into(),
            barcode: None,
            analyse_config: None,
        },
        json!({"gain": 0.125}),
        json!({}),
        json!({}),
    )
    .unwrap();
    let mut generations = StreamGenerationRegistry::open(&db).unwrap();
    let generation = match generations.reserve("request-1").unwrap() {
        GenerationReserveOutcome::New(permit) => permit.reservation().clone(),
        _ => panic!("expected a new stream generation"),
    };
    drop(generations);
    let mut registry = CaptureRegistryV2::open(&db).unwrap();
    let reservation = match registry
        .reserve("request-1", &serde_json::to_vec(&manifest).unwrap())
        .unwrap()
    {
        ReserveV2Outcome::New(permit) => permit.reservation().clone(),
        _ => panic!("expected a new capture reservation"),
    };
    drop(registry);
    Fixture {
        _temp: temp,
        db,
        manifest,
        generation,
        reservation,
    }
}

fn prepare(fixture: &Fixture, samples: &[f32]) -> (AnchoredRecovery, RecoveryDescriptor, Receipt) {
    let manifest = &fixture.manifest;
    let descriptor = RecoveryDescriptor {
        version: 1,
        kind: RecoveryKind::Live,
        stream_generation: Some(fixture.generation.generation.get()),
        sample_rate: manifest.sample_rate,
        source_channels: vec![0, 1],
        start_frame: 0,
        frames: 2,
        raw_observation: None,
        owners: vec![SavedOwner {
            capture_id: 1,
            run_id: Some(manifest.run_id.clone()),
            audio_data_id: Some(manifest.audio_data_id.clone()),
            planned_wav_path: Some(manifest.wav_path.clone()),
            actual_wav_path: None,
            channels: vec![0, 1],
            bounds: None,
            requested_seconds_bits: None,
            warmup_frames: None,
            target_frames: Some(manifest.expected_frames),
            durable_frames: 0,
            original_manifest: Some(manifest.clone()),
        }],
    };
    let fingerprint = fixture.reservation.fingerprint().unwrap();
    let directory = prepare_archive_directory(
        LIVE_STORE,
        &fixture.db,
        &fixture.generation.request_id,
        &fingerprint,
    )
    .unwrap();
    let directory_identity = directory.identity().clone();
    let file = directory
        .create_recovery(LIVE_STORE.leaf, &directory_identity)
        .unwrap();
    let receipt = Receipt {
        request_id: fixture.generation.request_id.clone(),
        stream_generation: fixture.generation.generation.get(),
        generation_reserved_at: fixture.generation.reserved_at.clone(),
        reservation_sha256: fingerprint,
        descriptor_sha256: hash(&serde_json::to_vec(&descriptor).unwrap()),
        payload_sha256: sample_digest_fragments([samples]),
        archive_path: file.resolved_guid_path().to_owned(),
        directory: directory_identity,
        file: file.file_identity().clone(),
    };
    (file, descriptor, receipt)
}

fn write_complete(
    file: AnchoredRecovery,
    descriptor: RecoveryDescriptor,
    samples: &[f32],
) -> [u8; 32] {
    let saved =
        persist_recovery_spans(file, descriptor, [(0, &samples[..2]), (1, &samples[2..])]).unwrap();
    let digest = saved.digest();
    drop(saved);
    digest
}

#[test]
fn matching_unsealed_archive_stays_unconfirmed_until_exact_seal() {
    let fixture = fixture();
    let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.5];
    let (file, descriptor, receipt) = prepare(&fixture, &samples);
    commit_receipt(LIVE_STORE, &fixture.db, &receipt, None).unwrap();
    let digest = write_complete(file, descriptor, &samples);
    let before = lookup_live_pcm(&fixture.db, "request-1", || false)
        .unwrap()
        .unwrap();
    assert!(!before.sync_confirmed);
    assert_eq!(before.payload_sha256, receipt.payload_sha256);
    assert_eq!(before.archive_sha256, digest);
    assert_eq!((before.start_frame, before.frames), (0, 2));

    commit_receipt(LIVE_STORE, &fixture.db, &receipt, Some(digest)).unwrap();
    commit_receipt(LIVE_STORE, &fixture.db, &receipt, Some(digest)).unwrap();
    let after = lookup_live_pcm(&fixture.db, "request-1", || false)
        .unwrap()
        .unwrap();
    assert!(after.sync_confirmed);
    assert_eq!(after.archive_sha256, digest);
    let mut wrong_digest = digest;
    wrong_digest[0] ^= 1;
    assert!(commit_receipt(LIVE_STORE, &fixture.db, &receipt, Some(wrong_digest)).is_err());
}

#[test]
fn truncated_or_same_bytes_replaced_archive_cannot_verify() {
    for replace in [false, true] {
        let fixture = fixture();
        let samples = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.5];
        let (file, descriptor, receipt) = prepare(&fixture, &samples);
        commit_receipt(LIVE_STORE, &fixture.db, &receipt, None).unwrap();
        let digest = write_complete(file, descriptor, &samples);
        commit_receipt(LIVE_STORE, &fixture.db, &receipt, Some(digest)).unwrap();
        assert!(
            lookup_live_pcm(&fixture.db, "request-1", || false)
                .unwrap()
                .unwrap()
                .sync_confirmed
        );
        if replace {
            let bytes = fs::read(&receipt.archive_path).unwrap();
            fs::rename(
                &receipt.archive_path,
                receipt.archive_path.with_file_name("KEPT.JCR"),
            )
            .unwrap();
            fs::write(&receipt.archive_path, bytes).unwrap();
        } else {
            let file = OpenOptions::new()
                .write(true)
                .open(&receipt.archive_path)
                .unwrap();
            file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        }
        assert!(lookup_live_pcm(&fixture.db, "request-1", || false).is_err());
    }
}

#[test]
fn wrong_reservation_or_extra_trigger_cannot_create_a_receipt() {
    let fixture = fixture();
    let samples = [0.0, -0.0, 0.25, 0.5];
    let (_file, _descriptor, receipt) = prepare(&fixture, &samples);
    let mut wrong = receipt.clone();
    wrong.reservation_sha256[0] ^= 1;
    assert!(commit_receipt(LIVE_STORE, &fixture.db, &wrong, None).is_err());

    let mut connection =
        CaptureRegistryV2::open_existing_writer(&fixture.db, RECEIPT_WINDOW).unwrap();
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert!(receipt_schema(LIVE_STORE, &tx, true).unwrap());
    tx.commit().unwrap();
    connection.execute_batch(
        "CREATE TRIGGER injected_ignore BEFORE INSERT ON capture_live_pcm_receipts_v1 BEGIN SELECT RAISE(IGNORE); END;",
    ).unwrap();
    assert!(commit_receipt(LIVE_STORE, &fixture.db, &receipt, None).is_err());
    let count: i64 = connection
        .query_row(
            "SELECT count(*) FROM capture_live_pcm_receipts_v1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn one_request_can_verify_separate_live_and_absolute_raw_archives() {
    use crate::recovery_spool::{
        persist_raw_batch, RawBatchDescriptor, RawBatchOrigin, RawCommitState, RawObservation,
    };

    let fixture = fixture();
    let live_samples = [0.0, -0.0, 0.25, 0.5];
    let (file, descriptor, live_receipt) = prepare(&fixture, &live_samples);
    commit_receipt(LIVE_STORE, &fixture.db, &live_receipt, None).unwrap();
    let live_digest = write_complete(file, descriptor, &live_samples);
    seal_archive(LIVE_STORE, &fixture.db, &live_receipt, live_digest).unwrap();
    assert!(
        lookup_raw_pcm(&fixture.db, &fixture.generation.request_id, || false)
            .unwrap()
            .is_none()
    );

    let block = |start, engine_commit_state| RawObservation {
        block_start: start,
        block_frames: 1,
        engine_commit_state,
        callback_seconds_bits: 0.25f64.to_bits(),
        capture_delay_seconds_bits: None,
        capture_clock_verified: false,
        wasapi_capture_nanos: None,
        wasapi_callback_nanos: None,
        wasapi_validity: None,
        first_unprojected_sample: Some(41),
        first_software_rejected_sample: None,
        backend_faults: 0,
        input_fault: None,
    };
    let raw_descriptor = RawBatchDescriptor {
        version: 3,
        stream_generation: fixture.generation.generation.get(),
        sample_rate: fixture.manifest.sample_rate,
        source_channels: vec![0, 1, 2],
        accepted_through: 45,
        blocks: vec![
            block(41, Some(RawCommitState::NotCommitted)),
            block(43, None),
        ],
        owners: vec![],
        origin: Some(RawBatchOrigin {
            request_id: fixture.generation.request_id.clone(),
            generation_reserved_at: fixture.generation.reserved_at.clone(),
            reservation_sha256: fixture.reservation.fingerprint().unwrap(),
            run_id: fixture.manifest.run_id.clone(),
            audio_data_id: fixture.manifest.audio_data_id.clone(),
        }),
    };
    let left = [0.5, f32::from_bits(0x7fc01234), -0.0];
    let right = [-0.25, 0.375, 0.125];
    let PreparedPcmArchive {
        file,
        receipt,
        database_pin: _pin,
    } = create_planned_archive(
        RAW_STORE,
        &fixture.db,
        &fixture.generation,
        fixture.reservation.fingerprint().unwrap(),
        hash(&serde_json::to_vec(&raw_descriptor).unwrap()),
        sample_digest_fragments([left.as_slice(), right.as_slice()]),
    )
    .unwrap();
    let raw = persist_raw_batch(
        file,
        raw_descriptor,
        [(41, left.as_slice()), (43, right.as_slice())],
    )
    .unwrap();
    let raw_digest = raw.digest();
    drop(raw);
    let unsealed = lookup_raw_pcm(&fixture.db, "request-1", || false)
        .unwrap()
        .unwrap();
    assert!(!unsealed.sync_confirmed);
    let live_verification = ReceiptVerification {
        store: LIVE_STORE,
        database: &fixture.db,
        receipt: &live_receipt,
        archive_sha256: live_digest,
        generation: &fixture.generation,
    };
    let raw_verification = ReceiptVerification {
        store: RAW_STORE,
        receipt: &receipt,
        archive_sha256: raw_digest,
        ..live_verification
    };
    assert!(matches!(live_verification.verify_current(Some(raw_verification)),
        Err(ManifestError::Conflict(_))));
    seal_archive(RAW_STORE, &fixture.db, &receipt, raw_digest).unwrap();
    live_verification.verify_current(Some(raw_verification)).unwrap();

    let locked = Connection::open(&fixture.db).unwrap();
    locked.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE").unwrap();
    assert!(matches!(live_verification.verify_current(Some(raw_verification)),
        Err(ManifestError::DatabaseReadBlocked(_))));
    locked.execute_batch("ROLLBACK").unwrap();
    live_verification.verify_current(Some(raw_verification)).unwrap();

    let timed_out: Result<i64> = CaptureRegistryV2::read_only_snapshot(
        &fixture.db, Duration::ZERO, || false,
        |tx| tx.query_row(
            "WITH RECURSIVE ticks(n) AS (VALUES(0) UNION ALL SELECT n + 1 FROM ticks WHERE n < 100000)
             SELECT sum(n) FROM ticks",
            [], |row| row.get(0),
        ).map_err(receipt_read_error),
    );
    assert!(matches!(timed_out, Err(PcmArchiveError::DatabaseReadBlocked(_))));
    live_verification.verify_current(Some(raw_verification)).unwrap();

    let mismatched = ReceiptVerification { archive_sha256: [0; 32], ..live_verification };
    assert!(matches!(mismatched.verify_current(Some(raw_verification)), Err(ManifestError::Conflict(_))));

    let recovered = lookup_raw_pcm(&fixture.db, "request-1", || false)
        .unwrap()
        .unwrap();
    assert_eq!(
        (recovered.start_frame, recovered.end_frame, recovered.frames),
        (41, 44, 2)
    );
    assert_eq!(recovered.accepted_through, 45);
    assert_eq!(recovered.source_channels, [0, 1, 2]);
    assert_eq!(
        (
            recovered.commit_states.not_committed,
            recovered.commit_states.unknown
        ),
        (1, 1)
    );
    assert_eq!(recovered.archive_sha256, raw_digest);
    assert!(recovered.sync_confirmed);
    assert_eq!(
        lookup_live_pcm(&fixture.db, "request-1", || false)
            .unwrap()
            .unwrap()
            .archive_sha256,
        live_digest
    );

    // Diagnostic custody checks raw+projected receipts in one reservation
    // snapshot; neither a missing seal nor a changed guard is confirmation.
    let (projected_receipt, projected_digest, _) = write_projected_test_archive(&fixture);
    let projected_verification = ReceiptVerification {
        store: PROJECTED_STORE,
        receipt: &projected_receipt,
        archive_sha256: projected_digest,
        ..raw_verification
    };
    assert!(matches!(raw_verification.verify_current(Some(projected_verification)),
        Err(ManifestError::Conflict(_))));
    seal_archive(PROJECTED_STORE, &fixture.db, &projected_receipt, projected_digest).unwrap();
    raw_verification.verify_current(Some(projected_verification)).unwrap();
    let wrong_projected = ReceiptVerification { archive_sha256: [0; 32], ..projected_verification };
    assert!(matches!(raw_verification.verify_current(Some(wrong_projected)),
        Err(ManifestError::Conflict(_))));
    Connection::open(&fixture.db).unwrap().execute_batch(
        "DROP TRIGGER capture_projected_pcm_receipts_v1_no_update"
    ).unwrap();
    assert!(matches!(raw_verification.verify_current(Some(projected_verification)),
        Err(ManifestError::Conflict(_))));
}

#[test]
fn held_database_pins_identify_the_same_database_and_reject_another() {
    let fixture = fixture();
    let first = pin_database(&fixture.db).unwrap();
    let second = pin_database(&fixture.db).unwrap();
    assert_eq!(pinned_database_identity(&first).unwrap(), pinned_database_identity(&second).unwrap());
    let other = fixture.db.with_file_name("other.db");
    Connection::open(&other).unwrap();
    let other_pin = pin_database(&other).unwrap();
    assert_ne!(pinned_database_identity(&first).unwrap(), pinned_database_identity(&other_pin).unwrap());
}

fn projected_test_descriptor(fixture: &Fixture) -> crate::recovery_spool::DiagnosticProjectedDescriptor {
    use crate::recovery_spool::{DiagnosticProjectedBlock, DiagnosticProjectedDescriptor,
        DiagnosticProjectedOwner, DiagnosticProjectedPendingBlock};
    DiagnosticProjectedDescriptor {
        version: 1,
        stream_generation: fixture.generation.generation.get(),
        sample_rate: fixture.manifest.sample_rate,
        source_channels: vec![0, 1],
        owner: DiagnosticProjectedOwner {
            capture_id: 1,
            run_id: Some(fixture.manifest.run_id.clone()),
            audio_data_id: Some(fixture.manifest.audio_data_id.clone()),
            planned_wav_path: Some(fixture.manifest.wav_path.clone()),
            actual_wav_path: None,
            bounds: None,
            requested_seconds_bits: Some((-0.0_f64).to_bits()),
            warmup_frames: Some(2),
            target_frames: Some(fixture.manifest.expected_frames),
            durable_frames: 0,
            original_manifest: Some(fixture.manifest.clone()),
        },
        // These deliberately conflict with the target and with one another;
        // the file records observations rather than proving a recording span.
        blocks: vec![
            DiagnosticProjectedBlock { start_frame: 1, end_frame: 2, sample_count: 4 },
            DiagnosticProjectedBlock { start_frame: 20, end_frame: 22, sample_count: 2 },
            DiagnosticProjectedBlock { start_frame: 0, end_frame: 0, sample_count: 0 },
        ],
        pending_blocks: vec![
            DiagnosticProjectedPendingBlock { declared_start_frame: u64::MAX, declared_frames: 0, sample_count: 2 },
            DiagnosticProjectedPendingBlock { declared_start_frame: 8, declared_frames: u64::MAX, sample_count: 0 },
        ],
    }
}

fn write_projected_test_archive(fixture: &Fixture) -> (Receipt, [u8; 32], [u8; 32]) {
    use crate::recovery_spool::persist_diagnostic_projected;
    let descriptor = projected_test_descriptor(fixture);
    let left = [0.0, -0.0, f32::from_bits(0x7fc01234), 0.25];
    let right = [0.5, -0.75];
    let pending = [f32::from_bits(0x7fc05678), -0.0];
    let expected = sample_digest_fragments([left.as_slice(), right.as_slice(), pending.as_slice()]);
    let PreparedPcmArchive { file, receipt, database_pin: _pin } = create_planned_archive(
        PROJECTED_STORE,
        &fixture.db,
        &fixture.generation,
        fixture.reservation.fingerprint().unwrap(),
        hash(&serde_json::to_vec(&descriptor).unwrap()),
        expected,
    ).unwrap();
    let saved = persist_diagnostic_projected(file, descriptor, [
        (1, 2, left.as_slice()), (20, 22, right.as_slice()), (0, 0, &[]),
    ], [
        (u64::MAX, 0, pending.as_slice()), (8, u64::MAX, &[]),
    ]).unwrap();
    assert_eq!(saved.payload_digest(), expected);
    let digest = saved.digest();
    drop(saved);
    (receipt, digest, expected)
}

#[test]
fn projected_diagnostic_uses_separate_receipt_and_roundtrips_gapped_ledger() {
    use crate::recovery_spool::inspect_diagnostic_projected_with_cancellation;
    let fixture = fixture();
    let (receipt, digest, expected_payload) = write_projected_test_archive(&fixture);
    let summary = lookup_projected_pcm(&fixture.db, "request-1", || false).unwrap().unwrap();
    assert!(!summary.sync_confirmed);
    assert_eq!((summary.block_count, summary.total_samples), (5, 8));
    assert_eq!(summary.payload_sha256, expected_payload);
    assert_eq!(summary.archive_sha256, digest);
    assert!(lookup_live_pcm(&fixture.db, "request-1", || false).unwrap().is_none());
    assert!(lookup_raw_pcm(&fixture.db, "request-1", || false).unwrap().is_none());
    seal_archive(PROJECTED_STORE, &fixture.db, &receipt, digest).unwrap();
    assert!(lookup_projected_pcm(&fixture.db, "request-1", || false).unwrap().unwrap().sync_confirmed);

    let mut file = File::open(&receipt.archive_path).unwrap();
    let observed = inspect_diagnostic_projected_with_cancellation(&mut file, || false).unwrap();
    assert_eq!(observed.descriptor, projected_test_descriptor(&fixture));
    assert_eq!(observed.payload_digest, expected_payload);
    assert!(inspect_recovery_with_cancellation(&mut file, || false).is_err());
    drop(file);
    assert!(create_planned_archive(PROJECTED_STORE, &fixture.db, &fixture.generation,
        fixture.reservation.fingerprint().unwrap(), receipt.descriptor_sha256, expected_payload).is_err());
    assert!(lookup_projected_pcm(&fixture.db, "missing", || false).unwrap().is_none());
}

#[test]
fn projected_diagnostic_rejects_replacement_tampering_truncation_and_wrong_reservation() {
    for case in 0..3 {
        let fixture = fixture();
        let (receipt, digest, _) = write_projected_test_archive(&fixture);
        let mut wrong = receipt.clone();
        wrong.reservation_sha256[0] ^= 1;
        assert!(commit_receipt(PROJECTED_STORE, &fixture.db, &wrong, None).is_err());
        seal_archive(PROJECTED_STORE, &fixture.db, &receipt, digest).unwrap();
        if case == 1 {
            let bytes = fs::read(&receipt.archive_path).unwrap();
            fs::rename(&receipt.archive_path, receipt.archive_path.with_file_name("KEPT.JCR")).unwrap();
            fs::write(&receipt.archive_path, bytes).unwrap();
        } else if case == 0 {
            let file = OpenOptions::new().write(true).open(&receipt.archive_path).unwrap();
            file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        } else {
            let mut bytes = fs::read(&receipt.archive_path).unwrap();
            let payload_byte = bytes.len() - 41;
            bytes[payload_byte] ^= 1;
            fs::write(&receipt.archive_path, bytes).unwrap();
        }
        assert!(lookup_projected_pcm(&fixture.db, "request-1", || false).is_err());
    }
}
