//! Independent evidence of an interrupted projected ledger.
//!
//! This archive contains observed entries, including gaps and overlaps. The
//! coordinates and owner fields are diagnostic after an input unwind. Even a
//! sealed receipt does not authorize replay, completion, or releasing RAM.

use crate::capture_worker::{DiagnosticProjectedRecovery, InputCommitState};
use crate::recovery_spool::{
    inspect_diagnostic_projected_with_cancellation, persist_diagnostic_projected,
    DiagnosticProjectedBlock, DiagnosticProjectedBounds, DiagnosticProjectedDescriptor,
    DiagnosticProjectedOwner, DiagnosticProjectedPendingBlock, PersistedDiagnosticProjected,
};

use super::*;

/// A bounded summary; the complete observations remain in the JCR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedPcmEvidence {
    pub request_id: String,
    pub run_id: String,
    pub audio_data_id: String,
    pub stream_generation: u64,
    pub sample_rate: u32,
    pub source_channels: Vec<usize>,
    pub block_count: usize,
    pub total_samples: u64,
    pub payload_sha256: [u8; 32],
    pub archive_sha256: [u8; 32],
    pub sync_confirmed: bool,
    pub archive_path: PathBuf,
    pub file_id: [u8; 16],
}

/// No handoff/ack is provided: the source and writer remain the owners.
pub struct ProjectedPcmBackup {
    pub evidence: ProjectedPcmEvidence,
    pub receipt_error: Option<PcmArchiveError>,
    /// Present only for the explicit custody-preserving entry point after a
    /// successful sync/readback/seal and database identity pin.
    pub diagnostic_custody: Option<UnknownProjectedCustody>,
}

/// Keeps the exact immutable worker snapshot and its original pinned JCR.
/// This does not authorize removing a ledger entry or finishing a recording.
#[must_use = "retain diagnostic custody until the original recording owner is reconciled"]
pub struct UnknownProjectedCustody {
    pub(super) database: PathBuf,
    pub(super) receipt: Receipt,
    pub(super) snapshot: Arc<DiagnosticProjectedRecovery>,
    pub(super) archive: PersistedDiagnosticProjected,
    pub(super) database_pin: File,
}

impl UnknownProjectedCustody {
    pub fn snapshot(&self) -> &DiagnosticProjectedRecovery { &self.snapshot }
}

fn describe(snapshot: &DiagnosticProjectedRecovery) -> Result<DiagnosticProjectedDescriptor> {
    let recovery = snapshot.recovery();
    let metadata = &recovery.metadata;
    let manifest = snapshot.manifest();
    let raw = snapshot.raw_batch();
    if snapshot.generation() != raw.generation()
        || snapshot.reservation_fingerprint() != raw.reservation_fingerprint()
        || raw.manifest() != manifest
        || raw.source_status().source_quiescent != Some(true)
        || !(0..raw.len()).any(|index| raw.block(index)
            .is_some_and(|block| block.engine_commit_state == InputCommitState::Unknown))
        || metadata.sample_rate != manifest.sample_rate
        || metadata.channels.iter().copied().ne(
            manifest.source_channels.iter().copied().map(usize::from))
    {
        return Err(evidence("投影诊断快照与原录音格式或未知输入不匹配"));
    }
    let mut blocks = Vec::new();
    blocks.try_reserve_exact(recovery.blocks.len()).map_err(evidence)?;
    for block in &recovery.blocks {
        blocks.push(DiagnosticProjectedBlock {
            start_frame: block.start,
            end_frame: block.end,
            sample_count: u64::try_from(block.samples().len()).map_err(evidence)?,
        });
    }
    let mut pending_blocks = Vec::new();
    pending_blocks.try_reserve_exact(snapshot.pending_blocks().len()).map_err(evidence)?;
    for block in snapshot.pending_blocks() {
        pending_blocks.push(DiagnosticProjectedPendingBlock {
            declared_start_frame: block.start_frame(),
            declared_frames: block.declared_frames(),
            sample_count: u64::try_from(block.samples().len()).map_err(evidence)?,
        });
    }
    let bounds = metadata.bounds.map(|value| DiagnosticProjectedBounds {
        requested_seconds_bits: value.requested_monotonic_seconds.to_bits(),
        attach_sample: value.attach_sample,
        attach_seconds_bits: value.attach_monotonic_seconds.to_bits(),
        timing_quality: value.timing_quality,
        warmup_frames: value.warmup_frames,
        target_frames: value.target_frames,
        retained_start: value.retained_start,
        retained_end: value.retained_end,
    });
    Ok(DiagnosticProjectedDescriptor {
        version: 1,
        stream_generation: snapshot.generation().generation.get(),
        sample_rate: metadata.sample_rate,
        source_channels: metadata.channels.clone(),
        owner: DiagnosticProjectedOwner {
            capture_id: recovery.capture_id,
            run_id: metadata.run_id.clone(),
            audio_data_id: metadata.audio_data_id.clone(),
            planned_wav_path: metadata.planned_wav_path.clone(),
            actual_wav_path: metadata.actual_wav_path.clone(),
            bounds,
            requested_seconds_bits: metadata.requested_monotonic_seconds.map(f64::to_bits),
            warmup_frames: metadata.warmup_frames,
            target_frames: metadata.target_frames,
            durable_frames: metadata.durable_frames,
            original_manifest: metadata.manifest_snapshot.clone(),
        },
        blocks,
        pending_blocks,
    })
}

