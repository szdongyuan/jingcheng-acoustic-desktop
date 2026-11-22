//! Ordered WAV + manifest persistence for one capture.
//!
//! Run on the dedicated writer thread, never on the audio callback. The empty
//! WAV is created and synced exclusively; the prepared manifest must then be
//! published successfully before the first sample is accepted. Each reported
//! checkpoint follows both the WAV sync and the corresponding manifest sync.
//! File completion is not a business decision: the actor must still validate
//! trigger timing and commit metadata before reporting a successful test.

use std::fs::File;
use std::path::{Path, PathBuf};

use crate::audio::CaptureBounds;
use crate::capture_manifest::{CaptureManifest, ManifestError, ManifestPhase, ManifestStore};
use crate::wav_store::{
    DurablePayloadDigest, FinishMode, WavFile, WavOutcome, WavReport, WavSpec, WavStore,
};

const MAX_FINALIZATION_REASON_BYTES: usize = 64 * 1024;

fn copy_reason(value: &str) -> Result<String, ()> {
    let mut owned = String::new();
    owned.try_reserve_exact(value.len()).map_err(|_| ())?;
    owned.push_str(value);
    Ok(owned)
}

fn utf8_prefix(value: &str, limit: usize) -> (&str, bool) {
    if value.len() <= limit { return (value, false); }
    let mut end = limit;
    while !value.is_char_boundary(end) { end -= 1; }
    (&value[..end], true)
}

fn bounded_failure(source: Option<&str>, stage: &str, detail: impl std::fmt::Display) -> String {
    const COMPONENT: usize = 16 * 1024;
    struct LimitedDisplay { text: String, truncated: bool }
    impl std::fmt::Write for LimitedDisplay {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            let available = COMPONENT.saturating_sub(self.text.len());
            let (part, truncated) = utf8_prefix(value, available);
            self.truncated |= truncated;
            self.text.try_reserve(part.len()).map_err(|_| std::fmt::Error)?;
            self.text.push_str(part);
            Ok(())
        }
    }
    let mut message = String::new();
    if let Some(source) = source {
        let (part, truncated) = utf8_prefix(source, COMPONENT);
        message.push_str("source failure: ");
        message.push_str(part);
        if truncated { message.push_str(" [truncated]"); }
        message.push_str("; ");
    }
    message.push_str(stage);
    message.push_str(": ");
    let mut formatted = LimitedDisplay { text: String::new(), truncated: false };
    if std::fmt::write(&mut formatted, format_args!("{detail}")).is_err() {
        message.push_str("[detail unavailable]");
    } else {
        message.push_str(&formatted.text);
        if formatted.truncated { message.push_str(" [truncated]"); }
    }
    message
}

#[derive(Debug, Clone)]
pub struct JournaledReport {
    pub wav: WavReport,
    pub manifest_path: PathBuf,
    /// The phase successfully published by this process; on a publication
    /// error the on-disk phase may be newer and must be re-opened for recovery.
    pub published_phase: ManifestPhase,
    /// WAV and its terminal manifest are complete. This is not a DB commit or
    /// a guarantee that the source trigger timing was acceptable.
    pub audio_complete: bool,
    /// A wider candidate envelope is fully synced. This is not an approved
    /// business window and must not be treated as `audio_complete`.
    pub envelope_durable: bool,
    pub failure: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JournaledError {
    pub message: String,
    /// Present only for a WAV created by this attempt, kept for recovery.
    pub wav_path: Option<PathBuf>,
    /// The journal path may exist even when publishing returned an error.
    pub manifest_path: Option<PathBuf>,
    pub report: Option<JournaledReport>,
}

impl std::fmt::Display for JournaledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(path) = &self.wav_path {
            write!(f, " (WAV: {})", path.display())?;
        }
        if let Some(path) = &self.manifest_path {
            write!(f, " (manifest: {})", path.display())?;
        }
        Ok(())
    }
}
impl std::error::Error for JournaledError {}

#[cfg(windows)]
#[derive(Debug)]
pub enum ReservedWriterError {
    /// Native creation did not confirm an owned file. Retain the reservation
    /// and inspect the possible path before attempting any recovery.
    Creation {
        reservation: Box<crate::capture_registry_v2::ReservationV2>,
        error: crate::anchored_wav::AnchorError,
    },
    Journal {
        reservation: Box<crate::capture_registry_v2::ReservationV2>,
        error: JournaledError,
    },
}

#[cfg(windows)]
impl std::fmt::Display for ReservedWriterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Creation { reservation, error } => {
                write!(f, "cannot create reserved WAV for {}: {error}", reservation.request_id)
            }
            Self::Journal { reservation, error } => {
                write!(f, "cannot prepare reserved writer for {}: {error}", reservation.request_id)
            }
        }
    }
}

#[cfg(windows)]
impl std::error::Error for ReservedWriterError {}

#[cfg(windows)]
impl ReservedWriterError {
    fn journal(reservation: &crate::capture_registry_v2::ReservationV2, error: JournaledError) -> Self {
        Self::Journal { reservation: Box::new(reservation.clone()), error }
    }
}

