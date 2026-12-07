//! One explicitly owned, reserved CPAL capture. This is a library building
//! block, not a production recorder, clock certification, or business result.
//!
//! All database and initial file operations occur before `start`. After start,
//! the owning capture thread must pump continuously, including while waiting
//! for an event. A timeout does not consume the session: retain it and its
//! application resource lease until source, writer and recovery ownership are
//! resolved. This type cannot prevent an application from explicitly dropping
//! it; doing so while unresolved abandons in-memory recovery evidence.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio::{frames_for_duration, CaptureFilterPolicy, CaptureId, CaptureSnapshot};
use crate::audio_output::OutputRoute;
use crate::capture_manifest::{CaptureManifest, ManifestError, ManifestPhase, MANIFEST_VERSION};
use crate::capture_pcm_archive::{LivePcmHandoff, RawPcmHandoff, UnknownCaptureCustody};
use crate::capture_registry_v2::{
    CaptureRegistryV2, LegacyReservation, NewCapturePermitV2, RegistryV2Error, ReservationV2,
    ReserveV2Outcome,
};
use crate::capture_worker::{
    BoundReservedHistory, CaptureEvent, CpalCaptureWorker, DiagnosticProjectedRecovery, EmptySourceRetirement, LiveMonitorControl,
    LiveMonitorReceiver, LiveMonitorSender, LivePreviewSender, LiveRecovery, PreparedReservedCapture, PreparedReservedCreateError,
    PreparedReservedHistory, PreparedReservedRequestError, PretriggerError, PretriggerObservation,
    PretriggerOptions, RecoveryInventory, ReservedCaptureOwner, ReservedHistoryError, RetiredUnknownWriter,
    ShutdownReport, SourceRecoveryStatus, UnknownReservedCapture,
};
#[doc(hidden)]
pub use crate::capture_worker::{RawBatchOwnerQuality, RawRecoveryBatch, ReservedLiveRecoverySnapshot};
use crate::cpal_input::{HostKind, InputConfig};
use crate::journaled_wav::{JournaledReport, ReservedCaptureFinalizer};
use crate::stream_generation_registry::{
    GenerationRegistryError, GenerationReservation, GenerationReserveOutcome, NewStreamGeneration,
    StreamGenerationRegistry,
};

/// Immutable inputs for a single attempt. The caller must serialize this
/// attempt against older processes and resource changes. `request_id` must
/// remain the same if the outcome of any reservation is uncertain.
#[derive(Debug)]
pub struct ReservedCaptureSessionInput {
    pub input: InputConfig,
    /// Frozen DSP policy, independent of the native input format.
    pub filter_policy: CaptureFilterPolicy,
    pub database_path: PathBuf,
    pub request_id: String,
    pub manifest_json: Vec<u8>,
    pub duration_seconds: f64,
    pub channels: Vec<usize>,
    pub writer_queue_capacity: usize,
}

/// The complete failed attempt is retained for inspection. In particular a
/// `Writer` error owns the exact worker, registry and possibly live permit or
/// file evidence; do not discard it until the effects have been reconciled.
/// Its private fields prevent replacing the original worker or permit.
/// ```compile_fail
/// use jingchen_backend::reserved_capture_session::{PreparationFailure, PreparationFailureCause, ReservedCaptureSessionInput};
/// fn forge(request: ReservedCaptureSessionInput, cause: PreparationFailureCause) {
///     let _ = PreparationFailure { request, generation: None, cause, unstarted: None, retained: None, retirement_stop_report: None };
/// }
/// ```
#[must_use = "retain a preparation failure until any possible effects are reconciled"]
pub struct PreparationFailure {
    request: ReservedCaptureSessionInput,
    generation: Option<GenerationReservation>,
    cause: PreparationFailureCause,
    /// Exact source returned by open; kept even when reservation fails before
    /// the source generation can be assigned. Never exposed for mutation.
    unstarted: Option<UnstartedOwner>,
    /// Keeps owners still held by the preparation state, including a writer
    /// already returned by its constructor. A consuming call can unwind with
    /// its own local values, leaving the result unknown.
    retained: Option<PreparationState>,
    retirement_stop_report: Option<crate::cpal_input::StopReport>,
}

struct UnstartedOwner {
    worker: CpalCaptureWorker,
    /// None means generation binding was never confirmed; even a successful
    /// database generation reservation does not change this until set succeeds.
    bound_generation: Option<u64>,
}

/// One unwind boundary owns every object that can be retained between
/// preparation phases. Options are taken only at the actual consuming call.
struct PreparationState {
    phase: &'static str,
    worker: Option<CpalCaptureWorker>,
    generation: Option<GenerationReservation>,
    bound_generation: Option<u64>,
    generation_registry: Option<StreamGenerationRegistry>,
    generation_permit: Option<NewStreamGeneration>,
    registry: Option<CaptureRegistryV2>,
    permit: Option<NewCapturePermitV2>,
    reservation_fingerprint: Option<[u8; 32]>,
    owner: Option<ReservedCaptureOwner>,
    prepared: Option<PreparedReservedCapture>,
    history: Option<PreparedReservedHistory>,
}

impl PreparationState {
    fn new(worker: CpalCaptureWorker) -> Self {
        Self { phase: "opened source", worker: Some(worker), generation: None,
            bound_generation: None, generation_registry: None, generation_permit: None,
            registry: None, permit: None, reservation_fingerprint: None,
            owner: None, prepared: None, history: None }
    }

    fn has_unsettled_writer_owner(&self) -> bool {
        self.generation_permit.is_some() || self.permit.is_some() || self.owner.is_some()
            || self.prepared.is_some() || self.history.is_some()
    }

    /// State remains outside the single unwind boundary. An entry is removed
    /// only when the next operation consumes it; an unwound operation can
    /// have had side effects and is never classified as safely unstarted.
    fn prepare(
        &mut self,
        request: &ReservedCaptureSessionInput,
        options: Option<PretriggerOptions>,
    ) -> Result<(), PreparationFailureCause> {
        self.phase = "generation open";
        self.generation_registry = Some(StreamGenerationRegistry::open(&request.database_path)
            .map_err(PreparationFailureCause::Generation)?);
        self.phase = "generation reservation";
        #[cfg(test)]
        inject_preparation_panic("generation-reserve");
        match self.generation_registry.as_mut().expect("generation registry present")
            .reserve(&request.request_id).map_err(PreparationFailureCause::Generation)? {
            GenerationReserveOutcome::New(permit) => self.generation_permit = Some(permit),
            GenerationReserveOutcome::ExistingNeedsInspection(existing) => {
                return Err(PreparationFailureCause::ExistingGeneration(existing));
            }
        }
        self.phase = "generation snapshot";
        #[cfg(test)]
        inject_preparation_panic("after-generation-reserve");
        self.generation = Some(self.generation_permit.as_ref().expect("generation permit present")
            .reservation().clone());
        self.phase = "source generation binding";
        let generation = self.generation_permit.take().expect("generation permit present")
            .into_generation().get();
        self.worker.as_mut().expect("source owner present").set_stream_generation(generation)
            .map_err(PreparationFailureCause::Source)?;
        #[cfg(test)]
        inject_preparation_panic("after-binding-before-record");
        self.bound_generation = Some(generation);
        self.phase = "generation registry release";
        drop(self.generation_registry.take());

        if let Some(options) = options {
            self.phase = "pretrigger setup";
            let worker = self.worker.as_mut().expect("source owner present");
            worker.set_keep_stream_open(true).and_then(|_| worker.enable_pretrigger(options))
                .map_err(PreparationFailureCause::Source)?;
        }
        self.phase = "capture registry open";
        self.registry = Some(CaptureRegistryV2::open(&request.database_path)
            .map_err(PreparationFailureCause::Registry)?);
        self.phase = "capture reservation";
        match self.registry.as_mut().expect("capture registry present")
            .reserve(&request.request_id, &request.manifest_json)
            .map_err(PreparationFailureCause::Registry)? {
            ReserveV2Outcome::New(permit) => self.permit = Some(permit),
            ReserveV2Outcome::ExistingV1NeedsRecovery(existing) => {
                return Err(PreparationFailureCause::ExistingV1(existing));
            }
            ReserveV2Outcome::ExistingV2NeedsRecovery(existing) => {
                return Err(PreparationFailureCause::ExistingV2(existing));
            }
        }
        self.phase = "reservation fingerprint";
        let fingerprint = reservation_fingerprint(self.permit.as_ref()
            .expect("capture permit present").reservation());
        self.reservation_fingerprint = Some(match fingerprint {
            Ok(value) => value,
            Err(error) => return Err(PreparationFailureCause::PreparedOwner {
                reason: format!("cannot fingerprint the capture reservation: {error}"),
                permit: self.permit.take().expect("capture permit present"),
                registry: self.registry.take().expect("capture registry present"),
            }),
        });
        self.phase = "reserved owner";
        #[cfg(test)]
        inject_preparation_panic("after-capture-reserve");
        match self.worker.as_ref().expect("source owner present").reserved_capture_owner() {
            Ok(owner) => self.owner = Some(owner),
            Err(reason) => return Err(PreparationFailureCause::PreparedOwner {
                reason,
                permit: self.permit.take().expect("capture permit present"),
                registry: self.registry.take().expect("capture registry present"),
            }),
        }
        self.phase = "reserved writer creation";
        #[cfg(test)]
        inject_preparation_panic("writer-create");
        let owner = self.owner.take().expect("reserved owner present");
        #[cfg(test)]
        inject_preparation_panic("writer-partial-move");
        let permit = self.permit.take().expect("capture permit present");
        match PreparedReservedCapture::create(owner, permit) {
            Ok(prepared) => self.prepared = Some(prepared),
            Err(error) => return Err(PreparationFailureCause::Writer {
                error, registry: self.registry.take().expect("capture registry present"),
            }),
        }
        self.phase = "writer prepared";
        #[cfg(test)]
        inject_preparation_panic("after-writer");
        if options.is_some() {
            self.phase = "history preparation";
            let history = self.worker.as_mut().expect("source owner present")
                .prepare_reserved_history(request.duration_seconds, request.channels.clone(),
                    self.prepared.as_ref().expect("prepared writer present"));
            match history {
                Ok(history) => self.history = Some(history),
                Err(reason) => return Err(PreparationFailureCause::HistoryPreparation {
                    reason,
                    prepared: self.prepared.take().expect("prepared writer present"),
                    registry: self.registry.take().expect("capture registry present"),
                }),
            }
        }
        self.phase = "ready";
        Ok(())
    }
}

pub enum PreparationFailureCause {
    Invalid(String),
    Source(String),
    Generation(GenerationRegistryError),
    ExistingGeneration(GenerationReservation),
    Registry(RegistryV2Error),
    ExistingV1(LegacyReservation),
    ExistingV2(ReservationV2),
    PreparedOwner {
        reason: String,
        permit: NewCapturePermitV2,
        registry: CaptureRegistryV2,
    },
    Writer {
        error: PreparedReservedCreateError,
        registry: CaptureRegistryV2,
    },
    HistoryPreparation {
        reason: PretriggerError,
        prepared: PreparedReservedCapture,
        registry: CaptureRegistryV2,
    },
    /// A panic may have interrupted file creation or ownership transfer.
    /// Keep every still-owned item; do not infer absence from a missing one.
    UnexpectedPanic {
        phase: &'static str,
    },
}

#[cfg(test)]
thread_local! {
    static TEST_PREPARATION_PANIC: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn inject_preparation_panic(phase: &'static str) {
    TEST_PREPARATION_PANIC.with(|hook| {
        if hook.get() == Some(phase) {
            hook.set(None);
            panic!("injected preparation panic: {phase}");
        }
    });
}

fn reservation_fingerprint(reservation: &ReservationV2) -> Result<[u8; 32], RegistryV2Error> {
    #[cfg(test)]
    if TEST_PREPARATION_PANIC.with(|hook| {
        if hook.get() == Some("fingerprint-error") { hook.set(None); true } else { false }
    }) {
        return Err(RegistryV2Error { code: "INJECTED", message: "fingerprint failure".into() });
    }
    reservation.fingerprint()
}

/// Result of retiring one provably unstarted, empty preparation. A pending or
/// unconfirmed result retains the entire failure and its original owners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparationRetirement {
    NotApplicable,
    Pending,
    Released,
    Unconfirmed(String),
}