fn projected_evidence(
    receipt: &Receipt,
    manifest: &CaptureManifest,
    descriptor: &DiagnosticProjectedDescriptor,
    payload_sha256: [u8; 32],
    archive_sha256: [u8; 32],
    synchronized: Option<[u8; 32]>,
) -> Result<ProjectedPcmEvidence> {
    if descriptor.stream_generation != receipt.stream_generation
        || descriptor.sample_rate != manifest.sample_rate
        || descriptor.source_channels.iter().copied().ne(
            manifest.source_channels.iter().copied().map(usize::from))
    {
        return Err(evidence("投影诊断文件与原录音格式或流代数不匹配"));
    }
    verify_archive_digests(receipt, descriptor, payload_sha256, archive_sha256, synchronized)?;
    let ledger_samples = descriptor.blocks.iter().try_fold(0_u64, |count, block| {
        count.checked_add(block.sample_count).ok_or_else(|| evidence("投影诊断样本总数溢出"))
    })?;
    let total_samples = descriptor.pending_blocks.iter().try_fold(ledger_samples, |count, block| {
        count.checked_add(block.sample_count).ok_or_else(|| evidence("投影诊断样本总数溢出"))
    })?;
    let block_count = descriptor.blocks.len().checked_add(descriptor.pending_blocks.len())
        .ok_or_else(|| evidence("投影诊断块总数溢出"))?;
    Ok(ProjectedPcmEvidence {
        request_id: receipt.request_id.clone(),
        run_id: manifest.run_id.clone(),
        audio_data_id: manifest.audio_data_id.clone(),
        stream_generation: descriptor.stream_generation,
        sample_rate: descriptor.sample_rate,
        source_channels: descriptor.source_channels.clone(),
        block_count,
        total_samples,
        payload_sha256,
        archive_sha256,
        sync_confirmed: synchronized.is_some(),
        archive_path: receipt.archive_path.clone(),
        file_id: *receipt.file.file_id(),
    })
}

/// Write a stopped worker's unchanged ledger on the background I/O thread.
/// The borrowed source remains held by its worker; this never creates a
/// release receipt or a trusted live handoff.
pub fn preserve_projected_pcm(database: &Path, snapshot: &DiagnosticProjectedRecovery) -> Result<ProjectedPcmBackup> {
    preserve_projected_inner(database, snapshot, None)
}

/// Like `preserve_projected_pcm`, but also retains the exact original snapshot
/// and file/DB pins for a later diagnostic retirement verification attempt.
pub fn preserve_projected_pcm_with_custody(
    database: &Path,
    snapshot: Arc<DiagnosticProjectedRecovery>,
) -> Result<ProjectedPcmBackup> {
    preserve_projected_inner(database, &snapshot, Some(Arc::clone(&snapshot)))
}

fn preserve_projected_inner(
    database: &Path,
    snapshot: &DiagnosticProjectedRecovery,
    retained_snapshot: Option<Arc<DiagnosticProjectedRecovery>>,
) -> Result<ProjectedPcmBackup> {
    let descriptor = describe(snapshot)?;
    let PreparedPcmArchive { file, receipt, database_pin } = create_planned_archive(
        PROJECTED_STORE,
        database,
        snapshot.generation(),
        snapshot.reservation_fingerprint(),
        hash(&serde_json::to_vec(&descriptor).map_err(evidence)?),
        sample_digest_fragments(snapshot.blocks().iter().map(|block| block.samples())
            .chain(snapshot.pending_blocks().iter().map(|block| block.samples()))),
    )?;
    let archive = persist_diagnostic_projected(
        file,
        descriptor,
        snapshot.blocks().iter().map(|block| (block.start, block.end, block.samples())),
        snapshot.pending_blocks().iter().map(|block|
            (block.start_frame(), block.declared_frames(), block.samples())),
    ).map_err(storage)?;
    let mut result = projected_evidence(
        &receipt, snapshot.manifest(), archive.descriptor(), archive.payload_digest(),
        archive.digest(), None,
    )?;
    let receipt_error = seal_archive(PROJECTED_STORE, database, &receipt, archive.digest())
        .err()
        .or_else(|| database_pin.is_none().then(|| evidence("录音数据库身份未能持续保持")));
    result.sync_confirmed = receipt_error.is_none();
    let diagnostic_custody = if result.sync_confirmed {
        match (database_pin, retained_snapshot) {
            (Some(database_pin), Some(snapshot)) => Some(UnknownProjectedCustody {
                database: database.to_owned(), receipt, snapshot, archive, database_pin,
            }),
            _ => None,
        }
    } else {
        None
    };
    Ok(ProjectedPcmBackup { evidence: result, receipt_error, diagnostic_custody })
}

/// Reopen the original file by receipt identity and verify its entire digest.
/// A result is diagnostic evidence, not an instruction to consume a ledger.
pub fn lookup_projected_pcm(
    database: &Path,
    request_id: &str,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Option<ProjectedPcmEvidence>> {
    let Some(mut archive) = open_pcm_archive(PROJECTED_STORE, database, request_id, cancelled.clone())?
    else { return Ok(None) };
    let inspected = inspect_diagnostic_projected_with_cancellation(&mut archive.file, cancelled.clone())
        .map_err(|error| archive_read_error(error, &cancelled))?;
    let (entry, _) = archive.entry();
    let verified = projected_evidence(
        &entry.receipt, &archive.snapshot.reservation.manifest, &inspected.descriptor,
        inspected.payload_digest, inspected.digest, entry.archive_sha256,
    )?;
    archive.revalidate(PROJECTED_STORE, database, request_id, cancelled)?;
    Ok(Some(verified))
}