trait Journal: Send {
    fn path(&self) -> &Path;
    fn phase(&self) -> ManifestPhase;
    fn reason(&self) -> Option<&str>;
    fn record_timing(&mut self, bounds: CaptureBounds) -> Result<(), ManifestError>;
    fn record_candidate_timing(
        &mut self,
        _bounds: CaptureBounds,
        _generation: u64,
    ) -> Result<(), ManifestError> {
        Err(ManifestError::Invalid(
            "candidate timing is unavailable".into(),
        ))
    }
    fn checkpoint(
        &mut self,
        report: &WavReport,
        digest: DurablePayloadDigest,
    ) -> Result<(), ManifestError>;
    fn partial(
        &mut self,
        report: &WavReport,
        reason: String,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError>;
    /// Default custom journals retain their existing failure behavior.
    fn failed(&mut self, report: &WavReport, reason: String) -> Result<(), ManifestError> {
        self.partial(report, reason, None)
    }
    fn operator_partial(
        &mut self,
        report: &WavReport,
        reason: String,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError> {
        self.partial(report, reason, digest)
    }
    fn complete(
        &mut self,
        report: &WavReport,
        digest: DurablePayloadDigest,
    ) -> Result<(), ManifestError>;
    /// Narrow typed access used only by the reserved-owner finalizer; custom
    /// journals cannot be treated as a bound manifest.
    #[cfg(windows)]
    fn manifest_store_mut(&mut self) -> Option<&mut ManifestStore> { None }
}

impl Journal for ManifestStore {
    #[cfg(windows)]
    fn manifest_store_mut(&mut self) -> Option<&mut ManifestStore> { Some(self) }
    fn path(&self) -> &Path {
        ManifestStore::path(self)
    }
    fn phase(&self) -> ManifestPhase {
        self.snapshot().phase
    }
    fn reason(&self) -> Option<&str> {
        self.snapshot().failure.as_deref()
    }
    fn record_timing(&mut self, bounds: CaptureBounds) -> Result<(), ManifestError> {
        ManifestStore::record_timing(self, bounds)
    }
    fn record_candidate_timing(
        &mut self,
        bounds: CaptureBounds,
        generation: u64,
    ) -> Result<(), ManifestError> {
        ManifestStore::record_candidate_timing(self, bounds, generation)
    }
    fn checkpoint(
        &mut self,
        report: &WavReport,
        digest: DurablePayloadDigest,
    ) -> Result<(), ManifestError> {
        ManifestStore::checkpoint_with_digest(self, report, digest)
    }
    fn partial(
        &mut self,
        report: &WavReport,
        reason: String,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError> {
        match digest {
            Some(digest) => self.mark_partial_with_digest(report, reason, digest),
            None => self.mark_partial(report, reason),
        }
    }
    fn failed(&mut self, report: &WavReport, reason: String) -> Result<(), ManifestError> {
        self.mark_failure_preserving_checkpoint(report, reason)
    }
    #[cfg(windows)]
    fn operator_partial(
        &mut self,
        report: &WavReport,
        reason: String,
        digest: Option<DurablePayloadDigest>,
    ) -> Result<(), ManifestError> {
        self.mark_operator_partial(report, reason, digest)
    }
    fn complete(
        &mut self,
        report: &WavReport,
        digest: DurablePayloadDigest,
    ) -> Result<(), ManifestError> {
        self.mark_audio_durable_with_digest(report, digest)
    }
}

pub struct JournaledWav<W: WavFile = File> {
    wav: WavStore<W>,
    journal: Box<dyn Journal>,
    failure: Option<String>,
    finished: bool,
    final_command: Option<(FinishMode, Option<String>, bool)>,
    timing_recorded: bool,
}

impl JournaledWav<File> {
    /// Reserve the exact path in the manifest exclusively, then install the
    /// prepared manifest before accepting any sample. Never overwrites a WAV
    /// or an existing manifest. On failure any newly created WAV is retained.
    pub fn create_new(directory: &Path, manifest: CaptureManifest) -> Result<Self, JournaledError> {
        let wav_path = manifest.wav_path.clone();
        let manifest_path = directory.join(format!("{}.capture.json", manifest.audio_data_id));
        if !directory.is_absolute() || !wav_path.is_absolute() {
            return Err(JournaledError {
                message: "WAV and manifest directory must be absolute".into(),
                wav_path: None,
                manifest_path: None,
                report: None,
            });
        }
        let channels =
            u16::try_from(manifest.source_channels.len()).map_err(|_| JournaledError {
                message: "too many recording channels".into(),
                wav_path: None,
                manifest_path: None,
                report: None,
            })?;
        let spec = WavSpec {
            sample_rate: manifest.sample_rate,
            channels,
            expected_frames: manifest.expected_frames,
        };
        let wav = WavStore::create_new(&wav_path, spec).map_err(|error| JournaledError {
            message: format!("cannot create WAV: {}", error.message),
            wav_path: error.path,
            manifest_path: None,
            report: None,
        })?;
        let timing_recorded = manifest.timing.is_some();
        let journal =
            ManifestStore::create_new(directory, manifest).map_err(|error| JournaledError {
                message: format!("cannot create capture manifest: {error}"),
                wav_path: Some(wav_path),
                manifest_path: Some(manifest_path),
                report: None,
            })?;
        Ok(Self {
            wav,
            journal: Box::new(journal),
            failure: None,
            finished: false,
            final_command: None,
            timing_recorded,
        })
    }
}

#[cfg(windows)]
impl JournaledWav<crate::anchored_wav::AnchoredWav> {
    /// Initializes the reserved WAV and bound journal on the storage worker.
    /// The caller retains directory arbitration from reservation through
    /// finalization. Errors leave the files and reservation available to inspect.
    pub fn create_reserved(
        permit: crate::capture_registry_v2::NewCapturePermitV2,
    ) -> Result<Self, ReservedWriterError> {
        let reservation = permit.reservation();
        let manifest = &reservation.manifest;
        let canonical_wav = manifest
            .wav_path
            .file_name()
            .map(|name| reservation.resolved_guid_directory.join(name));
        if !canonical_wav
            .as_deref()
            .is_some_and(crate::anchored_wav::is_canonical_volume_path)
        {
            return Err(ReservedWriterError::journal(reservation, JournaledError {
                message: "reserved WAV does not fit the canonical volume path format".into(),
                wav_path: None,
                manifest_path: None,
                report: None,
            }));
        }
        let channels = u16::try_from(manifest.source_channels.len()).map_err(|_| {
            ReservedWriterError::journal(reservation, JournaledError {
                message: "too many recording channels".into(),
                wav_path: None,
                manifest_path: None,
                report: None,
            })
        })?;
        let spec = WavSpec {
            sample_rate: manifest.sample_rate,
            channels,
            expected_frames: manifest.expected_frames,
        };
        let (reservation, file, origin) = permit
            .create_empty_paired()
            .map_err(|(reservation, error)| ReservedWriterError::Creation {
                reservation: Box::new(reservation),
                error,
            })?
            .into_bound_parts();
        let mut wav = WavStore::from_anchored(file, spec).map_err(|error| {
            ReservedWriterError::journal(&reservation, JournaledError {
                message: format!("cannot initialize reserved WAV: {error}"),
                wav_path: error.path,
                manifest_path: None,
                report: None,
            })
        })?;
        let manifest_path = reservation
            .resolved_guid_directory
            .join(format!("{}.capture.json", reservation.manifest.audio_data_id));
        let journal = ManifestStore::create_bound(&reservation, origin, wav.anchored_file())
            .map_err(|error| {
                ReservedWriterError::journal(&reservation, JournaledError {
                    message: format!("cannot create bound capture journal: {error}"),
                    wav_path: Some(wav.report().path),
                    manifest_path: Some(manifest_path),
                    report: None,
                })
            })?;
        Ok(Self {
            wav,
            journal: Box::new(journal),
            failure: None,
            finished: false,
            final_command: None,
            timing_recorded: false,
        })
    }
}

/// Move-only terminal owner of the same pinned WAV and bound manifest used
/// by a reserved capture. Taking it performs no reopen and does not itself
/// approve timing or commit legacy metadata. Retain partial/unknown owners for
/// recovery; dropping the last owner releases the underlying file locks.
#[cfg(windows)]
#[must_use = "retain the reserved recording owner until its outcome is reconciled"]
pub struct ReservedCaptureFinalizer {
    writer: JournaledWav<crate::anchored_wav::AnchoredWav>,
    engine_complete: bool,
    fresh_source: Option<crate::capture_worker::FreshSourceCompletion>,
}

#[cfg(windows)]
impl ReservedCaptureFinalizer {
    pub(crate) fn from_writer(writer: JournaledWav<crate::anchored_wav::AnchoredWav>) -> Self {
        Self { writer, engine_complete:false, fresh_source:None }
    }

    pub(crate) fn set_engine_completion(&mut self, complete: bool, fresh_source: Option<crate::capture_worker::FreshSourceCompletion>) {
        self.engine_complete = complete;
        self.fresh_source = fresh_source;
    }

    /// Diagnostic writer report; a complete file is not a business result.
    pub fn report(&self) -> JournaledReport { self.writer.report() }

    /// Both capture processing and the writer confirmed the complete window.
    pub fn is_audio_complete(&self) -> bool {
        self.engine_complete && self.writer.finished && self.writer.failure.is_none()
            && self.writer.wav.report().outcome == WavOutcome::Complete
            && matches!(self.writer.journal.phase(), ManifestPhase::AudioDurable | ManifestPhase::MetadataCommitted)
    }

    /// Re-read the synchronized terminal WAV through the same held file.
    /// A verified prefix does not authorize timing or a business result.
    pub fn verify_preserved_audio(&mut self) -> Result<(), ManifestError> {
        self.verify_preserved_audio_inner(false).map(drop)
    }

    /// For a raw-input handoff, verify the original, normally finalized
    /// positive Partial WAV without converting it into a business result.
    /// The bound manifest remains pinned and is checked before and after the
    /// same held WAV has been fully read and compared with its digest.
    pub(crate) fn verify_normal_partial_for_raw_handoff(&mut self) -> Result<u64, ManifestError> {
        let report = self.checked_normal_partial_report()?;
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        let wav = self.writer.wav.anchored_file();
        let verified = journal.verify_bound_normal_partial(wav)?;
        if verified != report.durable_frames {
            return Err(ManifestError::Conflict("原 WAV 帧数与写入终态不一致".into()));
        }
        Ok(verified)
    }

    /// Verify the held writer's normally finalized empty Partial for a raw
    /// input handoff. Zero is the WAV-relative frame count, not a claim that
    /// the raw input is empty or that any trigger time is known.
    pub(crate) fn verify_empty_partial_for_raw_handoff(&mut self) -> Result<u64, ManifestError> {
        let report = self.writer.wav.report();
        if self.engine_complete || !self.writer.finished || self.writer.failure.is_some()
            || !matches!(self.writer.final_command.as_ref(), Some((FinishMode::Partial, _, false)))
            || report.outcome != WavOutcome::Partial || report.error.is_some()
            || !report.header_durable || report.received_frames != 0
            || report.written_frames != 0 || report.durable_frames != 0
        {
            return Err(ManifestError::Invalid("原 WAV 不是正常完成的零帧部分录音".into()));
        }
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        if journal.snapshot().expected_frames != report.expected_frames {
            return Err(ManifestError::Conflict("原 WAV 目标帧数与写入终态不一致".into()));
        }
        let wav = self.writer.wav.anchored_file();
        journal.verify_bound_empty_partial_for_raw_handoff(wav)?;
        Ok(0)
    }

    /// Verify only an already-retired normal Partial through the original WAV
    /// and bound checkpoint. The worker must independently prove its exact
    /// diagnostic-retirement acknowledgement before calling this method. The
    /// returned frame count is file evidence, never proof that an Unknown
    /// input was committed, or an authorization to replay or commit audio.
    pub(crate) fn verify_diagnostic_retired_wav(&mut self) -> Result<u64, ManifestError> {
        let report = self.writer.wav.report();
        if report.received_frames == 0 && report.written_frames == 0 && report.durable_frames == 0 {
            self.verify_empty_partial_for_raw_handoff()
        } else {
            self.verify_normal_partial_for_raw_handoff()
        }
    }

    fn checked_normal_partial_report(&self) -> Result<WavReport, ManifestError> {
        let report = self.writer.wav.report();
        if self.engine_complete || !self.writer.finished || self.writer.failure.is_some()
            || !matches!(self.writer.final_command.as_ref(), Some((FinishMode::Partial, _, false)))
            || report.outcome != WavOutcome::Partial || report.error.is_some()
            || !report.header_durable || report.durable_frames == 0
            || report.received_frames != report.durable_frames
            || report.written_frames != report.durable_frames
        {
            return Err(ManifestError::Invalid("原 WAV 不是正常完成的非空部分录音".into()));
        }
        Ok(report)
    }

    /// Validate a normally finalized Partial and forward the WAV bytes that
    /// overlap a retained live tail. The sink output remains provisional until
    /// the entire WAV digest and bound checkpoint have both been verified.
    pub(crate) fn verify_normal_partial_live_prefix(
        &mut self,
        tail_start: u64,
        tail_end: u64,
        overlap_sink: &mut dyn std::io::Write,
    ) -> Result<u64, ManifestError> {
        let report = self.checked_normal_partial_report()?;
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        let wav = self.writer.wav.anchored_file();
        let verified = journal.verify_bound_normal_partial_with_overlap(
            wav, tail_start, tail_end, overlap_sink,
        )?;
        if verified != report.durable_frames {
            return Err(ManifestError::Conflict("原 WAV 帧数与写入终态不一致".into()));
        }
        Ok(verified)
    }

    /// Select by the writer's already-latched state before any verification.
    /// A validation failure is never retried through the other branch.
    pub(crate) fn verify_live_prefix(
        &mut self,
        tail_start: u64,
        tail_end: u64,
        overlap_sink: &mut dyn std::io::Write,
    ) -> Result<u64, ManifestError> {
        if self.writer.failure.is_some() {
            self.verify_failed_live_prefix(tail_start, tail_end, overlap_sink)
        } else {
            self.verify_normal_partial_live_prefix(tail_start, tail_end, overlap_sink)
        }
    }

    /// Verify the last published WAV prefix after a writer failure, while
    /// retaining the original WAV and journal owners. The sink receives only
    /// the overlapping `[tail_start, durable_prefix)` f32 bytes and must not
    /// treat them as verified until this method returns successfully. This is
    /// neither an acknowledgement nor evidence of a complete recording.
    #[doc(hidden)]
    pub fn verify_failed_live_prefix(
        &mut self,
        tail_start: u64,
        tail_end: u64,
        overlap_sink: &mut dyn std::io::Write,
    ) -> Result<u64, ManifestError> {
        if self.engine_complete || !self.writer.finished || self.writer.failure.is_none()
            || self.writer.wav.report().outcome != WavOutcome::Partial
        {
            return Err(ManifestError::Invalid("WAV writer has no settled failure".into()));
        }
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        let wav = self.writer.wav.anchored_file();
        journal.verify_bound_failed_prefix(wav, tail_start, tail_end, overlap_sink)
    }

    /// Verify the original writer's last published positive checkpoint after
    /// a returned write/sync failure. The caller must separately prove the
    /// writer's explicit failed-checkpoint retirement and retain its custody.
    /// This does not validate the current header or bytes beyond that prefix,
    /// reconcile Unknown input, or grant business-completion authority.
    pub(crate) fn verify_diagnostic_failed_checkpoint(&mut self) -> Result<u64, ManifestError> {
        let report = self.writer.report();
        if self.engine_complete || !self.writer.finished || self.writer.failure.is_none()
            || report.wav.outcome != WavOutcome::Partial || report.wav.error.is_none()
            || self.writer.wav.report().outcome != WavOutcome::Partial
            || report.audio_complete
        {
            return Err(ManifestError::Invalid("原 WAV 写入器没有已确认的失败终态".into()));
        }
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        if journal.snapshot().expected_frames != report.wav.expected_frames {
            return Err(ManifestError::Conflict("原 WAV 目标帧数与预留不一致".into()));
        }
        let wav = self.writer.wav.anchored_file();
        journal.verify_bound_failed_checkpoint(wav)
    }

    pub(crate) fn verify_partial_for_review(
        &mut self,
    ) -> Result<Option<crate::capture_manifest::VerifiedPartialRecording>, ManifestError> {
        self.verify_preserved_audio_inner(true)
    }

    fn verify_preserved_audio_inner(
        &mut self,
        review_partial: bool,
    ) -> Result<Option<crate::capture_manifest::VerifiedPartialRecording>, ManifestError> {
        let settled_partial = !self.engine_complete
            && self.writer.finished
            && self.writer.failure.is_none()
            && matches!(
                self.writer.final_command.as_ref(),
                Some((FinishMode::Partial, _, _))
            );
        let empty = self.writer.wav.report().received_frames == 0;
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        let wav = self.writer.wav.anchored_file();
        if settled_partial && empty {
            journal.verify_bound_empty_failure(wav)?;
        } else if settled_partial && review_partial {
            return journal.verify_bound_partial_for_review(wav);
        } else {
            journal.verify_bound_audio(wav)?;
        }
        Ok(None)
    }

    fn ensure_complete(&self) -> Result<(), ManifestError> {
        if !self.is_audio_complete() {
            return Err(ManifestError::Invalid("reserved recording is not an engine-confirmed complete window".into()));
        }
        Ok(())
    }

    /// Only already-recorded, independently qualified clock evidence can be
    /// approved. This API never manufactures or infers a physical timing claim.
    pub fn approve_timing(&mut self) -> Result<(), ManifestError> {
        self.ensure_complete()?;
        self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?
            .approve_timing()
    }

    /// Delegates to the bound commit on the original registry and held WAV;
    /// the caller must run it off the capture thread and retain errors.
    pub fn commit_bound_metadata(&mut self, registry: &mut crate::capture_registry_v2::CaptureRegistryV2)
        -> Result<crate::capture_manifest::MetadataCommit, ManifestError> {
        self.ensure_complete()?;
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        journal.commit_bound_metadata(self.writer.wav.anchored_file(), registry)
    }

    /// Commit a complete manual recording produced from frame zero of a new
    /// source. The engine must have supplied its completion evidence.
    pub(crate) fn commit_fresh_source_metadata(&mut self, registry: &mut crate::capture_registry_v2::CaptureRegistryV2)
        -> Result<crate::capture_manifest::MetadataCommit, crate::capture_manifest::FreshSourceCommitError> {
        self.ensure_complete()?;
        let completion = self.fresh_source.as_ref()
            .ok_or_else(|| ManifestError::Invalid("fresh source completion is unavailable".into()))?;
        let journal = self.writer.journal.manifest_store_mut()
            .ok_or_else(|| ManifestError::Invalid("reserved manifest is unavailable".into()))?;
        journal.commit_fresh_source_metadata(self.writer.wav.anchored_file(), registry, completion)
    }
}

impl<W: WavFile> JournaledWav<W> {
    /// Persist resolved capture timing before the first audio block. This does
    /// not approve timing for database insertion; the actor must do so later.
    pub fn record_timing(&mut self, bounds: CaptureBounds) -> Result<(), JournaledError> {
        self.ensure_open()?;
        if self.wav.report().received_frames != 0 {
            return Err(self.fail("trigger timing was not recorded before audio samples".into()));
        }
        if let Err(error) = self.journal.record_timing(bounds) {
            return Err(self.fail(format!("cannot persist trigger timing: {error}")));
        }
        self.timing_recorded = true;
        Ok(())
    }

    /// Start a v2 candidate-envelope file only after the supplied generation
    /// and exact source-frame coordinates match its durable declaration. This
    /// checks metadata consistency, not sample provenance or physical timing;
    /// production still needs a trusted coordinator handoff.
    pub fn record_candidate_timing(
        &mut self,
        bounds: CaptureBounds,
        generation: u64,
    ) -> Result<(), JournaledError> {
        self.ensure_open()?;
        if self.wav.report().received_frames != 0 {
            return Err(self.fail("candidate timing was not checked before audio samples".into()));
        }
        if let Err(error) = self.journal.record_candidate_timing(bounds, generation) {
            return Err(self.fail(format!("cannot verify candidate timing: {error}")));
        }
        self.timing_recorded = true;
        Ok(())
    }

    pub fn append(&mut self, samples: &[f32]) -> Result<(), JournaledError> {
        self.ensure_open()?;
        if !self.timing_recorded {
            return Err(self.fail("trigger timing must be recorded before audio samples".into()));
        }
        if let Err(error) = self.wav.append(samples) {
            return Err(self.fail(format!("WAV append failed: {error}")));
        }
        Ok(())
    }

    /// Report progress only after both the WAV and matching manifest update
    /// succeeded. Any failure freezes the recording as partial.
    pub fn sync(&mut self) -> Result<JournaledReport, JournaledError> {
        self.ensure_open()?;
        let report = match self.wav.sync() {
            Ok(report) => report,
            Err(error) => return Err(self.fail(format!("WAV sync failed: {error}"))),
        };
        let Some(digest) = self.wav.durable_payload_digest() else {
            return Err(self.fail("synced WAV payload digest is unavailable".into()));
        };
        if let Err(error) = self.journal.checkpoint(&report, digest) {
            return Err(self.fail(format!("manifest checkpoint failed: {error}")));
        }
        Ok(self.report())
    }

    /// Finish the file and publish a terminal manifest. Any supplied reason
    /// forces partial, even if `mode` is Complete. Repeated calls must match
    /// the original normalized command; conflicts never rewrite a terminal.
    pub fn finish(
        &mut self,
        mode: FinishMode,
        reason: Option<&str>,
    ) -> Result<JournaledReport, JournaledError> {
        self.finish_with_reason_copy(mode, reason, false, copy_reason)
    }

    /// Preserve a manually stopped recording using the normal partial write.
    /// The caller must have confirmed the operator request, the native close
    /// and the expected writer prefix. A durable marker is added only when
    /// the bound terminal WAV has healthy, positive and equal frame counts.
    pub fn finish_operator_partial(&mut self, reason: &str) -> Result<JournaledReport, JournaledError> {
        self.finish_with_reason_copy(FinishMode::Partial, Some(reason), true, copy_reason)
    }

    fn finish_with_reason_copy(
        &mut self,
        mode: FinishMode,
        reason: Option<&str>,
        operator_stop: bool,
        mut allocate: impl FnMut(&str) -> Result<String, ()>,
    ) -> Result<JournaledReport, JournaledError> {
        if let Some(failure) = &self.failure {
            return Err(self.error(failure.clone()));
        }
        if reason.is_some_and(|value| value.len() > MAX_FINALIZATION_REASON_BYTES) {
            let message = "finalization reason exceeds 64 KiB; preserve the original detail outside the recording";
            return Err(if self.finished {
                self.error(message.into())
            } else {
                self.fail(message.into())
            });
        }
        let operator_stop = operator_stop && reason.is_some_and(|value| !value.trim().is_empty());
        let reason = reason.map(|value| {
            if value.trim().is_empty() {
                "source failure reason was empty"
            } else {
                value
            }
        });
        // A supplied failure reason cannot accompany a successful completion,
        // even if all target samples happened to be written.
        let effective_mode = if reason.is_some() {
            FinishMode::Partial
        } else {
            mode
        };
        if self.finished {
            if self
                .final_command
                .as_ref()
                .is_some_and(|(previous_mode, previous_reason, previous_operator_stop)| {
                    *previous_mode == effective_mode
                        && previous_reason.as_deref() == reason
                        && *previous_operator_stop == operator_stop
                })
            {
                return Ok(self.report());
            }
            return Err(self.error(
                "conflicting finalization; the published file and manifest were not changed".into(),
            ));
        }
        let final_reason = match reason {
            Some(value) => match allocate(value) {
                Ok(owned) => Some(owned),
                Err(()) => {
                    return Err(self.fail(
                        "cannot retain finalization reason; recording marked partial".into(),
                    ))
                }
            },
            None => None,
        };
        let partial_reason = match allocate(reason.unwrap_or("recording ended before completion")) {
            Ok(owned) => owned,
            Err(()) => {
                return Err(
                    self.fail("cannot retain partial reason; recording marked partial".into())
                )
            }
        };
        let wav = self.wav.finish(effective_mode);
        if let Some(error) = &wav.error {
            return Err(self.fail(bounded_failure(reason, "WAV finalization failed", error)));
        }
        let transition =
            if wav.outcome == WavOutcome::Complete && effective_mode == FinishMode::Complete {
                let Some(digest) = self.wav.durable_payload_digest() else {
                    return Err(self.fail("completed WAV payload digest is unavailable".into()));
                };
                self.journal.complete(&wav, digest)
            } else if operator_stop {
                self.journal
                    .operator_partial(&wav, partial_reason, self.wav.durable_payload_digest())
            } else {
                self.journal
                    .partial(&wav, partial_reason, self.wav.durable_payload_digest())
            };
        if let Err(error) = transition {
            return Err(self.fail(bounded_failure(reason, "manifest finalization failed", error)));
        }
        self.final_command = Some((effective_mode, final_reason, operator_stop));
        self.finished = true;
        Ok(self.report())
    }

    pub fn report(&self) -> JournaledReport {
        let mut wav = self.wav.report();
        if let Some(failure) = &self.failure {
            // A complete WAV without a confirmed journal is not a complete
            // recording at this boundary, regardless of its physical bytes.
            wav.outcome = WavOutcome::Partial;
            if wav.error.is_none() {
                wav.error = Some(failure.clone());
            }
        }
        JournaledReport {
            audio_complete: self.finished
                && self.failure.is_none()
                && wav.outcome == WavOutcome::Complete
                && self.journal.phase() == ManifestPhase::AudioDurable,
            envelope_durable: self.finished
                && self.failure.is_none()
                && wav.outcome == WavOutcome::Complete
                && self.journal.phase() == ManifestPhase::EnvelopeDurable,
            wav,
            manifest_path: self.journal.path().to_owned(),
            published_phase: self.journal.phase(),
            failure: self
                .failure
                .clone()
                .or_else(|| self.journal.reason().map(str::to_owned)),
        }
    }

    fn ensure_open(&self) -> Result<(), JournaledError> {
        if let Some(failure) = &self.failure {
            return Err(self.error(failure.clone()));
        }
        if self.finished {
            return Err(self.error("recording is already finished".into()));
        }
        Ok(())
    }

    fn error(&self, message: String) -> JournaledError {
        JournaledError {
            message,
            wav_path: Some(self.wav.report().path),
            manifest_path: Some(self.journal.path().to_owned()),
            report: Some(self.report()),
        }
    }

    fn fail(&mut self, reason: String) -> JournaledError {
        if self.failure.is_none() {
            self.failure = Some(reason.clone());
            let mut partial = self.wav.finish(FinishMode::Partial);
            partial.outcome = WavOutcome::Partial;
            partial.error = Some(match partial.error.take() {
                Some(detail) if !reason.contains(&detail) => {
                    format!("{reason}; WAV finalization: {detail}")
                }
                _ => reason.clone(),
            });
            if let Err(error) = self.journal.failed(&partial, reason) {
                if let Some(failure) = &mut self.failure {
                    failure.push_str(&format!("; partial manifest update failed: {error}"));
                }
            }
            self.finished = true;
        }
        self.error(
            self.failure
                .clone()
                .unwrap_or_else(|| "recording failed".into()),
        )
    }
}

impl<W: WavFile> Drop for JournaledWav<W> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.finish(
                FinishMode::Partial,
                Some("writer stopped before finalization"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::TimingQuality;
    use crate::capture_manifest::{LegacyMetadata, ManifestStore};
    use serde_json::json;
    use std::fs;

    fn manifest(path: PathBuf, id: &str, frames: u64) -> CaptureManifest {
        CaptureManifest::new(
            "run-1".into(),
            id.into(),
            path,
            48_000,
            vec![0, 1],
            frames,
            LegacyMetadata {
                product_model: "M".into(),
                record_date: "2026-11-16T19:00:00+08:00".into(),
                barcode: None,
                analyse_config: None,
            },
            json!({}),
            json!({}),
            json!({}),
        )
        .unwrap()
    }

    fn read_manifest(path: &Path) -> CaptureManifest {
        let envelope: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        serde_json::from_value(envelope["manifest"].clone()).unwrap()
    }

    fn timing(frames: u64) -> CaptureBounds {
        CaptureBounds {
            requested_monotonic_seconds: 1.0,
            attach_sample: 0,
            attach_monotonic_seconds: 1.0,
            timing_quality: TimingQuality::EstimatedCaptureClock,
            warmup_frames: 2400,
            target_frames: frames,
            retained_start: 2400,
            retained_end: 2400 + frames,
        }
    }

    // This journal exists only to exercise WAV ownership in unit tests. It
    // does not write a manifest and cannot establish production durability.
    #[cfg(windows)]
    struct MemoryOnlyJournal {
        path: PathBuf,
        wav_guid_path: PathBuf,
        phase: ManifestPhase,
        reason: Option<String>,
        fail_checkpoint: bool,
        events: std::sync::Arc<std::sync::Mutex<Vec<MemoryJournalEvent>>>,
    }

    #[cfg(windows)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct MemoryJournalEvent {
        kind: &'static str,
        wav_path: PathBuf,
        frames: u64,
        digest: Option<DurablePayloadDigest>,
    }

    #[cfg(windows)]
    impl MemoryOnlyJournal {
        fn observe(
            &mut self,
            kind: &'static str,
            report: &WavReport,
            digest: Option<DurablePayloadDigest>,
        ) -> Result<(), ManifestError> {
            if report.path != self.wav_guid_path
                || digest.is_some_and(|value| value.frames != report.durable_frames)
            {
                return Err(ManifestError::Conflict("test journal observed a different WAV".into()));
            }
            self.events.lock().unwrap().push(MemoryJournalEvent {
                kind,
                wav_path: report.path.clone(),
                frames: report.durable_frames,
                digest,
            });
            Ok(())
        }
    }

    #[cfg(windows)]
    impl Journal for MemoryOnlyJournal {
        fn path(&self) -> &Path { &self.path }
        fn phase(&self) -> ManifestPhase { self.phase }
        fn reason(&self) -> Option<&str> { self.reason.as_deref() }
        fn record_timing(&mut self, _bounds: CaptureBounds) -> Result<(), ManifestError> {
            Ok(())
        }
        fn checkpoint(
            &mut self,
            report: &WavReport,
            digest: DurablePayloadDigest,
        ) -> Result<(), ManifestError> {
            self.observe("checkpoint", report, Some(digest))?;
            if self.fail_checkpoint {
                return Err(ManifestError::Io("injected in-memory journal failure".into()));
            }
            self.phase = ManifestPhase::Capturing;
            Ok(())
        }
        fn partial(
            &mut self,
            report: &WavReport,
            reason: String,
            digest: Option<DurablePayloadDigest>,
        ) -> Result<(), ManifestError> {
            self.observe("partial", report, digest)?;
            self.phase = ManifestPhase::Partial;
            self.reason = Some(reason);
            Ok(())
        }
        fn complete(
            &mut self,
            report: &WavReport,
            digest: DurablePayloadDigest,
        ) -> Result<(), ManifestError> {
            self.observe("complete", report, Some(digest))?;
            self.phase = ManifestPhase::AudioDurable;
            Ok(())
        }
    }

    #[cfg(windows)]
    struct AnchoredTestFixture {
        // Drop the writer and its pinned directory handles before the temp dir.
        writer: JournaledWav<crate::anchored_wav::AnchoredWav>,
        events: std::sync::Arc<std::sync::Mutex<Vec<MemoryJournalEvent>>>,
        directory: PathBuf,
        database: PathBuf,
        manifest_json: Vec<u8>,
        wav_guid_path: PathBuf,
        _temp: tempfile::TempDir,
    }

    #[cfg(windows)]
    fn anchored_test_fixture(fail_checkpoint: bool) -> AnchoredTestFixture {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        fs::create_dir(&directory).unwrap();
        let database = root.join("legacy.db");
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT)")
            .unwrap();
        let manifest = manifest(directory.join("TEST0001.WAV"), "audio-1", 3);
        let manifest_json = serde_json::to_vec(&manifest).unwrap();
        let mut registry = CaptureRegistryV2::open(&database).unwrap();
        let permit = match registry.reserve("request-1", &manifest_json).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("fresh temporary database must issue a new permit"),
        };
        assert_eq!(permit.reservation().manifest_json, manifest_json);
        let paired = permit.create_empty_paired().unwrap();
        let (reservation, file) = paired.into_parts();
        assert_eq!(file.path(), reservation.manifest.wav_path.as_path());
        assert_eq!(file.directory_identity(), &reservation.directory_identity);
        assert_eq!(file.resolved_guid_path().parent(), Some(reservation.resolved_guid_directory.as_path()));
        let wav_guid_path = file.resolved_guid_path().to_owned();
        assert_ne!(wav_guid_path, reservation.manifest.wav_path);
        let wav = WavStore::from_anchored(file, WavSpec {
            sample_rate: reservation.manifest.sample_rate,
            channels: u16::try_from(reservation.manifest.source_channels.len()).unwrap(),
            expected_frames: reservation.manifest.expected_frames,
        }).unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let journal = MemoryOnlyJournal {
            path: directory.join("TEST-ONLY-NO-JOURNAL"),
            wav_guid_path: wav_guid_path.clone(),
            phase: ManifestPhase::Prepared,
            reason: None,
            fail_checkpoint,
            events: events.clone(),
        };
        // Direct field construction is private to this test module; no
        // production constructor accepts an unbound file/journal pair.
        let writer = JournaledWav {
            wav,
            journal: Box::new(journal),
            failure: None,
            finished: false,
            final_command: None,
            timing_recorded: false,
        };
        drop(registry);
        AnchoredTestFixture { writer, events, directory, database, manifest_json, wav_guid_path, _temp: temp }
    }

    #[cfg(windows)]
    #[test]
    fn anchored_permit_moves_single_writer_through_generic_journal_and_matches_scipy() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use sha2::{Digest, Sha256};

        let mut fixture = anchored_test_fixture(false);
        let path = fixture.directory.join("TEST0001.WAV");
        assert_eq!(fixture.writer.report().wav.path, fixture.wav_guid_path);
        assert!(!fixture.writer.report().manifest_path.exists());
        assert!(fs::rename(&fixture.directory, fixture.directory.with_file_name("moved")).is_err());
        assert!(fs::OpenOptions::new().write(true).open(&path).is_err());
        assert!(fs::remove_file(&path).is_err());

        fixture.writer.record_timing(timing(3)).unwrap();
        fixture.writer.append(&[0.25, -0.5]).unwrap();
        assert_eq!(fixture.writer.sync().unwrap().wav.durable_frames, 1);
        fixture.writer.append(&[1.0, -1.0, 0.125, -0.0]).unwrap();
        let report = fixture.writer.finish(FinishMode::Complete, None).unwrap();
        assert_eq!(report.wav.outcome, WavOutcome::Complete);
        assert_eq!(report.wav.durable_frames, 3);
        assert_eq!(report.wav.path, fixture.wav_guid_path);
        assert!(!report.manifest_path.exists()); // memory journal is not durable
        assert_eq!(fixture.writer.finish(FinishMode::Complete, None).unwrap().wav, report.wav);
        assert!(fixture.writer.finish(FinishMode::Partial, None).is_err());

        // scipy.io.wavfile.write(BytesIO(), 48000, float32 stereo frames
        // [[.25, -.5], [1., -1.], [.125, -0.]]) independently yields this.
        const SCIPY_WAV: &[u8] = &[
            0x52,0x49,0x46,0x46,0x4a,0x00,0x00,0x00,0x57,0x41,0x56,0x45,
            0x66,0x6d,0x74,0x20,0x12,0x00,0x00,0x00,0x03,0x00,0x02,0x00,
            0x80,0xbb,0x00,0x00,0x00,0xdc,0x05,0x00,0x08,0x00,0x20,0x00,
            0x00,0x00,0x66,0x61,0x63,0x74,0x04,0x00,0x00,0x00,0x03,0x00,
            0x00,0x00,0x64,0x61,0x74,0x61,0x18,0x00,0x00,0x00,0x00,0x00,
            0x80,0x3e,0x00,0x00,0x00,0xbf,0x00,0x00,0x80,0x3f,0x00,0x00,
            0x80,0xbf,0x00,0x00,0x00,0x3e,0x00,0x00,0x00,0x80,
        ];
        assert_eq!(fs::read(&path).unwrap(), SCIPY_WAV);
        let expected_digest: [u8; 32] = Sha256::digest(&SCIPY_WAV[58..]).into();
        let events = fixture.events.lock().unwrap().clone();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].kind, events[0].frames), ("checkpoint", 1));
        assert_eq!((events[1].kind, events[1].frames), ("complete", 3));
        assert_eq!(events[1].digest.unwrap().sha256, expected_digest);
        assert!(events.iter().all(|event| event.wav_path == fixture.wav_guid_path));

        drop(fixture.writer);
        let mut reopened = CaptureRegistryV2::open(&fixture.database).unwrap();
        assert!(matches!(reopened.reserve("request-1", &fixture.manifest_json).unwrap(),
            ReserveV2Outcome::ExistingV2NeedsRecovery(_)));
        assert_eq!(fs::read(path).unwrap(), SCIPY_WAV);
    }

    #[cfg(windows)]
    #[test]
    fn anchored_journal_failure_keeps_partial_wav_and_does_not_report_complete() {
        let mut fixture = anchored_test_fixture(true);
        let path = fixture.directory.join("TEST0001.WAV");
        fixture.writer.record_timing(timing(3)).unwrap();
        fixture.writer.append(&[0.25, -0.5, 1.0, -1.0]).unwrap();
        let error = fixture.writer.sync().unwrap_err();
        assert_eq!(error.wav_path.as_ref(), Some(&fixture.wav_guid_path));
        let report = error.report.unwrap();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.wav.durable_frames, 2);
        assert!(!report.audio_complete);
        assert!(!report.manifest_path.exists());
        assert!(fixture.writer.append(&[0.125, -0.0]).is_err());
        let events = fixture.events.lock().unwrap().clone();
        assert_eq!(events.iter().map(|event| event.kind).collect::<Vec<_>>(), ["checkpoint", "partial"]);
        drop(fixture.writer);
        let retained = fs::read(path).unwrap();
        assert_eq!(retained.len(), 58 + 2 * 2 * 4);
        assert_eq!(&retained[0..4], b"RIFF");
        assert_eq!(&retained[58..62], &0.25_f32.to_le_bytes());
    }

    #[test]
    fn real_capture_float_survives_checkpoint_and_finalization() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("float-timing.wav");
        let mut writer =
            JournaledWav::create_new(&directory, manifest(path, "float-timing", 3)).unwrap();
        let mut bounds = timing(3);
        bounds.requested_monotonic_seconds = 0.0383412;
        bounds.attach_monotonic_seconds = 0.052151499999999996;
        bounds.timing_quality = TimingQuality::EstimatedLateStart;
        writer.record_timing(bounds).unwrap();
        writer.append(&[0.25; 6]).unwrap();
        assert_eq!(writer.sync().unwrap().wav.durable_frames, 3);
        let report = writer.finish(FinishMode::Complete, None).unwrap();
        assert!(report.audio_complete);
        let path = report.manifest_path.clone();
        drop(writer);
        let restored = ManifestStore::open(&path).unwrap();
        assert_eq!(
            restored
                .snapshot()
                .timing
                .unwrap()
                .bounds
                .attach_monotonic_seconds
                .to_bits(),
            bounds.attach_monotonic_seconds.to_bits()
        );
    }

    struct FaultJournal {
        inner: Box<dyn Journal>,
        fail_checkpoint: bool,
        fail_complete: bool,
        fail_partial: bool,
        fail_timing: bool,
    }
    impl Journal for FaultJournal {
        fn path(&self) -> &Path {
            self.inner.path()
        }
        fn phase(&self) -> ManifestPhase {
            self.inner.phase()
        }
        fn reason(&self) -> Option<&str> {
            self.inner.reason()
        }
        fn record_timing(&mut self, bounds: CaptureBounds) -> Result<(), ManifestError> {
            if self.fail_timing {
                Err(ManifestError::Io("injected timing failure".into()))
            } else {
                self.inner.record_timing(bounds)
            }
        }
        fn record_candidate_timing(
            &mut self,
            bounds: CaptureBounds,
            generation: u64,
        ) -> Result<(), ManifestError> {
            if self.fail_timing {
                Err(ManifestError::Io(
                    "injected candidate timing failure".into(),
                ))
            } else {
                self.inner.record_candidate_timing(bounds, generation)
            }
        }
        fn checkpoint(
            &mut self,
            report: &WavReport,
            digest: DurablePayloadDigest,
        ) -> Result<(), ManifestError> {
            if self.fail_checkpoint {
                Err(ManifestError::Io("injected checkpoint failure".into()))
            } else {
                self.inner.checkpoint(report, digest)
            }
        }
        fn partial(
            &mut self,
            report: &WavReport,
            reason: String,
            digest: Option<DurablePayloadDigest>,
        ) -> Result<(), ManifestError> {
            if self.fail_partial {
                Err(ManifestError::Io("injected partial failure".into()))
            } else {
                self.inner.partial(report, reason, digest)
            }
        }
        fn failed(&mut self, report: &WavReport, reason: String) -> Result<(), ManifestError> {
            if self.fail_partial {
                Err(ManifestError::Io("injected partial failure".into()))
            } else {
                self.inner.failed(report, reason)
            }
        }
        fn complete(
            &mut self,
            report: &WavReport,
            digest: DurablePayloadDigest,
        ) -> Result<(), ManifestError> {
            if self.fail_complete {
                Err(ManifestError::Io("injected completion failure".into()))
            } else {
                self.inner.complete(report, digest)
            }
        }
    }

    fn fault_wrapper(writer: &mut JournaledWav, checkpoint: bool, complete: bool, partial: bool) {
        let inner = std::mem::replace(&mut writer.journal, Box::new(UnreachableJournal));
        writer.journal = Box::new(FaultJournal {
            inner,
            fail_checkpoint: checkpoint,
            fail_complete: complete,
            fail_partial: partial,
            fail_timing: false,
        });
    }

    #[test]
    fn candidate_envelope_never_completes_after_checkpoint_or_terminal_journal_failure() {
        use crate::candidate_coverage::CandidateCoverage;
        use crate::pretrigger_alignment::CandidateRange;
        use crate::pretrigger_ring::GenerationTrigger;
        use crate::qpc_alignment::TriggerQpc;

        for fail_checkpoint in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let directory = fs::canonicalize(temp.path()).unwrap();
            let plan = CandidateCoverage::new(
                CandidateRange {
                    earliest: 0,
                    latest: 2,
                    sample_rate: 48_000,
                    assumed_errors: None,
                    max_adjacent_error_ns: 100,
                    trigger: GenerationTrigger {
                        generation: 7,
                        qpc: TriggerQpc::new(10, 10_000_000).unwrap(),
                    },
                },
                1,
            )
            .unwrap();
            let prepared = manifest(directory.join("candidate.wav"), "candidate", 3)
                .with_candidate_coverage(&plan, None)
                .unwrap();
            let mut writer = JournaledWav::create_new(&directory, prepared).unwrap();
            let bounds = CaptureBounds {
                requested_monotonic_seconds: 0.0,
                attach_sample: 0,
                attach_monotonic_seconds: 0.0,
                timing_quality: TimingQuality::UnverifiedCaptureClock,
                warmup_frames: 2_400,
                target_frames: 3,
                retained_start: 2_400,
                retained_end: 2_403,
            };
            writer.record_candidate_timing(bounds, 7).unwrap();
            fault_wrapper(&mut writer, fail_checkpoint, !fail_checkpoint, false);
            writer.append(&[0.25; 6]).unwrap();
            let failure = if fail_checkpoint {
                writer.sync()
            } else {
                writer.finish(FinishMode::Complete, None)
            };
            assert!(failure.is_err());
            let report = writer.report();
            assert!(!report.audio_complete && !report.envelope_durable);
            assert!(report.wav.path.exists() && report.manifest_path.exists());
            let path = report.manifest_path.clone();
            drop(writer);
            let recovered = ManifestStore::open(&path).unwrap();
            assert_eq!(recovered.snapshot().phase, ManifestPhase::Partial);
            assert!(!recovered.snapshot().audio_complete);
        }
    }

    struct UnreachableJournal;
    impl Journal for UnreachableJournal {
        fn path(&self) -> &Path {
            unreachable!()
        }
        fn phase(&self) -> ManifestPhase {
            unreachable!()
        }
        fn reason(&self) -> Option<&str> {
            unreachable!()
        }
        fn record_timing(&mut self, _: CaptureBounds) -> Result<(), ManifestError> {
            unreachable!()
        }
        fn checkpoint(
            &mut self,
            _: &WavReport,
            _: DurablePayloadDigest,
        ) -> Result<(), ManifestError> {
            unreachable!()
        }
        fn partial(
            &mut self,
            _: &WavReport,
            _: String,
            _: Option<DurablePayloadDigest>,
        ) -> Result<(), ManifestError> {
            unreachable!()
        }
        fn complete(
            &mut self,
            _: &WavReport,
            _: DurablePayloadDigest,
        ) -> Result<(), ManifestError> {
            unreachable!()
        }
    }

    #[test]
    fn manifest_precedes_first_sample_and_each_sync_precedes_progress() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("first.wav");
        let mut writer =
            JournaledWav::create_new(&directory, manifest(path.clone(), "one", 3)).unwrap();
        let journal_path = writer.report().manifest_path;
        assert_eq!(read_manifest(&journal_path).phase, ManifestPhase::Prepared);
        assert_eq!(fs::metadata(&path).unwrap().len(), 58);
        writer.record_timing(timing(3)).unwrap();
        assert_eq!(
            read_manifest(&journal_path).timing.unwrap().bounds,
            timing(3)
        );
        writer.append(&[1.0, -1.0, 0.5, -0.5]).unwrap();
        assert_eq!(read_manifest(&journal_path).durable_frames, 0);
        let progress = writer.sync().unwrap();
        assert_eq!(progress.wav.durable_frames, 2);
        assert_eq!(read_manifest(&journal_path).durable_frames, 2);
        assert_eq!(
            read_manifest(&journal_path).payload_digest.unwrap().frames,
            2
        );
        assert_eq!(read_manifest(&journal_path).phase, ManifestPhase::Capturing);
        writer.append(&[0.25, -0.25]).unwrap();
        let done = writer.finish(FinishMode::Complete, None).unwrap();
        assert!(done.audio_complete);
        assert_eq!(done.published_phase, ManifestPhase::AudioDurable);
        assert_eq!(read_manifest(&journal_path).durable_frames, 3);
        drop(writer);
        let saved_digest = read_manifest(&journal_path).payload_digest.unwrap();
        let mut file = File::open(&path).unwrap();
        let (info, actual_hash) =
            crate::wav_validation::validate_wav_and_hash(&mut file, 48_000).unwrap();
        assert_eq!(
            (saved_digest.frames, saved_digest.sha256),
            (info.frames, actual_hash)
        );
        assert_eq!(
            ManifestStore::open(&journal_path).unwrap().snapshot().phase,
            ManifestPhase::AudioDurable
        );
    }

    #[test]
    fn manifest_creation_failure_keeps_new_empty_wav_and_reports_path() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let invalid_dir = directory.join("not-a-directory");
        fs::write(&invalid_dir, b"existing").unwrap();
        let wav_path = directory.join("retained.wav");
        let error =
            match JournaledWav::create_new(&invalid_dir, manifest(wav_path.clone(), "one", 2)) {
                Ok(_) => panic!("manifest must fail"),
                Err(error) => error,
            };
        assert_eq!(error.wav_path, Some(wav_path.clone()));
        assert_eq!(fs::metadata(wav_path).unwrap().len(), 58);
        assert_eq!(fs::read(invalid_dir).unwrap(), b"existing");
    }

    #[test]
    fn conflicting_manifest_or_wav_never_overwrites_existing_content() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let existing = directory.join("existing.wav");
        fs::write(&existing, b"original").unwrap();
        let error =
            match JournaledWav::create_new(&directory, manifest(existing.clone(), "other", 1)) {
                Ok(_) => panic!("existing WAV must not be replaced"),
                Err(error) => error,
            };
        assert_eq!(error.wav_path, None);
        assert_eq!(fs::read(existing).unwrap(), b"original");
        let first =
            JournaledWav::create_new(&directory, manifest(directory.join("a.wav"), "shared", 1))
                .unwrap();
        let second_path = directory.join("b.wav");
        let error = match JournaledWav::create_new(
            &directory,
            manifest(second_path.clone(), "shared", 1),
        ) {
            Ok(_) => panic!("existing manifest must not be replaced"),
            Err(error) => error,
        };
        assert_eq!(error.wav_path, Some(second_path.clone()));
        assert_eq!(fs::metadata(second_path).unwrap().len(), 58);
        assert_eq!(
            read_manifest(first.journal.path()).wav_path,
            directory.join("a.wav")
        );
    }

    #[test]
    fn manifest_checkpoint_failure_freezes_and_keeps_synced_partial_wav() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer =
            JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 3))
                .unwrap();
        writer.record_timing(timing(3)).unwrap();
        writer.append(&[0.5, -0.5]).unwrap();
        fault_wrapper(&mut writer, true, false, false);
        let error = writer.sync().unwrap_err();
        let report = error.report.unwrap();
        assert!(!report.audio_complete);
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.wav.durable_frames, 1);
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert!(report.wav.path.is_file());
        assert!(writer.append(&[1.0, 1.0]).is_err());
    }

    #[test]
    fn failed_append_does_not_erase_or_advance_the_published_wav_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let path = directory.join("audio.wav");
        let mut writer = JournaledWav::create_new(&directory, manifest(path.clone(), "one", 3)).unwrap();
        writer.record_timing(timing(3)).unwrap();
        writer.append(&[0.25, -0.5]).unwrap();
        writer.sync().unwrap();
        let checkpoint = read_manifest(writer.journal.path());
        assert_eq!(checkpoint.durable_frames, 1);
        let digest = checkpoint.payload_digest.expect("first checkpoint has a digest");
        writer.append(&[0.75, -1.0]).unwrap();
        assert!(writer.append(&[1.0]).is_err()); // malformed frame latches WAV failure
        let report = writer.report();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.wav.durable_frames, 2); // best-effort finalization only
        assert!(report.failure.is_some() && !report.audio_complete);
        let saved = read_manifest(writer.journal.path());
        assert_eq!(saved.phase, ManifestPhase::Partial);
        assert_eq!(saved.payload_digest, Some(digest));
        assert_eq!((saved.received_frames, saved.written_frames, saved.durable_frames),
            (checkpoint.received_frames, checkpoint.written_frames, checkpoint.durable_frames));
        assert!(saved.failure.as_deref().is_some_and(|message| message.contains("WAV append failed")));
        assert!(crate::capture_manifest::validate_recorded_wav_header(&saved).is_err(),
            "a newer physical header must not be mistaken for the old checkpoint");
        let manifest_path = writer.journal.path().to_owned();
        drop(writer);
        let reopened = ManifestStore::open(&manifest_path).unwrap();
        assert_eq!(reopened.snapshot().payload_digest, Some(digest));
        assert_eq!(reopened.snapshot().phase, ManifestPhase::Partial);
    }

    #[cfg(windows)]
    #[test]
    fn raw_handoff_checks_positive_normal_partial_on_the_original_files() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use std::io::{Seek, SeekFrom, Write};
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        fs::create_dir(&directory).unwrap();
        let database = root.join("legacy.db");
        rusqlite::Connection::open(&database).unwrap().execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT)",
        ).unwrap();
        let source = manifest(directory.join("PART0001.WAV"), "partial-audio", 3);
        let mut registry = CaptureRegistryV2::open(&database).unwrap();
        let permit = match registry.reserve("partial-request", &serde_json::to_vec(&source).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected a fresh reservation"),
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.record_timing(timing(3)).unwrap();
        writer.append(&[0.25, -0.5]).unwrap();
        let mut owner = ReservedCaptureFinalizer::from_writer(writer);
        assert!(owner.verify_normal_partial_for_raw_handoff().is_err(), "recording writer is not terminal");
        assert!(owner.verify_diagnostic_retired_wav().is_err());
        assert!(owner.verify_diagnostic_failed_checkpoint().is_err());
        assert!(owner.verify_normal_partial_live_prefix(0, 1, &mut Vec::new()).is_err());
        let report = owner.writer.finish(FinishMode::Partial, Some("source input failed")).unwrap();
        assert_eq!(report.wav.durable_frames, 1);
        assert!(!report.audio_complete && report.failure.is_some());
        let wav_path = report.wav.path.clone();
        let manifest_path = report.manifest_path.clone();
        let original_wav = fs::read(&wav_path).unwrap();
        let original_manifest = fs::read(&manifest_path).unwrap();
        assert_eq!(owner.verify_normal_partial_for_raw_handoff().unwrap(), 1);
        assert_eq!(owner.verify_diagnostic_retired_wav().unwrap(), 1);
        assert!(owner.verify_diagnostic_failed_checkpoint().is_err(),
            "normal Partial is not a returned writer failure");
        assert!(!owner.is_audio_complete());
        assert!(owner.approve_timing().is_err());
        let expected: Vec<u8> = [0.25f32, -0.5]
            .into_iter().flat_map(|sample| sample.to_bits().to_le_bytes()).collect();
        let mut overlap = Vec::new();
        assert_eq!(owner.verify_normal_partial_live_prefix(0, 2, &mut overlap).unwrap(), 1);
        assert_eq!(overlap, expected);
        let mut routed = Vec::new();
        assert_eq!(owner.verify_live_prefix(0, 2, &mut routed).unwrap(), 1);
        assert_eq!(routed, expected);
        let mut no_overlap = Vec::new();
        assert_eq!(owner.verify_normal_partial_live_prefix(1, 2, &mut no_overlap).unwrap(), 1);
        assert!(no_overlap.is_empty());
        for (start, end) in [(2, 2), (0, 0), (0, 4)] {
            let mut rejected = Vec::new();
            assert!(owner.verify_normal_partial_live_prefix(start, end, &mut rejected).is_err());
            assert!(rejected.is_empty());
        }
        struct ExpectedBytes<'a> { expected: &'a [u8], position: usize }
        impl Write for ExpectedBytes<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let end = self.position.checked_add(bytes.len()).ok_or_else(||
                    std::io::Error::other("comparison overflow"))?;
                if self.expected.get(self.position..end) != Some(bytes) {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "overlap differs"));
                }
                self.position = end;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut matching = ExpectedBytes { expected: &expected, position: 0 };
        assert_eq!(owner.verify_normal_partial_live_prefix(0, 1, &mut matching).unwrap(), 1);
        assert_eq!(matching.position, expected.len());
        let mut wrong_bytes = expected.clone();
        wrong_bytes[0] ^= 1;
        let mut wrong = ExpectedBytes { expected: &wrong_bytes, position: 0 };
        assert!(owner.verify_normal_partial_live_prefix(0, 1, &mut wrong).is_err());
        let mut wrong = ExpectedBytes { expected: &wrong_bytes, position: 0 };
        assert!(owner.verify_live_prefix(0, 1, &mut wrong).is_err(),
            "a failed normal overlap must not fall back to the failed-writer route");
        assert_eq!(fs::read(&wav_path).unwrap(), original_wav);
        assert_eq!(fs::read(&manifest_path).unwrap(), original_manifest);

        // A writer with access to the journal prevents a read-only pinned
        // checkpoint from being acquired; it is never considered verified.
        let conflicting = fs::OpenOptions::new().read(true).write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&manifest_path).unwrap();
        assert!(owner.verify_normal_partial_for_raw_handoff().is_err());
        drop(conflicting);
        assert_eq!(owner.verify_normal_partial_for_raw_handoff().unwrap(), 1);

        // The check reads the bound WAV itself, rather than trusting counters.
        let wav = owner.writer.wav.anchored_file();
        wav.seek(SeekFrom::Start(source.header_bytes)).unwrap();
        wav.write_all(&[original_wav[source.header_bytes as usize] ^ 1]).unwrap();
        wav.sync_all().unwrap();
        assert!(owner.verify_normal_partial_for_raw_handoff().is_err());
        assert!(owner.verify_diagnostic_retired_wav().is_err());
        assert!(owner.verify_normal_partial_live_prefix(0, 1, &mut Vec::new()).is_err());
        let wav = owner.writer.wav.anchored_file();
        wav.seek(SeekFrom::Start(source.header_bytes)).unwrap();
        wav.write_all(&original_wav[source.header_bytes as usize..source.header_bytes as usize + 1]).unwrap();
        wav.sync_all().unwrap();
        assert_eq!(owner.verify_normal_partial_for_raw_handoff().unwrap(), 1);

        // A valid zero-frame source-failure checkpoint is separate evidence,
        // never a positive prefix for this handoff.
        let mut empty_source = manifest(directory.join("PART0002.WAV"), "empty-audio", 3);
        empty_source.run_id = "empty-run".into();
        let empty_permit = match registry.reserve("empty-request", &serde_json::to_vec(&empty_source).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected a fresh reservation"),
        };
        let empty = JournaledWav::create_reserved(empty_permit).unwrap();
        let mut empty_owner = ReservedCaptureFinalizer::from_writer(empty);
        assert!(empty_owner.verify_empty_partial_for_raw_handoff().is_err(),
            "an unfinalized empty writer is not terminal evidence");
        empty_owner.writer.finish(FinishMode::Partial, Some("source input failed before first frame")).unwrap();
        assert!(empty_owner.verify_normal_partial_for_raw_handoff().is_err());
        assert_eq!(empty_owner.verify_empty_partial_for_raw_handoff().unwrap(), 0);
        assert_eq!(empty_owner.verify_diagnostic_retired_wav().unwrap(), 0);
        assert!(!empty_owner.is_audio_complete());
        let empty_manifest_path = empty_owner.report().manifest_path;
        let conflicting = fs::OpenOptions::new().read(true).write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&empty_manifest_path).unwrap();
        assert!(empty_owner.verify_empty_partial_for_raw_handoff().is_err());
        drop(conflicting);
        assert_eq!(empty_owner.verify_empty_partial_for_raw_handoff().unwrap(), 0);
        let empty_wav = empty_owner.writer.wav.anchored_file();
        empty_wav.seek(SeekFrom::End(0)).unwrap();
        empty_wav.write_all(&[0]).unwrap();
        empty_wav.sync_all().unwrap();
        assert!(empty_owner.verify_empty_partial_for_raw_handoff().is_err(),
            "an extra physical byte must not be accepted as an empty WAV");
        assert!(empty_owner.verify_diagnostic_retired_wav().is_err());

        let mut operator_source = manifest(directory.join("PART0004.WAV"), "operator-audio", 3);
        operator_source.run_id = "operator-run".into();
        let operator_permit = match registry.reserve("operator-request", &serde_json::to_vec(&operator_source).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected a fresh reservation"),
        };
        let mut operator = JournaledWav::create_reserved(operator_permit).unwrap();
        operator.finish_operator_partial("operator stopped").unwrap();
        let mut operator_owner = ReservedCaptureFinalizer::from_writer(operator);
        assert!(operator_owner.verify_empty_partial_for_raw_handoff().is_err(),
            "operator-stop finalization cannot be promoted to raw-fault handoff");
        assert!(operator_owner.verify_diagnostic_retired_wav().is_err());

        let mut failed_source = manifest(directory.join("PART0005.WAV"), "failed-audio", 3);
        failed_source.run_id = "failed-run".into();
        let failed_permit = match registry.reserve("failed-request", &serde_json::to_vec(&failed_source).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected a fresh reservation"),
        };
        let mut failed = JournaledWav::create_reserved(failed_permit).unwrap();
        assert!(failed.append(&[0.25, -0.5]).is_err(), "timing was never recorded");
        let mut failed_owner = ReservedCaptureFinalizer::from_writer(failed);
        assert!(failed_owner.verify_empty_partial_for_raw_handoff().is_err(),
            "a writer failure is not a normal empty Partial");
        assert!(failed_owner.verify_diagnostic_retired_wav().is_err());
        assert!(failed_owner.verify_diagnostic_failed_checkpoint().is_err(),
            "a failed zero-frame writer has no positive published checkpoint");
    }

    #[cfg(windows)]
    #[test]
    fn empty_rf64_raw_handoff_requires_exact_header_and_length() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use std::io::{Seek, SeekFrom, Write};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        fs::create_dir(&directory).unwrap();
        let database = root.join("legacy.db");
        rusqlite::Connection::open(&database).unwrap().execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT)",
        ).unwrap();
        let frames = (u64::from(u32::MAX) / 8) + 1;
        let source = manifest(directory.join("EMPTY064.WAV"), "empty-rf64", frames);
        assert_eq!(source.container, crate::capture_manifest::ManifestContainer::Rf64);
        let mut registry = CaptureRegistryV2::open(&database).unwrap();
        let permit = match registry.reserve("empty-rf64-request", &serde_json::to_vec(&source).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected a fresh reservation"),
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.finish(FinishMode::Partial, Some("source input failed before first frame")).unwrap();
        let mut owner = ReservedCaptureFinalizer::from_writer(writer);
        assert_eq!(owner.verify_empty_partial_for_raw_handoff().unwrap(), 0);
        let wav = owner.writer.wav.anchored_file();
        wav.seek(SeekFrom::End(0)).unwrap();
        wav.write_all(&[0]).unwrap();
        wav.sync_all().unwrap();
        assert!(owner.verify_empty_partial_for_raw_handoff().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn normal_partial_overlap_checks_rf64_header_without_large_allocation() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use std::io::{Seek, SeekFrom, Write};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        fs::create_dir(&directory).unwrap();
        let database = root.join("legacy.db");
        rusqlite::Connection::open(&database).unwrap().execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT)",
        ).unwrap();
        // The target selects RF64, but this partial fixture writes only one
        // frame; no large file or large memory allocation is needed.
        let frames = (u64::from(u32::MAX) / 8) + 1;
        let source = manifest(directory.join("RF640001.WAV"), "rf64-audio", frames);
        assert_eq!(source.container, crate::capture_manifest::ManifestContainer::Rf64);
        let mut registry = CaptureRegistryV2::open(&database).unwrap();
        let permit = match registry.reserve("rf64-request", &serde_json::to_vec(&source).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected a fresh reservation"),
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.record_timing(timing(frames)).unwrap();
        writer.append(&[0.25, -0.5]).unwrap();
        writer.finish(FinishMode::Partial, Some("source input failed")).unwrap();
        let mut owner = ReservedCaptureFinalizer::from_writer(writer);
        let mut overlap = Vec::new();
        assert_eq!(owner.verify_normal_partial_live_prefix(0, 1, &mut overlap).unwrap(), 1);
        assert_eq!(overlap, [0.25f32, -0.5].into_iter()
            .flat_map(|sample| sample.to_bits().to_le_bytes()).collect::<Vec<_>>());
        assert_eq!(owner.verify_normal_partial_for_raw_handoff().unwrap(), 1);
        let original = fs::read(owner.report().wav.path).unwrap();
        let wav = owner.writer.wav.anchored_file();
        wav.seek(SeekFrom::Start(20)).unwrap();
        wav.write_all(&[original[20] ^ 1]).unwrap();
        wav.sync_all().unwrap();
        let mut rejected = Vec::new();
        assert!(owner.verify_live_prefix(0, 1, &mut rejected).is_err());
        assert!(rejected.is_empty(), "an invalid RF64 header must not forward payload");
        assert!(owner.verify_normal_partial_for_raw_handoff().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn locked_append_retains_original_bound_prefix_for_overlap_and_export() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use std::io::{Seek, SeekFrom, Write};
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, UnlockFileEx, FILE_SHARE_READ, FILE_SHARE_WRITE,
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        fs::create_dir(&directory).unwrap();
        let database = root.join("legacy.db");
        rusqlite::Connection::open(&database).unwrap().execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT)",
        ).unwrap();
        let source_manifest = manifest(directory.join("FAULT001.WAV"), "audio-1", 3);
        let mut registry = CaptureRegistryV2::open(&database).unwrap();
        let permit = match registry.reserve("request-1", &serde_json::to_vec(&source_manifest).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected an exclusive reservation"),
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.record_timing(timing(3)).unwrap();
        let first = [0.25f32, -0.5];
        writer.append(&first).unwrap();
        writer.sync().unwrap();
        let digest = writer.wav.durable_payload_digest().unwrap();
        writer.append(&[0.75, -1.0]).unwrap();

        let wav_path = writer.wav.report().path;
        let lock = fs::OpenOptions::new().read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&wav_path).unwrap();
        let mut region = OVERLAPPED::default();
        let offset = source_manifest.header_bytes + 2 * 8;
        unsafe {
            region.Anonymous.Anonymous.Offset = offset as u32;
            region.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            assert_ne!(LockFileEx(lock.as_raw_handle(), LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0, 8, 0, &mut region), 0, "cannot inject a byte-range write failure");
        }
        let failed = writer.append(&[1.0, -1.0]);
        unsafe { assert_ne!(UnlockFileEx(lock.as_raw_handle(), 0, 8, 0, &mut region), 0); }
        drop(lock);
        assert!(failed.is_err(), "the locked native append must fail");
        let report = writer.report();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert!(!report.audio_complete && report.failure.is_some());
        let manifest_path = report.manifest_path.clone();
        let before_wav = fs::read(&wav_path).unwrap();
        let before_manifest = fs::read(&manifest_path).unwrap();

        let mut owner = ReservedCaptureFinalizer::from_writer(writer);
        assert!(owner.verify_normal_partial_for_raw_handoff().is_err(),
            "a failed writer is not a normally finalized partial");
        assert!(owner.verify_diagnostic_retired_wav().is_err(),
            "the normal retired-WAV route must never accept a writer failure");
        assert_eq!(owner.verify_diagnostic_failed_checkpoint().unwrap(), 1);
        assert!(!owner.is_audio_complete());
        assert!(owner.approve_timing().is_err());
        assert!(owner.verify_normal_partial_live_prefix(0, 2, &mut Vec::new()).is_err());
        let mut overlap = Vec::new();
        assert_eq!(owner.verify_failed_live_prefix(0, 2, &mut overlap).unwrap(), 1);
        assert_eq!(overlap, first.iter().flat_map(|sample| sample.to_bits().to_le_bytes()).collect::<Vec<_>>());
        let mut routed = Vec::new();
        assert_eq!(owner.verify_live_prefix(0, 2, &mut routed).unwrap(), 1);
        assert_eq!(routed, overlap);
        let mut no_overlap = Vec::new();
        assert_eq!(owner.verify_failed_live_prefix(1, 2, &mut no_overlap).unwrap(), 1);
        assert!(no_overlap.is_empty());
        assert!(owner.verify_failed_live_prefix(2, 2, &mut Vec::new()).is_err());
        assert!(owner.verify_failed_live_prefix(0, 0, &mut Vec::new()).is_err());
        assert_eq!(fs::read(&wav_path).unwrap(), before_wav);
        assert_eq!(fs::read(&manifest_path).unwrap(), before_manifest);

        // The manifest must stay pinned throughout the check. A conflicting
        // writer or changed journal cannot be treated as the old checkpoint.
        let conflicting = fs::OpenOptions::new().read(true).write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&manifest_path).unwrap();
        assert!(owner.verify_diagnostic_failed_checkpoint().is_err());
        drop(conflicting);
        fs::write(&manifest_path, b"changed journal").unwrap();
        assert!(owner.verify_diagnostic_failed_checkpoint().is_err());
        fs::write(&manifest_path, &before_manifest).unwrap();
        assert_eq!(owner.verify_diagnostic_failed_checkpoint().unwrap(), 1);

        // Bytes after the published checkpoint are not used as evidence; a
        // changed tail must not change the reported historical frame count.
        let wav = owner.writer.wav.anchored_file();
        let tail = source_manifest.header_bytes + 8;
        wav.seek(SeekFrom::Start(tail)).unwrap();
        wav.write_all(&[before_wav[tail as usize] ^ 1]).unwrap();
        wav.sync_all().unwrap();
        assert_eq!(owner.verify_diagnostic_failed_checkpoint().unwrap(), 1);
        let wav = owner.writer.wav.anchored_file();
        wav.seek(SeekFrom::Start(tail)).unwrap();
        wav.write_all(&before_wav[tail as usize..tail as usize + 1]).unwrap();
        wav.sync_all().unwrap();

        // Altering even one already-confirmed sample must defeat the proof.
        let wav = owner.writer.wav.anchored_file();
        wav.seek(SeekFrom::Start(source_manifest.header_bytes)).unwrap();
        wav.write_all(&[before_wav[source_manifest.header_bytes as usize] ^ 1]).unwrap();
        wav.sync_all().unwrap();
        assert!(owner.verify_failed_live_prefix(0, 2, &mut Vec::new()).is_err());
        assert!(owner.verify_diagnostic_failed_checkpoint().is_err());
        let wav = owner.writer.wav.anchored_file();
        wav.seek(SeekFrom::Start(source_manifest.header_bytes)).unwrap();
        wav.write_all(&before_wav[source_manifest.header_bytes as usize..source_manifest.header_bytes as usize + 1]).unwrap();
        wav.sync_all().unwrap();
        assert_eq!(owner.verify_diagnostic_failed_checkpoint().unwrap(), 1);
        drop(owner);

        let target = root.join("confirmed.wav");
        let exported = ManifestStore::stage_confirmed_prefix(&database, "request-1", digest, &target, || false)
            .unwrap().publish().unwrap();
        assert_eq!(exported.frames, 1);
        assert_eq!(exported.sha256, digest.sha256);
        let exported_bytes = fs::read(&target).unwrap();
        assert_eq!(&exported_bytes[source_manifest.header_bytes as usize..],
            first.iter().flat_map(|sample| sample.to_bits().to_le_bytes()).collect::<Vec<_>>());
        drop(registry);
    }

    #[cfg(windows)]
    #[test]
    fn diagnostic_failed_checkpoint_refuses_best_effort_frames_without_published_digest() {
        use crate::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let database = root.join("legacy.db");
        rusqlite::Connection::open(&database).unwrap().execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT)",
        ).unwrap();
        let source = manifest(root.join("FAULT002.WAV"), "no-checkpoint", 3);
        let mut registry = CaptureRegistryV2::open(&database).unwrap();
        let permit = match registry.reserve("no-checkpoint-request", &serde_json::to_vec(&source).unwrap()).unwrap() {
            ReserveV2Outcome::New(permit) => permit,
            _ => panic!("expected a fresh reservation"),
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer.record_timing(timing(3)).unwrap();
        writer.append(&[0.25, -0.5]).unwrap();
        // This returned failure may finalize and sync a WAV header, but no
        // successful journal checkpoint ever published its payload digest.
        assert!(writer.append(&[1.0]).is_err());
        assert_eq!(writer.report().wav.outcome, WavOutcome::Partial);
        let mut owner = ReservedCaptureFinalizer::from_writer(writer);
        assert!(owner.verify_diagnostic_failed_checkpoint().is_err());
        assert!(!owner.is_audio_complete());
    }

    #[test]
    fn terminal_manifest_failure_cannot_be_reported_as_complete() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer =
            JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 1))
                .unwrap();
        writer.record_timing(timing(1)).unwrap();
        writer.append(&[1.0, -1.0]).unwrap();
        fault_wrapper(&mut writer, false, true, false);
        let error = writer.finish(FinishMode::Complete, None).unwrap_err();
        assert!(error.message.contains(
            "manifest finalization failed: capture manifest I/O: injected completion failure"
        ));
        let report = error.report.unwrap();
        assert!(!report.audio_complete);
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.wav.durable_frames, 1);
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert!(report.wav.path.is_file());
    }

    #[test]
    fn conflicting_finish_cannot_reclassify_an_existing_result() {
        for mode in [FinishMode::Complete, FinishMode::Partial] {
            let temp = tempfile::tempdir().unwrap();
            let directory = fs::canonicalize(temp.path()).unwrap();
            let mut writer = JournaledWav::create_new(
                &directory,
                manifest(directory.join("audio.wav"), "one", 1),
            )
            .unwrap();
            writer.record_timing(timing(1)).unwrap();
            writer.append(&[0.5, -0.5]).unwrap();
            let reason = (mode == FinishMode::Partial).then_some("user stopped");
            let first = writer.finish(mode, reason).unwrap();
            let audio_before = fs::read(&first.wav.path).unwrap();
            let journal_before = fs::read(&first.manifest_path).unwrap();
            let repeat = writer.finish(mode, reason).unwrap();
            assert_eq!(repeat.wav, first.wav);
            assert_eq!(repeat.published_phase, first.published_phase);
            let opposite = if mode == FinishMode::Complete {
                FinishMode::Partial
            } else {
                FinishMode::Complete
            };
            let error = writer.finish(opposite, None).unwrap_err();
            assert!(error.message.contains("conflicting finalization"));
            assert_eq!(fs::read(&first.wav.path).unwrap(), audio_before);
            assert_eq!(fs::read(&first.manifest_path).unwrap(), journal_before);
            assert_eq!(writer.report().published_phase, first.published_phase);
        }
    }

    #[test]
    fn failure_reason_forces_partial_even_if_every_frame_was_received() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer =
            JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 1))
                .unwrap();
        writer.record_timing(timing(1)).unwrap();
        writer.append(&[0.5, -0.5]).unwrap();
        let report = writer
            .finish(FinishMode::Complete, Some("source failed"))
            .unwrap();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert!(!report.audio_complete && !report.envelope_durable);
        assert_eq!(report.failure.as_deref(), Some("source failed"));
        assert!(writer.finish(FinishMode::Complete, None).is_err());
        assert!(writer
            .finish(FinishMode::Partial, Some("source failed"))
            .is_ok());
    }

    #[test]
    fn blank_or_oversized_failure_details_never_report_complete() {
        for reason in ["", "   \n"] {
            let temp = tempfile::tempdir().unwrap();
            let directory = fs::canonicalize(temp.path()).unwrap();
            let mut writer = JournaledWav::create_new(
                &directory,
                manifest(directory.join("audio.wav"), "one", 1),
            )
            .unwrap();
            writer.record_timing(timing(1)).unwrap();
            writer.append(&[0.5, -0.5]).unwrap();
            let report = writer.finish(FinishMode::Complete, Some(reason)).unwrap();
            assert_eq!(report.wav.outcome, WavOutcome::Partial);
            assert_eq!(
                report.failure.as_deref(),
                Some("source failure reason was empty")
            );
            assert!(!report.audio_complete);
        }
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer =
            JournaledWav::create_new(&directory, manifest(directory.join("long.wav"), "long", 1))
                .unwrap();
        writer.record_timing(timing(1)).unwrap();
        writer.append(&[0.5, -0.5]).unwrap();
        let long = "x".repeat(MAX_FINALIZATION_REASON_BYTES + 1);
        let error = writer
            .finish(FinishMode::Complete, Some(&long))
            .unwrap_err();
        assert!(error.message.contains("exceeds 64 KiB"));
        let report = error.report.unwrap();
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert!(!report.audio_complete && report.wav.path.exists());
    }

    #[test]
    fn reason_allocation_failure_latches_partial_and_cannot_be_retried_as_complete() {
        for failing_call in 1..=2 {
            let temp = tempfile::tempdir().unwrap();
            let directory = fs::canonicalize(temp.path()).unwrap();
            let mut writer = JournaledWav::create_new(
                &directory,
                manifest(directory.join("alloc.wav"), "alloc", 1),
            )
            .unwrap();
            writer.record_timing(timing(1)).unwrap();
            writer.append(&[0.5, -0.5]).unwrap();
            let mut calls = 0;
            let error = writer
                .finish_with_reason_copy(FinishMode::Complete, Some("source failed"), false, |value| {
                    calls += 1;
                    if calls == failing_call {
                        Err(())
                    } else {
                        copy_reason(value)
                    }
                })
                .unwrap_err();
            assert!(error.message.contains("cannot retain"));
            let report = error.report.unwrap();
            assert_eq!(report.wav.outcome, WavOutcome::Partial);
            assert_eq!(report.published_phase, ManifestPhase::Partial);
            assert!(!report.audio_complete && report.wav.path.exists());
            assert!(writer.finish(FinishMode::Complete, None).is_err());
        }
    }

    #[test]
    fn source_and_writer_failures_are_both_preserved_with_bounded_details() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer = JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 1)).unwrap();
        writer.record_timing(timing(1)).unwrap();
        assert!(writer.wav.append(&[1.0]).is_err()); // malformed stereo frame latches a WAV fault
        let error = writer.finish(FinishMode::Partial, Some("device invalidated")).unwrap_err();
        assert!(error.message.contains("device invalidated"));
        assert!(error.message.contains("WAV finalization failed"));
        assert!(error.message.contains("complete interleaved frames"));
        let path = error.manifest_path.unwrap();
        drop(writer);
        let journal = ManifestStore::open(&path).unwrap();
        let failure = journal.snapshot().failure.as_deref().unwrap();
        assert!(failure.contains("device invalidated") && failure.contains("WAV finalization failed"));

        let source = "中".repeat(20_000);
        let detail = "故".repeat(20_000);
        let combined = bounded_failure(Some(&source), "WAV finalization failed", &detail);
        assert!(combined.contains("source failure:") && combined.contains("WAV finalization failed:"));
        assert_eq!(combined.matches("[truncated]").count(), 2);
        assert!(combined.len() < 33_000);
    }

    #[test]
    fn source_reason_survives_a_failed_partial_manifest_update() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer = JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 1)).unwrap();
        writer.record_timing(timing(1)).unwrap();
        writer.append(&[0.5, -0.5]).unwrap();
        fault_wrapper(&mut writer, false, false, true);
        let error = writer.finish(FinishMode::Partial, Some("device invalidated")).unwrap_err();
        assert!(error.message.contains("device invalidated"));
        assert!(error.message.contains("injected partial failure"));
        assert!(error.wav_path.unwrap().exists());
        assert!(error.manifest_path.unwrap().exists());
    }

    #[test]
    fn append_failure_and_failed_partial_manifest_preserve_both_paths() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer =
            JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 1))
                .unwrap();
        writer.record_timing(timing(1)).unwrap();
        fault_wrapper(&mut writer, false, false, true);
        let error = writer.append(&[1.0]).unwrap_err(); // incomplete stereo frame
        assert!(error.message.contains("partial manifest update failed"));
        assert!(error.wav_path.unwrap().is_file());
        assert!(error.manifest_path.unwrap().is_file());
        assert!(!error.report.unwrap().audio_complete);
    }

    #[test]
    fn wav_finalization_error_is_latched_and_reported_not_success() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer =
            JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 1))
                .unwrap();
        writer.record_timing(timing(1)).unwrap();
        assert!(writer.wav.append(&[1.0]).is_err()); // simulate an already-latched WAV error
        let error = writer.finish(FinishMode::Complete, None).unwrap_err();
        let report = error.report.unwrap();
        assert!(!report.audio_complete);
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.published_phase, ManifestPhase::Partial);
        assert!(report.failure.unwrap().contains("WAV finalization failed"));
    }

    #[test]
    fn manual_partial_exposes_its_reason_without_claiming_success() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut writer =
            JournaledWav::create_new(&directory, manifest(directory.join("audio.wav"), "one", 3))
                .unwrap();
        writer.record_timing(timing(3)).unwrap();
        writer.append(&[0.5, -0.5]).unwrap();
        let report = writer
            .finish(FinishMode::Partial, Some("user stopped"))
            .unwrap();
        assert!(!report.audio_complete);
        assert_eq!(report.wav.outcome, WavOutcome::Partial);
        assert_eq!(report.failure.as_deref(), Some("user stopped"));
        assert_eq!(report.published_phase, ManifestPhase::Partial);
    }

    #[test]
    fn samples_before_timing_or_failed_timing_write_are_rejected_and_partial() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let mut missing = JournaledWav::create_new(
            &directory,
            manifest(directory.join("missing.wav"), "missing", 1),
        )
        .unwrap();
        let error = missing.append(&[0.5, -0.5]).unwrap_err();
        assert!(error.message.contains("timing"));
        assert_eq!(error.report.unwrap().wav.durable_frames, 0);
        assert_eq!(
            fs::metadata(directory.join("missing.wav")).unwrap().len(),
            58
        );

        let mut failed = JournaledWav::create_new(
            &directory,
            manifest(directory.join("failed.wav"), "failed", 1),
        )
        .unwrap();
        let inner = std::mem::replace(&mut failed.journal, Box::new(UnreachableJournal));
        failed.journal = Box::new(FaultJournal {
            inner,
            fail_checkpoint: false,
            fail_complete: false,
            fail_partial: false,
            fail_timing: true,
        });
        assert!(failed.record_timing(timing(1)).is_err());
        assert!(failed.append(&[0.5, -0.5]).is_err());
        assert_eq!(
            fs::metadata(directory.join("failed.wav")).unwrap().len(),
            58
        );
    }
}