impl fmt::Display for PreparationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cause {
            PreparationFailureCause::Invalid(error) => {
                write!(f, "invalid capture request: {error}")
            }
            PreparationFailureCause::Source(error) => {
                write!(f, "capture source preparation failed: {error}")
            }
            PreparationFailureCause::Generation(error) => write!(f, "stream generation: {error}"),
            PreparationFailureCause::ExistingGeneration(_) => write!(
                f,
                "stream generation request already exists and requires inspection"
            ),
            PreparationFailureCause::Registry(error) => write!(f, "capture reservation: {error}"),
            PreparationFailureCause::ExistingV1(_) | PreparationFailureCause::ExistingV2(_) => {
                write!(
                    f,
                    "capture reservation already exists and requires recovery"
                )
            }
            PreparationFailureCause::PreparedOwner { reason, .. } => write!(
                f,
                "committed reservation could not be prepared: {reason}"
            ),
            PreparationFailureCause::Writer { error, .. } => {
                write!(f, "reserved writer preparation: {error}")
            }
            PreparationFailureCause::HistoryPreparation { reason, .. } => {
                write!(f, "reserved history preparation: {reason:?}")
            }
            PreparationFailureCause::UnexpectedPanic { phase, .. } => {
                write!(f, "preparation panicked during {phase}; source and file outcomes require inspection")
            }
        }
    }
}

impl fmt::Debug for PreparationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparationFailure")
            .field("request_id", &self.request.request_id)
            .field("generation", &self.generation)
            .field("error", &self.to_string())
            .finish_non_exhaustive()
    }
}
impl std::error::Error for PreparationFailure {}

impl PreparationFailure {
    /// Read-only access prevents callers from substituting the original
    /// worker, one-use permit, or request before attempting retirement.
    pub fn request(&self) -> &ReservedCaptureSessionInput { &self.request }
    pub fn generation(&self) -> Option<&GenerationReservation> { self.generation.as_ref() }
    pub fn cause(&self) -> &PreparationFailureCause { &self.cause }

    /// Native stop faults remain inspectable even when teardown is confirmed
    /// and no application samples or writers ever existed.
    pub fn retirement_stop_report(&self) -> Option<&crate::cpal_input::StopReport> {
        self.retirement_stop_report.as_ref()
    }

    /// Retire only the original pre-writer, unstarted source. Call on its
    /// owning capture thread, outside callbacks. `Pending`/`Unconfirmed`
    /// retain the original worker, permit, registry and persistent IDs; retry
    /// `Pending` with the same value. `Released` is not recording success and
    /// does not make the durable generation or request ID reusable.
    pub fn retire_unstarted(&mut self, timeout: Duration) -> PreparationRetirement {
        let (permit, owner) = match &self.cause {
            PreparationFailureCause::PreparedOwner { permit, .. } => (Some(permit), None),
            PreparationFailureCause::Writer {
                error: PreparedReservedCreateError::Invalid { permit, owner, .. }, ..
            } => (Some(permit), Some(owner)),
            PreparationFailureCause::Source(_) | PreparationFailureCause::Generation(_)
            | PreparationFailureCause::ExistingGeneration(_) | PreparationFailureCause::Registry(_)
            | PreparationFailureCause::ExistingV1(_) | PreparationFailureCause::ExistingV2(_) => (None, None),
            PreparationFailureCause::UnexpectedPanic { .. } => {
                return PreparationRetirement::Unconfirmed("preparation panicked; writer and source outcomes are unknown".into());
            }
            _ => return PreparationRetirement::NotApplicable,
        };
        if self.retained.as_ref().is_some_and(PreparationState::has_unsettled_writer_owner) {
            return PreparationRetirement::Unconfirmed("preparation still retains an unexpected permit or writer".into());
        }
        let Some(unstarted) = self.unstarted.as_mut() else {
            return PreparationRetirement::NotApplicable;
        };
        if self.generation.as_ref().is_some_and(|g| g.request_id != self.request.request_id)
            || unstarted.bound_generation.is_some_and(|bound| {
                self.generation.as_ref().is_none_or(|g| g.generation.get() != bound)
            }) {
            return PreparationRetirement::Unconfirmed("preparation generation identity differs".into());
        }
        if let Some(permit) = permit {
            if unstarted.bound_generation.is_none()
                || permit.reservation().request_id != self.request.request_id
                || permit.reservation().manifest_json != self.request.manifest_json
            {
                return PreparationRetirement::Unconfirmed("preparation reservation identity differs".into());
            }
        }
        match unstarted.worker.retire_unstarted_empty(unstarted.bound_generation, owner, timeout) {
            EmptySourceRetirement::Pending => PreparationRetirement::Pending,
            EmptySourceRetirement::Unconfirmed(reason) => PreparationRetirement::Unconfirmed(reason),
            EmptySourceRetirement::Released(report) => {
                self.retirement_stop_report = Some(report);
                PreparationRetirement::Released
            }
        }
    }

    /// Whether some reservation or file outcome must be inspected before the
    /// supervisor can release its recovery lease. Even `false` does not make
    /// the same generation request ID reusable.
    pub fn requires_recovery(&self) -> bool {
        match &self.cause {
            PreparationFailureCause::Generation(GenerationRegistryError::CommitUncertain(_))
            | PreparationFailureCause::ExistingGeneration(_)
            | PreparationFailureCause::ExistingV1(_)
            | PreparationFailureCause::ExistingV2(_)
            | PreparationFailureCause::PreparedOwner { .. }
            | PreparationFailureCause::Writer { .. }
            | PreparationFailureCause::HistoryPreparation { .. }
            | PreparationFailureCause::UnexpectedPanic { .. } => true,
            PreparationFailureCause::Registry(error) => error.code == "COMMIT_UNCERTAIN",
            _ => false,
        }
    }
}

#[derive(Debug)]
pub enum TriggerOutcome {
    Accepted {
        id: CaptureId,
    },
    /// The exact prepared owner remains held. A retry must use the same
    /// original `Instant`; a later event is a different capture request.
    NotSubmitted {
        reason: String,
    },
    /// The original bound event and its guarded history are retained.
    NeedMoreAudio,
    /// Distinct software-model frame boundaries could contain the event.
    Ambiguous {
        earliest: u64,
        latest: u64,
    },
    /// Never retry or replace this request. Worker and recovery handle remain
    /// owned by the session, even if an ID was not returned.
    OutcomeUnknown {
        reason: String,
        capture_id: Option<CaptureId>,
    },
    InvalidState {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservedOwnerState {
    Prepared,
    Accepted { id: CaptureId },
    OutcomeUnknown { capture_id: Option<CaptureId> },
    FinalizerHeld { id: CaptureId },
    Transferred,
}

/// This reports progress, not business completion. A settled worker can still
/// have a `Prepared` or `FinalizerHeld` owner that the caller must take.
#[derive(Debug)]
pub struct StopProgress {
    pub source_quiescent: Option<bool>,
    pub writers_settled: bool,
    pub events: Vec<CaptureEvent>,
    pub finalizer_held: bool,
    pub finalizer_error: Option<String>,
}

struct ArchivedRawInput {
    batch: RawRecoveryBatch,
    projected_frames: u64,
}

/// A pinned pair of diagnostic archives whose receipts were checked together.
#[doc(hidden)]
pub struct VerifiedUnknownCustody(Box<UnknownCaptureCustody>);

impl VerifiedUnknownCustody {
    pub fn verify(
        custody: Box<UnknownCaptureCustody>,
    ) -> Result<Self, (ManifestError, Box<UnknownCaptureCustody>)> {
        let verified = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            custody.verify_receipts_current()
        })) {
            Ok(result) => result,
            Err(payload) => {
                // Retain both pinned archives even if the panic payload has a panicking destructor.
                std::mem::forget(payload);
                Err(ManifestError::Conflict("保全凭据核验异常终止".into()))
            }
        };
        match verified {
            Ok(()) => Ok(Self(custody)),
            Err(error) => Err((error, custody)),
        }
    }
}

/// The original joined writer and the two diagnostic archives remain held
/// together through physical WAV and receipt verification.
#[must_use = "retain the retired writer until its recording is verified"]
pub struct UnknownTerminalOwner {
    writer: RetiredUnknownWriter,
    _registry: CaptureRegistryV2,
    custody: Box<UnknownCaptureCustody>,
}

impl UnknownTerminalOwner {
    pub fn report(&self) -> JournaledReport {
        match &self.writer {
            RetiredUnknownWriter::CleanPartial(finalizer)
            | RetiredUnknownWriter::FailedCheckpoint { finalizer, .. } => finalizer.report(),
        }
    }

    pub fn writer_failure(&self) -> Option<&str> {
        match &self.writer {
            RetiredUnknownWriter::CleanPartial(_) => None,
            RetiredUnknownWriter::FailedCheckpoint { failure_detail, .. } => Some(failure_detail),
        }
    }

    pub fn verify_preserved_audio(&mut self) -> Result<u64, ManifestError> {
        self.custody.verify_receipts_current()?;
        let frames = match &mut self.writer {
            RetiredUnknownWriter::CleanPartial(finalizer) => finalizer.verify_diagnostic_retired_wav(),
            RetiredUnknownWriter::FailedCheckpoint { finalizer, .. } => {
                finalizer.verify_diagnostic_failed_checkpoint()
            }
        }?;
        self.custody.verify_receipts_current()?;
        Ok(frames)
    }
}

/// The same WAV, journal and issuing registry remain owned together. The
/// report never grants clock approval or declares business success.
#[must_use = "retain the terminal owner until its recording is reconciled"]
pub struct ReservedTerminalOwner {
    finalizer: ReservedCaptureFinalizer,
    registry: CaptureRegistryV2,
    generation: GenerationReservation,
    reservation_fingerprint: [u8; 32],
    archived_live: Option<Arc<LiveRecovery>>,
    // Keep the original input allocations alongside the original WAV owner
    // until the separately held archive receipt has been revalidated.
    archived_raw: Option<ArchivedRawInput>,
}
impl ReservedTerminalOwner {
    pub fn report(&self) -> JournaledReport {
        self.finalizer.report()
    }
    pub fn is_audio_complete(&self) -> bool {
        self.finalizer.is_audio_complete()
    }
    pub fn verify_preserved_audio(&mut self) -> Result<(), crate::capture_manifest::ManifestError> {
        self.require_unarchived_terminal()?;
        self.finalizer.verify_preserved_audio()
    }
    /// Projected coverage established by the stopped capture worker.
    #[doc(hidden)]
    pub fn archived_projected_frames(&self) -> Option<u64> {
        self.archived_raw.as_ref().map(|held| held.projected_frames).or_else(|| {
            self.archived_live.as_ref()?.blocks.last().map(|block| block.end)
        })
    }
    /// Reconcile the retained source with its archives and held WAV. Returns
    /// its original synchronized and projected WAV frame counts.
    #[doc(hidden)]
    pub fn verify_archived_partial_pcm(
        &mut self,
        live: Option<&LivePcmHandoff>,
        raw: Option<&RawPcmHandoff>,
    ) -> Result<(u64, u64), ManifestError> {
        match (&self.archived_live, live) {
            (None, None) => {}
            (Some(held), Some(proof)) if Arc::ptr_eq(held, proof.snapshot()) => {}
            _ => return Err(ManifestError::Conflict("保全的投影样本与原录音不匹配".into())),
        }
        match (&self.archived_raw, raw) {
            (None, None) => {}
            (Some(held), Some(proof)) if held.batch.same_original_batch(proof.snapshot()) => {}
            _ => return Err(ManifestError::Conflict("保全的原始输入与原录音批次不匹配".into())),
        }
        let (durable, projected) = match (live, raw) {
            (Some(proof), raw) => {
                let durable = proof.verify_overlap(raw, |start, end, sink| {
                    self.finalizer.verify_live_prefix(start, end, sink)
                })?;
                (durable, proof.end_frame())
            }
            (None, Some(proof)) => {
                let durable = if self.archived_projected_frames() == Some(0) {
                    self.finalizer.verify_empty_partial_for_raw_handoff()?
                } else {
                    self.finalizer.verify_normal_partial_for_raw_handoff()?
                };
                proof.verify_receipt_current()?;
                (durable, durable)
            }
            (None, None) => return Err(ManifestError::Invalid("缺少原录音的保全凭据".into())),
        };
        if self.archived_raw.as_ref().is_some_and(|held| held.projected_frames != projected) {
            return Err(ManifestError::Conflict("保全文件与原录音的投影帧数不匹配".into()));
        }
        Ok((durable, projected))
    }

