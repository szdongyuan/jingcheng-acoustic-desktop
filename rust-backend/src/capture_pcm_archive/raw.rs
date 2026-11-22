//! Hold a stopped input generation's original blocks as independent evidence.

use crate::capture_worker::{
    InputCommitState, RawInputRecovery, RawRecoveryBatch, SourceRecoveryStatus,
};
use crate::raw_recovery_verify::{input_fault_name, qpc_validity_name};
use crate::recovery_spool::{
    inspect_raw_batch_with_cancellation, persist_raw_batch, PersistedRawBatch, RawBatchDescriptor,
    RawBatchOrigin, RawCommitState, RawObservation,
};

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RawCommitCounts {
    pub committed: usize,
    pub not_committed: usize,
    pub unknown: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPcmEvidence {
    pub request_id: String,
    pub run_id: String,
    pub audio_data_id: String,
    pub stream_generation: u64,
    /// Absolute stream coordinates, including any gaps between blocks.
    pub start_frame: u64,
    pub end_frame: u64,
    /// Sum of preserved block lengths, excluding gaps.
    pub frames: u64,
    pub accepted_through: u64,
    pub block_count: usize,
    pub sample_rate: u32,
    pub source_channels: Vec<usize>,
    pub commit_states: RawCommitCounts,
    pub payload_sha256: [u8; 32],
    pub archive_sha256: [u8; 32],
    pub sync_confirmed: bool,
    pub archive_path: PathBuf,
    pub file_id: [u8; 16],
}

pub struct RawPcmBackup {
    pub evidence: RawPcmEvidence,
    pub receipt_error: Option<PcmArchiveError>,
    pub handoff: Option<RawPcmHandoff>,
    /// Only for a synced Unknown batch. This is diagnostic custody, not an
    /// acknowledgement or permission to drop the worker's original source.
    pub diagnostic_custody: Option<UnknownRawCustody>,
}

/// Pinned evidence paired with the exact stopped input allocation. This type
/// carries no standalone source-release or playback authority.
#[must_use = "retain diagnostic custody until the original recording owner is reconciled"]
pub struct UnknownRawCustody {
    pub(super) database: PathBuf,
    pub(super) receipt: Receipt,
    pub(super) batch: RawRecoveryBatch,
    pub(super) archive: PersistedRawBatch,
    pub(super) database_pin: File,
}

impl UnknownRawCustody {
    pub fn raw_batch(&self) -> &RawRecoveryBatch { &self.batch }
}

/// Holds the sealed JCR and the exact frozen pool blocks. The capture owner
/// must still reconcile native closure, source bounds and the original WAV.
pub struct RawPcmHandoff {
    database: PathBuf,
    receipt: Receipt,
    batch: RawRecoveryBatch,
    archive: PersistedRawBatch,
    _database_pin: File,
}

impl RawPcmHandoff {
    pub(crate) fn snapshot(&self) -> &RawRecoveryBatch {
        &self.batch
    }

    pub(crate) fn verify_receipt_current(&self) -> std::result::Result<(), ManifestError> {
        self.receipt_verification().verify_current(None)
    }

    pub(super) fn receipt_verification(&self) -> ReceiptVerification<'_> {
        ReceiptVerification {
            store: RAW_STORE,
            database: &self.database,
            receipt: &self.receipt,
            archive_sha256: self.archive.digest(),
            generation: self.batch.generation(),
        }
    }
}

fn raw_observation(block: &RawInputRecovery<'_>, status: SourceRecoveryStatus) -> RawObservation {
    RawObservation {
        block_start: block.sample_start,
        block_frames: block.frames,
        engine_commit_state: match block.engine_commit_state {
            InputCommitState::Committed => Some(RawCommitState::Committed),
            InputCommitState::NotCommitted => Some(RawCommitState::NotCommitted),
            InputCommitState::Unknown => None,
        },
        callback_seconds_bits: block.callback_monotonic_seconds.to_bits(),
        capture_delay_seconds_bits: block.capture_delay_seconds.map(f64::to_bits),
        capture_clock_verified: block.capture_clock_verified,
        wasapi_capture_nanos: block
            .wasapi_qpc
            .map(|value| value.capture_nanos.to_string()),
        wasapi_callback_nanos: block
            .wasapi_qpc
            .map(|value| value.callback_nanos.to_string()),
        wasapi_validity: block
            .wasapi_qpc
            .map(|value| qpc_validity_name(value.validity).to_owned()),
        first_unprojected_sample: status.first_unprojected_sample,
        first_software_rejected_sample: status.first_software_rejected_sample,
        backend_faults: status.backend_faults,
        input_fault: status
            .input_fault
            .map(|fault| input_fault_name(fault).to_owned()),
    }
}