    fn require_unarchived_terminal(&self) -> Result<(), ManifestError> {
        if self.archived_live.is_some() || self.archived_raw.is_some() {
            return Err(ManifestError::Conflict("原录音需要核对样本保全凭据".into()));
        }
        Ok(())
    }
    /// Verify preservation on the held writer, then capture evidence for an
    /// optional read-only analysis. The caller confirms a clean user stop.
    pub fn verify_partial_for_review(
        &mut self,
    ) -> Result<Option<crate::capture_manifest::VerifiedPartialRecording>, crate::capture_manifest::ManifestError> {
        self.require_unarchived_terminal()?;
        self.finalizer.verify_partial_for_review()
    }
    /// Verify and index an engine-confirmed fresh-source recording through
    /// its original held file and registry. An error leaves this owner held.
    pub fn commit_fresh_source_metadata(&mut self) -> Result<crate::capture_manifest::MetadataCommit, crate::capture_manifest::FreshSourceCommitError> {
        self.require_unarchived_terminal()
            .map_err(crate::capture_manifest::FreshSourceCommitError::AudioVerification)?;
        self.finalizer.commit_fresh_source_metadata(&mut self.registry)
    }
}

/// A never-admitted prepared writer and its original registry. Its files may
/// exist even though there are no admitted recording samples.
#[must_use = "retain the unsubmitted writer until its files are reconciled"]
pub struct ReservedUnsubmittedOwner {
    prepared: PreparedReservedCapture,
    registry: CaptureRegistryV2,
}
impl ReservedUnsubmittedOwner {
    pub fn into_parts(self) -> (PreparedReservedCapture, CaptureRegistryV2) {
        (self.prepared, self.registry)
    }
}

// Keep state transitions independent of physical hardware for regression
// tests. The real backend never fabricates clock evidence.
enum BackendRequestError<P, U> {
    NotSubmitted {
        reason: String,
        prepared: P,
    },
    OutcomeUnknown {
        reason: String,
        capture_id: Option<CaptureId>,
        recovery: U,
    },
}
#[derive(Clone, Copy)]
enum StopIntent {
    Ordinary,
    Operator,
}

trait SessionBackend {
    type Prepared;
    type Unknown;
    type Finalizer;
    fn start(&mut self) -> Result<(), String>;
    fn request(
        &mut self,
        duration: f64,
        channels: Vec<usize>,
        trigger: Instant,
        prepared: Self::Prepared,
    ) -> Result<CaptureId, BackendRequestError<Self::Prepared, Self::Unknown>>;
    fn pump(&mut self) -> Vec<CaptureEvent>;
    fn shutdown(&mut self, timeout: Duration, intent: StopIntent) -> ShutdownReport;
    fn source_ready(&self) -> bool;
    fn take_finalizer(&mut self, id: CaptureId) -> Result<Option<Self::Finalizer>, String>;
    fn settled(&mut self) -> bool;
}
impl SessionBackend for CpalCaptureWorker {
    type Prepared = PreparedReservedCapture;
    type Unknown = UnknownReservedCapture;
    type Finalizer = ReservedCaptureFinalizer;
    fn start(&mut self) -> Result<(), String> {
        CpalCaptureWorker::start(self)
    }
    fn request(
        &mut self,
        duration: f64,
        channels: Vec<usize>,
        trigger: Instant,
        prepared: Self::Prepared,
    ) -> Result<CaptureId, BackendRequestError<Self::Prepared, Self::Unknown>> {
        self.request_prepared_reserved_at(duration, channels, trigger, prepared)
            .map_err(|error| match error {
                PreparedReservedRequestError::NotSubmitted { reason, prepared } => {
                    BackendRequestError::NotSubmitted { reason, prepared }
                }
                PreparedReservedRequestError::OutcomeUnknown {
                    reason,
                    capture_id,
                    recovery,
                } => BackendRequestError::OutcomeUnknown {
                    reason,
                    capture_id,
                    recovery,
                },
            })
    }
    fn pump(&mut self) -> Vec<CaptureEvent> {
        CpalCaptureWorker::pump(self)
    }
    fn shutdown(&mut self, timeout: Duration, intent: StopIntent) -> ShutdownReport {
        match intent {
            StopIntent::Ordinary => CpalCaptureWorker::shutdown(self, timeout),
            StopIntent::Operator => self.shutdown_operator_partial(timeout),
        }
    }
    fn source_ready(&self) -> bool {
        self.source_recovery_ready()
    }
    fn take_finalizer(&mut self, id: CaptureId) -> Result<Option<Self::Finalizer>, String> {
        self.take_reserved_finalizer(id)
    }
    fn settled(&mut self) -> bool {
        CpalCaptureWorker::settled(self)
    }
}

struct SessionCore<W: SessionBackend> {
    worker: W,
    prepared: Option<W::Prepared>,
    unknown: Option<W::Unknown>,
    finalizer: Option<W::Finalizer>,
    duration_seconds: f64,
    channels: Vec<usize>,
    event: Option<Instant>,
    capture_id: Option<CaptureId>,
    start_attempted: bool,
    started: bool,
    stopping: bool,
    transferred: bool,
}
impl<W: SessionBackend> SessionCore<W> {
    fn new(worker: W, prepared: W::Prepared, duration_seconds: f64, channels: Vec<usize>) -> Self {
        Self {
            worker,
            prepared: Some(prepared),
            unknown: None,
            finalizer: None,
            duration_seconds,
            channels,
            event: None,
            capture_id: None,
            start_attempted: false,
            started: false,
            stopping: false,
            transferred: false,
        }
    }
    fn start(&mut self) -> Result<(), String> {
        if self.start_attempted || self.stopping || self.transferred || self.unknown.is_some() {
            return Err("capture session cannot be started again".into());
        }
        self.start_attempted = true;
        self.worker.start()?;
        self.started = true;
        Ok(())
    }
    fn trigger_at(&mut self, trigger: Instant) -> TriggerOutcome {
        if !self.started
            || self.stopping
            || self.transferred
            || self.capture_id.is_some()
            || self.unknown.is_some()
        {
            return TriggerOutcome::InvalidState {
                reason: "capture is not awaiting its original event".into(),
            };
        }
        if self.event.is_some_and(|original| original != trigger) {
            return TriggerOutcome::InvalidState {
                reason: "the originally bound event cannot be replaced".into(),
            };
        }
        let Some(prepared) = self.prepared.take() else {
            return TriggerOutcome::InvalidState {
                reason: "prepared writer is unavailable".into(),
            };
        };
        self.event = Some(trigger);
        match self.worker.request(
            self.duration_seconds,
            self.channels.clone(),
            trigger,
            prepared,
        ) {
            Ok(id) => {
                self.capture_id = Some(id);
                TriggerOutcome::Accepted { id }
            }
            Err(BackendRequestError::NotSubmitted { reason, prepared }) => {
                self.prepared = Some(prepared);
                TriggerOutcome::NotSubmitted { reason }
            }
            Err(BackendRequestError::OutcomeUnknown {
                reason,
                capture_id,
                recovery,
            }) => {
                self.capture_id = capture_id;
                self.unknown = Some(recovery);
                TriggerOutcome::OutcomeUnknown { reason, capture_id }
            }
        }
    }
    fn owner_state(&self) -> ReservedOwnerState {
        if self.transferred {
            ReservedOwnerState::Transferred
        } else if self.unknown.is_some() {
            ReservedOwnerState::OutcomeUnknown {
                capture_id: self.capture_id,
            }
        } else if self.finalizer.is_some() {
            ReservedOwnerState::FinalizerHeld {
                id: self.capture_id.expect("finalizer has capture ID"),
            }
        } else if let Some(id) = self.capture_id {
            ReservedOwnerState::Accepted { id }
        } else {
            ReservedOwnerState::Prepared
        }
    }
    fn pump(&mut self) -> Vec<CaptureEvent> {
        if !self.start_attempted || self.transferred {
            Vec::new()
        } else {
            self.worker.pump()
        }
    }
    fn stop(&mut self, timeout: Duration, intent: StopIntent) -> StopProgress {
        self.stopping = true;
        let started = Instant::now();
        let mut events = Vec::new();
        let mut finalizer_error = None;
        let mut report;
        loop {
            // The underlying worker cannot be settled before we claim its
            // finalizer. Use short bounded waits so the owner is claimed as
            // soon as its writer exits instead of waiting the whole timeout.
            let remaining = timeout.saturating_sub(started.elapsed());
            report = self
                .worker
                .shutdown(remaining.min(Duration::from_millis(10)), intent);
            events.append(&mut report.events);
            if self.worker.source_ready() && self.unknown.is_none() && self.finalizer.is_none() {
                if let Some(id) = self.capture_id {
                    match self.worker.take_finalizer(id) {
                        Ok(finalizer) => self.finalizer = finalizer,
                        Err(error) => finalizer_error = Some(error),
                    }
                }
            }
            if self.finalizer.is_some() {
                let mut next = self.worker.shutdown(Duration::ZERO, intent);
                report.source_quiescent = next.source_quiescent;
                report.writers_settled = next.writers_settled;
                events.append(&mut next.events);
            }
            if self.unknown.is_some() {
                report.writers_settled = false;
            }
            if report.writers_settled || finalizer_error.is_some() || started.elapsed() >= timeout {
                break;
            }
            std::thread::sleep(
                Duration::from_millis(1).min(timeout.saturating_sub(started.elapsed())),
            );
        }
        StopProgress {
            source_quiescent: report.source_quiescent,
            writers_settled: report.writers_settled,
            events,
            finalizer_held: self.finalizer.is_some(),
            finalizer_error,
        }
    }
    fn ready_to_transfer(&mut self) -> bool {
        self.stopping
            && !self.transferred
            && self.unknown.is_none()
            && self.worker.source_ready()
            && self.worker.settled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_manifest::LegacyMetadata;
    use crate::cpal_input::HostKind;
    use serde_json::json;
    use std::collections::VecDeque;

    #[derive(Clone, Copy)]
    enum Answer {
        Reject,
        Accept,
        Unknown,
    }
    struct FakeWorker {
        answers: VecDeque<Answer>,
        requested: Vec<Instant>,
        ready: bool,
        may_settle: bool,
        finalizer: Option<usize>,
        finalized: bool,
    }
    impl FakeWorker {
        fn new(answers: &[Answer]) -> Self {
            Self {
                answers: answers.iter().copied().collect(),
                requested: Vec::new(),
                ready: false,
                may_settle: false,
                finalizer: None,
                finalized: false,
            }
        }
    }
    impl SessionBackend for FakeWorker {
        type Prepared = usize;
        type Unknown = usize;
        type Finalizer = usize;
        fn start(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn request(
            &mut self,
            _: f64,
            _: Vec<usize>,
            trigger: Instant,
            prepared: usize,
        ) -> Result<CaptureId, BackendRequestError<usize, usize>> {
            self.requested.push(trigger);
            match self
                .answers
                .pop_front()
                .expect("test has a scripted answer")
            {
                Answer::Reject => Err(BackendRequestError::NotSubmitted {
                    reason: "not ready".into(),
                    prepared,
                }),
                Answer::Accept => Ok(17),
                Answer::Unknown => Err(BackendRequestError::OutcomeUnknown {
                    reason: "handoff unknown".into(),
                    capture_id: None,
                    recovery: prepared,
                }),
            }
        }
        fn pump(&mut self) -> Vec<CaptureEvent> {
            Vec::new()
        }
        fn shutdown(&mut self, _: Duration, _: StopIntent) -> ShutdownReport {
            ShutdownReport {
                source_quiescent: Some(self.ready),
                writers_settled: self.settled(),
                events: Vec::new(),
            }
        }
        fn source_ready(&self) -> bool {
            self.ready
        }
        fn take_finalizer(&mut self, _: CaptureId) -> Result<Option<usize>, String> {
            let result = self.finalizer.take();
            if result.is_some() {
                self.finalized = true;
            }
            Ok(result)
        }
        fn settled(&mut self) -> bool {
            self.ready && self.may_settle && (self.finalizer.is_none() || self.finalized)
        }
    }

    #[test]
    fn same_event_retry_and_timeout_keep_one_owner_until_finalizer_is_safe() {
        let mut core = SessionCore::new(
            FakeWorker::new(&[Answer::Reject, Answer::Accept]),
            13,
            0.1,
            vec![0],
        );
        core.start().unwrap();
        let original = Instant::now();
        assert!(matches!(
            core.trigger_at(original),
            TriggerOutcome::NotSubmitted { .. }
        ));
        assert_eq!(core.prepared, Some(13));
        assert!(matches!(
            core.trigger_at(original + Duration::from_millis(1)),
            TriggerOutcome::InvalidState { .. }
        ));
        assert!(matches!(
            core.trigger_at(original),
            TriggerOutcome::Accepted { id: 17 }
        ));
        assert_eq!(core.worker.requested, [original, original]);
        let stopped = core.stop(Duration::ZERO, StopIntent::Ordinary);
        assert!(!stopped.writers_settled && !stopped.finalizer_held);
        assert_eq!(core.owner_state(), ReservedOwnerState::Accepted { id: 17 });
        assert!(!core.ready_to_transfer());
        core.worker.ready = true;
        core.worker.may_settle = true;
        core.worker.finalizer = Some(23);
        let stopped = core.stop(Duration::from_millis(10), StopIntent::Ordinary);
        assert!(stopped.writers_settled && stopped.finalizer_held);
        assert_eq!(
            core.owner_state(),
            ReservedOwnerState::FinalizerHeld { id: 17 }
        );
        assert!(core.ready_to_transfer());
        assert_eq!(core.finalizer, Some(23));
    }

    #[test]
    fn unknown_never_retries_or_releases_owner_even_when_source_is_stopped() {
        let mut core = SessionCore::new(FakeWorker::new(&[Answer::Unknown]), 37, 0.1, vec![0]);
        core.start().unwrap();
        let event = Instant::now();
        assert!(matches!(
            core.trigger_at(event),
            TriggerOutcome::OutcomeUnknown {
                capture_id: None,
                ..
            }
        ));
        assert_eq!(core.unknown, Some(37));
        assert!(matches!(
            core.trigger_at(event),
            TriggerOutcome::InvalidState { .. }
        ));
        core.worker.ready = true;
        core.worker.may_settle = true;
        let stopped = core.stop(Duration::ZERO, StopIntent::Ordinary);
        assert!(!stopped.writers_settled);
        assert_eq!(
            core.owner_state(),
            ReservedOwnerState::OutcomeUnknown { capture_id: None }
        );
        assert!(!core.ready_to_transfer());
        assert_eq!(core.unknown, Some(37));
    }

    #[test]
    fn stopped_unsubmitted_writer_is_retained_until_source_is_settled() {
        let mut core = SessionCore::new(FakeWorker::new(&[]), 11, 0.1, vec![0]);
        core.start().unwrap();
        core.stop(Duration::ZERO, StopIntent::Ordinary);
        assert!(!core.ready_to_transfer());
        assert_eq!(core.prepared, Some(11));
        core.worker.ready = true;
        core.worker.may_settle = true;
        assert!(core.stop(Duration::ZERO, StopIntent::Ordinary).writers_settled);
        assert!(core.ready_to_transfer());
        assert_eq!(core.prepared, Some(11));
    }

    fn request() -> ReservedCaptureSessionInput {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let manifest = CaptureManifest::new(
            "run-id".into(),
            "audio-id".into(),
            dir.join("RECORD01.WAV"),
            48_000,
            vec![1, 0],
            480,
            LegacyMetadata {
                product_model: "model".into(),
                record_date: "2026-11-20".into(),
                barcode: None,
                analyse_config: None,
            },
            json!({}),
            json!({}),
            json!({}),
        )
        .unwrap();
        ReservedCaptureSessionInput {
            filter_policy: crate::audio::CaptureFilterPolicy::disabled(),
            input: InputConfig {
                dyblue: None,
                host: HostKind::Wasapi,
                device_id: "id".into(),
                sample_rate: 48_000,
                channels: 2,
                channel_scales_v: vec![1.0; 2],
                max_callback_frames: 4096,
                queue_capacity: 32,
            },
            database_path: dir.join("database.db"),
            request_id: "request-id".into(),
            manifest_json: serde_json::to_vec(&manifest).unwrap(),
            duration_seconds: 0.01,
            channels: vec![1, 0],
            writer_queue_capacity: 8,
        }
    }

    #[test]
    fn reservation_passes_frozen_filter_to_the_common_source_open() {
        use crate::audio::CaptureFilterPolicy;
        let policy = CaptureFilterPolicy { highpass_20hz_enabled: true, vibration_channel: Some(1), cutoff_milli_hz: 0 };
        for (host, diagnostic) in [(HostKind::Wasapi, false), (HostKind::Asio, false), (HostKind::Wasapi, true)] {
            let mut request = request();
            request.input.host = host;
            request.filter_policy = policy;
            let options = diagnostic.then_some(PretriggerOptions { capacity_frames: 4800, max_packets: 8,
                max_pins: 1, memory_limit_bytes: 100_000, max_remembered_requests: 1 });
            let mut observed = None;
            let result = ReservedCaptureSession::prepare_inner(request, options, |_, _, policy| {
                observed = Some(policy);
                Err("fixture did not open hardware".into())
            });
            assert!(result.is_err());
            assert_eq!(observed, Some(policy));
        }
    }

    #[test]
    fn all_reserved_source_modes_validate_the_frozen_filter_before_open() {
        // An invalid DSP rate distinguishes policy-aware construction from
        // a native-open failure without requiring any physical endpoint.
        let request = |host| {
            let mut request = request();
            request.input.host = host;
            request.input.sample_rate = 40;
            request.filter_policy = CaptureFilterPolicy { highpass_20hz_enabled: true, vibration_channel: Some(1), cutoff_milli_hz: 0 };
            let mut manifest: CaptureManifest = serde_json::from_slice(&request.manifest_json).unwrap();
            manifest.sample_rate = 40;
            manifest.expected_frames = 1;
            request.manifest_json = serde_json::to_vec(&manifest).unwrap();
            request
        };
        let options = PretriggerOptions { capacity_frames: 64, max_packets: 8,
            max_pins: 1, memory_limit_bytes: 100_000, max_remembered_requests: 1 };
        let (_, receiver, control) = crate::capture_worker::live_monitor_channel(40, 2, 0, 0.0).unwrap();
        let failures = [
            ReservedCaptureSession::prepare(request(HostKind::Wasapi)).err().unwrap(),
            ReservedCaptureSession::prepare_recording(request(HostKind::Wasapi)).err().unwrap(),
            ReservedCaptureSession::prepare_recording_with_asio_monitor(
                request(HostKind::Asio), OutputRoute::DefaultWasapi, receiver, control,
            ).err().unwrap(),
            ReservedCaptureSession::prepare_with_pretrigger(request(HostKind::Wasapi), options).err().unwrap(),
        ];
        for failure in failures {
            assert!(matches!(failure.cause(), PreparationFailureCause::Source(reason)
                if reason.contains("cannot configure capture high-pass filter")), "{failure}");
        }
    }

    #[test]
    fn validation_rejects_mismatched_request_before_open_or_reservation() {
        let mut valid = request();
        assert!(validate_request(&valid).is_ok());
        valid.channels.reverse();
        assert!(validate_request(&valid).is_err());
        valid.channels.reverse();
        valid.duration_seconds = 0.02;
        assert!(validate_request(&valid).is_err());
        valid.duration_seconds = 0.01;
        valid.input.queue_capacity = 1;
        assert!(validate_request(&valid).is_err());
    }

    #[test]
    fn validation_preserves_frozen_ai_requirement_and_old_manifest_shape() {
        let mut input = request();
        let mut manifest: CaptureManifest = serde_json::from_slice(&input.manifest_json).unwrap();
        assert!(serde_json::to_value(&manifest)
            .unwrap()
            .get("judgment_ai_required")
            .is_none());
        for required in [false, true] {
            manifest.judgment_ai_required = Some(required);
            input.manifest_json = serde_json::to_vec(&manifest).unwrap();
            assert!(validate_request(&input).is_ok());
        }
    }

    #[test]
    fn validation_preserves_the_frozen_output_without_exporting_local_identity() {
        use crate::audio_output::{FrozenOutput, OutputEndpoint, OutputHost};
        let mut input = request();
        let mut manifest: CaptureManifest = serde_json::from_slice(&input.manifest_json).unwrap();
        assert!(serde_json::to_value(&manifest).unwrap().get("frozen_output").is_none());
        let endpoint = OutputEndpoint {
            host: OutputHost::Wasapi,
            device_id: "local-audio-id".into(),
            device_name: "Speaker".into(),
            sample_rate: 48_000,
        };
        manifest.frozen_output = Some(FrozenOutput::Bound {
            endpoint, machine_fingerprint: "local-fingerprint".into(),
        });
        input.manifest_json = serde_json::to_vec(&manifest).unwrap();
        assert!(validate_request(&input).is_ok());
        let prepared = manifest.canonical_prepared().unwrap();
        assert_eq!(prepared.frozen_output, manifest.frozen_output);
        assert_eq!(prepared.config_snapshot, serde_json::json!({}));
        if let Some(FrozenOutput::Bound { endpoint, .. }) = &mut manifest.frozen_output {
            endpoint.device_id.clear();
        }
        input.manifest_json = serde_json::to_vec(&manifest).unwrap();
        assert!(validate_request(&input).is_err());
    }

    #[test]
    fn uncertain_preparation_requires_recovery_but_plain_validation_does_not() {
        let failure = PreparationFailure {
            request: request(),
            generation: None,
            cause: PreparationFailureCause::Generation(GenerationRegistryError::CommitUncertain(
                "injected".into(),
            )),
            unstarted: None,
            retained: None,
            retirement_stop_report: None,
        };
        assert!(failure.requires_recovery());
        assert!(failure.to_string().contains("unknown"));
        let mut failure = PreparationFailure {
            request: request(),
            generation: None,
            cause: PreparationFailureCause::Invalid("injected".into()),
            unstarted: None,
            retained: None,
            retirement_stop_report: None,
        };
        assert!(!failure.requires_recovery());
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::NotApplicable);
    }

    fn retirement_fixture(
        host: HostKind, fail_owner: bool,
    ) -> (tempfile::TempDir, PathBuf, PreparationFailure) {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("retirement.db");
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT UNIQUE NOT NULL,product_model TEXT NOT NULL,sample_rate INTEGER NOT NULL,record_date TEXT NOT NULL,labels TEXT,label_source TEXT,barcode TEXT,analyse_config TEXT,config_content TEXT)").unwrap();
        drop(db);
        // The recovery-node cap is stricter than the reservation's JSON byte
        // cap, providing a real Writer::Invalid after reservation but before
        // any WAV or journal is created.
        let config = if fail_owner { json!({}) } else { json!({"nodes": vec![0u8; 16_384]}) };
        let wav = directory.join("PREP0001.WAV");
        let manifest = CaptureManifest::new("run-retire".into(), "audio-retire".into(), wav.clone(),
            1_000, vec![1, 0], 4, LegacyMetadata { product_model:"test".into(),
                record_date:"2026-11-20".into(), barcode:None, analyse_config:None },
            config, json!({}), json!({})).unwrap();
        let request = ReservedCaptureSessionInput {
            filter_policy: crate::audio::CaptureFilterPolicy::disabled(),
            input:InputConfig { dyblue:None, host, device_id:"synthetic".into(), sample_rate:1_000,
                channels:2, channel_scales_v: vec![1.0; 2], max_callback_frames:8, queue_capacity:8 },
            database_path:database, request_id:"prestart-retirement".into(),
            manifest_json:serde_json::to_vec(&manifest).unwrap(), duration_seconds:0.004,
            channels:vec![1, 0], writer_queue_capacity:8,
        };
        let failure = match ReservedCaptureSession::prepare_inner(request, None, |config, capacity, _| {
            let mut worker = CpalCaptureWorker::synthetic_unstarted_for_retirement(config, capacity)?;
            if fail_owner { worker.synthetic_retirement_source_failure(); }
            Ok(worker)
        }) {
            Err(error) => error,
            Ok(_) => panic!("fixture should fail before WAV creation"),
        };
        assert!(!wav.exists());
        assert!(!directory.join("audio-retire.capture.json").exists());
        (temp, wav, failure)
    }

    fn early_request(directory: &std::path::Path, database: PathBuf, host: HostKind) -> ReservedCaptureSessionInput {
        let manifest = CaptureManifest::new("early-run".into(), "early-audio".into(),
            directory.join("EARLY001.WAV"), 1_000, vec![1, 0], 4,
            LegacyMetadata { product_model:"test".into(), record_date:"2026-11-20".into(),
                barcode:None, analyse_config:None }, json!({}), json!({}), json!({})).unwrap();
        ReservedCaptureSessionInput {
            filter_policy: crate::audio::CaptureFilterPolicy::disabled(),
            input: InputConfig { dyblue: None, host, device_id:"synthetic".into(), sample_rate:1_000,
                channels:2, channel_scales_v: vec![1.0; 2], max_callback_frames:8, queue_capacity:8 },
            database_path:database, request_id:"early-request".into(),
            manifest_json:serde_json::to_vec(&manifest).unwrap(), duration_seconds:0.004,
            channels:vec![1, 0], writer_queue_capacity:8,
        }
    }