fn describe_batch(
    batch: &RawRecoveryBatch,
    blocks: &[RawInputRecovery<'_>],
) -> Result<RawBatchDescriptor> {
    let first = blocks
        .first()
        .ok_or_else(|| evidence("没有待保全的原始输入块"))?;
    let generation = batch.generation().generation.get();
    let status = batch.source_status();
    if status.source_quiescent != Some(true)
        || first.sample_rate != batch.manifest().sample_rate
        || blocks.iter().any(|block| {
            block.stream_generation != Some(generation)
                || block.channels != first.channels
                || block.sample_rate != first.sample_rate
        })
    {
        return Err(evidence("原始输入仍在变化或与原流格式不匹配"));
    }
    let owners = batch
        .owners()
        .iter()
        .map(|(capture_id, metadata)| SavedOwner {
            capture_id: *capture_id,
            run_id: metadata.run_id.clone(),
            audio_data_id: metadata.audio_data_id.clone(),
            planned_wav_path: metadata.planned_wav_path.clone(),
            actual_wav_path: metadata.actual_wav_path.clone(),
            channels: metadata.channels.clone(),
            bounds: metadata.bounds,
            requested_seconds_bits: metadata.requested_monotonic_seconds.map(f64::to_bits),
            warmup_frames: metadata.warmup_frames,
            target_frames: metadata.target_frames,
            durable_frames: metadata.durable_frames,
            original_manifest: metadata.manifest_snapshot.clone(),
        })
        .collect();
    Ok(RawBatchDescriptor {
        version: 3,
        stream_generation: generation,
        sample_rate: first.sample_rate,
        source_channels: (0..first.channels).collect(),
        accepted_through: batch.accepted_through(),
        blocks: blocks
            .iter()
            .map(|block| raw_observation(block, status))
            .collect(),
        owners,
        origin: Some(RawBatchOrigin {
            request_id: batch.generation().request_id.clone(),
            generation_reserved_at: batch.generation().reserved_at.clone(),
            reservation_sha256: batch.reservation_fingerprint(),
            run_id: batch.manifest().run_id.clone(),
            audio_data_id: batch.manifest().audio_data_id.clone(),
        }),
    })
}

fn raw_evidence(
    receipt: &Receipt,
    manifest: &CaptureManifest,
    descriptor: &RawBatchDescriptor,
    payload_sha256: [u8; 32],
    archive_sha256: [u8; 32],
    synchronized: Option<[u8; 32]>,
) -> Result<RawPcmEvidence> {
    if descriptor.stream_generation != receipt.stream_generation
        || descriptor.sample_rate != manifest.sample_rate
        || manifest
            .source_channels
            .iter()
            .any(|&channel| usize::from(channel) >= descriptor.source_channels.len())
    {
        return Err(evidence("原始输入保全的流代数或声音格式与原预留不匹配"));
    }
    if descriptor.origin.as_ref().is_some_and(|origin| {
        origin.request_id != receipt.request_id
            || origin.generation_reserved_at != receipt.generation_reserved_at
            || origin.reservation_sha256 != receipt.reservation_sha256
            || origin.run_id != manifest.run_id
            || origin.audio_data_id != manifest.audio_data_id
    }) {
        return Err(evidence("原始输入文件中的预留来源与数据库凭据不匹配"));
    }
    verify_archive_digests(
        receipt,
        descriptor,
        payload_sha256,
        archive_sha256,
        synchronized,
    )?;
    let first = descriptor
        .blocks
        .first()
        .ok_or_else(|| evidence("原始输入批次没有样本"))?;
    let last = descriptor
        .blocks
        .last()
        .ok_or_else(|| evidence("原始输入批次没有样本"))?;
    // Both the spool writer and reader have checked these coordinates and
    // verified the exact byte count for every recorded block.
    let end_frame = last.block_start + last.block_frames;
    let mut frames = 0;
    let mut commit_states = RawCommitCounts {
        committed: 0,
        not_committed: 0,
        unknown: 0,
    };
    for block in &descriptor.blocks {
        frames += block.block_frames;
        match block.engine_commit_state {
            Some(RawCommitState::Committed) => commit_states.committed += 1,
            Some(RawCommitState::NotCommitted) => commit_states.not_committed += 1,
            None => commit_states.unknown += 1,
        }
    }
    Ok(RawPcmEvidence {
        request_id: receipt.request_id.clone(),
        run_id: manifest.run_id.clone(),
        audio_data_id: manifest.audio_data_id.clone(),
        stream_generation: descriptor.stream_generation,
        start_frame: first.block_start,
        end_frame,
        frames,
        accepted_through: descriptor.accepted_through,
        block_count: descriptor.blocks.len(),
        sample_rate: descriptor.sample_rate,
        source_channels: descriptor.source_channels.clone(),
        commit_states,
        payload_sha256,
        archive_sha256,
        sync_confirmed: synchronized.is_some(),
        archive_path: receipt.archive_path.clone(),
        file_id: *receipt.file.file_id(),
    })
}

/// Copy the exact, frozen input batch off the capture thread. The worker
/// retains its own batch handle. The original WAV window is verified by its
/// owner, independently of the archive's raw stream coordinates.
pub fn preserve_raw_pcm(database: &Path, batch: &RawRecoveryBatch) -> Result<RawPcmBackup> {
    let blocks = (0..batch.len())
        .map(|index| {
            batch
                .block(index)
                .ok_or_else(|| evidence("冻结的原始输入批次缺少一个块"))
        })
        .collect::<Result<Vec<_>>>()?;
    let descriptor = describe_batch(batch, &blocks)?;
    let PreparedPcmArchive {
        file,
        receipt,
        database_pin,
    } = create_planned_archive(
        RAW_STORE,
        database,
        batch.generation(),
        batch.reservation_fingerprint(),
        hash(&serde_json::to_vec(&descriptor).map_err(evidence)?),
        sample_digest_fragments(blocks.iter().map(|block| block.samples)),
    )?;
    let archive = persist_raw_batch(
        file,
        descriptor,
        blocks
            .iter()
            .map(|block| (block.sample_start, block.samples)),
    )
    .map_err(storage)?;
    let mut result = raw_evidence(
        &receipt,
        batch.manifest(),
        archive.descriptor(),
        archive.payload_digest(),
        archive.digest(),
        None,
    )?;
    let receipt_error = seal_archive(RAW_STORE, database, &receipt, archive.digest()).err();
    result.sync_confirmed = receipt_error.is_none();
    let known_handoff = result.sync_confirmed
        && batch.writer_finalization_allowed()
        && batch.software_contiguous_to_accepted()
        && result.commit_states.unknown == 0
        && result.commit_states.committed == 0;
    let diagnostic = result.sync_confirmed && result.commit_states.unknown != 0;
    let (handoff, diagnostic_custody) = if known_handoff {
        (database_pin.map(|database_pin| RawPcmHandoff {
            database: database.to_owned(),
            receipt,
            batch: batch.clone(),
            archive,
            _database_pin: database_pin,
        }), None)
    } else if diagnostic {
        (None, database_pin.map(|database_pin| UnknownRawCustody {
            database: database.to_owned(), receipt, batch: batch.clone(), archive, database_pin,
        }))
    } else {
        (None, None)
    };
    Ok(RawPcmBackup {
        evidence: result,
        receipt_error,
        handoff,
        diagnostic_custody,
    })
}

/// Verify raw PCM without opening the original WAV or promoting the samples
/// to an attributed recording window.
pub fn lookup_raw_pcm(
    database: &Path,
    request_id: &str,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Option<RawPcmEvidence>> {
    let Some(mut archive) = open_pcm_archive(RAW_STORE, database, request_id, cancelled.clone())?
    else {
        return Ok(None);
    };
    let inspected = inspect_raw_batch_with_cancellation(&mut archive.file, cancelled.clone())
        .map_err(|error| archive_read_error(error, &cancelled))?;
    let (entry, _) = archive.entry();
    let verified = raw_evidence(
        &entry.receipt,
        &archive.snapshot.reservation.manifest,
        &inspected.descriptor,
        inspected.payload_digest,
        inspected.digest,
        entry.archive_sha256,
    )?;
    archive.revalidate(RAW_STORE, database, request_id, cancelled)?;
    Ok(Some(verified))
}