    fn prepare_synthetic_failure(request: ReservedCaptureSessionInput) -> PreparationFailure {
        match ReservedCaptureSession::prepare_inner(request, None,
            |config, capacity, _| CpalCaptureWorker::synthetic_unstarted_for_retirement(config, capacity)) {
            Err(error) => error,
            Ok(_) => panic!("fixture should fail before writer creation"),
        }
    }

    #[test]
    fn reserved_live_snapshot_waits_then_keeps_original_owner_and_pcm() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("live-snapshot.db");
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT UNIQUE NOT NULL,product_model TEXT NOT NULL,sample_rate INTEGER NOT NULL,record_date TEXT NOT NULL,labels TEXT,label_source TEXT,barcode TEXT,analyse_config TEXT,config_content TEXT)").unwrap();
        drop(db);
        let mut session = ReservedCaptureSession::prepare_inner(
            early_request(&directory, database.clone(), HostKind::Wasapi), None,
            |config, capacity, _| CpalCaptureWorker::synthetic_unstarted_for_retirement(config, capacity),
        ).unwrap();
        let original_generation = session.generation().clone();
        let receipt = CaptureRegistryV2::lookup_read_only(&database, &original_generation.request_id)
            .unwrap().expect("the new permit was durably reserved");
        let expected_fingerprint = receipt.fingerprint().unwrap();
        assert_eq!(session.live_pcm_reservation_fingerprint(), expected_fingerprint);
        let locked = rusqlite::Connection::open(&database).unwrap();
        locked.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert_eq!(session.live_pcm_reservation_fingerprint(), expected_fingerprint,
            "the saved fingerprint must not query the database");
        locked.execute_batch("ROLLBACK").unwrap();
        drop(locked);
        let prepared = session.core.prepared.take().unwrap();
        let id = session.core.worker.request_prepared_reserved_from_source_start(0.004, vec![1, 0], prepared).unwrap();
        session.core.capture_id = Some(id);
        session.core.worker.synthetic_recovery_start().unwrap();
        session.core.start_attempted = true;
        session.core.started = true;
        assert!(matches!(session.snapshot_unsettled_live_recovery().unwrap(), ReservedLiveRecoverySnapshot::Waiting));
        for (start, end) in [(0,8), (8,16), (16,24), (24,32), (32,40), (40,48), (48,52)] {
            let samples:Vec<f32> = (start..end).flat_map(|n| [n as f32, -(n as f32)]).collect();
            session.core.worker.synthetic_recovery_push(&samples);
            session.pump();
        }
        assert_eq!(session.snapshot().unwrap().unwrap().retained_frames, 2);
        session.core.worker.synthetic_recovery_fail_writer(id);
        let deadline = Instant::now() + Duration::from_secs(5);
        let recovery = loop {
            session.stop(Duration::from_millis(10));
            match session.snapshot_unsettled_live_recovery().unwrap() {
                ReservedLiveRecoverySnapshot::Ready(recovery) => break recovery,
                ReservedLiveRecoverySnapshot::Waiting => {},
                ReservedLiveRecoverySnapshot::Empty => panic!("received PCM cannot be empty"),
            }
            assert!(Instant::now() < deadline, "reserved live writer did not settle");
        };
        assert_eq!(session.generation(), &original_generation);
        assert_eq!(recovery.metadata.stream_generation, Some(original_generation.generation.get()));
        assert_eq!(recovery.metadata.run_id.as_deref(), Some("early-run"));
        assert_eq!(recovery.metadata.audio_data_id.as_deref(), Some("early-audio"));
        assert_eq!(recovery.blocks.iter().map(|b| (b.start, b.end)).collect::<Vec<_>>(), [(0,2)]);
        assert_eq!(recovery.blocks[0].samples(), &[-50.0,50.0,-51.0,51.0]);
        assert!(session.core.finalizer.is_some() && session.registry.is_some());
        assert!(matches!(session.owner_state(), ReservedOwnerState::FinalizerHeld { id:got } if got == id));
        assert!(session.take_finalizer().unwrap().is_none(), "unacknowledged PCM must prevent owner transfer");
        let again = match session.snapshot_unsettled_live_recovery().unwrap() {
            ReservedLiveRecoverySnapshot::Ready(recovery) => recovery,
            _ => panic!("read-only snapshot must preserve the live ledger"),
        };
        assert!(std::ptr::eq(recovery.blocks[0].samples().as_ptr(), again.blocks[0].samples().as_ptr()));
        assert!(session.core.finalizer.is_some() && session.registry.is_some());
    }

    #[test]
    fn stopped_unsubmitted_reservation_is_distinct_from_waiting() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("empty-snapshot.db");
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT UNIQUE NOT NULL,product_model TEXT NOT NULL,sample_rate INTEGER NOT NULL,record_date TEXT NOT NULL,labels TEXT,label_source TEXT,barcode TEXT,analyse_config TEXT,config_content TEXT)").unwrap();
        drop(db);
        let mut session = ReservedCaptureSession::prepare_inner(
            early_request(&directory, database, HostKind::Wasapi), None,
            |config, capacity, _| CpalCaptureWorker::synthetic_unstarted_for_retirement(config, capacity),
        ).unwrap();
        assert!(matches!(session.snapshot_unsettled_live_recovery().unwrap(), ReservedLiveRecoverySnapshot::Waiting));
        let stop = session.stop(Duration::from_secs(1));
        assert_eq!(stop.source_quiescent, Some(true));
        assert!(matches!(session.snapshot_unsettled_live_recovery().unwrap(), ReservedLiveRecoverySnapshot::Empty));
        assert!(session.core.prepared.is_some() && session.registry.is_some());
    }

    #[test]
    fn failed_reservation_fingerprint_keeps_exact_permit_and_never_creates_wav() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("fingerprint-error.db");
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT UNIQUE NOT NULL,product_model TEXT NOT NULL,sample_rate INTEGER NOT NULL,record_date TEXT NOT NULL,labels TEXT,label_source TEXT,barcode TEXT,analyse_config TEXT,config_content TEXT)").unwrap();
        drop(db);
        let request = early_request(&directory, database.clone(), HostKind::Wasapi);
        let expected_manifest = request.manifest_json.clone();
        TEST_PREPARATION_PANIC.with(|hook| hook.set(Some("fingerprint-error")));
        let mut failure = prepare_synthetic_failure(request);
        match failure.cause() {
            PreparationFailureCause::PreparedOwner { reason, permit, .. } => {
                assert!(reason.contains("fingerprint"));
                assert_eq!(permit.reservation().request_id, "early-request");
                assert_eq!(permit.reservation().manifest_json, expected_manifest);
            }
            _ => panic!("fingerprint error must retain the original permit"),
        }
        assert!(failure.requires_recovery());
        assert!(!directory.join("EARLY001.WAV").exists());
        assert!(!directory.join("early-audio.capture.json").exists());
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Released);
        let receipt = CaptureRegistryV2::lookup_read_only(&database, "early-request").unwrap().unwrap();
        assert_eq!(receipt.manifest_json, expected_manifest);
        assert!(!directory.join("EARLY001.WAV").exists());
    }

    #[test]
    fn post_open_generation_database_failure_retains_source_until_retryable_close() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("missing-parent").join("missing.db");
        let request = early_request(&directory, database.clone(), HostKind::Wasapi);
        let mut failure = prepare_synthetic_failure(request);
        assert!(matches!(failure.cause(), PreparationFailureCause::Generation(_)));
        assert!(failure.generation().is_none());
        assert_eq!(failure.unstarted.as_ref().unwrap().bound_generation, None);
        assert!(!failure.requires_recovery());
        let original = failure.to_string();
        let sender = failure.unstarted.as_mut().unwrap().worker.synthetic_retirement_defer_wasapi();
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Pending);
        assert_eq!(failure.to_string(), original);
        sender.send(None).unwrap();
        assert_eq!(failure.retire_unstarted(Duration::from_secs(1)), PreparationRetirement::Released);
        assert_eq!(failure.to_string(), original);
        assert!(!database.exists() && !directory.join("EARLY001.WAV").exists());
    }

    #[test]
    fn existing_generation_is_inspection_only_even_after_source_retires() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("existing-generation.db");
        drop(rusqlite::Connection::open(&database).unwrap());
        let mut registry = StreamGenerationRegistry::open(&database).unwrap();
        let GenerationReserveOutcome::New(new) = registry.reserve("early-request").unwrap() else { panic!("expected new generation") };
        let original = new.reservation().clone();
        drop(new);
        drop(registry);
        let mut failure = prepare_synthetic_failure(early_request(&directory, database.clone(), HostKind::Wasapi));
        assert!(matches!(failure.cause(), PreparationFailureCause::ExistingGeneration(value) if value == &original));
        assert!(failure.generation().is_none());
        assert_eq!(failure.unstarted.as_ref().unwrap().bound_generation, None);
        assert!(failure.requires_recovery());
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Released);
        assert!(failure.requires_recovery());
        assert!(matches!(failure.cause(), PreparationFailureCause::ExistingGeneration(value) if value == &original));
        assert!(!directory.join("EARLY001.WAV").exists());
        let db = rusqlite::Connection::open(&database).unwrap();
        assert_eq!(db.query_row("SELECT generation FROM audio_stream_generations_v1 WHERE request_id='early-request'", [], |r| r.get::<_, i64>(0)).unwrap() as u64, original.generation.get());
    }

    #[test]
    fn post_generation_registry_error_and_asio_refusal_preserve_worker_and_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("no-audio-table.db");
        // Generation installation succeeds; capture registry opening then
        // fails because the legacy audio table is absent.
        drop(rusqlite::Connection::open(&database).unwrap());
        let mut failure = prepare_synthetic_failure(early_request(&directory, database.clone(), HostKind::Asio));
        assert!(matches!(failure.cause(), PreparationFailureCause::Registry(_)));
        let generation = failure.generation().unwrap().generation.get();
        assert_eq!(failure.unstarted.as_ref().unwrap().bound_generation, Some(generation));
        let original = failure.to_string();
        let sender = failure.unstarted.as_mut().unwrap().worker.synthetic_retirement_defer_asio();
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Pending);
        sender.send(Err("injected native ASIO refusal".into())).unwrap();
        assert!(matches!(failure.retire_unstarted(Duration::from_secs(1)), PreparationRetirement::Unconfirmed(_)));
        assert_eq!(failure.to_string(), original);
        assert_eq!(failure.generation().unwrap().generation.get(), generation);
        assert!(!directory.join("EARLY001.WAV").exists());
        let db = rusqlite::Connection::open(&database).unwrap();
        assert_eq!(db.query_row("SELECT generation FROM audio_stream_generations_v1 WHERE request_id='early-request'", [], |r| r.get::<_, i64>(0)).unwrap() as u64, generation);
    }

    #[test]
    fn existing_capture_receipts_remain_inspection_only_after_source_retires() {
        use crate::capture_registry::{CaptureRegistry, ReserveOutcome};
        for legacy in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let database = directory.join("existing-receipt.db");
            let db = rusqlite::Connection::open(&database).unwrap();
            db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT UNIQUE,product_model TEXT)").unwrap();
            drop(db);
            let request = early_request(&directory, database.clone(), HostKind::Wasapi);
            if legacy {
                let mut registry = CaptureRegistry::open(&database).unwrap();
                assert!(matches!(registry.reserve(&request.request_id, &request.manifest_json).unwrap(), ReserveOutcome::New(_)));
            } else {
                let mut registry = CaptureRegistryV2::open(&database).unwrap();
                assert!(matches!(registry.reserve(&request.request_id, &request.manifest_json).unwrap(), ReserveV2Outcome::New(_)));
            }
            let mut failure = prepare_synthetic_failure(request);
            assert_eq!(matches!(failure.cause(), PreparationFailureCause::ExistingV1(_)), legacy);
            assert_eq!(matches!(failure.cause(), PreparationFailureCause::ExistingV2(_)), !legacy);
            assert!(failure.generation().is_some());
            assert!(failure.requires_recovery());
            assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Released);
            assert!(failure.requires_recovery());
            assert!(!directory.join("EARLY001.WAV").exists());
        }
    }

    #[test]
    fn failed_generation_binding_never_guesses_worker_binding() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("binding.db");
        drop(rusqlite::Connection::open(&database).unwrap());
        let request = early_request(&directory, database, HostKind::Wasapi);
        let mut failure = match ReservedCaptureSession::prepare_inner(request, None, |config, capacity, _| {
            let mut worker = CpalCaptureWorker::synthetic_unstarted_for_retirement(config, capacity)?;
            worker.set_stream_generation(999)?;
            Ok(worker)
        }) { Err(error) => error, Ok(_) => panic!("binding must fail") };
        assert!(matches!(failure.cause(), PreparationFailureCause::Source(_)));
        assert!(failure.generation().is_some());
        assert_eq!(failure.unstarted.as_ref().unwrap().bound_generation, None);
        assert!(matches!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Unconfirmed(_)));
        assert!(!directory.join("EARLY001.WAV").exists());
    }

    #[test]
    fn pretrigger_setup_failure_keeps_the_bound_source_until_close() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let database = directory.join("pretrigger.db");
        drop(rusqlite::Connection::open(&database).unwrap());
        let request = early_request(&directory, database, HostKind::Wasapi);
        let options = PretriggerOptions { capacity_frames:32, max_packets:0, max_pins:1,
            memory_limit_bytes:1024 * 1024, max_remembered_requests:1 };
        let mut failure = match ReservedCaptureSession::prepare_inner(request, Some(options),
            |config, capacity, _| CpalCaptureWorker::synthetic_unstarted_for_retirement(config, capacity)) {
            Err(error) => error, Ok(_) => panic!("pretrigger setup must fail"),
        };
        assert!(matches!(failure.cause(), PreparationFailureCause::Source(_)));
        assert_eq!(failure.unstarted.as_ref().unwrap().bound_generation,
            Some(failure.generation().unwrap().generation.get()));
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Released);
        assert!(!failure.requires_recovery());
        assert!(!directory.join("EARLY001.WAV").exists());
    }

    #[test]
    fn post_open_panics_keep_the_source_and_never_guess_writer_outcome() {
        for phase in ["generation-reserve", "after-generation-reserve", "after-binding-before-record",
            "after-capture-reserve", "writer-create", "writer-partial-move", "after-writer"] {
            let temp = tempfile::tempdir().unwrap();
            let directory = std::fs::canonicalize(temp.path()).unwrap();
            let database = directory.join("panic.db");
            let db = rusqlite::Connection::open(&database).unwrap();
            db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT UNIQUE,product_model TEXT)").unwrap();
            drop(db);
            TEST_PREPARATION_PANIC.with(|hook| hook.set(Some(phase)));
            let mut failure = prepare_synthetic_failure(early_request(&directory, database, HostKind::Wasapi));
            assert!(matches!(failure.cause(), PreparationFailureCause::UnexpectedPanic { .. }));
            assert!(failure.unstarted.is_some());
            assert!(failure.requires_recovery());
            assert!(matches!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Unconfirmed(_)));
            let retained = failure.retained.as_ref().expect("preparation state remains owned");
            match phase {
                "generation-reserve" => assert!(retained.generation_registry.is_some()),
                "after-generation-reserve" => assert!(retained.generation_registry.is_some()
                    && retained.generation_permit.is_some()),
                "after-binding-before-record" => assert!(retained.generation_registry.is_some()
                    && failure.generation().is_some() && failure.unstarted.as_ref().unwrap().bound_generation.is_none()),
                "after-capture-reserve" => assert!(retained.registry.is_some() && retained.permit.is_some()),
                "writer-create" => assert!(retained.registry.is_some() && retained.permit.is_some()
                    && retained.owner.is_some()),
                "writer-partial-move" => assert!(retained.registry.is_some() && retained.permit.is_some()
                    && retained.owner.is_none()),
                "after-writer" => assert!(retained.registry.is_some() && retained.prepared.is_some()),
                _ => unreachable!(),
            }
            if phase == "after-writer" {
                let wav = directory.join("EARLY001.WAV");
                let before = std::fs::read(&wav).unwrap();
                assert_eq!(before.len(), 58);
                assert!(matches!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Unconfirmed(_)));
                assert_eq!(std::fs::read(wav).unwrap(), before);
                // Even an accidentally misclassified normal cause cannot
                // retire a failure while a prepared writer remains owned.
                let original = std::mem::replace(&mut failure.cause,
                    PreparationFailureCause::Source("injected mismatch".into()));
                assert!(matches!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Unconfirmed(_)));
                failure.cause = original;
            }
        }
    }

    #[test]
    fn retirement_releases_only_confirmed_empty_prestart_errors_and_preserves_reservations() {
        for fail_owner in [true, false] {
            let (_temp, wav, mut failure) = retirement_fixture(HostKind::Wasapi, fail_owner);
            assert_eq!(matches!(failure.cause(), PreparationFailureCause::PreparedOwner { .. }), fail_owner);
            assert_eq!(matches!(failure.cause(), PreparationFailureCause::Writer {
                error: PreparedReservedCreateError::Invalid { .. }, .. }), !fail_owner);
            let request_id = failure.request().request_id.clone();
            let database = failure.request().database_path.clone();
            let generation = failure.generation().unwrap().generation;
            assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Released);
            let report = failure.retirement_stop_report().unwrap();
            assert!(report.quiescent && report.native_closed);
            assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Released);
            assert!(!wav.exists());
            assert!(CaptureRegistryV2::lookup_read_only(&database, &request_id).unwrap().is_some());
            let db = rusqlite::Connection::open(&database).unwrap();
            let persisted:i64 = db.query_row("SELECT generation FROM audio_stream_generations_v1 WHERE request_id=?1", [&request_id], |row| row.get(0)).unwrap();
            assert_eq!(persisted as u64, generation.get());
        }
    }

    #[test]
    fn retirement_keeps_original_owner_on_timeout_and_native_asio_failure() {
        let (_temp, _wav, mut failure) = retirement_fixture(HostKind::Wasapi, true);
        assert!(matches!(failure.cause(), PreparationFailureCause::PreparedOwner { .. }));
        let sender = failure.unstarted.as_mut().unwrap().worker.synthetic_retirement_defer_wasapi();
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Pending);
        assert!(failure.retirement_stop_report().is_none());
        sender.send(None).unwrap();
        assert_eq!(failure.retire_unstarted(Duration::from_secs(1)), PreparationRetirement::Released);

        let (_temp, _wav, mut failure) = retirement_fixture(HostKind::Asio, false);
        assert!(matches!(failure.cause(), PreparationFailureCause::Writer { .. }));
        let sender = failure.unstarted.as_mut().unwrap().worker.synthetic_retirement_defer_asio();
        sender.send(Err("injected ASIO close failure".into())).unwrap();
        assert!(matches!(failure.retire_unstarted(Duration::from_secs(1)),
            PreparationRetirement::Unconfirmed(reason) if reason.contains("native input close")));
        assert!(matches!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Unconfirmed(_)));
        assert!(failure.retirement_stop_report().is_none());
    }

    #[test]
    fn retirement_rejects_failed_start_before_draining_accepted_samples() {
        let (_temp, _wav, mut failure) = retirement_fixture(HostKind::Wasapi, false);
        assert!(matches!(failure.cause(), PreparationFailureCause::Writer { .. }));
        let worker = &mut failure.unstarted.as_mut().unwrap().worker;
        assert!(worker.synthetic_retirement_failed_start(&[0.25, -0.5]).is_err());
        let before = worker.synthetic_retirement_queued();
        assert_eq!(before, (1, 1));
        assert!(matches!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Unconfirmed(_)));
        let after = failure.unstarted.as_ref().unwrap().worker.synthetic_retirement_queued();
        assert_eq!(after, before);
    }

    #[test]
    fn retirement_rejects_an_owner_from_another_source_even_with_same_generation() {
        let (_temp, _wav, mut failure) = retirement_fixture(HostKind::Wasapi, false);
        let generation = failure.generation().unwrap().generation.get();
        let mut other = CpalCaptureWorker::synthetic_unstarted_for_retirement(&failure.request().input, 8).unwrap();
        other.set_stream_generation(generation).unwrap();
        let wrong_owner = other.reserved_capture_owner().unwrap();
        let original = match &mut failure.cause {
            PreparationFailureCause::Writer { error:PreparedReservedCreateError::Invalid { owner, .. }, .. } =>
                std::mem::replace(owner, wrong_owner),
            _ => panic!("expected writer validation failure"),
        };
        assert!(matches!(failure.retire_unstarted(Duration::ZERO),
            PreparationRetirement::Unconfirmed(reason) if reason.contains("another input")));
        match &mut failure.cause {
            PreparationFailureCause::Writer { error:PreparedReservedCreateError::Invalid { owner, .. }, .. } => { *owner = original; }
            _ => unreachable!(),
        }
        assert_eq!(failure.retire_unstarted(Duration::ZERO), PreparationRetirement::Released);
    }
}

/// One source, one event and one reserved writer. Keep it on its capture
/// thread. Never dispose of this value after an unresolved shutdown timeout.
#[must_use = "retain the capture session until its owner and recovery state are resolved"]
pub struct ReservedCaptureSession {
    core: SessionCore<CpalCaptureWorker>,
    registry: Option<CaptureRegistryV2>,
    generation: GenerationReservation,
    reservation_fingerprint: [u8; 32],
    history: Option<ReservedHistoryState>,
    archived_live: Option<Arc<LiveRecovery>>,
    archived_raw: Option<ArchivedRawInput>,
}

enum ReservedHistoryState {
    Ready(PreparedReservedHistory),
    Bound {
        bound: BoundReservedHistory,
        retryable: bool,
    },
    Accepted,
    Unknown,
}

fn validate_request(request: &ReservedCaptureSessionInput) -> Result<(), String> {
    request.input.validate_buffers()?;
    if request.input.device_id.trim().is_empty() || request.writer_queue_capacity == 0 {
        return Err("input identity and writer queue capacity are required".into());
    }
    if request.request_id.is_empty()
        || request.request_id.len() > 128
        || !request
            .request_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("unsafe request ID".into());
    }
    if !request.database_path.is_absolute()
        || request.manifest_json.is_empty()
        || request.manifest_json.len() > 128 * 1024
    {
        return Err("invalid database path or manifest length".into());
    }
    let manifest: CaptureManifest =
        serde_json::from_slice(&request.manifest_json).map_err(|e| e.to_string())?;
    let pristine = manifest.canonical_prepared().map_err(|e| e.to_string())?;
    if manifest != pristine
        || manifest.version != MANIFEST_VERSION
        || manifest.phase != ManifestPhase::Prepared
        || manifest
            .run_id
            .eq_ignore_ascii_case(&manifest.audio_data_id)
    {
        return Err("manifest is not an untouched single-window request".into());
    }
    let frames = frames_for_duration(request.input.sample_rate, request.duration_seconds)
        .map_err(|e| e.to_string())?;
    if request.input.sample_rate != manifest.sample_rate
        || frames != manifest.expected_frames
        || request.channels.is_empty()
        || request
            .channels
            .iter()
            .any(|&channel| channel >= usize::from(request.input.channels))
        || request
            .channels
            .iter()
            .enumerate()
            .any(|(i, channel)| request.channels[..i].contains(channel))
        || manifest
            .source_channels
            .iter()
            .copied()
            .map(usize::from)
            .ne(request.channels.iter().copied())
    {
        return Err(
            "source, duration or selected channels differ from the reserved manifest".into(),
        );
    }
    Ok(())
}

impl ReservedCaptureSession {
    /// Opens the exact device without starting it, commits a one-use source
    /// generation and reservation, then creates/syncs the writer and journal.
    /// Call only on the future capture thread, off the trigger/callback path.
    pub fn prepare(request: ReservedCaptureSessionInput) -> Result<Self, PreparationFailure> {
        Self::prepare_inner(request, None, CpalCaptureWorker::open_with_filter)
    }

    /// Production input may share its driver token with its own WASAPI sink.
    pub fn prepare_recording(request: ReservedCaptureSessionInput) -> Result<Self, PreparationFailure> {
        Self::prepare_inner(request, None, CpalCaptureWorker::open_for_recording)
    }

    /// The ASIO owner opens input and monitor output together before the real
    /// capture gate. A monitor-only refusal is returned alongside valid input.
    pub fn prepare_recording_with_asio_monitor(
        request: ReservedCaptureSessionInput,
        route: OutputRoute,
        receiver: LiveMonitorReceiver,
        control: LiveMonitorControl,
    ) -> Result<(Self, Option<String>), PreparationFailure> {
        let mut monitor_error = None;
        let monitor = crate::cpal_input::AsioMonitorRequest {
            route,
            receiver,
            control,
        };
        let session = Self::prepare_inner(request, None, |config, capacity, filter_policy| {
            let (worker, error) = CpalCaptureWorker::open_for_recording_with_asio_monitor(
                config, capacity, filter_policy, monitor,
            )?;
            monitor_error = error;
            Ok(worker)
        })?;
        Ok((session, monitor_error))
    }

    pub fn try_share_wasapi_monitor(&self) -> Result<crate::audio_process_lease::WasapiMonitorPermit, String> {
        self.core.worker.try_share_wasapi_monitor()
    }

    /// Explicit WASAPI-only historical capture. Reserve a bounded history
    /// ring and evidence storage before starting the source. This does not
    /// qualify driver/ADC timing or turn a software observation into a
    /// physical trigger. ASIO continues to use `prepare` instead.
    pub fn prepare_with_pretrigger(
        request: ReservedCaptureSessionInput,
        options: PretriggerOptions,
    ) -> Result<Self, PreparationFailure> {
        Self::prepare_inner(request, Some(options), CpalCaptureWorker::open_with_filter)
    }

    fn prepare_inner(
        request: ReservedCaptureSessionInput,
        options: Option<PretriggerOptions>,
        open: impl FnOnce(&InputConfig, usize, CaptureFilterPolicy) -> Result<CpalCaptureWorker, String>,
    ) -> Result<Self, PreparationFailure> {
        macro_rules! fail {
            ($cause:expr) => {
                return Err(PreparationFailure {
                    request,
                    generation: None,
                    cause: $cause,
                    unstarted: None,
                    retained: None,
                    retirement_stop_report: None,
                })
            };
        }
        if let Err(error) = validate_request(&request) {
            fail!(PreparationFailureCause::Invalid(error));
        }
        if options.is_some() && request.input.host != HostKind::Wasapi {
            fail!(PreparationFailureCause::Invalid(
                "pretrigger history requires WASAPI".into()
            ));
        }
        let worker =
            match open(&request.input, request.writer_queue_capacity, request.filter_policy) {
                Ok(worker) => worker,
                Err(error) => fail!(PreparationFailureCause::Source(error)),
            };
        let mut state = PreparationState::new(worker);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.prepare(&request, options)
        }));
        let ready = state.worker.is_some() && state.generation.is_some()
            && state.bound_generation == state.generation.as_ref().map(|g| g.generation.get())
            && state.registry.is_some() && state.prepared.is_some() && state.reservation_fingerprint.is_some()
            && state.generation_registry.is_none() && state.generation_permit.is_none()
            && state.permit.is_none() && state.owner.is_none()
            && state.history.is_some() == options.is_some();
        let mut cause = match result {
            Ok(Ok(())) if ready => {
                let worker = state.worker.take().expect("checked source owner");
                let prepared = state.prepared.take().expect("checked prepared writer");
                let registry = state.registry.take().expect("checked capture registry");
                let generation = state.generation.take().expect("checked generation");
                let reservation_fingerprint = state.reservation_fingerprint.take().expect("checked reservation fingerprint");
                let history = state.history.take().map(ReservedHistoryState::Ready);
                return Ok(Self {
                    core: SessionCore::new(worker, prepared, request.duration_seconds, request.channels),
                    registry: Some(registry), generation, reservation_fingerprint, history,
                    archived_live: None, archived_raw: None,
                });
            }
            Ok(Ok(())) => PreparationFailureCause::UnexpectedPanic { phase: "inconsistent preparation result" },
            Ok(Err(cause)) => cause,
            Err(payload) => {
                // An arbitrary panic payload may itself panic while dropping.
                // Keep the exact source/owners even in that case; this leaks
                // only the payload of an already unresolved exceptional path.
                std::mem::forget(payload);
                PreparationFailureCause::UnexpectedPanic { phase: state.phase }
            },
        };
        let unstarted = state.worker.take().map(|worker| UnstartedOwner {
            worker, bound_generation: state.bound_generation,
        });
        if unstarted.is_none() {
            cause = PreparationFailureCause::UnexpectedPanic { phase: "source owner missing" };
        }
        let generation = state.generation.take();
        Err(PreparationFailure {
            request, generation, cause, unstarted, retained: Some(state), retirement_stop_report: None,
        })
    }
    pub fn generation(&self) -> &GenerationReservation {
        &self.generation
    }
    /// Fingerprint of the exact fresh V2 permit, frozen before writer creation.
    /// Returning it does not read SQLite or certify a later file or commit.
    #[doc(hidden)]
    pub fn live_pcm_reservation_fingerprint(&self) -> [u8; 32] {
        self.reservation_fingerprint
    }
    pub fn owner_state(&self) -> ReservedOwnerState {
        if matches!(self.history.as_ref(), Some(ReservedHistoryState::Unknown)) {
            return ReservedOwnerState::OutcomeUnknown {
                capture_id: self.core.capture_id,
            };
        }
        self.core.owner_state()
    }
    pub fn start(&mut self) -> Result<(), String> {
        self.core.start()
    }
    /// Test-only fault: retain the first whole source block whose absolute
    /// start reaches this frame, before any engine projection. The caller is
    /// responsible for additionally restricting this to its fixture database.
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    #[doc(hidden)]
    pub fn set_test_uncommitted_failure_frame(&mut self, threshold: u64) -> Result<(), String> {
        if self.core.start_attempted || self.core.stopping || self.core.transferred {
            return Err("test raw failure must be configured before source start".into());
        }
        self.core.worker.set_test_uncommitted_failure_frame(threshold)
    }
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    #[doc(hidden)]
    pub fn set_test_mixed_admission_failure_frame(&mut self, threshold: u64) -> Result<(), String> {
        if self.core.start_attempted || self.core.stopping || self.core.transferred {
            return Err("test mixed failure must be configured before source start".into());
        }
        self.core.worker.set_test_mixed_admission_failure_frame(threshold)
    }
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    #[doc(hidden)]
    pub fn set_test_unknown_failure_frame(&mut self, threshold: u64) -> Result<(), String> {
        if self.core.start_attempted || self.core.stopping || self.core.transferred {
            return Err("test unknown commit must be configured before source start".into());
        }
        self.core.worker.set_test_unknown_failure_frame(threshold)
    }
    /// Arm the original writer at source frame zero, then start the new
    /// input. An error still requires the usual stop and ownership checks:
    /// the prepared writer may have been handed off before start failed.
    pub fn start_from_first_sample(&mut self) -> Result<CaptureId, String> {
        let core = &mut self.core;
        if self.history.is_some() || core.start_attempted || core.stopping
            || core.transferred || core.capture_id.is_some() || core.unknown.is_some() {
            return Err("source-start capture requires a new session without pretrigger history".into());
        }
        let prepared = core.prepared.take().ok_or("reserved writer is unavailable")?;
        let id = match core.worker.request_prepared_reserved_from_source_start(
            core.duration_seconds,
            core.channels.clone(),
            prepared,
        ) {
            Ok(id) => id,
            Err(PreparedReservedRequestError::NotSubmitted { reason, prepared }) => {
                core.prepared = Some(prepared);
                return Err(reason);
            }
            Err(PreparedReservedRequestError::OutcomeUnknown { reason, capture_id, recovery }) => {
                core.capture_id = capture_id;
                core.unknown = Some(recovery);
                return Err(reason);
            }
        };
        core.capture_id = Some(id);
        core.start()?;
        Ok(id)
    }

    /// Start the same reserved recording with a best-effort PCM preview. The
    /// device can enqueue callbacks during `start`, while this caller still
    /// owns the session. Attach before it pumps any of those samples. A
    /// preview format mismatch does not affect the recording admission.
    pub fn start_from_first_sample_with_preview(
        &mut self,
        preview: LivePreviewSender,
    ) -> Result<CaptureId, String> {
        let id = self.start_from_first_sample()?;
        self.core.worker.attach_live_preview(id, preview);
        Ok(id)
    }

    /// Attach optional monitoring after source-start admission and before
    /// pumping its first retained frame. Failure leaves recording active.
    pub fn attach_live_monitor(&mut self, monitor: LiveMonitorSender) -> bool {
        let core = &mut self.core;
        if !core.started || core.stopping || core.transferred || core.unknown.is_some()
            || core.event.is_some() || self.history.is_some()
        {
            return false;
        }
        core.capture_id.is_some_and(|id| core.worker.attach_live_monitor(id, monitor))
    }
    pub fn trigger_at(&mut self, observed_at: Instant) -> TriggerOutcome {
        if self.history.is_some() {
            return TriggerOutcome::InvalidState {
                reason: "WASAPI history requires a bound QPC/Instant observation".into(),
            };
        }
        self.core.trigger_at(observed_at)
    }
    /// Submit a QPC and Instant captured at the original event entrance. The
    /// pair and generation are declarations; physical timing remains unknown.
    pub fn trigger_pretrigger(&mut self, observation: PretriggerObservation) -> TriggerOutcome {
        if !self.core.started
            || self.core.stopping
            || self.core.transferred
            || self.core.capture_id.is_some()
            || self.core.unknown.is_some()
        {
            return TriggerOutcome::InvalidState {
                reason: "capture is not awaiting its original event".into(),
            };
        }
        let Some(history) = self.history.take() else {
            return TriggerOutcome::InvalidState {
                reason: "pretrigger history was not prepared".into(),
            };
        };
        let valid = match &history {
            ReservedHistoryState::Ready(_) => true,
            ReservedHistoryState::Bound { bound, retryable } => {
                *retryable && bound.observation() == observation
            }
            _ => false,
        };
        if !valid {
            self.history = Some(history);
            return TriggerOutcome::InvalidState {
                reason: "only the original event may be retried after NeedMoreAudio".into(),
            };
        }
        let Some(writer) = self.core.prepared.take() else {
            self.history = Some(history);
            return TriggerOutcome::InvalidState {
                reason: "reserved writer is unavailable".into(),
            };
        };
        self.core.event = Some(observation.observed_at);
        let result = match history {
            ReservedHistoryState::Ready(prepared) => {
                self.core
                    .worker
                    .submit_reserved_history(prepared, observation, writer)
            }
            ReservedHistoryState::Bound { bound, .. } => {
                self.core.worker.retry_reserved_history(bound, writer)
            }
            _ => unreachable!("history state was checked"),
        };
        match result {
            Ok(id) => {
                self.core.capture_id = Some(id);
                self.history = Some(ReservedHistoryState::Accepted);
                TriggerOutcome::Accepted { id }
            }
            Err(ReservedHistoryError::NotSubmitted {
                reason,
                bound,
                prepared,
            }) => {
                let retryable = reason == PretriggerError::NeedMoreAudio;
                self.core.prepared = Some(prepared);
                self.history = Some(ReservedHistoryState::Bound { bound, retryable });
                match reason {
                    PretriggerError::NeedMoreAudio => TriggerOutcome::NeedMoreAudio,
                    PretriggerError::Ambiguous { earliest, latest } => {
                        TriggerOutcome::Ambiguous { earliest, latest }
                    }
                    other => TriggerOutcome::NotSubmitted {
                        reason: format!("{other:?}"),
                    },
                }
            }
            Err(ReservedHistoryError::OutcomeUnknown {
                reason,
                capture_id,
                recovery,
            }) => {
                self.core.capture_id = capture_id;
                self.core.unknown = Some(recovery);
                self.history = Some(ReservedHistoryState::Unknown);
                TriggerOutcome::OutcomeUnknown { reason, capture_id }
            }
        }
    }
    pub fn pump(&mut self) -> Vec<CaptureEvent> {
        let events = self.core.pump();
        if matches!(self.history.as_ref(), Some(ReservedHistoryState::Accepted)) {
            self.core.worker.stop_received_reserved_window();
        }
        events
    }
    pub fn stop(&mut self, timeout: Duration) -> StopProgress {
        self.stop_with_intent(timeout, StopIntent::Ordinary)
    }
    /// The production controller calls this after an explicit operator stop
    /// and, for PLC, only after admission and acknowledgement of the reset.
    pub fn stop_for_operator(&mut self, timeout: Duration) -> StopProgress {
        self.stop_with_intent(timeout, StopIntent::Operator)
    }
    fn stop_with_intent(&mut self, timeout: Duration, intent: StopIntent) -> StopProgress {
        // An observed event can have protected raw samples even when no
        // writer was admitted. Stopping never silently cancels that guard.
        let mut progress = self.core.stop(timeout, intent);
        if matches!(
            self.history.as_ref(),
            Some(ReservedHistoryState::Bound { .. } | ReservedHistoryState::Unknown)
        ) {
            progress.writers_settled = false;
        }
        progress
    }
    pub fn source_status(&self) -> SourceRecoveryStatus {
        self.core.worker.source_recovery_status()
    }
    /// True only after the same source's native stream and input callbacks
    /// have actually closed, not merely when application acceptance stopped.
    /// This performs a nonblocking retry of the existing teardown state.
    #[doc(hidden)]
    pub fn native_source_closed_for_handoff(&mut self) -> bool {
        self.core.stopping && !self.core.transferred
            && self.core.worker.native_source_closed_for_handoff()
    }
    pub fn recovery_inventory(&mut self) -> Result<RecoveryInventory, String> {
        self.core.worker.recovery_inventory()
    }

    /// Retain the complete currently held raw tail without projection or
    /// acknowledgement. The worker keeps an Arc to every original CPAL slot;
    /// no source or writer owner is released. Background readers may clone
    /// the returned immutable batch, whose metadata is diagnostic if a handoff
    /// was interrupted. No raw replay or business completion is implied.
    #[doc(hidden)]
    pub fn freeze_raw_recovery(&mut self) -> Result<Option<RawRecoveryBatch>, String> {
        if !self.core.stopping || self.core.transferred || self.registry.is_none() {
            return Err("original reserved capture must remain held and stopping".into());
        }
        if !self.core.worker.source_recovery_ready() {
            return Err("input acceptance gate has not reached the stopped recovery barrier".into());
        }
        if !self.core.worker.raw_recovery_triggered() { return Ok(None); }
        if let Some(batch) = self.core.worker.held_raw_recovery_batch() {
            if batch.generation() != &self.generation
                || batch.reservation_fingerprint() != self.reservation_fingerprint {
                return Err("held raw batch belongs to another reservation".into());
            }
            return Ok(Some(batch));
        }
        let manifest = if let Some(prepared) = &self.core.prepared {
            prepared.logical_manifest()
        } else if let Some(unknown) = &self.core.unknown {
            unknown.logical_manifest()
        } else {
            let id = self.core.capture_id.ok_or("original reserved capture identity is unavailable")?;
            self.core.worker.reserved_manifest_for_raw(id)?
        }.clone();
        self.core.worker.freeze_reserved_raw_recovery(
            &self.generation, self.reservation_fingerprint, &manifest,
        )
    }

    /// Share the original retained ledger for an independent diagnostic copy.
    /// The session remains the owner of the source, writer and both ledgers.
    #[doc(hidden)]
    pub fn snapshot_unknown_projected_pcm(
        &self, raw: &RawRecoveryBatch,
    ) -> Result<Option<DiagnosticProjectedRecovery>, String> {
        if self.history.is_some() || !self.core.stopping || self.core.transferred
            || self.registry.is_none() || self.core.unknown.is_some() || self.core.prepared.is_some() {
            return Err("original ordinary reserved capture is unavailable for a projected snapshot".into());
        }
        let id = self.core.capture_id.ok_or("original reserved capture owner is missing")?;
        self.core.worker.snapshot_unknown_projected_pcm(id, raw)
    }

    /// Move the original writer and sealed evidence together only after the
    /// Unknown capture has obtained a verified outcome from the joined writer.
    #[doc(hidden)]
    pub fn retire_unknown_writer(
        &mut self, custody: &mut Option<VerifiedUnknownCustody>,
    ) -> Result<Option<UnknownTerminalOwner>, String> {
        if self.history.is_some() || !self.core.stopping || self.core.transferred
            || self.registry.is_none() || self.core.unknown.is_some() || self.core.prepared.is_some()
            || self.core.finalizer.is_some() || self.archived_live.is_some() || self.archived_raw.is_some() {
            return Err("original ordinary reserved capture is unavailable for writer retirement".into());
        }
        let proof = &custody.as_ref().ok_or("verified diagnostic capture evidence is missing")?.0;
        let raw = proof.raw_batch();
        if raw.generation() != &self.generation || raw.reservation_fingerprint() != self.reservation_fingerprint {
            return Err("retirement evidence belongs to a different reserved capture".into());
        }
        let id = self.core.capture_id.ok_or("original reserved capture owner is missing")?;
        let Some(writer) = self.core.worker.retire_unknown_writer(id, proof.snapshot())? else {
            return Ok(None);
        };
        let registry = self.registry.take().expect("checked original registry");
        let custody = custody.take().expect("checked archive custody").0;
        self.core.transferred = true;
        Ok(Some(UnknownTerminalOwner { writer, _registry: registry, custody }))
    }

    /// Snapshot the single original ordinary recording's retained live PCM
    /// after the source acceptance gate is sealed and the writer has exited.
    /// This never polls writers, changes events, acknowledges data, transfers
    /// the finalizer, or does I/O. It shares budgeted PCM through Arc handles.
    /// `Waiting` is retryable; `Empty` proves no received tail is held;
    /// `Ready` is an independent backup input, not a persistence receipt.
    /// Native ASIO close may still be unconfirmed even when the accepted
    /// prefix is sealed; this snapshot never releases that driver or lease.
    #[doc(hidden)]
    pub fn snapshot_unsettled_live_recovery(&self) -> Result<ReservedLiveRecoverySnapshot, String> {
        if self.history.is_some() {
            return Err("historical or pretrigger recording is not supported by live-only backup".into());
        }
        if self.core.transferred || self.registry.is_none() || self.core.unknown.is_some() {
            return Err("reserved recording ownership has already moved or is unknown".into());
        }
        if !self.core.stopping {
            return Ok(ReservedLiveRecoverySnapshot::Waiting);
        }
        let status = self.core.worker.snapshot_reserved_live_recovery(
            self.core.capture_id, self.generation.generation.get(),
        )?;
        match &status {
            ReservedLiveRecoverySnapshot::Waiting => {},
            ReservedLiveRecoverySnapshot::Empty if self.core.capture_id.is_none() => {
                if self.core.prepared.is_none() || self.core.finalizer.is_some() {
                    return Err("unsubmitted reserved writer ownership is inconsistent".into());
                }
            }
            ReservedLiveRecoverySnapshot::Empty => {
                if self.core.prepared.is_some() || self.core.finalizer.is_none() {
                    return Err("finished reserved writer owner is missing".into());
                }
            }
            ReservedLiveRecoverySnapshot::Ready(recovery) => {
                let finalizer = self.core.finalizer.as_ref().ok_or("finished reserved writer owner is missing")?;
                if self.core.prepared.is_some() || Some(recovery.capture_id) != self.core.capture_id
                    || recovery.metadata.stream_generation != Some(self.generation.generation.get()) {
                    return Err("reserved live recovery owner or generation differs".into());
                }
                let report = finalizer.report();
                if recovery.metadata.actual_wav_path.as_ref() != Some(&report.wav.path)
                    || recovery.metadata.target_frames != Some(report.wav.expected_frames) {
                    return Err("reserved live recovery differs from its original writer".into());
                }
            }
        }
        Ok(status)
    }

    /// Consume the current live ledger only for the same fully synchronized,
    /// read-back and sealed JCR proof. This does not release the original WAV,
    /// manifest, registry or the enclosing capture/storage lease. The caller
    /// must still reconcile the original durable prefix and archived overlap.
    #[doc(hidden)]
    pub fn consume_archived_live_pcm(
        &mut self, proof: &crate::live_pcm_archive::LivePcmHandoff,
    ) -> Result<(), String> {
        if proof.generation() != &self.generation
            || proof.reservation_fingerprint() != self.reservation_fingerprint {
            return Err("archived PCM reservation or stream generation differs".into());
        }
        match self.snapshot_unsettled_live_recovery()? {
            ReservedLiveRecoverySnapshot::Ready(_) => {},
            ReservedLiveRecoverySnapshot::Waiting => return Err("reserved writer or input is still pending".into()),
            ReservedLiveRecoverySnapshot::Empty => return Err("reserved live recovery is no longer present".into()),
        }
        let id = self.core.capture_id.ok_or("reserved capture owner is missing")?;
        let through = proof.snapshot().blocks.last().ok_or("archived live PCM is empty")?.end;
        let finalizer = self.core.finalizer.as_ref().ok_or("finished reserved writer owner is missing")?;
        let report = finalizer.report();
        if let Some(projected) = self.core.worker.validate_held_raw_before_live(
            id, &self.generation, self.reservation_fingerprint,
            &report.wav.path, report.wav.expected_frames,
        )? {
            if projected != through {
                return Err("archived live PCM does not end at the original raw boundary".into());
            }
        }
        let retained = Arc::clone(proof.snapshot());
        self.core.worker.consume_archived_reserved_live_recovery(
            id, self.generation.generation.get(), &retained,
        )?;
        self.archived_live = Some(retained);
        Ok(())
    }

    /// Hand off a sealed, exactly matching known-uncommitted raw tail. The
    /// original batch remains retained here and then by the terminal owner;
    /// this only permits the stopped worker to reach its normal terminal
    /// transfer. The caller must retain the opaque archive proof and outer
    /// lease until the original WAV/live prefix and raw receipt are verified.
    #[doc(hidden)]
    pub fn consume_archived_raw_pcm(
        &mut self, proof: &crate::capture_pcm_archive::RawPcmHandoff,
    ) -> Result<(), String> {
        if self.history.is_some() || !self.core.stopping || self.core.transferred
            || self.registry.is_none() || self.core.unknown.is_some() || self.core.prepared.is_some()
            || self.archived_raw.is_some() {
            return Err("original ordinary reserved capture is not held in a handoff state".into());
        }
        let snapshot = proof.snapshot();
        if snapshot.generation() != &self.generation
            || snapshot.reservation_fingerprint() != self.reservation_fingerprint {
            return Err("archived raw PCM reservation or stream generation differs".into());
        }
        let id = self.core.capture_id.ok_or("reserved capture owner is missing")?;
        let finalizer = self.core.finalizer.as_ref().ok_or("finished reserved writer owner is missing")?;
        let report = finalizer.report();
        // Acquire our replacement owner before removing the worker's Arc.
        let retained = snapshot.clone();
        let archived_live_through = self.archived_live.as_ref()
            .and_then(|snapshot| snapshot.blocks.last()).map(|block| block.end);
        let projected = self.core.worker.consume_archived_reserved_raw_recovery(
            id, &self.generation, self.reservation_fingerprint, snapshot,
            &report.wav.path, report.wav.expected_frames, archived_live_through,
        )?;
        self.archived_raw = Some(ArchivedRawInput { batch: retained, projected_frames: projected });
        Ok(())
    }
    pub fn unknown_recovery(&self) -> Option<&UnknownReservedCapture> {
        self.core.unknown.as_ref()
    }
    pub fn snapshot(&self) -> Result<Option<CaptureSnapshot>, String> {
        self.core
            .capture_id
            .map(|id| self.core.worker.snapshot(id))
            .transpose()
    }

    /// Process-monotonic origin for `CaptureBounds` software timestamps.
    pub fn stream_clock_origin(&self) -> Instant {
        self.core.worker.stream_clock_origin()
    }
    pub fn take_finalizer(&mut self) -> Result<Option<ReservedTerminalOwner>, String> {
        if self.registry.is_none() {
            return Err("capture owner was already transferred".into());
        }
        if !self.core.ready_to_transfer() {
            return Ok(None);
        }
        let Some(finalizer) = self.core.finalizer.take() else {
            return Ok(None);
        };
        let registry = self.registry.take().expect("registry was checked");
        self.core.transferred = true;
        Ok(Some(ReservedTerminalOwner {
            finalizer,
            registry,
            generation: self.generation.clone(),
            reservation_fingerprint: self.reservation_fingerprint,
            archived_live: self.archived_live.take(),
            archived_raw: self.archived_raw.take(),
        }))
    }
    pub fn take_unsubmitted(&mut self) -> Result<Option<ReservedUnsubmittedOwner>, String> {
        if self.registry.is_none() {
            return Err("capture owner was already transferred".into());
        }
        if matches!(
            self.history.as_ref(),
            Some(ReservedHistoryState::Bound { .. } | ReservedHistoryState::Unknown)
        ) {
            return Ok(None);
        }
        if !self.core.ready_to_transfer() {
            return Ok(None);
        }
        let Some(prepared) = self.core.prepared.take() else {
            return Ok(None);
        };
        // The static slot's extra Arc is released while `prepared` still owns
        // the writer, so the caller retains its final lock and drop authority.
        self.history = None;
        let registry = self.registry.take().expect("registry was checked");
        self.core.transferred = true;
        Ok(Some(ReservedUnsubmittedOwner { prepared, registry }))
    }
}
