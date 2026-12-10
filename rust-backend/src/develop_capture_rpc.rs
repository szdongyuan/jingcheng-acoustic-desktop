//! Manual capture windows from a resident CPAL source, with independent
//! durable storage and cancellation for each configuration.

use crate::current_meter_rpc::CurrentView;
use crate::develop_capture_plan::{
    capture_source_identity, fit_capture_ai_context, frozen_golden_references,
    unavailable_golden_references, CapturePlan, GoldenReferenceTiming, GOLDEN_REFERENCES,
};
use crate::develop_capture_store::{
    AcceptedCapture, CaptureStore, CaptureTerminal, CaptureTrigger, CaptureWavSeal,
    NonAnalysisTerminalState, PlcObservedCursor, VerifiedCaptureAudio,
};
use crate::develop_live_monitor::DevelopLiveMonitor;
use crate::develop_native_binding::NativeBinding;
use crate::develop_plc_trigger_input::FrozenPlcInput;
use crate::develop_resident_actor::{
    ResidentEnd, ResidentFleet, ResidentSource, ResidentWindow, MAX_RECORDINGS,
};
use crate::develop_run_judgment::{reserve_unique_run_id, sanitize_run_sn_token, RunIdReservation};
use crate::develop_station_plan::{StationPlan, StationRunPlan};
use crate::develop_volatile_recovery::{self, VolatileRunInput};
use crate::runtime_resources::{BackgroundIo, RuntimeResources, Work};
use crate::{database, test_run_plan};
use jingchen_backend::capture_registry::generate_wav_name;
use jingchen_backend::cpal_input::InputConfig;
use jingchen_backend::develop_capture_audio::{
    AppendFailure, DevelopArtifactIdentity, DevelopAudioProgress, DevelopAudioSpec, DevelopCreateFailure,
    DevelopAudioWriter, ProjectedChunk, MAX_CONTEXT_BYTES,
};
use jingchen_backend::develop_capture_source::{ProjectedBlock, SourceOutcome};
use jingchen_backend::develop_resident_input::{ResidentTicketObservation, ResidentTriggerTicket, ResidentUnprocessedTail};
use jingchen_backend::dyblue_protocol::DyblueInputType;
use jingchen_backend::plc_trigger::DetectedTrigger;
use jingchen_backend::wav_store::DurablePayloadDigest;
use jingchen_backend::wav_validation::WavEncoding;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

type Result<T> = std::result::Result<T, (&'static str, String)>;
const RECENT_RUNS: usize = 24;
const MAX_CALLBACK_BYTES: usize = 4 * 1024 * 1024;
const PENDING_AUDIO_BYTES: usize = 64 * 1024 * 1024;
const MAX_PREPARATION_BLOCKS: usize = 8192;
const CHECKPOINT_BYTES: usize = 32 * 1024 * 1024;
const CHECKPOINT_PERIOD: Duration = Duration::from_millis(250);
const PLC_WORKORDER_WAIT: Duration = Duration::from_secs(8);
const WINDOW_METADATA_POLL: Duration = Duration::from_millis(5);
const MAX_SCANS_PER_SESSION: usize = 65_536;
const MAX_WORKORDER_TEXT_BYTES: usize = 1024;
static GOLDEN_READERS: AtomicUsize = AtomicUsize::new(0);

#[path = "develop_live_preview.rs"]
mod preview;

pub(crate) struct PlcRecordingRequest {
    pub(crate) station: Arc<StationPlan>,
    pub(crate) source: Arc<ResidentSource>,
    pub(crate) trigger: DetectedTrigger,
    pub(crate) ticket: ResidentTriggerTicket,
    pub(crate) workorder: Receiver<Result<Arc<StationRunPlan>>>,
    pub(crate) checkpoint: Arc<OnceLock<PlcCaptureCheckpoint>>,
    pub(crate) golden_references: Option<Arc<Value>>,
}

/// Issued by the writer after a published native prefix has been synced to
/// its WAV and JCR under the original run identity. It is a start-admission
/// receipt, separate from a result, final analysis, or physical clock proof.
pub(crate) struct PlcCaptureCheckpoint {
    identity: DevelopArtifactIdentity,
    observation: PlcObservedCursor,
    prefix: DurablePayloadDigest,
}

impl PlcCaptureCheckpoint {
    pub(crate) fn run_id(&self) -> &str {
        &self.identity.run_id
    }

    pub(crate) fn frames(&self) -> u64 {
        self.prefix.frames
    }

    pub(crate) fn source_start_frame(&self) -> u64 {
        self.observation.first_source_frame()
    }

    pub(crate) fn matches(&self, plc_id: i64, trigger: DetectedTrigger) -> bool {
        self.observation.matches(plc_id, trigger)
    }

    pub(crate) fn source_evidence(&self) -> [u8; 32] {
        Sha256::digest(
            json!({
                "schema":"develop-plc-capture-checkpoint/v1", "identity":self.identity,
                "observation":self.observation.wire(), "frames":self.prefix.frames.to_string(),
                "pcm16_sha256":self.prefix.sha256,
            })
            .to_string()
            .as_bytes(),
        )
        .into()
    }
}

#[derive(Default)]
pub(crate) struct ManualRecorder {
    data: PathBuf,
    jobs: Vec<Job>,
    fleet: Arc<ResidentFleet>,
    live_monitor: Arc<DevelopLiveMonitor>,
    saved_notify: Arc<AtomicBool>,
    wake_handle: crate::WakeHandle,
    recovery_worker: Option<JoinHandle<()>>,
    scans: ScanLedger,
    preview: Option<preview::Hub>,
}

/// An in-memory ingress reservation is installed before capture admission.
/// It is retained for the entire authenticated session, even after a job's
/// ordinary status has aged out. It is not a cross-restart idempotency claim.
#[derive(Default)]
struct ScanLedger {
    session: Option<u64>,
    entries: HashMap<String, ScanSlot>,
}

struct ScanSlot {
    declaration: [u8; 32],
    run_id: Option<String>,
}

#[derive(Clone)]
struct ScannerRequest {
    config_id: i64,
    config_generation: Option<String>,
    scan_id: String,
    sn: String,
    model: Option<String>,
}

impl ScannerRequest {
    fn parse(params: &Value) -> Result<Self> {
        let invalid = || ("INVALID_ARGUMENT", "扫码请求、配置代次或工单无效".into());
        let config_id = params["config_id"]
            .as_str()
            .filter(|value| {
                (1..=19).contains(&value.len())
                    && !value.starts_with('0')
                    && value.bytes().all(|byte| byte.is_ascii_digit())
            })
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or_else(invalid)?;
        let config_generation = match params.get("config_generation") {
            Some(Value::Null) => None,
            Some(Value::String(value))
                if jingchen_backend::config_id_history::is_generation(value) =>
            {
                Some(value.clone())
            }
            _ => return Err(invalid()),
        };
        let scan_id = params["scan_id"]
            .as_str()
            .filter(|value| {
                (1..=64).contains(&value.len())
                    && value.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
                    })
            })
            .ok_or_else(invalid)?
            .to_owned();
        let sn = params["workorder"]["sn"]
            .as_str()
            .map(str::trim)
            .filter(|value| {
                !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
            })
            .ok_or_else(invalid)?
            .to_owned();
        let raw_model = params["workorder"]
            .get("model")
            .or_else(|| params["workorder"].get("product_model"));
        let model = match raw_model {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
                    return Err(invalid());
                }
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Some(_) => return Err(invalid()),
        };
        Ok(Self { config_id, config_generation, scan_id, sn, model })
    }

    fn declaration(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(b"develop-scanner-request/v1\0");
        digest.update(self.config_id.to_le_bytes());
        match &self.config_generation {
            Some(generation) => { digest.update([1]); digest.update(generation.as_bytes()); }
            None => digest.update([0]),
        }
        digest.update((self.sn.len() as u64).to_le_bytes());
        digest.update(self.sn.as_bytes());
        match &self.model {
            Some(model) => {
                digest.update([1]);
                digest.update((model.len() as u64).to_le_bytes());
                digest.update(model.as_bytes());
            }
            None => digest.update([0]),
        }
        digest.finalize().into()
    }
}

impl ScanLedger {
    fn reserve(&mut self, session: u64, request: &ScannerRequest) -> Result<()> {
        if self.session != Some(session) {
            self.entries.clear();
            self.session = Some(session);
        }
        let declaration = request.declaration();
        if let Some(existing) = self.entries.get(&request.scan_id) {
            if existing.declaration != declaration {
                return Err(("SCAN_ID_CONFLICT", "扫码编号已用于另一配置、代次或工单".into()));
            }
            return match &existing.run_id {
                Some(run_id) => Err(("SCAN_DUPLICATE", format!("此扫码已提交，请核对原录音 {run_id}"))),
                None => Err(("SCAN_OUTCOME_UNKNOWN", "此扫码的原提交结果待核对，不能重复录音".into())),
            };
        }
        if self.entries.len() >= MAX_SCANS_PER_SESSION {
            return Err(("SCAN_SESSION_LIMIT", "本次登录的扫码记录已满，请重新登录后再扫码".into()));
        }
        self.entries.insert(request.scan_id.clone(), ScanSlot { declaration, run_id: None });
        Ok(())
    }

    fn mark_started(&mut self, session: u64, scan_id: &str, run_id: &str) {
        if self.session == Some(session) {
            if let Some(slot) = self.entries.get_mut(scan_id) {
                slot.run_id = Some(run_id.to_owned());
            }
        }
    }
}

struct Job {
    session: u64,
    config_id: i64,
    trigger: CaptureTrigger,
    capture_id: String,
    control: Arc<Control>,
    worker: JoinHandle<()>,
}

struct Control {
    capture_id: String,
    canceled: Arc<AtomicBool>,
    writer_failed: Arc<AtomicBool>,
    saved_notify: Arc<AtomicBool>,
    wake: crate::WakeHandle,
    status: Mutex<Status>,
    run_reservation: Mutex<Option<RunIdReservation>>,
    volatile_recovery: Mutex<Option<Arc<PendingRecovery>>>,
    preparation_custody: Mutex<Option<PreparationCustody>>,
    preview: Arc<preview::View>,
    current: Arc<CurrentView>,
}

struct CurrentStopGuard<'a>(&'a CurrentView);

impl Drop for CurrentStopGuard<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[derive(Default)]
struct VolatileRecovery {
    projected: Vec<ProjectedChunk>,
    raw_tail: Option<Arc<ResidentUnprocessedTail>>,
}

impl VolatileRecovery {
    fn block_count(&self) -> usize {
        self.projected.len() + self.raw_tail.as_ref().map_or(0, |tail| tail.len())
    }
}

struct RecoveryContext {
    data_dir: PathBuf,
    run_id: String,
    sample_rate: u32,
    source_channels: u16,
    columns: Vec<u16>,
    generation: u64,
    window_start: u64,
    target: u64,
}

struct PendingRecovery {
    context: RecoveryContext,
    durable_frames: u64,
    wav_path: Option<PathBuf>,
    audio: VolatileRecovery,
}

#[derive(Default)]
struct WorkorderSummary {
    sn: Option<String>,
    model: Option<String>,
}

impl WorkorderSummary {
    fn from_json(workorder: &Value) -> Self {
        let text = |keys: [&str; 2]| {
            keys.into_iter()
                .find_map(|key| workorder[key].as_str().and_then(trimmed_workorder_text))
                .map(str::to_owned)
        };
        Self {
            sn: text(["sn", "barcode"]),
            model: text(["model", "product_model"]),
        }
    }
}

fn trimmed_workorder_text(text: &str) -> Option<&str> {
    // Match the capture plan's raw byte bound before trimming or copying.
    if text.len() > MAX_WORKORDER_TEXT_BYTES || text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

struct Status {
    run_id: String,
    sn: Option<String>,
    model: Option<String>,
    phase: &'static str,
    frame_origin: &'static str,
    target: u64,
    received: u64,
    durable: u64,
    native_accepted: u64,
    source_generation: Option<u64>,
    source_start: Option<u64>,
    output: Option<PathBuf>,
    preparation_journal_path: Option<PathBuf>,
    audio_id: Option<String>,
    recovery_path: Option<PathBuf>,
    recovery_sha256: Option<String>,
    recovery_error: Option<String>,
    detail: Option<String>,
    code: Option<&'static str>,
}

impl Status {
    fn set_workorder(&mut self, workorder: WorkorderSummary) {
        self.sn = workorder.sn;
        self.model = workorder.model;
    }
}

impl Control {
    #[cfg(test)]
    fn new(saved_notify: Arc<AtomicBool>) -> Self {
        Self::with_wake(saved_notify, crate::WakeHandle::default())
    }

    #[cfg(test)]
    fn with_wake(saved_notify: Arc<AtomicBool>, wake: crate::WakeHandle) -> Self {
        Self::build(String::new(), String::new(), None, saved_notify, wake)
    }

    fn with_identity(
        capture_id: String,
        reservation: RunIdReservation,
        saved_notify: Arc<AtomicBool>,
        wake: crate::WakeHandle,
    ) -> Self {
        let run_id = reservation.run_id().to_owned();
        Self::build(capture_id, run_id, Some(reservation), saved_notify, wake)
    }

    fn build(
        capture_id: String,
        run_id: String,
        reservation: Option<RunIdReservation>,
        saved_notify: Arc<AtomicBool>,
        wake: crate::WakeHandle,
    ) -> Self {
        Self {
            capture_id,
            canceled: Arc::new(AtomicBool::new(false)),
            writer_failed: Arc::new(AtomicBool::new(false)),
            saved_notify,
            wake,
            status: Mutex::new(Status {
                run_id,
                sn: None,
                model: None,
                phase: "preparing",
                frame_origin: "resident_cursor",
                target: 0,
                received: 0,
                durable: 0,
                native_accepted: 0,
                source_generation: None,
                source_start: None,
                output: None,
                preparation_journal_path: None,
                audio_id: None,
                recovery_path: None,
                recovery_sha256: None,
                recovery_error: None,
                detail: None,
                code: None,
            }),
            run_reservation: Mutex::new(reservation),
            volatile_recovery: Mutex::new(None),
            preparation_custody: Mutex::new(None),
            preview: Arc::new(preview::View::new()),
            current: Arc::default(),
        }
    }

    fn current_run_id(&self) -> String {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .run_id
            .clone()
    }

    fn has_uncertain_commit(&self) -> bool {
        self.status
            .lock()
            .map_or(true, |status| status.phase == "commit_pending")
    }

    fn release_reservation_unless_uncertain(&self) {
        if !self.has_uncertain_commit() {
            self.run_reservation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
        }
    }

    fn resolve_plc_workorder(
        &self,
        workorder: WorkorderSummary,
        reservation: RunIdReservation,
    ) -> String {
        let final_run_id = reservation.run_id().to_owned();
        self.update(|status| {
            status.set_workorder(workorder);
            status.run_id = final_run_id.clone();
        });
        *self
            .run_reservation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reservation);
        self.wake.wake();
        final_run_id
    }

    fn start_current(
        &self,
        observation: ResidentTicketObservation,
        plan: &CapturePlan,
    ) -> CurrentStopGuard<'_> {
        self.current.observe_develop_start(
            observation.observation_end,
            plan.spec.sample_rate,
            plan.spec.expected_frames,
        );
        self.current.start_detached(plan.current_meter.clone());
        CurrentStopGuard(&self.current)
    }

    fn update(&self, edit: impl FnOnce(&mut Status)) {
        edit(
            &mut self
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    fn progress(&self, progress: DevelopAudioProgress) {
        self.update(|status| {
            status.received = progress.received_frames;
            status.durable = progress.durable_frames;
            if status.received == status.target || self.canceled.load(Ordering::Acquire) {
                status.phase = "saving";
            }
        });
    }

    fn retain_recovery(&self, context: RecoveryContext, audio: VolatileRecovery) {
        if audio.block_count() != 0 {
            let (durable_frames, wav_path) = {
                let status = self
                    .status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (status.durable, status.output.clone())
            };
            *self
                .volatile_recovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(Arc::new(PendingRecovery {
                    context,
                    durable_frames,
                    wav_path,
                    audio,
                }));
        }
    }

    fn retain_preparation_custody(&self, custody: Option<PreparationCustody>) {
        if let Some(custody) = custody {
            *self.preparation_custody.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(custody);
        }
    }

    fn release_preparation_after_recovery(&self) -> Result<()> {
        // The preparation failure owns no samples. Its original empty or
        // unbound WAV/JCR can be released only once the source tail is either
        // absent or independently persisted; files themselves are not removed.
        let pending = self.volatile_recovery.lock().map_err(internal)?;
        if pending.is_none() {
            self.preparation_custody.lock().map_err(internal)?.take();
        }
        Ok(())
    }

    fn persist_recovery(&self) -> Result<()> {
        // A status poll and another configuration's writer never wait on
        // this diagnostic copy's file sync.
        let pending = { self.volatile_recovery.lock().map_err(internal)?.clone() };
        let Some(pending) = pending else {
            return self.release_preparation_after_recovery();
        };
        let context = &pending.context;
        let recovery = develop_volatile_recovery::persist(
            &context.data_dir,
            &VolatileRunInput {
                run_id: &context.run_id,
                sample_rate: context.sample_rate,
                source_channels: context.source_channels,
                physical_columns: &context.columns,
                source_generation: Some(context.generation),
                window_start: Some(context.window_start),
                target_frames: context.target,
                durable_frames: pending.durable_frames,
                wav_path: pending.wav_path.as_deref(),
                projected: &pending.audio.projected,
                raw_tail: pending.audio.raw_tail.as_deref(),
            },
        );
        match recovery {
            Ok(Some(verified))
                if verified.projected_blocks + verified.raw_packets
                    == pending.audio.block_count() =>
            {
                self.update(|status| {
                    status.recovery_path = Some(verified.path);
                    status.recovery_sha256 = Some(
                        verified
                            .content_sha256
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect(),
                    );
                    status.recovery_error = None;
                });
                let mut held = self.volatile_recovery.lock().map_err(internal)?;
                if held
                    .as_ref()
                    .is_some_and(|held| Arc::ptr_eq(held, &pending))
                {
                    held.take();
                }
                drop(held);
                self.release_preparation_after_recovery()
            }
            Ok(_) => Err(internal("恢复副本未确认全部待保全采样块")),
            Err((code, detail)) => {
                self.update(|status| status.recovery_error = Some(detail.clone()));
                Err((code, detail))
            }
        }
    }
}

impl ManualRecorder {
    pub(crate) fn new(fleet: Arc<ResidentFleet>, data: PathBuf) -> Self {
        Self::with_monitor(fleet, data, Arc::new(DevelopLiveMonitor::default()))
    }

    pub(crate) fn with_monitor(fleet: Arc<ResidentFleet>, data: PathBuf, live_monitor: Arc<DevelopLiveMonitor>) -> Self {
        Self {
            data,
            jobs: Vec::new(),
            fleet,
            live_monitor,
            saved_notify: Arc::new(AtomicBool::new(false)),
            wake_handle: crate::WakeHandle::default(),
            recovery_worker: None,
            scans: ScanLedger::default(),
            preview: preview::Hub::start().ok(),
        }
    }

    pub(crate) fn set_wake_handle(&mut self, wake_handle: crate::WakeHandle) {
        self.wake_handle = wake_handle;
    }

    pub(crate) fn take_saved_notification(&self) -> bool {
        self.saved_notify.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn has_active_workers(&self) -> bool {
        self.jobs.iter().any(|job| !job.worker.is_finished())
    }

    pub(crate) fn live_monitor_snapshot(&self) -> Value {
        self.live_monitor.snapshot()
    }

    pub(crate) fn release_idle_monitor_grace(&self) {
        self.live_monitor.release_idle_grace();
    }

    pub(crate) fn runtime_phase(&self) -> &'static str {
        let mut phase = "idle";
        let mut commit_pending = false;
        for job in &self.jobs {
            if job.worker.is_finished() {
                if job.has_recovery() {
                    return "recovery_pending";
                }
                commit_pending |= job.has_uncertain_commit();
                continue;
            }
            match job.control.status.lock().map(|status| status.phase) {
                Ok("capturing") => phase = "capturing",
                Ok("preparing") if phase != "capturing" => phase = "preparing",
                _ if phase == "idle" => phase = "saving",
                _ => {}
            }
        }
        if phase == "idle" && commit_pending { "commit_pending" } else { phase }
    }

    pub(crate) fn start(
        &mut self,
        config_path: PathBuf,
        config_id: i64,
        workorder: Value,
        session: u64,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value> {
        let live_monitor = Arc::clone(&self.live_monitor);
        let data = self.data.clone();
        self.enqueue(
            config_id,
            session,
            CaptureTrigger::Manual,
            resources,
            WorkorderSummary::from_json(&workorder),
            move |run_id, control, fleet, monitor_order| {
                capture(
                    data,
                    config_path,
                    config_id,
                    workorder,
                    None,
                    run_id,
                    control,
                    fleet,
                    &live_monitor,
                    monitor_order,
                )
            },
        )
    }

    /// The dispatcher admits scanner ingress for its single selected
    /// configuration only once the factory confirms local capture is available.
    pub(crate) fn start_scan(
        &mut self,
        config_path: PathBuf,
        params: &Value,
        session: u64,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value> {
        let request = ScannerRequest::parse(params)?;
        self.scans.reserve(session, &request)?;
        let scan_id = request.scan_id.clone();
        let config_id = request.config_id;
        let mut workorder = json!({"barcode": request.sn.clone()});
        if let Some(model) = &request.model {
            workorder["product_model"] = json!(model);
        }
        let live_monitor = Arc::clone(&self.live_monitor);
        let data = self.data.clone();
        let outcome = self.enqueue(
            config_id,
            session,
            CaptureTrigger::Scanner,
            resources,
            WorkorderSummary::from_json(&workorder),
            move |run_id, control, fleet, monitor_order| {
                capture(
                    data,
                    config_path,
                    config_id,
                    workorder,
                    Some(request),
                    run_id,
                    control,
                    fleet,
                    &live_monitor,
                    monitor_order,
                )
            },
        );
        if let Ok(value) = &outcome {
            if let Some(run_id) = value["run_id"].as_str() {
                self.scans.mark_started(session, &scan_id, run_id);
            }
        }
        outcome
    }

    pub(crate) fn start_plc(
        &mut self,
        request: PlcRecordingRequest,
        session: u64,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value> {
        self.try_start_plc(request, session, resources)
            .map_err(|(_, error)| error)
    }

    pub(crate) fn try_start_plc(
        &mut self,
        request: PlcRecordingRequest,
        session: u64,
        resources: &Arc<RuntimeResources>,
    ) -> std::result::Result<Value, (Option<PlcRecordingRequest>, (&'static str, String))> {
        let config_id = request.station.capture().config_id;
        let lease = match self.reserve_enqueue(config_id, resources) {
            Ok(lease) => lease,
            Err(error @ ("BACKEND_BUSY" | "CAPTURE_BUSY" | "ANALYSIS_COMMIT_PENDING", _)) => {
                return Err((Some(request), error));
            }
            Err(error) => return Err((None, error)),
        };
        let live_monitor = Arc::clone(&self.live_monitor);
        let data = self.data.clone();
        self.spawn_with_lease(
            config_id,
            session,
            CaptureTrigger::Plc,
            lease,
            WorkorderSummary::default(),
            move |run_id, control, _, monitor_order| {
                capture_plc(&data, request, run_id, control, &live_monitor, monitor_order)
            },
        )
        .map_err(|error| (None, error))
    }

    fn reserve_enqueue(
        &self,
        _config_id: i64,
        resources: &Arc<RuntimeResources>,
    ) -> Result<crate::runtime_resources::Lease> {
        if self.jobs.iter().any(Job::has_recovery) {
            return Err((
                "CAPTURE_RECOVERY_PENDING",
                "仍有未落盘的录音采样，内存中的原样本已保留".into(),
            ));
        }
        let total_unfinished = self.jobs.iter().filter(|job| !job.worker.is_finished()).count();
        if total_unfinished >= MAX_RECORDINGS {
            return Err((
                "CAPTURE_BUSY",
                "同时录音数已达上限，请等待任一录音完成后重试".into(),
            ));
        }
        if self.jobs.len() >= RECENT_RUNS && !self.jobs.iter().any(|job| {
            job.worker.is_finished() && !job.has_recovery() && !job.has_uncertain_commit()
        }) {
            return Err(("CAPTURE_HISTORY_PENDING", "录音登记待核对记录已满，请先处理已有记录".into()));
        }
        // An already-running analysis commit and this resident window may
        // share the same process-owned storage token. Acquire before spawning
        // so the original trigger ticket can attach without waiting for the
        // analysis transaction to finish.
        resources.begin(Work::ResidentCapture)
    }

    fn enqueue(
        &mut self,
        config_id: i64,
        session: u64,
        trigger: CaptureTrigger,
        resources: &Arc<RuntimeResources>,
        workorder: WorkorderSummary,
        perform: impl FnOnce(String, &Control, &ResidentFleet, u64) -> Result<()> + Send + 'static,
    ) -> Result<Value> {
        let lease = self.reserve_enqueue(config_id, resources)?;
        self.spawn_with_lease(config_id, session, trigger, lease, workorder, perform)
    }

    fn spawn_with_lease(
        &mut self,
        config_id: i64,
        session: u64,
        trigger: CaptureTrigger,
        lease: crate::runtime_resources::Lease,
        workorder: WorkorderSummary,
        perform: impl FnOnce(String, &Control, &ResidentFleet, u64) -> Result<()> + Send + 'static,
    ) -> Result<Value> {
        let capture_id = new_uuid()?;
        let initial_sn = match trigger {
            CaptureTrigger::Plc => None,
            CaptureTrigger::Manual | CaptureTrigger::Scanner => workorder.sn.as_deref(),
        };
        let reservation =
            reserve_unique_run_id(&self.data.join("run_v2.db"), initial_sn, false)?;
        let job_run = reservation.run_id().to_owned();
        // Reserve in admission order, before the writers can finish setup out of order.
        let monitor_order = self.live_monitor.reserve_start_id();
        let control = Arc::new(Control::with_identity(
            capture_id.clone(),
            reservation,
            Arc::clone(&self.saved_notify),
            self.wake_handle.clone(),
        ));
        control.update(|status| status.set_workorder(workorder));
        if let Some(preview) = &self.preview { preview.register(&control.preview); }
        let job_control = Arc::clone(&control);
        let fleet = Arc::clone(&self.fleet);
        let worker = thread::Builder::new()
            .name("develop-capture-writer".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _lease = lease;
                    perform(job_run, &job_control, &fleet, monitor_order)
                }))
                .unwrap_or_else(|_| Err(("CAPTURE_WORKER", "录音工作线程异常结束".into())));
                job_control.current.stop();
                job_control.preview.finish();
                if let Err((code, detail)) = outcome {
                    job_control.update(|status| {
                        status.phase = if code == "CAPTURE_STORE_COMMIT_UNCERTAIN" {
                            "commit_pending"
                        } else {
                            "failed"
                        };
                        status.code = Some(code);
                        status.detail = Some(detail);
                    });
                }
                let _ = job_control.persist_recovery();
                job_control.release_reservation_unless_uncertain();
                job_control.wake.wake();
            })
            .map_err(internal)?;
        let prior = std::mem::take(&mut self.jobs);
        for job in prior {
            if !job.worker.is_finished()
                || job.has_recovery()
                || job.has_uncertain_commit()
                || (job.session == session && job.config_id != config_id)
            {
                self.jobs.push(job);
            } else {
                let _ = job.worker.join();
            }
        }
        if self.jobs.len() >= RECENT_RUNS {
            if let Some(index) = self
                .jobs
                .iter()
                .position(|job| job.worker.is_finished() && !job.has_recovery() && !job.has_uncertain_commit())
            {
                let retired = self.jobs.remove(index);
                let _ = retired.worker.join();
            }
        }
        self.jobs.push(Job {
            session,
            config_id,
            trigger,
            capture_id,
            control,
            worker,
        });
        self.status_for(session, self.jobs.last())
    }

    pub(crate) fn status(&self, session: u64) -> Result<Value> {
        let mut visible = self.jobs.iter().filter(|job| job.session == session).rev();
        let focus = visible
            .clone()
            .find(|job| !job.worker.is_finished())
            .or_else(|| visible.next());
        self.status_for(session, focus)
    }

    /// Read only the exact session/run. Display data is provisional and may
    /// be dropped or stale; it is never recording or judgment evidence.
    pub(crate) fn live_preview(&self, session: u64, run_id: &Value, after: Option<u64>) -> Result<Value> {
        let Some(requested) = run_id.as_str().filter(|id| !id.is_empty()) else {
            return Err(("CAPTURE_STALE", "这条录音已停止或录音编号已变化".into()));
        };
        let job = self.jobs.iter()
            .find(|job| job.session == session && job.matches_id(requested))
            .ok_or(("CAPTURE_STALE", "这条录音已停止或录音编号已变化".into()))?;
        let mut reply = job.control.preview.read(requested, job.config_id, after, !job.worker.is_finished());
        reply["capture_id"] = json!(job.capture_id);
        if reply["phase"] != "ended" {
            if let Some(current) = job.control.current.live_full_snapshot() {
                reply["current"] = current;
            }
        }
        Ok(reply)
    }

    fn status_for(&self, session: u64, focus: Option<&Job>) -> Result<Value> {
        let runs = self
            .jobs
            .iter()
            .filter(|job| job.session == session)
            .map(Job::snapshot)
            .collect::<Result<Vec<_>>>()?;
        let mut result = runs
            .iter()
            .find(|run| focus.is_some_and(|job| run["capture_id"] == job.capture_id.as_str()))
            .cloned()
            .unwrap_or_else(|| json!({"phase":"idle"}));
        result["runs"] = Value::Array(runs);
        result["live_monitor"] = self.live_monitor.snapshot();
        Ok(result)
    }

    pub(crate) fn stop(&self, session: u64, run_id: &Value) -> Result<Value> {
        let Some(requested) = run_id.as_str().filter(|id| !id.is_empty()) else {
            return Err(("CAPTURE_STALE", "这条录音已停止或录音编号已变化".into()));
        };
        let job = self
            .jobs
            .iter()
            .find(|job| job.session == session && job.matches_id(requested))
            .ok_or(("CAPTURE_STALE", "这条录音已停止或录音编号已变化".into()))?;
        if matches!(job.trigger, CaptureTrigger::Plc) {
            return Err(("PLC_CAPTURE_OWNED", "这条录音由 PLC 检测控制，请等候工位完成".into()));
        }
        if !job.worker.is_finished() {
            job.control.canceled.store(true, Ordering::Release);
            job.control.current.stop();
        }
        self.status_for(session, Some(job))
    }

    pub(crate) fn stop_session(&self) {
        for job in &self.jobs {
            if !job.worker.is_finished() {
                job.control.canceled.store(true, Ordering::Release);
                job.control.current.stop();
            }
        }
        self.live_monitor.stop_all();
        self.fleet.retire();
    }

    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> Result<()> {
        self.stop_session();
        let started = Instant::now();
        while !self.fleet.finished()
            || self.live_monitor.is_active()
            || self.jobs.iter().any(|job| !job.worker.is_finished())
        {
            if started.elapsed() >= timeout {
                return Err((
                    "CAPTURE_SHUTDOWN_PENDING",
                    "正在停止声卡并同步录音，请稍后退出".into(),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
        if self.jobs.iter().any(Job::has_recovery) {
            self.retry_recovery();
            return Err((
                "CAPTURE_RECOVERY_PENDING",
                "尚有录音采样未落盘，已继续保留在内存".into(),
            ));
        }
        Ok(())
    }

    fn retry_recovery(&mut self) {
        if self
            .recovery_worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return;
        }
        let pending: Vec<_> = self
            .jobs
            .iter()
            .filter(|job| job.has_recovery())
            .map(|job| Arc::clone(&job.control))
            .collect();
        self.recovery_worker = thread::Builder::new()
            .name("develop-capture-recovery".into())
            .spawn(move || {
                for control in pending {
                    let _ = control.persist_recovery();
                }
            })
            .ok();
    }

    pub(crate) fn shutdown(&mut self) {
        self.stop_session();
        let mut controls = Vec::new();
        for job in self.jobs.drain(..) {
            let _ = job.worker.join();
            controls.push(job.control);
        }
        self.live_monitor.shutdown();
        self.fleet.join();
        if let Some(worker) = self.recovery_worker.take() {
            let _ = worker.join();
        }
        // On EOF there is no renderer to retry. Keep ownership and retry a
        // diagnostic copy while storage is unavailable.
        let mut retry_delay = Duration::from_secs(1);
        loop {
            controls.retain(|control| control.persist_recovery().is_err());
            if controls.is_empty() {
                break;
            }
            if retry_delay == Duration::from_secs(1) {
                use std::io::Write;
                let _ = writeln!(std::io::stderr().lock(), "仍保留未落盘录音，等待恢复存储");
            }
            thread::sleep(retry_delay);
            retry_delay = (retry_delay * 2).min(Duration::from_secs(60));
        }
    }
}

impl Job {
    fn current_run_id(&self) -> String {
        self.control.current_run_id()
    }

    fn matches_id(&self, id: &str) -> bool {
        self.capture_id == id || self.current_run_id() == id
    }

    fn has_uncertain_commit(&self) -> bool {
        self.control.has_uncertain_commit()
    }

    fn has_recovery(&self) -> bool {
        self.control
            .volatile_recovery
            .lock()
            .map_or(true, |recovery| recovery.is_some())
            || self.control.preparation_custody.lock().map_or(true, |custody| custody.is_some())
    }

    fn snapshot(&self) -> Result<Value> {
        let status = self.control.status.lock().map_err(internal)?;
        let volatile = self
            .control
            .volatile_recovery
            .lock()
            .map_err(internal)?
            .as_ref()
            .map_or(0, |pending| pending.audio.block_count());
        let preparation_retained = self.control.preparation_custody.lock().map_err(internal)?.is_some();
        let mut snapshot = json!({
            "config_id": self.config_id.to_string(),
            "capture_id": self.capture_id,
            "run_id": status.run_id,
            "phase": status.phase,
            "trigger_source": self.trigger.text(),
            "target_frames": status.target, "received_frames": status.received, "durable_frames": status.durable,
            "native_accepted_frames": status.native_accepted, "path": status.output,
            "audio_id": status.audio_id, "detail": status.detail, "code": status.code,
            "preparation_journal_path": status.preparation_journal_path,
            "volatile_recovery_path": status.recovery_path, "volatile_recovery_error": status.recovery_error,
            "volatile_recovery_sha256": status.recovery_sha256,
            "volatile_recovery_blocks": volatile,
            "preparation_custody_retained": preparation_retained,
            "stop_requested": self.control.canceled.load(Ordering::Acquire),
            "frame_origin": status.frame_origin, "source_generation": status.source_generation,
            "source_start_frame": status.source_start,
        });
        if status.sn.is_some() || status.model.is_some() {
            snapshot["workorder"] = json!({"sn": status.sn, "model": status.model});
        }
        if !self.worker.is_finished() && matches!(status.phase, "preparing" | "capturing" | "saving") {
            if let Some(metrics) = self.control.preview.read_live_summary(true) {
                snapshot["live_metrics"] = metrics;
            }
        }
        Ok(snapshot)
    }
}

struct MonitorRunGuard {
    live_monitor: Arc<DevelopLiveMonitor>,
    run_id: String,
}

impl MonitorRunGuard {
    fn new(live_monitor: &Arc<DevelopLiveMonitor>, run_id: &str) -> Self {
        Self {
            live_monitor: Arc::clone(live_monitor),
            run_id: run_id.to_owned(),
        }
    }
}

impl Drop for MonitorRunGuard {
    fn drop(&mut self) {
        // Writer settlement only wakes the manager; the source owns PCM EOF.
        self.live_monitor.finish_run(&self.run_id);
    }
}

fn attach_live_monitor(
    live_monitor: &Arc<DevelopLiveMonitor>,
    monitor_order: u64,
    run_id: &str,
    plan: &CapturePlan,
    binding: &NativeBinding,
    source: &Arc<ResidentSource>,
) -> (
    MonitorRunGuard,
    Option<crate::develop_live_monitor::WindowMonitor>,
) {
    let guard = MonitorRunGuard::new(live_monitor, run_id);
    let monitor_source = Arc::clone(source);
    let sender = live_monitor.start_for_window_with_id(
        monitor_order,
        run_id,
        plan.config_id,
        plan,
        plan.spec.sample_rate,
        binding.channel_count,
        move || {
            monitor_source
                .try_share_wasapi_monitor()
                .map(Some)
                .map_err(|(_, detail)| detail)
        },
    );
    (guard, sender)
}

fn capture(
    data: PathBuf,
    config_path: PathBuf,
    config_id: i64,
    workorder: Value,
    scanner: Option<ScannerRequest>,
    run_id: String,
    control: &Control,
    fleet: &ResidentFleet,
    live_monitor: &Arc<DevelopLiveMonitor>,
    monitor_order: u64,
) -> Result<()> {
    let run_path = data.join("run_v2.db");
    let store = CaptureStore::new(&run_path);
    store.check_encoding(WavEncoding::IeeeFloat)?;
    let (plan, binding, channel_ranges, channel_input_types) = read_plan(&config_path, &data, config_id, &workorder, scanner.as_ref())?;
    let input = input_config(&data, &binding, channel_ranges, channel_input_types)?;
    if control.canceled.load(Ordering::Acquire) {
        control.update(|status| status.phase = "canceled");
        return Ok(());
    }
    control.update(|status| status.target = plan.spec.expected_frames);
    let source = fleet.source(
        &data,
        &input,
        &binding.sample_formats,
        &run_id,
        &control.canceled,
    );
    let (source, generation) = match source.and_then(|source| {
        source
            .wait_ready(&control.canceled)
            .map(|generation| (source, generation))
    }) {
        Err(_) if control.canceled.load(Ordering::Acquire) => {
            control.update(|status| status.phase = "canceled");
            return Ok(());
        }
        result => result?,
    };
    let source = Arc::new(source);
    let ticket = source.cursor_observer()?.observe().map_err(|error| {
        (
            "CAPTURE_SOURCE_FAULT",
            format!("无法读取驻留源游标 ({error:?})"),
        )
    })?;
    let observation = ticket.observation();
    if scanner.is_some() && observation.generation != generation {
        return Err((
            "CAPTURE_SOURCE_FAULT",
            "扫码后的驻留源代次已变化，请核对本次请求".into(),
        ));
    }
    capture_resident_window(
        CaptureWrite {
            data: &data,
            plan: &plan,
            binding: &binding,
            run_id,
            generation,
            origin: if scanner.is_some() { CaptureOrigin::ScannerCursor } else { CaptureOrigin::ResidentCursor },
            checkpoint: None,
            golden_references: None,
        },
        &source,
        ticket,
        control,
        live_monitor,
        monitor_order,
    )
}

fn capture_resident_window(
    run: CaptureWrite<'_>,
    source: &Arc<ResidentSource>,
    ticket: ResidentTriggerTicket,
    control: &Control,
    live_monitor: &Arc<DevelopLiveMonitor>,
    monitor_order: u64,
) -> Result<()> {
    let observation = ticket.observation();
    let monitor_id = if control.capture_id.is_empty() {
        run.run_id.as_str()
    } else {
        control.capture_id.as_str()
    };
    let (_monitor_guard, monitor_sender) =
        attach_live_monitor(live_monitor, monitor_order, monitor_id, run.plan, run.binding, source);
    let window = match source.attach_with_monitor(
        ticket,
        run.plan.physical_columns.clone(),
        run.plan.spec.expected_frames,
        run.plan.filter_policy,
        Arc::clone(&control.canceled),
        Arc::clone(&control.writer_failed),
        monitor_sender,
    ) {
        Ok(window) => window,
        Err(_) if control.canceled.load(Ordering::Acquire) => {
            control.update(|status| status.phase = "canceled");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let _current_guard = control.start_current(observation, run.plan);
    write_window(run, &window, control, VecDeque::new())
}

fn capture_plc(
    data: &Path,
    request: PlcRecordingRequest,
    run_id: String,
    control: &Control,
    live_monitor: &Arc<DevelopLiveMonitor>,
    monitor_order: u64,
) -> Result<()> {
    let observation = request.ticket.observation();
    let generation = observation.generation;
    let base_plan = request.station.capture();
    let binding = request.station.binding();
    let plc_id = request.station.plc().plc_id;
    let origin =
        CaptureOrigin::plc_observed_cursor(plc_id, request.trigger, observation.source_cursor)
            .map_err(|detail| ("CAPTURE_PLC_OBSERVATION", detail))?;
    if request.trigger.audio_generation.map(NonZeroU64::get) != Some(generation) {
        return Err((
            "CAPTURE_PLC_OBSERVATION",
            "PLC 触发与录音游标的源代数不一致".into(),
        ));
    }
    let monitor_id = if control.capture_id.is_empty() {
        run_id.as_str()
    } else {
        control.capture_id.as_str()
    };
    let (_monitor_guard, monitor_sender) =
        attach_live_monitor(live_monitor, monitor_order, monitor_id, base_plan, binding, &request.source);
    let window = request.source.attach_with_monitor(
        request.ticket,
        base_plan.physical_columns.clone(),
        base_plan.spec.expected_frames,
        base_plan.filter_policy,
        Arc::clone(&control.canceled),
        Arc::clone(&control.writer_failed),
        monitor_sender,
    )?;
    let _current_guard = control.start_current(observation, base_plan);
    control.preview.configure(base_plan, generation, window.source_start);
    control.preview.spawn_golden_limits(
        data,
        &run_id,
        base_plan,
        request.golden_references.as_deref(),
        &control.canceled,
    );
    let base = CaptureWrite {
        data,
        plan: base_plan,
        binding,
        run_id,
        generation,
        origin,
        checkpoint: Some(&request.checkpoint),
        golden_references: request.golden_references.as_deref(),
    };
    control.update(|status| {
        status.source_start = Some(window.source_start);
        status.source_generation = Some(generation);
        status.frame_origin = origin.as_str();
        status.target = base_plan.spec.expected_frames;
    });
    let mut buffered = VecDeque::new();
    let order = wait_plc_workorder(
        data,
        &request.workorder,
        control,
        &mut buffered,
        PlcWorkorderContext {
            trigger: request.trigger,
            plc: request.station.plc(),
            observation,
            window_start: window.source_start,
            capture: base_plan,
            binding,
        },
        |wait| receive_preview(&window, control, Some(wait)),
    );
    match order {
        Ok((order, final_run_id)) => write_window(
            CaptureWrite {
                plan: &order.capture,
                run_id: final_run_id,
                ..base
            },
            &window,
            control,
            buffered,
        ),
        Err(error) => {
            preserve_failed_window(
                control,
                &window,
                base.context(window.source_start),
                &mut buffered,
            );
            Err(error)
        }
    }
}

struct PlcWorkorderContext<'a> {
    trigger: DetectedTrigger,
    plc: &'a FrozenPlcInput,
    observation: ResidentTicketObservation,
    window_start: u64,
    capture: &'a CapturePlan,
    binding: &'a NativeBinding,
}

impl PlcWorkorderContext<'_> {
    fn matches(&self, order: &StationRunPlan) -> bool {
        order.workorder.trigger == self.trigger
            && order.plc == *self.plc
            && order.observed_at <= self.observation.observation_begin
            && self.window_start == self.observation.source_cursor
            && order.capture.config_id == self.capture.config_id
            && order.capture.spec == self.capture.spec
            && order.capture.physical_columns == self.capture.physical_columns
            && order.binding.hardware_id == self.binding.hardware_id
            && order.binding.binding_revision == self.binding.binding_revision
            && order.binding.host == self.binding.host
            && order.binding.device_id == self.binding.device_id
    }
}

fn wait_plc_workorder(
    data: &Path,
    workorder: &Receiver<Result<Arc<StationRunPlan>>>,
    control: &Control,
    buffered: &mut VecDeque<ProjectedBlock>,
    expected: PlcWorkorderContext<'_>,
    receive: impl FnMut(Duration) -> std::result::Result<ProjectedBlock, RecvTimeoutError>,
) -> Result<(Arc<StationRunPlan>, String)> {
    let order = receive_window_metadata(
        workorder, &control.canceled, buffered, PLC_WORKORDER_WAIT, receive,
    ).map_err(|failure| {
        let detail = match failure {
            MetadataWait::Canceled => "等待 PLC 工单时录音已停止",
            MetadataWait::TimedOut => "等待 PLC 工单超时，保留已采样本",
            MetadataWait::Disconnected => "PLC 工单通道在确认前关闭",
            MetadataWait::Capacity => "PLC 工单等待超过采样保留容量",
        };
        ("CAPTURE_PLC_WORKORDER", detail.into())
    })??;
    if !expected.matches(&order) {
        return Err((
            "CAPTURE_PLC_OBSERVATION",
            "PLC 工单、录音游标与冻结工位不一致".into(),
        ));
    }
    let summary = WorkorderSummary::from_json(&order.capture.config_snapshot["workorder"]);
    let final_run_id = if sanitize_run_sn_token(summary.sn.as_deref()) == "NOSN" {
        control.update(|status| status.set_workorder(summary));
        control.wake.wake();
        control.current_run_id()
    } else {
        let final_reservation = reserve_unique_run_id(
            &data.join("run_v2.db"),
            summary.sn.as_deref(),
            false,
        )?;
        control.resolve_plc_workorder(summary, final_reservation)
    };
    Ok((order, final_run_id))
}

enum MetadataWait {
    Canceled,
    TimedOut,
    Disconnected,
    Capacity,
}

fn receive_preview(
    window: &ResidentWindow,
    control: &Control,
    wait: Option<Duration>,
) -> std::result::Result<ProjectedBlock, RecvTimeoutError> {
    let block = window.receive(wait)?;
    control.current.advance_frames(
        block.start_frame.saturating_add(block.frames).saturating_sub(window.source_start),
    );
    control.preview.offer(&block);
    Ok(block)
}

fn receive_window_metadata<T>(
    metadata: &Receiver<T>,
    canceled: &AtomicBool,
    buffered: &mut VecDeque<ProjectedBlock>,
    timeout: Duration,
    mut receive: impl FnMut(Duration) -> std::result::Result<ProjectedBlock, RecvTimeoutError>,
) -> std::result::Result<T, MetadataWait> {
    let deadline = Instant::now() + timeout;
    let mut ended = false;
    let mut bytes = buffered.iter().try_fold(0usize, |sum, block| {
        sum.checked_add(std::mem::size_of_val(block.samples.as_ref()))
    }).ok_or(MetadataWait::Capacity)?;
    loop {
        if canceled.load(Ordering::Acquire) {
            return Err(MetadataWait::Canceled);
        }
        if Instant::now() >= deadline {
            return Err(MetadataWait::TimedOut);
        }
        if ended {
            match metadata.recv_timeout(WINDOW_METADATA_POLL) {
                Ok(result) => return Ok(result),
                Err(RecvTimeoutError::Disconnected) => return Err(MetadataWait::Disconnected),
                Err(RecvTimeoutError::Timeout) => continue,
            }
        }
        match metadata.try_recv() {
            Ok(result) => return Ok(result),
            Err(TryRecvError::Disconnected) => return Err(MetadataWait::Disconnected),
            Err(TryRecvError::Empty) => {}
        }
        // Reserve before taking ownership of a block: an allocation failure
        // must leave that block in the window rather than silently drop it.
        if buffered.len() >= MAX_PREPARATION_BLOCKS || buffered.try_reserve(1).is_err() {
            return Err(MetadataWait::Capacity);
        }
        match receive(WINDOW_METADATA_POLL) {
            Ok(block) => {
                let size = std::mem::size_of_val(block.samples.as_ref());
                buffered.push_back(block);
                bytes = bytes.checked_add(size).ok_or(MetadataWait::Capacity)?;
                if bytes > PENDING_AUDIO_BYTES || buffered.len() > MAX_PREPARATION_BLOCKS {
                    return Err(MetadataWait::Capacity);
                }
            }
            Err(RecvTimeoutError::Disconnected) => ended = true,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Keep consuming the admitted window while its single preparation owner is
/// opening files or waiting for SQLite. Once the local bound is reached,
/// signal this window to stop and retain the already received final block;
/// leave subsequent blocks in the bounded feed/native owners until the
/// preparation thread returns. Never abandon or duplicate that thread/result.
fn prepare_while_draining<T: Send>(
    writer_failed: &AtomicBool,
    buffered: &mut VecDeque<ProjectedBlock>,
    limits: (usize, usize),
    mut receive: impl FnMut(Duration) -> std::result::Result<ProjectedBlock, RecvTimeoutError>,
    source_ended: impl Fn() -> bool,
    prepare: impl FnOnce() -> T + Send,
) -> std::io::Result<(std::thread::Result<T>, bool)> {
    thread::scope(|scope| {
        let worker = thread::Builder::new()
            .name("develop-writer-prepare".into())
            .spawn_scoped(scope, prepare)?;
        let mut bytes = buffered.iter().try_fold(0usize, |sum, block| {
            sum.checked_add(std::mem::size_of_val(block.samples.as_ref()))
        }).unwrap_or(usize::MAX);
        let mut ended = false;
        let mut paused = false;
        let mut exceeded = false;
        loop {
            if worker.is_finished() {
                return Ok((worker.join(), exceeded));
            }
            if !paused && (bytes >= limits.0 || buffered.len() >= limits.1) {
                // An already terminal source cannot publish more data; its
                // remaining bounded feed can wait for the writer harmlessly.
                if !source_ended() {
                    writer_failed.store(true, Ordering::Release);
                    exceeded = true;
                }
                paused = true;
            }
            if ended || paused {
                thread::park_timeout(WINDOW_METADATA_POLL);
                continue;
            }
            if buffered.try_reserve(1).is_err() {
                if !source_ended() {
                    writer_failed.store(true, Ordering::Release);
                    exceeded = true;
                }
                paused = true;
                continue;
            }
            match receive(WINDOW_METADATA_POLL) {
                Ok(block) => {
                    let size = std::mem::size_of_val(block.samples.as_ref());
                    buffered.push_back(block);
                    bytes = bytes.checked_add(size).unwrap_or(usize::MAX);
                }
                Err(RecvTimeoutError::Disconnected) => ended = true,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    })
}

struct GoldenReaderSlot;

impl Drop for GoldenReaderSlot {
    fn drop(&mut self) {
        GOLDEN_READERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn capture_golden_references(
    data: &Path,
    run_id: &str,
    plan: &CapturePlan,
    window: &ResidentWindow,
    control: &Control,
    buffered: &mut VecDeque<ProjectedBlock>,
) -> Option<Value> {
    match plan.requests_goldens() {
        Ok(false) => return None,
        Err((_, detail)) => return Some(unavailable_golden_references(&detail)),
        Ok(true) => {}
    }
    if GOLDEN_READERS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
        (active < MAX_RECORDINGS).then_some(active + 1)
    }).is_err() {
        return Some(unavailable_golden_references("黄金样本读取繁忙"));
    }
    let slot = GoldenReaderSlot;
    let data = data.to_owned();
    let scope = run_id.to_owned();
    let plan = plan.clone();
    let canceled = Arc::new(AtomicBool::new(false));
    let worker_canceled = Arc::clone(&canceled);
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker = thread::Builder::new().name("develop-golden-capture".into()).spawn(move || {
        let _slot = slot;
        let _background = BackgroundIo::enter();
        let references = plan.freeze_goldens(&data, &scope, &|| worker_canceled.load(Ordering::Acquire));
        let evidence = match references {
            Ok(goldens) => frozen_golden_references(&goldens, GoldenReferenceTiming::AfterAdmission),
            Err((_, detail)) => unavailable_golden_references(&detail),
        };
        let _ = sender.send(evidence);
    });
    if let Err(error) = worker {
        return Some(unavailable_golden_references(&error.to_string()));
    }
    // Keep draining the exact window while the optional reference is hashed.
    // WAV registration proceeds after a bounded wait even if the file stalls.
    let reference = receive_window_metadata(&receiver, &control.canceled, buffered, CHECKPOINT_PERIOD,
        |wait| receive_preview(window, control, Some(wait)),
    );
    canceled.store(true, Ordering::Release);
    Some(reference.unwrap_or_else(|failure| unavailable_golden_references(match failure {
        MetadataWait::Canceled => "等待黄金样本核验时录音已停止",
        MetadataWait::TimedOut => "录音准备期间黄金样本核验超时",
        MetadataWait::Disconnected => "黄金样本核验线程异常结束",
        MetadataWait::Capacity => "黄金样本等待超过采样保留容量",
    })))
}

struct CaptureWrite<'a> {
    data: &'a Path,
    plan: &'a CapturePlan,
    binding: &'a NativeBinding,
    run_id: String,
    generation: u64,
    origin: CaptureOrigin,
    checkpoint: Option<&'a OnceLock<PlcCaptureCheckpoint>>,
    golden_references: Option<&'a Value>,
}

impl CaptureWrite<'_> {
    fn context(&self, window_start: u64) -> RecoveryContext {
        RecoveryContext {
            data_dir: self.data.to_path_buf(),
            run_id: self.run_id.clone(),
            sample_rate: self.binding.sample_rate_hz,
            source_channels: self.binding.channel_count,
            columns: self.plan.physical_columns.clone(),
            generation: self.generation,
            window_start,
            target: self.plan.spec.expected_frames,
        }
    }
}

fn write_window(
    run: CaptureWrite<'_>,
    window: &ResidentWindow,
    control: &Control,
    mut buffered: VecDeque<ProjectedBlock>,
) -> Result<()> {
    let context = run.context(window.source_start);
    let CaptureWrite {
        data,
        plan,
        binding,
        run_id,
        generation,
        origin,
        checkpoint,
        golden_references,
    } = run;
    control.preview.configure(plan, generation, window.source_start);
    control.update(|status| {
        status.source_start = Some(window.source_start);
        status.source_generation = Some(generation);
        status.frame_origin = origin.as_str();
        status.target = plan.spec.expected_frames;
    });
    let mut recovery = VolatileRecovery::default();
    let golden_references = if matches!(origin, CaptureOrigin::PlcObservedCursor(_)) {
        golden_references.cloned()
    } else {
        capture_golden_references(data, &run_id, plan, window, control, &mut buffered)
    };
    control.preview.spawn_golden_limits(
        data,
        &run_id,
        plan,
        golden_references.as_ref(),
        &control.canceled,
    );
    // The exact source window is already attached. Prepare its one writer on
    // a scoped worker while this thread drains the feed; user stop or a full
    // buffer never detaches a potentially committed writer or loses its reply.
    let (prepared, preparation_limit) = match prepare_while_draining(
        &control.writer_failed,
        &mut buffered,
        (PENDING_AUDIO_BYTES, MAX_PREPARATION_BLOCKS),
        |wait| receive_preview(window, control, Some(wait)),
        || window.result().is_some(),
        || DevelopRunWriter::prepare(data, plan, binding, run_id, generation, origin, golden_references),
    ) {
        Ok((Ok(prepared), exceeded)) => (prepared, exceeded),
        Ok((Err(_), _)) => {
            preserve_failed_window(control, window, context, &mut buffered);
            return Err(("CAPTURE_STORE_COMMIT_UNCERTAIN", "录音文件准备线程异常，需核对原运行".into()));
        }
        Err(error) => {
            preserve_failed_window(control, window, context, &mut buffered);
            return Err(("CAPTURE_WORKER", format!("无法启动录音准备线程：{error}")));
        }
    };
    let mut run = match prepared {
        Ok(run) => run,
        Err(error) => {
            let RunWriterPrepareError { code, detail, output, journal, custody } = error;
            control.update(|status| { status.output = output; status.preparation_journal_path = journal; });
            control.retain_preparation_custody(custody);
            preserve_failed_window(control, window, context, &mut buffered);
            return Err((code, detail));
        }
    };
    control.update(|status| status.output = Some(run.identity().logical_wav_path.clone()));
    let checkpoint = checkpoint.filter(|_| run.can_ack_plc_start(plan));
    let notify = |writer: &DevelopAudioWriter| {
        let (Some(receipt), CaptureOrigin::PlcObservedCursor(observation)) = (checkpoint, origin)
        else {
            return;
        };
        if receipt.get().is_some()
            || control.canceled.load(Ordering::Acquire)
            || control.writer_failed.load(Ordering::Acquire)
        {
            return;
        }
        if let Some(prefix) = writer.durable_payload() {
            if prefix.frames != 0 && prefix.frames <= window.confirmed_prefix() {
                let _ = receipt.set(PlcCaptureCheckpoint {
                    identity: writer.identity().clone(),
                    observation,
                    prefix,
                });
            }
        }
    };
    let binding = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run.bind_window(window.source_start)
    }))
    .unwrap_or_else(|_| Err("录音会话绑定异常中断".into()));
    let write_fault = match binding {
        Ok(()) => {
            control.update(|status| status.phase = "capturing");
            let write_error = copy_blocks(
                window,
                generation,
                run.writer_mut(),
                control,
                &mut buffered,
                &mut recovery.projected,
                &notify,
            );
            match (preparation_limit, write_error) {
                (true, Some(detail)) => Some(format!("录音准备期间采样保留容量已满；随后写入失败：{detail}")),
                (true, None) => Some("录音准备期间采样保留容量已满，已保留收到的前缀".into()),
                (false, detail) => detail,
            }
        }
        Err(detail) => {
            control.writer_failed.store(true, Ordering::Release);
            drain_unwritten(window, generation, &mut buffered, &mut recovery.projected);
            Some(detail)
        }
    };
    let ended = window.result().unwrap_or_else(|| ResidentEnd {
        outcome: SourceOutcome::Failed("录音窗口未返回源状态".into()),
        accepted_frames: 0,
        raw_tail: None,
        history: None,
    });
    control.current.stop();
    control.update(|status| {
        status.phase = "saving";
        status.native_accepted = ended.accepted_frames;
    });
    recovery.raw_tail = ended.raw_tail;
    let conclusion = if let Some(detail) = write_fault {
        RunWriterConclusion::Failed(detail)
    } else {
        match ended.outcome {
            SourceOutcome::Complete => RunWriterConclusion::Complete,
            SourceOutcome::Failed(detail) => RunWriterConclusion::Failed(detail),
            SourceOutcome::Canceled => {
                RunWriterConclusion::Canceled("操作员结束录音，已采的完整帧将保留供恢复".into())
            }
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        settle_writer(&mut run, control, conclusion, Some(&control.current))
    }))
    .unwrap_or_else(|_| Err(internal("录音收尾异常中断，保留未确认的样本")));
    if result.is_ok()
        && control
            .status
            .lock()
            .is_ok_and(|status| status.phase == "saved")
    {
        notify(run.writer_mut());
    }
    recovery
        .projected
        .extend(run.writer_mut().uncheckpointed_chunks().cloned());
    retain_history(
        &mut recovery.projected,
        ended.history,
        generation,
        run.progress().durable_frames,
    );
    control.retain_recovery(context, recovery);
    result
}

fn preserve_failed_window(
    control: &Control,
    window: &ResidentWindow,
    context: RecoveryContext,
    buffered: &mut VecDeque<ProjectedBlock>,
) {
    control.writer_failed.store(true, Ordering::Release);
    let mut recovery = VolatileRecovery::default();
    drain_unwritten(
        window,
        context.generation,
        buffered,
        &mut recovery.projected,
    );
    if let Some(ended) = window.result() {
        control.update(|status| status.native_accepted = ended.accepted_frames);
        recovery.raw_tail = ended.raw_tail;
        retain_history(
            &mut recovery.projected,
            ended.history,
            context.generation,
            0,
        );
    }
    control.retain_recovery(context, recovery);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureOrigin {
    FreshStream,
    ResidentCursor,
    ScannerCursor,
    PlcObservedCursor(PlcObservedCursor),
}

impl CaptureOrigin {
    pub(crate) fn plc_observed_cursor(
        plc_id: i64,
        event: DetectedTrigger,
        first_source_frame: u64,
    ) -> std::result::Result<Self, String> {
        PlcObservedCursor::new(plc_id, event, first_source_frame).map(Self::PlcObservedCursor)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::FreshStream => "fresh_stream",
            Self::ResidentCursor => "resident_cursor",
            Self::ScannerCursor => "scanner_resident_cursor",
            Self::PlcObservedCursor(_) => "plc_observed_cursor",
        }
    }

    fn capture_trigger(self) -> CaptureTrigger {
        match self {
            Self::FreshStream | Self::ResidentCursor => CaptureTrigger::Manual,
            Self::ScannerCursor => CaptureTrigger::Scanner,
            Self::PlcObservedCursor(_) => CaptureTrigger::Plc,
        }
    }

    fn observation(self, plan: &CapturePlan, source_generation: u64) -> Result<Option<Value>> {
        let Self::PlcObservedCursor(cursor) = self else {
            return Ok(None);
        };
        if !cursor.matches_run(
            &plan.config_snapshot,
            source_generation,
            plan.spec.expected_frames,
        ) {
            return Err((
                "CAPTURE_PLC_OBSERVATION",
                "PLC 工位或主机观测游标与冻结配置及音频源代次不一致".into(),
            ));
        }
        Ok(Some(cursor.wire()))
    }

    fn trigger(self, first_source_frame: u64) -> std::result::Result<Value, String> {
        let mut trigger = json!({"mode":self.as_str(),"trigger_clock_verified":false});
        match self {
            Self::FreshStream if first_source_frame != 0 => {
                return Err("新启动的录音必须从源帧零开始".into());
            }
            Self::PlcObservedCursor(cursor) => {
                if cursor.first_source_frame() != first_source_frame {
                    return Err("实际绑定的音频帧与已冻结的 PLC 观测游标不一致".into());
                }
                trigger["plc_observation"] = cursor.wire();
            }
            _ => {}
        }
        Ok(trigger)
    }
}

#[derive(Debug)]
pub(crate) struct RunWriterPrepareError {
    pub(crate) code: &'static str,
    pub(crate) detail: String,
    pub(crate) output: Option<PathBuf>,
    journal: Option<PathBuf>,
    custody: Option<PreparationCustody>,
}

/// These objects were created before any window PCM was handed to the WAV.
/// They remain held until independently retained PCM has been persisted.
enum PreparationCustody {
    Creation(DevelopCreateFailure),
    UnboundWriter(DevelopAudioWriter),
    #[cfg(test)]
    Test(Arc<()>),
}

impl std::fmt::Debug for PreparationCustody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Creation(error) => f.debug_tuple("Creation").field(error).finish(),
            Self::UnboundWriter(writer) => f.debug_tuple("UnboundWriter").field(&writer.progress().received_frames).finish(),
            #[cfg(test)]
            Self::Test(token) => f.debug_tuple("Test").field(&Arc::strong_count(token)).finish(),
        }
    }
}

pub(crate) enum RunWriterConclusion {
    Complete,
    Canceled(String),
    Failed(String),
}

#[derive(Debug)]
pub(crate) enum RunWriterSettlement {
    Saved {
        audio_id: String,
        journal_warning: Option<String>,
    },
    Canceled {
        detail: String,
    },
    Failed {
        detail: String,
    },
}

/// One accepted run and its original WAV/JCR. Source drivers supply absolute
/// sample coordinates independently. The run may not receive samples before
/// its own bind is durable.
pub(crate) struct DevelopRunWriter {
    run_path: PathBuf,
    accepted: AcceptedCapture,
    calibration_trailer: Vec<u8>,
    origin: CaptureOrigin,
    writer: DevelopAudioWriter,
}

impl DevelopRunWriter {
    pub(crate) fn prepare(
        data_dir: &Path,
        plan: &CapturePlan,
        binding: &NativeBinding,
        run_id: String,
        source_generation: u64,
        origin: CaptureOrigin,
        golden_references: Option<Value>,
    ) -> std::result::Result<Self, RunWriterPrepareError> {
        let mut output = None;
        let mut journal = None;
        let mut creation_failure = None;
        let mut writer_slot = None;
        // Keep the last known WAV path outside the unwind boundary. A panic
        // after file creation or SQLite admission is an unknown outcome, not
        // proof that no run/file was created.
        let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let observation = origin.observation(plan, source_generation)?;
            let run_path = data_dir.join("run_v2.db");
            let store = CaptureStore::new(&run_path);
            store.check_encoding(WavEncoding::IeeeFloat)?;
            let directory = data_dir.join("run_audio");
            std::fs::create_dir_all(&directory)
                .map_err(|error| ("CAPTURE_PATH", error.to_string()))?;
            let directory = std::path::absolute(directory)
                .map_err(|error| ("CAPTURE_PATH", error.to_string()))?;
            let source_identity =
                capture_source_identity(binding.hardware_id, binding.binding_revision, &run_id);
            let accepted_at = SystemTime::now();
            let accepted_at_micros = accepted_at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(internal)?
                .as_micros();
            let mut context = json!({
                "config":plan.config_snapshot, "hardware":plan.hardware, "calibration":plan.calibration_snapshot,
                "binding":binding, "frame_origin":origin.as_str(), "accepted_at_micros":accepted_at_micros.to_string(),
            });
            if let Some(observation) = &observation {
                context["plc_observation"] = observation.clone();
            }
            if let Some(references) = golden_references {
                context[GOLDEN_REFERENCES] = references;
            }
            let over_budget = |context: &Value| {
                serde_json::to_vec(context).is_ok_and(|body| body.len() > MAX_CONTEXT_BYTES)
            };
            if context["config"]["config"].get("current_meter").is_some() && over_budget(&context) {
                // Drop optional telemetry metadata before sacrificing AI or
                // golden evidence. The live sampler uses the separate frozen plan.
                context["config"]["config"]["current_meter"] =
                    jingchen_backend::legacy_config::normalize_current_meter(&serde_json::Map::new())
                        .map_err(internal)?;
            }
            if context.get(GOLDEN_REFERENCES).is_some() && over_budget(&context) {
                context[GOLDEN_REFERENCES] = unavailable_golden_references("录音快照无法容纳黄金样本凭据");
            }
            fit_capture_ai_context(&mut context, MAX_CONTEXT_BYTES);
            if context.get(GOLDEN_REFERENCES).is_some() && over_budget(&context) {
                context.as_object_mut().expect("capture context is an object").remove(GOLDEN_REFERENCES);
            }
            let config_snapshot = context["config"].clone();
            let golden_references = context.get(GOLDEN_REFERENCES).cloned();
            let channel_order = plan.physical_columns.clone();
            let calibration_trailer = plan.calibration_trailer()?;
            let audio_spec = DevelopAudioSpec {
                run_id: run_id.clone(),
                audio_id: new_uuid()?,
                save_job_id: new_uuid()?,
                source_identity,
                source_generation,
                wav: plan.spec,
                source_channels: channel_order,
                calibration_trailer: calibration_trailer.clone(),
                context,
            };
            let leaf = generate_wav_name().map_err(internal)?;
            let writer =
                DevelopAudioWriter::create(&directory, &leaf, audio_spec, PENDING_AUDIO_BYTES)
                    .map_err(|error| {
                        output = error.wav_path.clone();
                        journal = error.journal_path.clone();
                        let reason = error.reason.clone();
                        creation_failure = Some(error);
                        ("CAPTURE_PATH", reason)
                    })?;
            writer_slot = Some(writer);
            let identity = writer_slot.as_ref().expect("writer retained").identity();
            output = Some(identity.logical_wav_path.clone());
            journal = Some(identity.journal_guid_path.clone());
            let artifacts = serde_json::to_value(identity).map_err(internal)?;
            let mut hardware_snapshot = json!({
                "managed_input":plan.hardware,"native_binding":binding,"capture_artifacts":artifacts,
            });
            if let Some(observation) = observation {
                hardware_snapshot["plc_observation"] = observation;
            }
            if let Some(references) = golden_references {
                hardware_snapshot[GOLDEN_REFERENCES] = references;
            }
            let accepted = AcceptedCapture {
                run_id,
                trigger: origin.capture_trigger(),
                config_id: plan.config_id,
                hardware_id: i64::try_from(plan.hardware.hardware_id).map_err(internal)?,
                config_snapshot,
                hardware_snapshot,
                calibration_snapshot: plan.calibration_snapshot.clone(),
                accepted_at,
                wav_encoding: WavEncoding::IeeeFloat,
            };
            let receipt = retry_store(|| store.accept(&accepted))?;
            if receipt.state != "ACTIVE" || receipt.causal_revision != 0 {
                return Err(("CAPTURE_STORE_CONFLICT", "原录音运行已发生状态变化".into()));
            }
            Ok(Self {
                run_path,
                accepted,
                calibration_trailer,
                origin,
                writer: writer_slot.take().expect("writer retained until handoff"),
            })
        })).unwrap_or_else(|_| Err(("CAPTURE_STORE_COMMIT_UNCERTAIN", "录音准备异常中断，需核对原运行和文件".into())));
        if output.is_none() {
            output = writer_slot.as_ref().map(|writer| writer.identity().logical_wav_path.clone());
        }
        if journal.is_none() {
            journal = writer_slot.as_ref().map(|writer| writer.identity().journal_guid_path.clone());
        }
        prepared.map_err(|(code, detail)| RunWriterPrepareError {
            code,
            detail,
            output,
            journal,
            custody: writer_slot.map(PreparationCustody::UnboundWriter)
                .or_else(|| creation_failure.map(PreparationCustody::Creation)),
        })
    }

    fn can_ack_plc_start(&self, plan: &CapturePlan) -> bool {
        self.accepted.config_snapshot["analysis"]["algorithm_revision"].as_str() == Some("legacy-judgment/v1")
            && (plan.requires_goldens() == Ok(false)
                || self.accepted.hardware_snapshot[GOLDEN_REFERENCES]["observed"].as_str() == Some("before_arming"))
    }

    pub(crate) fn bind_window(
        &mut self,
        first_source_frame: u64,
    ) -> std::result::Result<(), String> {
        let trigger = self.origin.trigger(first_source_frame)?;
        let identity = self.writer.identity().clone();
        self.writer.activate(&identity)?;
        self.writer.bind_window(first_source_frame, trigger)
    }

    pub(crate) fn identity(&self) -> &DevelopArtifactIdentity {
        self.writer.identity()
    }

    pub(crate) fn progress(&self) -> DevelopAudioProgress {
        self.writer.progress()
    }

    pub(crate) fn writer_mut(&mut self) -> &mut DevelopAudioWriter {
        &mut self.writer
    }

    #[cfg(test)]
    pub(crate) fn finish(&mut self, conclusion: RunWriterConclusion) -> Result<RunWriterSettlement> {
        self.finish_with_current(conclusion, None)
    }

    fn finish_with_current(
        &mut self,
        conclusion: RunWriterConclusion,
        current: Option<&CurrentView>,
    ) -> Result<RunWriterSettlement> {
        match conclusion {
            RunWriterConclusion::Complete => self.finish_complete(current),
            RunWriterConclusion::Canceled(detail) => self.finish_partial(true, detail),
            RunWriterConclusion::Failed(detail) => self.finish_partial(false, detail),
        }
    }

    fn finish_complete(&mut self, current: Option<&CurrentView>) -> Result<RunWriterSettlement> {
        let sealed = match self.writer.seal_complete() {
            Ok(sealed) => sealed,
            Err(detail) => return self.finish_partial(false, detail),
        };
        let current_trace_json = current.and_then(|current| {
            current.seal(sealed.digest.frames);
            current.run_current_trace_v1().map(|trace| trace.to_string())
        });
        let store = CaptureStore::new(&self.run_path);
        let identity = &sealed.identity;
        let publication = CaptureWavSeal {
            run_id: identity.run_id.clone(),
            audio_id: identity.audio_id.clone(),
            save_job_id: identity.save_job_id.clone(),
            source_identity: identity.source_identity.clone(),
            final_path: identity.logical_wav_path.clone(),
            sample_rate_hz: identity.sample_rate,
            channel_count: identity.channels,
            frame_count: identity.expected_frames,
            encoding: WavEncoding::IeeeFloat,
            payload_sha256: sealed.digest.sha256,
            artifact_identity: self.accepted.hardware_snapshot["capture_artifacts"].clone(),
            verified_at: SystemTime::now().max(self.accepted.accepted_at),
        };
        // Verify the same held WAV once. A retried SQLite commit retains that
        // file borrow and the completely unchanged publication facts.
        let publish = self
            .writer
            .with_held_completed_wav(&|| false, |mut reader, _| {
                let verified = VerifiedCaptureAudio::verify_held(
                    &mut reader,
                    publication,
                    &self.calibration_trailer,
                )?;
                retry_store(|| store.publish_audio_with_current_trace(
                    &self.accepted, 0, &verified, current_trace_json.as_deref(),
                ))
            })
            .map_err(|detail| ("CAPTURE_STORE_WAV", detail))
            .and_then(|result| result);
        let receipt = match publish {
            Ok(receipt) => receipt,
            Err(("CAPTURE_STORE_WAV" | "CAPTURE_STORE_ARGUMENT", detail)) => {
                return self.finish_metadata(false, detail);
            }
            Err(error) => return Err(error),
        };
        let journal_warning = self
            .writer
            .note_publication_observed(
                &identity.run_id,
                &identity.audio_id,
                receipt.causal_revision as u64,
            )
            .err();
        Ok(RunWriterSettlement::Saved {
            audio_id: identity.audio_id.clone(),
            journal_warning,
        })
    }

    fn finish_partial(
        &mut self,
        canceled: bool,
        mut detail: String,
    ) -> Result<RunWriterSettlement> {
        truncate_summary(&mut detail);
        let wav_status = self.writer.finish_partial(&detail);
        let canceled = canceled && wav_status.is_ok();
        if let Err(error) = wav_status {
            detail.push_str("。录音恢复检查点：");
            detail.push_str(&error);
        }
        self.finish_metadata(canceled, detail)
    }

    fn finish_metadata(&self, canceled: bool, mut detail: String) -> Result<RunWriterSettlement> {
        truncate_summary(&mut detail);
        let terminal = CaptureTerminal {
            state: if canceled {
                NonAnalysisTerminalState::Canceled
            } else {
                NonAnalysisTerminalState::Failed
            },
            code: if canceled {
                "MANUAL_STOP"
            } else {
                "CAPTURE_FAILED"
            }
            .into(),
            summary: Some(detail.clone()),
            terminal_at: SystemTime::now().max(self.accepted.accepted_at),
        };
        let store = CaptureStore::new(&self.run_path);
        retry_store(|| store.finish(&self.accepted, 0, &terminal))?;
        Ok(if canceled {
            RunWriterSettlement::Canceled { detail }
        } else {
            RunWriterSettlement::Failed { detail }
        })
    }
}

fn read_plan(
    config_path: &Path,
    data: &Path,
    config_id: i64,
    workorder: &Value,
    scanner: Option<&ScannerRequest>,
) -> Result<(CapturePlan, NativeBinding, Option<Vec<f64>>, Option<Vec<DyblueInputType>>)> {
    let files = crate::develop_channel_workbench::lock(data)?;
    files.ensure_v2_migrated(config_path)?;
    let mut config = database::open_configuration(config_path, true)
        .map_err(|detail| ("DATABASE_ERROR", detail))?;
    let tx = config.transaction().map_err(internal)?;
    if let Some(scanner) = scanner {
        if scanner.config_id != config_id {
            return Err(("CONFIG_SELECTION_CHANGED", "扫码配置与录音配置不一致".into()));
        }
        crate::config_scan::require_develop_scanner(&tx, config_id, scanner.config_generation.as_deref())?;
    }
    let mut plan = CapturePlan::read(&tx, config_id, workorder)?;
    if let Some(scanner) = scanner {
        if plan.config_snapshot["workorder"]["sn"].as_str() != Some(scanner.sn.as_str()) {
            return Err(("CONFIG_ERROR", "扫码工单与冻结工单不一致".into()));
        }
        // This is an ingress declaration, not a trusted physical clock.  It
        // lives inside the original frozen workorder in both the run and JCR.
        plan.config_snapshot["workorder"]["scanner_ingress"] = json!({
            "schema":crate::config_scan::SCANNER_INGRESS_SCHEMA, "scan_id":scanner.scan_id,
            "config_id":scanner.config_id.to_string(), "config_generation":scanner.config_generation,
            "position":"resident_cursor_after_configuration_snapshot", "trigger_clock_verified":false,
        });
    } else {
        plan.config_snapshot["workorder"]["manual_ingress"] = json!({
            "schema":crate::develop_analysis_store::MANUAL_INGRESS_SCHEMA,
        });
    }
    let (binding, ranges, input_types) = files.binding_and_ranges(&tx, i64::try_from(plan.hardware.hardware_id).map_err(internal)?)?;
    let binding = binding.ok_or((
        "NATIVE_BINDING_REQUIRED",
        "请先在采集硬件中确认此输入设备对应的系统设备".into(),
    ))?;
    tx.commit().map_err(internal)?;
    Ok((plan, binding, ranges, input_types))
}

pub(crate) fn input_config(
    data: &Path,
    binding: &NativeBinding,
    channel_ranges_v: Option<Vec<f64>>,
    channel_input_types: Option<Vec<DyblueInputType>>,
) -> Result<InputConfig> {
    use jingchen_backend::{
        cpal_input::{DyblueOpenConfig, HostKind},
        dyblue_protocol::load_endpoints,
    };
    let unity = || vec![1.0; usize::from(binding.channel_count)];
    let (dyblue, channel_scales_v) = if binding.host == HostKind::Dyblue {
        let channel_ranges_v = channel_ranges_v.filter(|ranges| ranges.len() == usize::from(binding.channel_count))
            .ok_or(("DYBLUE_RANGE_MISMATCH", "缺少已核对的网口设备硬件量程".into()))?;
        let channel_input_types = channel_input_types.filter(|modes| modes.len() == usize::from(binding.channel_count))
            .ok_or(("DYBLUE_RANGE_MISMATCH", "缺少已核对的网口设备输入模式".into()))?;
        let endpoints = load_endpoints(data).map_err(|e| ("STORAGE_ERROR", format!("无法读取网口设备配置：{e}")))?.endpoints;
        (Some(DyblueOpenConfig {
            channels: binding.channel_count,
            sample_rate: binding.sample_rate_hz,
            channel_ranges_v,
            channel_input_types,
            endpoints,
        }), unity())
    } else { (None, channel_ranges_v.unwrap_or_else(unity)) };
    let limits = test_run_plan::DEFAULT_CAPTURE_BUFFER_LIMITS;
    let config = InputConfig {
        dyblue,
        channel_scales_v,
        host: binding.host,
        device_id: binding.device_id.clone(),
        sample_rate: binding.sample_rate_hz,
        channels: binding.channel_count,
        max_callback_frames: limits
            .max_callback_frames
            .min(MAX_CALLBACK_BYTES / (usize::from(binding.channel_count) * 4)),
        queue_capacity: limits.queue_capacity,
    };
    config
        .validate_buffers()
        .map_err(|detail| ("DEVICE_ERROR", detail))?;
    Ok(config)
}

fn copy_blocks(
    window: &ResidentWindow,
    generation: u64,
    writer: &mut DevelopAudioWriter,
    control: &Control,
    buffered: &mut VecDeque<ProjectedBlock>,
    retained: &mut Vec<ProjectedChunk>,
    notify: impl Fn(&DevelopAudioWriter),
) -> Option<String> {
    let mut last_checkpoint = Instant::now();
    let mut checkpoint_flushed = false;
    let write_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut pending_bytes = 0;
        loop {
            let wait = (pending_bytes != 0)
                .then(|| CHECKPOINT_PERIOD.saturating_sub(last_checkpoint.elapsed()));
            let block = match buffered
                .pop_front()
                .map_or_else(|| receive_preview(window, control, wait), Ok)
            {
                Ok(block) => block,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    report_progress(window, control, writer.checkpoint()?);
                    notify(writer);
                    checkpoint_flushed = true;
                    last_checkpoint = Instant::now();
                    pending_bytes = 0;
                    continue;
                }
            };
            let chunk = project(generation, block);
            // Keep a reference through panic unwinding and handoff. Normal
            // append moves custody to the writer until WAV+JCR checkpoint.
            retained.push(chunk.clone());
            let progress = match writer.append_projected(chunk, &|| false) {
                Ok(progress) => progress,
                Err(AppendFailure::NotAccepted { reason, .. }) => return Err(reason),
                Err(AppendFailure::Retained { reason }) => {
                    retained.pop();
                    return Err(reason);
                }
            };
            retained.pop();
            pending_bytes = progress.pending_bytes;
            if !checkpoint_flushed
                || last_checkpoint.elapsed() >= CHECKPOINT_PERIOD
                || progress.pending_bytes >= CHECKPOINT_BYTES
            {
                report_progress(window, control, writer.checkpoint()?);
                notify(writer);
                checkpoint_flushed = true;
                last_checkpoint = Instant::now();
                pending_bytes = 0;
            } else {
                report_progress(window, control, progress);
                notify(writer);
            }
        }
        Ok(())
    }))
    .unwrap_or_else(|_| Err("录音写入异常中断".into()));
    if let Err(detail) = write_result {
        control.writer_failed.store(true, Ordering::Release);
        drain_unwritten(window, generation, buffered, retained);
        Some(detail)
    } else {
        None
    }
}

fn report_progress(window: &ResidentWindow, control: &Control, progress: DevelopAudioProgress) {
    window.mark_durable(progress.durable_frames);
    control.progress(progress);
}

fn retain_history(
    retained: &mut Vec<ProjectedChunk>,
    history: Option<ProjectedBlock>,
    generation: u64,
    durable_frames: u64,
) {
    if let Some(history) = history {
        if durable_frames < history.frames
            && !retained
                .iter()
                .any(|chunk| Arc::ptr_eq(&chunk.samples, &history.samples))
        {
            retained.push(project(generation, history));
        }
    }
}

fn drain_unwritten(
    window: &ResidentWindow,
    generation: u64,
    buffered: &mut VecDeque<ProjectedBlock>,
    retained: &mut Vec<ProjectedChunk>,
) {
    // Close only this window and keep its originals even if the sink has failed.
    retained.extend(buffered.drain(..).map(|block| project(generation, block)));
    while let Ok(block) = window.receive(None) {
        retained.push(project(generation, block));
    }
}

fn project(generation: u64, block: ProjectedBlock) -> ProjectedChunk {
    ProjectedChunk {
        source_generation: generation,
        first_source_frame: block.start_frame,
        samples: block.samples,
    }
}

fn settle_writer(
    run: &mut DevelopRunWriter,
    control: &Control,
    conclusion: RunWriterConclusion,
    current: Option<&CurrentView>,
) -> Result<()> {
    let result = run.finish_with_current(conclusion, current);
    control.progress(run.progress());
    control.update(|status| match result.as_ref() {
        Ok(RunWriterSettlement::Saved {
            audio_id,
            journal_warning,
        }) => {
            status.phase = "saved";
            status.audio_id = Some(audio_id.clone());
            status.detail = journal_warning.clone();
            control.saved_notify.store(true, Ordering::Release);
            control.wake.wake();
        }
        Ok(RunWriterSettlement::Canceled { detail }) => {
            status.phase = "canceled";
            status.detail = Some(detail.clone());
            status.code = Some("MANUAL_STOP");
        }
        Ok(RunWriterSettlement::Failed { detail }) => {
            status.phase = "failed";
            status.detail = Some(detail.clone());
            status.code = Some("CAPTURE_FAILED");
        }
        Err(_) => {}
    });
    result.map(|_| ())
}

fn truncate_summary(detail: &mut String) {
    let limit = 4096;
    if detail.len() > limit {
        let mut boundary = limit;
        while !detail.is_char_boundary(boundary) {
            boundary -= 1;
        }
        detail.truncate(boundary);
    }
}

fn retry_store<T>(mut operation: impl FnMut() -> Result<T>) -> Result<T> {
    let mut uncertain = None;
    for delay in [40, 100, 200, 350] {
        match operation() {
            Err(error @ ("CAPTURE_STORE_COMMIT_UNCERTAIN", _)) => {
                uncertain = Some(error);
                thread::sleep(Duration::from_millis(delay));
            }
            Err(("CAPTURE_STORE_DATABASE", _)) => thread::sleep(Duration::from_millis(delay)),
            done => return done,
        }
    }
    match operation() {
        Err(error @ ("CAPTURE_STORE_DATABASE", _)) => Err(uncertain.unwrap_or(error)),
        result => result,
    }
}

pub(crate) fn new_uuid() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(internal)?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn internal(error: impl std::fmt::Display) -> (&'static str, String) {
    ("CAPTURE_WORKER", error.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jingchen_backend::{plc_trigger::TriggerId, qpc_alignment::TriggerQpc};
    use std::sync::mpsc::sync_channel;

    pub(crate) fn plc_capture_fixture(
        data: &Path,
        station: &StationRunPlan,
        run_id: String,
        first_frame: u64,
    ) -> (DevelopRunWriter, PlcCaptureCheckpoint) {
        // At the fixture's 48 kHz sample rate, this 1 kHz tone exercises SPL.
        plc_capture_fixture_with_samples(data, station, run_id, first_frame, |frame, _| {
            0.125 * (std::f32::consts::TAU * (frame % 48) as f32 / 48.0).sin()
        })
    }

    pub(crate) fn plc_capture_fixture_with_samples(
        data: &Path,
        station: &StationRunPlan,
        run_id: String,
        first_frame: u64,
        sample_at: impl Fn(u64, u16) -> f32,
    ) -> (DevelopRunWriter, PlcCaptureCheckpoint) {
        let trigger = station.workorder.trigger;
        let generation = trigger.audio_generation.unwrap().get();
        let origin = CaptureOrigin::plc_observed_cursor(station.plc.plc_id, trigger, first_frame)
            .unwrap();
        let CaptureOrigin::PlcObservedCursor(observation) = origin else {
            unreachable!();
        };
        let mut run = DevelopRunWriter::prepare(
            data,
            &station.capture,
            &station.binding,
            run_id,
            generation,
            origin,
            None,
        )
        .unwrap();
        assert!(run.can_ack_plc_start(&station.capture));
        run.bind_window(first_frame).unwrap();
        let spec = station.capture.spec;
        let halfway = spec.expected_frames / 2;
        let append = |run: &mut DevelopRunWriter, offset, frames| {
            let channels = u64::from(spec.channels);
            let samples: Vec<_> = (0..frames * channels)
                .map(|index| {
                    let frame = offset + index / channels;
                    let channel = (index % channels) as u16;
                    sample_at(frame, channel)
                })
                .collect();
            run.writer_mut()
                .append_projected(
                    ProjectedChunk {
                        source_generation: generation,
                        first_source_frame: first_frame + offset,
                        samples: samples.into(),
                    },
                    &|| false,
                )
                .unwrap();
        };
        append(&mut run, 0, halfway);
        run.writer_mut().checkpoint().unwrap();
        let checkpoint = PlcCaptureCheckpoint {
            identity: run.identity().clone(),
            observation,
            prefix: run.writer.durable_payload().unwrap(),
        };
        assert_eq!(checkpoint.frames(), halfway);
        append(&mut run, halfway, spec.expected_frames - halfway);
        (run, checkpoint)
    }

    #[test]
    fn start_and_scan_snapshots_include_only_nonempty_workorders() {
        let resources = Arc::new(RuntimeResources::default());
        let data = tempfile::tempdir().unwrap();
        let mut recorder = ManualRecorder {
            data: data.path().to_owned(),
            ..ManualRecorder::default()
        };
        let missing_config = data.path().join("missing-capture-config.db");
        let manual = recorder.start(
            missing_config.clone(), 7, json!({"barcode":" SN-01 ","product_model":" M-100 "}), 1, &resources,
        ).unwrap();
        assert_eq!(manual["workorder"], json!({"sn":"SN-01","model":"M-100"}));
        assert_eq!(manual["runs"][0]["workorder"], manual["workorder"]);

        let empty = recorder.start(
            missing_config.clone(), 8, json!({"barcode":"  ","product_model":""}), 1, &resources,
        ).unwrap();
        assert!(empty.get("workorder").is_none());

        let scan = recorder.start_scan(
            missing_config,
            &json!({
                "config_id":"9","config_generation":null,"scan_id":"scan-1",
                "workorder":{"sn":" SCAN-09 ","product_model":"   "}
            }),
            1,
            &resources,
        ).unwrap();
        assert_eq!(scan["workorder"], json!({"sn":"SCAN-09","model":null}));
        recorder.shutdown();
    }

    #[test]
    fn failed_manual_job_does_not_retain_an_oversized_barcode() {
        let resources = Arc::new(RuntimeResources::default());
        let data = tempfile::tempdir().unwrap();
        let mut recorder = ManualRecorder {
            data: data.path().to_owned(),
            ..ManualRecorder::default()
        };
        // Missing run DB forces preflight to fail before any device is opened.
        let receipt = recorder.start(
            data.path().join("config.db"), 7, json!({"barcode": "序".repeat(342)}), 1, &resources,
        ).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !recorder.jobs[0].worker.is_finished() {
            assert!(Instant::now() < deadline, "manual preflight did not finish");
            thread::sleep(Duration::from_millis(1));
        }
        let failed = recorder.status(1).unwrap();
        let run = &failed["runs"][0];
        assert_eq!(run["run_id"], receipt["run_id"]);
        assert_eq!(run["phase"], "failed");
        assert!(recorder.jobs[0].control.status.lock().unwrap().sn.is_none());
        assert!(receipt.get("workorder").is_none());
        assert!(run.get("workorder").is_none());
        recorder.shutdown();
    }

    #[test]
    fn status_workorder_text_is_bounded_and_rejects_control_characters() {
        let max_bytes = "é".repeat(512);
        let bounded = WorkorderSummary::from_json(&json!({"sn": &max_bytes, "product_model":" M1 "}));
        assert_eq!(bounded.sn.as_deref(), Some(max_bytes.as_str()));
        assert_eq!(bounded.model.as_deref(), Some("M1"));

        for invalid in [format!(" {max_bytes}"), "SN\0BAD".into(), "\tMODEL".into(), "M\n1".into()] {
            let text = WorkorderSummary::from_json(&json!({"sn": &invalid, "model": &invalid}));
            assert!(text.sn.is_none(), "retained invalid SN: {invalid:?}");
            assert!(text.model.is_none(), "retained invalid model: {invalid:?}");
        }
    }

    fn plc_config_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER,config_name TEXT,plc_id INTEGER,
                 input_hardware_device_id INTEGER,input_device_samplerate REAL,selected_channels TEXT,
                 record_duration REAL,analysis_duration REAL,analysis_window_offset_ms INTEGER,
                 fault_types_json TEXT,manual_judgment_buttons_visible INTEGER);
             CREATE TABLE channel_config_table(channel_config_id INTEGER,config_id INTEGER,channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER,config_id INTEGER);
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER,alias TEXT,hardware_revision INTEGER,
                 stable_backend_uid TEXT,descriptor_device_name TEXT,descriptor_hostapi_name TEXT,
                 descriptor_sample_rate_hz REAL,descriptor_input_channels INTEGER,calibration_revision INTEGER,
                 calibration_json TEXT,created_time TEXT,updated_time TEXT);
             CREATE TABLE plc_table(id INTEGER,plc_name TEXT,plc_ip TEXT,plc_rack INTEGER,plc_slot INTEGER,
                 plc_db_number INTEGER,plc_poll_interval_ms INTEGER,plc_reconnect_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER,start_signal_offset TEXT,sn_code_offset TEXT,
                 product_model_offset TEXT,rotation_speed_offset TEXT);
             INSERT INTO test_config_table VALUES(7,'Fixture',11,31,48000,'[0,2]',1,1,0,'[]',1);
             INSERT INTO channel_config_table VALUES(1,7,0),(2,7,2);
             INSERT INTO plc_table VALUES(11,'PLC A','127.0.0.1:1102',0,1,7,50,3000);
             INSERT INTO plc_field_offset_table VALUES(11,'0.2','8.0','40.0',NULL);",
        ).unwrap();
        let calibration = r#"{"version":2,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":94.0,"standard_spl":94.0},{"channel_index":1,"trusted":false,"channel_calibration_revision":0,"correction_db":null},{"channel_index":2,"trusted":true,"channel_calibration_revision":1,"correction_db":94.0,"standard_spl":114.0}]}"#;
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES(31,'Fixture',1,NULL,'Input','Windows WASAPI',48000,3,1,?1,'2026','2026')",
            [calibration],
        ).unwrap();
        conn
    }

    #[test]
    fn capture_plan_freezes_modbus_and_exact_plc_without_making_meter_required() {
        let conn = plc_config_db();
        let tx = conn.unchecked_transaction().unwrap();
        let read = || CapturePlan::read(&tx, 7, &json!({})).unwrap();
        assert!(matches!(read().current_meter, Ok(None)));
        tx.execute_batch("ALTER TABLE test_config_table ADD COLUMN current_meter_enabled;
            ALTER TABLE test_config_table ADD COLUMN current_meter_source;
            ALTER TABLE test_config_table ADD COLUMN current_meter_host;
            ALTER TABLE test_config_table ADD COLUMN current_meter_scale;
            ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout;
            ALTER TABLE plc_field_offset_table ADD COLUMN current_value_offset;
            UPDATE test_config_table SET current_meter_enabled=1,current_meter_host='127.0.0.1';").unwrap();
        let mut layout = jingchen_backend::dashboard_layout::default_develop_layout();
        layout["rows"] = json!(3);
        let padded = format!("{}{}", layout, " ".repeat(32 * 1024));
        tx.execute("UPDATE test_config_table SET result_dashboard_layout=?1", [&padded]).unwrap();
        let modbus = read();
        assert_eq!(modbus.config_snapshot["config"]["result_dashboard_layout"], layout);
        assert_eq!(modbus.config_snapshot["config"]["current_meter"]["host"], "127.0.0.1");
        assert_eq!(modbus.current_meter.unwrap().unwrap().unit(), Some("mA"));
        tx.execute_batch("UPDATE test_config_table SET current_meter_source='plc',plc_id=9007199254740993;
            UPDATE plc_table SET id=9007199254740993;
            UPDATE plc_field_offset_table SET plc_id=9007199254740993,current_value_offset='100.0';").unwrap();
        let plc = read();
        assert_eq!(plc.config_snapshot["config"]["plc_id"].as_i64(), Some(9007199254740993));
        assert_eq!(plc.config_snapshot["config"]["current_meter"]["source"], "plc");
        assert_eq!(plc.current_meter.unwrap().unwrap().unit(), Some("A"));
        for malformed in ["1.5", "NULL", "zeroblob(3145728)", "'not-an-id'", "CAST(X'FF' AS TEXT)", "1e100"] {
            tx.execute_batch(&format!("UPDATE test_config_table SET plc_id={malformed}")).unwrap();
            let plan = read();
            assert!(matches!(plan.current_meter, Err(ref detail) if detail.contains("plc_id")), "{malformed}");
            assert_eq!(plan.config_snapshot["config"]["current_meter"]["enabled"], false);
            assert_eq!(plan.spec.expected_frames, 48_000);
        }
    }

    fn plc_run_plan() -> StationRunPlan {
        use crate::develop_plc_trigger_input::ObservedWorkorder;
        use jingchen_backend::cpal_input::HostKind;

        let conn = plc_config_db();
        let plc = FrozenPlcInput::load(&conn, 7, None).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let capture = CapturePlan::read(
            &tx, 7, &json!({"barcode":" PLC-SN ","product_model":" PLC-MODEL "}),
        ).unwrap();
        let binding = NativeBinding {
            hardware_id: 31,
            hardware_revision: 1,
            hardware_signature: "a".repeat(64),
            binding_revision: 1,
            host: HostKind::Wasapi,
            device_id: "fixture".into(),
            device_name: "Input".into(),
            sample_rate_hz: 48_000,
            channel_count: 3,
            sample_formats: vec!["F32".into()],
        };
        let workorder = ObservedWorkorder {
            trigger: DetectedTrigger {
                id: TriggerId { generation: 1, sequence: 1 },
                observed: TriggerQpc::new(123, 10_000_000).unwrap(),
                audio_generation: NonZeroU64::new(42),
            },
            config_id: 7,
            plc_id: 11,
            sn: Some("PLC-SN".into()),
            model: Some("PLC-MODEL".into()),
            rotation_speed: None,
            torque: None,
            torque_source: None,
            torque_status: None,
        };
        StationRunPlan { plc, capture, binding, workorder, observed_at: Instant::now(), output: None }
    }

    #[test]
    fn current_meter_never_consumes_the_required_wav_context_budget() {
        let (directory, _, _) = crate::develop_capture_store::tests::fixture(3);
        let conn = plc_config_db();
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN current_meter_enabled;
            ALTER TABLE test_config_table ADD COLUMN current_meter_host;
            UPDATE test_config_table SET current_meter_enabled=1;").unwrap();
        let host = "\u{0001}".repeat(4096);
        conn.execute("UPDATE test_config_table SET current_meter_host=?1", [&host]).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let (_, optional) = jingchen_backend::config_read::get_develop_capture_config_in_transaction(&tx, 7).unwrap();
        let mut plan = CapturePlan::read(&tx, 7, &json!({})).unwrap();
        let control = Control::new(Arc::default());
        assert!(!control.current.start_detached(plan.current_meter.clone()));
        let current = control.current.live_full_snapshot().unwrap();
        assert_eq!(current["phase"], "unavailable");
        assert!(!current["detail"].as_str().unwrap().is_empty());
        plan.config_snapshot["config"]["ai_binding"] = json!({"enabled":true,"toolchain_id":"fixture"});
        plan.config_snapshot["analysis"]["toolchain"] = json!({
            "toolchain_id":"fixture", "execution_revision":"rust-sha256:fixture",
            "execution_mode":"resident_process", "entrypoint":"fixture.exe",
            "package_dir":"fixture", "params":{"payload":"x".repeat(115 * 1024)},
            "timeout_seconds":1.0,
        });
        let binding = plc_run_plan().binding;
        let prepare = |plan: &CapturePlan| DevelopRunWriter::prepare(directory.path(), plan, &binding,
            new_uuid().unwrap(), 42, CaptureOrigin::FreshStream, None).unwrap();
        let run = prepare(&plan);
        let saved = &run.accepted.config_snapshot;
        assert_eq!(saved["config"]["current_meter"]["enabled"], false);
        assert_eq!(saved["analysis"]["toolchain"], plan.config_snapshot["analysis"]["toolchain"]);
        drop(run);
        assert!(optional.unwrap_err().contains("current_meter_host"));

        // A caller with an already-frozen context must get the same budget
        // isolation, even if it bypassed the current config reader.
        plan.config_snapshot["config"]["current_meter"]["host"] = json!(host);
        let run = prepare(&plan);
        assert_eq!(run.accepted.config_snapshot["config"]["current_meter"]["host"], "");
        assert_eq!(run.accepted.config_snapshot["analysis"]["toolchain"], plan.config_snapshot["analysis"]["toolchain"]);
    }

    #[test]
    fn current_meter_plan_load_failure_leaves_disabled_snapshot_settings() {
        let conn = plc_config_db();
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN current_meter_enabled;
            ALTER TABLE test_config_table ADD COLUMN current_meter_source;
            UPDATE test_config_table SET current_meter_enabled=1,current_meter_source='plc';").unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let plan = CapturePlan::read(&tx, 7, &json!({})).unwrap();
        assert!(plan.current_meter.is_err()); // Fixture has no PLC current offset column.
        assert_eq!(plan.config_snapshot["config"]["current_meter"]["enabled"], false);
    }

    #[test]
    fn current_meter_delayed_ticket_reaches_the_real_resident_writer_with_history_and_live_blocks() {
        use crate::current_meter_io::MeterPlan;
        use jingchen_backend::{
            cpal_input::{DyblueOpenConfig, HostKind},
            dyblue_protocol::{DyblueEndpoint, DYBLUE_DEFAULT_INPUT_TYPE, DYBLUE_MAX_CHANNELS},
        };
        use std::collections::HashMap;
        use std::io::{self, BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let _pool = crate::current_meter_rpc::DETACHED_POOL_TEST.lock().unwrap();
        let (directory, _, conn) = crate::develop_capture_store::tests::fixture(3);
        let StationRunPlan { mut capture, mut binding, .. } = plc_run_plan();
        let card = TcpListener::bind("127.0.0.1:0").unwrap();
        let meter = TcpListener::bind("127.0.0.1:0").unwrap();
        card.set_nonblocking(true).unwrap();
        meter.set_nonblocking(true).unwrap();
        let endpoint = DyblueEndpoint { ip: "127.0.0.1".into(), port: card.local_addr().unwrap().port() };
        let (grant, packets) = mpsc::channel::<usize>();
        let packets = Arc::new(Mutex::new(packets));
        let (quit, stop) = mpsc::channel::<()>();
        let device = thread::spawn(move || {
            let mut connections = Vec::new();
            while matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
                match card.accept() {
                    Ok((stream, _)) => {
                        let packets = Arc::clone(&packets);
                        connections.push(thread::spawn(move || -> io::Result<()> {
                            stream.set_nonblocking(false)?;
                            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                            let mut socket = BufReader::new(stream);
                            let mut line = String::new();
                            let mut mask = String::new();
                            let mut channels = (0..DYBLUE_MAX_CHANNELS)
                                .map(|index| (format!("voltage{index}"), ("10.0".to_owned(), 0.05_f64)))
                                .collect::<HashMap<_, _>>();
                            while socket.read_line(&mut line)? != 0 {
                                let tokens = line.split_ascii_whitespace().collect::<Vec<_>>();
                                match tokens.as_slice() {
                                    ["READ", _, .., attr] => {
                                        let channel = tokens.get(3).and_then(|&name| channels.get(name));
                                        let value = match (*attr, channel) {
                                            ("MachineId", _) => "current-history".into(),
                                            ("Model", _) => "VE3668N".into(),
                                            ("DeviceStatus", _) => "Available".into(),
                                            ("InputType", Some(_)) => "IEPE".into(),
                                            ("InputRange", Some((current_range, _))) => current_range.clone(),
                                            ("SamplingFrequency", _) => "48000".into(),
                                            ("ScaleMultiplier", Some(_)) => "1".into(),
                                            ("AccelSensitivity", Some((_, accel_sensitivity))) => {
                                                format!("{accel_sensitivity:.10}")
                                            }
                                            ("ScaleDivisor", Some((_, accel_sensitivity))) => {
                                                (1_000_000.0 * accel_sensitivity).to_string()
                                            }
                                            _ => { writeln!(socket.get_mut(), "-22")?; line.clear(); continue; }
                                        };
                                        write!(socket.get_mut(), "{}\n{value}\n", value.len())?;
                                    }
                                    ["WRITE", _, .., attr, len] => {
                                        let mut bytes = vec![0; len.parse().unwrap()];
                                        socket.read_exact(&mut bytes)?;
                                        let channel = tokens.get(3).and_then(|&name| channels.get_mut(name));
                                        match (*attr, channel) {
                                            ("InputRange", Some((current_range, _))) => {
                                                *current_range = String::from_utf8(bytes).unwrap();
                                            }
                                            ("AccelSensitivity", Some((_, accel_sensitivity))) => {
                                                *accel_sensitivity = std::str::from_utf8(&bytes).unwrap().parse().unwrap();
                                            }
                                            _ => {}
                                        }
                                        writeln!(socket.get_mut(), "{len}")?;
                                    }
                                    ["OPEN2", _, _, channels, "CYCLIC"] => {
                                        mask = (*channels).to_owned();
                                        writeln!(socket.get_mut(), "0")?;
                                    }
                                    ["READBUF2", _, requested] => {
                                        let Ok(frames) = packets.lock().unwrap().recv_timeout(Duration::from_secs(3)) else { break };
                                        let bytes = frames * 16; // Three PCM lanes plus status.
                                        assert!(bytes <= requested.parse().unwrap());
                                        write!(socket.get_mut(), "{bytes}\n{mask}\n")?;
                                        socket.get_mut().write_all(&vec![0; bytes])?;
                                    }
                                    ["CLOSE", _] => break,
                                    _ => panic!("unexpected loopback request: {line}"),
                                }
                                line.clear();
                            }
                            Ok(())
                        }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(1)),
                    Err(error) => panic!("card accept: {error}"),
                }
            }
            for connection in connections {
                let _ = connection.join().unwrap(); // EOF/reset is expected on shutdown.
            }
        });
        let (finished, device_finished) = mpsc::channel();
        let control = Arc::new(Control::new(Arc::default()));
        let (advanced, retained) = mpsc::channel();
        assert!(control.current.frames_advanced.set(Box::new(move |frames| {
            advanced.send(frames).unwrap();
        })).is_ok());
        let (observed, sampled_at) = mpsc::channel();
        assert!(control.current.sample_observed.set(Box::new(move |sample| {
            observed.send(sample).unwrap();
        })).is_ok());
        binding.host = HostKind::Dyblue;
        binding.device_id = "dyblue:current-history".into();
        capture.current_meter = MeterPlan::load(&conn, &json!({"current_meter":{
            "enabled":true,"source":"modbus_tcp","host":"127.0.0.1",
            "port":meter.local_addr().unwrap().port(),"unit_id":1,
            "register_type":"input","register_address":0,"register_count":1,"data_type":"uint16",
            "byte_order":"big","word_order":"big","scale":1.0,"offset":0.0,
            "poll_interval_ms":60000,"timeout_ms":5000,
        }}));
        let fleet = ResidentFleet::default();
        let run_id = new_uuid().unwrap();
        let source = Arc::new(fleet.source(directory.path(), &InputConfig {
            host: binding.host, device_id: binding.device_id.clone(),
            sample_rate: binding.sample_rate_hz, channels: binding.channel_count,
            channel_scales_v: vec![1.0; usize::from(binding.channel_count)],
            max_callback_frames: 4096, queue_capacity: 16,
            dyblue: Some(DyblueOpenConfig {
                channels: binding.channel_count, sample_rate: binding.sample_rate_hz,
                channel_ranges_v: vec![10.0; usize::from(binding.channel_count)],
                channel_input_types: vec![DYBLUE_DEFAULT_INPUT_TYPE; usize::from(binding.channel_count)],
                endpoints: vec![endpoint],
            }),
        }, &binding.sample_formats, &run_id, &control.canceled).unwrap());
        const BLOCK: u64 = 1024;
        grant.send(BLOCK as usize).unwrap();
        let generation = source.wait_ready(&control.canceled).unwrap();
        let observer = source.cursor_observer().unwrap();
        let ticket = observer.observe().unwrap();
        let observation = ticket.observation();
        assert_eq!(observation.source_cursor, BLOCK);
        fn wait_until(mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !ready() {
                assert!(Instant::now() < deadline, "fixture did not make progress");
                thread::sleep(Duration::from_millis(1));
            }
        }
        grant.send(BLOCK as usize).unwrap();
        wait_until(|| observer.observe().is_ok_and(|now| {
            now.observation().source_cursor == observation.source_cursor + BLOCK
        }));
        // Model a delayed trigger consumer, with the new block already in
        // the source history but no subsequent live PCM yet available.
        thread::sleep(Duration::from_millis(80));
        let path = directory.path().to_owned();
        let target = capture.spec.expected_frames;
        let worker_source = Arc::clone(&source);
        let worker_control = Arc::clone(&control);
        let persisted_run = run_id.clone();
        let capture_worker = thread::spawn(move || {
            let monitor = Arc::<DevelopLiveMonitor>::default();
            let result = capture_resident_window(CaptureWrite {
                data: &path, plan: &capture, binding: &binding, run_id, generation,
                origin: CaptureOrigin::ResidentCursor, checkpoint: None, golden_references: None,
            }, &worker_source, ticket, &worker_control, &monitor, monitor.reserve_start_id());
            finished.send(result).unwrap();
        });
        let wait = Duration::from_secs(2);
        assert_eq!(retained.recv_timeout(wait).unwrap(), BLOCK);
        let mut stream = None;
        wait_until(|| match meter.accept() {
            Ok((peer, _)) => { stream = Some(peer); true }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
            Err(error) => panic!("meter accept: {error}"),
        });
        let mut stream = stream.unwrap();
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(wait)).unwrap();
        let mut request = [0; 12];
        stream.read_exact(&mut request).unwrap();
        stream.write_all(&[request[0], request[1], 0, 0, 0, 5, 1, 4, 2, 0, 42]).unwrap();
        let expected_time = sampled_at.recv_timeout(wait).unwrap()
            .duration_since(observation.observation_end).as_secs_f64();
        assert!(expected_time > BLOCK as f64 / 48_000.0);
        assert_eq!(control.current.live_full_snapshot().unwrap()["points"], json!([]));
        for wanted in (2..=32).map(|blocks| blocks * BLOCK) {
            grant.send(BLOCK as usize).unwrap();
            assert_eq!(retained.recv_timeout(wait).unwrap(), wanted);
        }
        assert_eq!(control.current.live_full_snapshot().unwrap()["phase"], "sampling");
        let mut received = 32 * BLOCK;
        while received < target {
            let frames = BLOCK.min(target - received);
            grant.send(frames as usize).unwrap();
            received += frames;
            assert_eq!(retained.recv_timeout(wait).unwrap(), received);
        }
        device_finished.recv_timeout(wait).unwrap().unwrap();
        capture_worker.join().unwrap();
        let saved: String = conn.query_row("SELECT current_trace_json FROM run WHERE run_id=?1",
            [&persisted_run], |row| row.get(0)).unwrap();
        let trace: Value = serde_json::from_str(&saved).unwrap();
        let samples = trace["samples"].as_array().unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0][1], 42.0);
        let time = samples[0][0].as_f64().unwrap();
        assert!((time - expected_time).abs() < 1e-12, "{time} vs ticket clock {expected_time}");
        assert_eq!(control.status.lock().unwrap().source_start, Some(observation.source_cursor));
        drop(source);
        drop(grant);
        fleet.retire();
        fleet.join();
        drop(quit);
        device.join().unwrap();
    }

    #[test]
    fn settle_writer_includes_current_observed_after_the_last_checkpoint() {
        use crate::current_meter_io::MeterPlan;
        use crate::current_meter_rpc::Submitter;
        use jingchen_backend::audio::{CaptureBounds, TimingQuality};
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let (directory, db_path, conn) = crate::develop_capture_store::tests::fixture(3);
        let StationRunPlan { capture, binding, .. } = plc_run_plan();
        let run_id = new_uuid().unwrap();
        let mut writer = DevelopRunWriter::prepare(directory.path(), &capture, &binding, run_id.clone(),
            42, CaptureOrigin::FreshStream, None).unwrap();
        writer.bind_window(0).unwrap();
        let target = capture.spec.expected_frames;
        for (start, frames) in [(0, 1), (1, target - 1)] {
            writer.writer_mut().append_projected(ProjectedChunk { source_generation: 42,
                first_source_frame: start, samples: [0.5, -0.5].repeat(frames as usize).into() }, &|| false).unwrap();
            if start == 0 { writer.writer_mut().checkpoint().unwrap(); }
        }
        assert_eq!(writer.progress().durable_frames, 1);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let meter = MeterPlan::load(&conn, &json!({"current_meter":{
            "enabled":true,"source":"modbus_tcp","host":"127.0.0.1","port":port,"unit_id":1,
            "register_type":"input","register_address":0,"register_count":1,"data_type":"uint16",
            "byte_order":"big","word_order":"big","scale":0.001,"offset":0.0,
            "poll_interval_ms":20,"timeout_ms":5000,
        }})).unwrap();
        listener.set_nonblocking(true).unwrap();
        let control = Control::new(Arc::default());
        let worker = Submitter::spawn().unwrap();
        let bounds = CaptureBounds { requested_monotonic_seconds: 0.0, attach_sample: 0,
            attach_monotonic_seconds: 0.0, timing_quality: TimingQuality::FreshSourceStart,
            warmup_frames: 0, target_frames: target, retained_start: 0, retained_end: target };
        assert!(control.current.start(Ok(meter), Some(&worker)));
        let until = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "meter never connected");
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("{e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut request = [0; 12];
        stream.read_exact(&mut request).unwrap();
        let origin = Instant::now() - Duration::from_millis(100);
        control.current.observe_capture(origin, capture.spec.sample_rate, bounds, target);
        stream.write_all(&[request[0], request[1], 0, 0, 0, 5, 1, 4, 2, 0, 42]).unwrap();
        let until = Instant::now() + Duration::from_millis(800);
        while control.current.snapshot().unwrap()["phase"] != "sampling" {
            assert!(Instant::now() < until, "meter never published a reading");
            thread::sleep(Duration::from_millis(2));
        }
        control.current.observe_capture(origin, capture.spec.sample_rate, bounds, 1);
        control.current.stop();
        settle_writer(&mut writer, &control, RunWriterConclusion::Complete, Some(&control.current)).unwrap();
        assert_eq!(control.status.lock().unwrap().phase, "saved");
        let trace: Option<String> = conn.query_row("SELECT current_trace_json FROM run WHERE run_id=?1",
            [&run_id], |row| row.get(0)).unwrap();
        let trace: Value = serde_json::from_str(&trace.expect("sealed trace")).unwrap();
        assert_eq!(trace["schema"], "run-current-trace/v1");
        assert_eq!(trace["unit"], "mA");
        assert!(trace["samples"][0][0].as_f64().unwrap() >= 0.1);
        assert_eq!(trace["samples"][0][1], 0.042);
        assert_eq!(CaptureStore::new(&db_path).check_encoding(WavEncoding::Pcm), Ok(()));
    }

    #[test]
    fn live_capture_publishes_calibration_from_the_frozen_plan() {
        use crate::develop_analysis_store::AnalysisStore;
        use crate::develop_capture_recovery_rpc::open_analysis_capture;
        use jingchen_backend::{
            playback_wav::WavStream, wav_calibration_metadata::read_from_reader,
            wav_validation::validate_wav_and_hash,
        };
        use std::io::Cursor;

        let (directory, db_path, conn) = crate::develop_capture_store::tests::fixture(2);
        let StationRunPlan { capture, binding, .. } = plc_run_plan();
        let run_id = new_uuid().unwrap();
        let mut writer = DevelopRunWriter::prepare(
            directory.path(),
            &capture,
            &binding,
            run_id.clone(),
            42,
            CaptureOrigin::FreshStream,
            None,
        )
        .unwrap();
        assert_eq!(crate::develop_run_history::schema_version(&conn).unwrap(), 3);
        let identity = writer.identity().clone();
        assert_eq!(identity.sample_format, "IEEE_FLOAT32LE");
        assert_eq!(identity.header_bytes, 58);
        writer.bind_window(0).unwrap();
        let samples = [0.5, -0.5].repeat(identity.expected_frames as usize).into();
        writer
            .writer_mut()
            .append_projected(
                ProjectedChunk {
                    source_generation: 42,
                    first_source_frame: 0,
                    samples,
                },
                &|| false,
            )
            .unwrap();
        let settlement = writer.finish(RunWriterConclusion::Complete).unwrap();
        assert!(
            matches!(settlement, RunWriterSettlement::Saved { journal_warning: None, .. }),
            "{settlement:?}"
        );
        drop(writer);

        let bytes = std::fs::read(&identity.logical_wav_path).unwrap();
        let mut reader = Cursor::new(&bytes);
        let metadata = read_from_reader(&mut reader)
            .unwrap()
            .expect("capture must write calibration");
        assert_eq!(metadata.recorded_channels.len(), 2);
        for (index, (physical, spl)) in [(0, 94.0), (2, 114.0)].into_iter().enumerate() {
            let channel = &metadata.recorded_channels[index];
            assert_eq!(
                (channel.wav_channel_index, channel.physical_input_channel),
                (index, Some(physical))
            );
            assert!(channel.calibrated);
            assert_eq!(channel.v2pa_factor, Some(20e-6 * 10.0_f64.powf(94.0 / 20.0)));
            assert_eq!(channel.standard_spl, Some(spl));
        }
        let (info, digest) = validate_wav_and_hash(&mut reader, 48_000).unwrap();
        assert_eq!((info.channels, info.frames), (2, identity.expected_frames));
        assert_eq!((info.encoding, info.bits_per_sample), (WavEncoding::IeeeFloat, 32));
        let frame: Vec<_> = [0.5f32, -0.5].into_iter().flat_map(f32::to_le_bytes).collect();
        assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(frame.repeat(info.frames as usize))));
        let mut wav = WavStream::open(reader).unwrap();
        assert_eq!((wav.info().channels, wav.info().frames), (2, info.frames));
        let mut decoded = [0.0; 2];
        assert_eq!(wav.read_frames(&mut decoded).unwrap(), 1);
        assert_eq!(decoded, [0.5, -0.5]);
        let registered = AnalysisStore::new(&db_path)
            .registered_audio(&run_id, &identity.audio_id)
            .unwrap();
        assert_eq!(registered.container_format(), "WAV_IEEE_FLOAT");
        assert_eq!(registered.byte_size, bytes.len() as u64);
        assert!(open_analysis_capture(&db_path, &registered, || false).is_ok());
    }

    #[test]
    fn plc_snapshot_only_exposes_workorder_after_the_wait_resolves() {
        let resources = Arc::new(RuntimeResources::default());
        let mut recorder = ManualRecorder::default();
        let order = Arc::new(plc_run_plan());
        let mut base_capture = order.capture.clone();
        base_capture.config_snapshot["workorder"] = json!({});
        let plc = order.plc.clone();
        let binding = order.binding.clone();
        let trigger = order.workorder.trigger;
        let observation_begin = Instant::now();
        let observation = ResidentTicketObservation {
            generation: 42,
            source_cursor: 8192,
            observation_begin,
            observation_end: observation_begin,
            monotonic_seconds: 0.2,
        };
        let (deliver, metadata) = sync_channel(1);
        let (waiting, started_wait) = sync_channel(1);
        let (settled, completed_wait) = sync_channel(1);
        let receipt = recorder.enqueue(
            base_capture.config_id, 1, CaptureTrigger::Plc, &resources, WorkorderSummary::default(),
            move |_, control, _, _| {
                let mut buffered = VecDeque::new();
                wait_plc_workorder(
                    Path::new(""),
                    &metadata,
                    control,
                    &mut buffered,
                    PlcWorkorderContext {
                        trigger,
                        plc: &plc,
                        observation,
                        window_start: 8192,
                        capture: &base_capture,
                        binding: &binding,
                    },
                    // Stand in for an ended device feed, after observing an empty metadata channel.
                    |_| {
                        waiting.send(()).unwrap();
                        Err(RecvTimeoutError::Disconnected)
                    },
                )?;
                settled.send(()).unwrap();
                Ok(())
            },
        ).unwrap();
        assert!(crate::develop_run_judgment::develop_uuid(receipt["capture_id"].as_str().unwrap()));
        assert!(receipt["run_id"].as_str().unwrap().starts_with("NOSN_"));
        assert!(crate::develop_run_judgment::develop_run_id(receipt["run_id"].as_str().unwrap()));
        assert!(receipt.get("workorder").is_none());
        started_wait.recv_timeout(Duration::from_secs(2)).unwrap();
        let preparing = recorder.status(1).unwrap();
        assert_eq!(preparing["runs"][0]["phase"], "preparing");
        assert_eq!(preparing["runs"][0]["capture_id"], receipt["capture_id"]);
        assert_eq!(preparing["runs"][0]["run_id"], receipt["run_id"]);
        assert!(preparing["runs"][0].get("workorder").is_none());
        let preview_before = recorder.live_preview(1, &receipt["capture_id"], None).unwrap();
        assert_eq!(preview_before["run_id"], receipt["capture_id"]);
        assert_eq!(preview_before["capture_id"], receipt["capture_id"]);

        deliver.send(Ok(order)).unwrap();
        completed_wait.recv_timeout(Duration::from_secs(2)).unwrap();
        let accepted = recorder.status(1).unwrap();
        let run = &accepted["runs"][0];
        assert_eq!(run["capture_id"], receipt["capture_id"]);
        assert_ne!(run["run_id"], receipt["run_id"]);
        assert!(run["run_id"].as_str().unwrap().starts_with("PLC-SN_"));
        assert!(crate::develop_run_judgment::develop_run_id(run["run_id"].as_str().unwrap()));
        assert_eq!(run["workorder"], json!({"sn":"PLC-SN","model":"PLC-MODEL"}));
        let preview_by_capture = recorder.live_preview(1, &receipt["capture_id"], None).unwrap();
        assert_eq!(preview_by_capture["run_id"], receipt["capture_id"]);
        assert_eq!(preview_by_capture["capture_id"], receipt["capture_id"]);
        let preview_by_run = recorder.live_preview(1, &run["run_id"], None).unwrap();
        assert_eq!(preview_by_run["run_id"], run["run_id"]);
        assert_eq!(preview_by_run["capture_id"], receipt["capture_id"]);
        recorder.shutdown();
    }

    #[test]
    fn live_monitor_orders_real_starts_by_capture_admission_not_writer_setup() {
        use jingchen_backend::live_monitor_output::MonitorCallbackSlot;

        let resources = Arc::new(RuntimeResources::default());
        let mut recorder = ManualRecorder::new(resources.resident_sources(), PathBuf::new());
        let (opens, opened) = mpsc::channel();
        let monitor = Arc::new(DevelopLiveMonitor::with_runner(Arc::new(move |_, rate, initial, _, _, session| {
            let slot = MonitorCallbackSlot::new(session.clone(), initial, rate, 1);
            opens.send((session.clone(), slot)).unwrap();
            while !session.is_stopped() {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })));
        recorder.live_monitor = Arc::clone(&monitor);
        let mut plan = plc_run_plan().capture;
        plan.frozen_output = None;
        let config = &mut plan.config_snapshot["config"];
        config["output_device_name"] = json!("Speaker");
        config["output_device_hostapi"] = json!("Windows WASAPI");
        config["output_device_samplerate"] = json!(48_000);
        config["monitor_channel_index"] = json!(0);
        let plan = Arc::new(plan);

        let timeout = Duration::from_secs(2);
        let (allow_setup, delayed) = mpsc::channel();
        let start = |gate: Option<Receiver<()>>| {
            let (sender, tap) = mpsc::channel();
            let monitor = Arc::clone(&monitor);
            let plan = Arc::clone(&plan);
            (tap, move |run_id: String, _: &Control, _: &ResidentFleet, order| {
                if let Some(gate) = gate {
                    gate.recv_timeout(timeout).unwrap();
                }
                let tx = monitor.start_for_window_with_id(order, &run_id, plan.config_id, &plan, 48_000, 1, || Ok(None)).unwrap();
                sender.send((order, tx.sender)).unwrap();
                Ok(())
            })
        };
        let (first_tap, first_writer) = start(Some(delayed));
        recorder.enqueue(plan.config_id, 1, CaptureTrigger::Manual, &resources, WorkorderSummary::default(), first_writer).unwrap();
        let (second_tap, second_writer) = start(None);
        let lease = recorder.reserve_enqueue(plan.config_id, &resources).unwrap();
        let second = recorder.spawn_with_lease(plan.config_id, 1, CaptureTrigger::Plc, lease, WorkorderSummary::default(), second_writer).unwrap();
        let (new_order, mut newer) = second_tap.recv_timeout(timeout).unwrap();
        let (session, mut slot) = opened.recv_timeout(timeout).unwrap();
        let now = Instant::now();
        newer.publish(0, now, &[0.75; 3840]);
        newer.publish(3840, now, &[0.75; 2880]);
        let mut out = [0.0; 961];
        slot.fill(&mut out);
        assert_eq!(out[960], 0.75);

        allow_setup.send(()).unwrap();
        let (old_order, older) = first_tap.recv_timeout(timeout).unwrap();
        let deadline = Instant::now() + timeout;
        while !older.is_stopped() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(older.is_stopped(), "the earlier admission finished setup last and must be rejected");
        assert!(0 < old_order && old_order < new_order);
        assert_eq!(session.applied_id(), new_order);
        assert_eq!(monitor.snapshot()["run_id"], second["run_id"]);
        assert!(!newer.is_stopped());
        slot.fill(&mut out);
        assert!(out.iter().all(|&sample| sample == 0.75));
        assert!(opened.try_recv().is_err());
        recorder.shutdown();
    }

    #[test]
    fn resident_writer_starts_without_waiting_for_an_existing_analysis_commit() {
        let resources = Arc::new(RuntimeResources::default());
        let commit = resources.begin(Work::AnalysisCommit).unwrap();
        let mut recorder = ManualRecorder::new(resources.resident_sources(), PathBuf::new());
        let (entered, observed) = sync_channel(1);
        let (release, resume) = sync_channel(1);
        recorder
            .enqueue(7, 1, CaptureTrigger::Manual, &resources, WorkorderSummary::default(), move |_, _, _, _| {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            })
            .unwrap();
        // This reply arrives while the original commit is still held. The
        // real PLC caller attaches its existing cursor in this same closure.
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(resources.capture_active());
        assert_eq!(resources.capture_generation(), 1);
        release.send(()).unwrap();
        recorder.shutdown();
        assert_eq!(resources.capture_generation(), 2);
        drop(commit);
    }

    #[test]
    fn a_later_recording_does_not_discard_an_unknown_commit_record() {
        let resources = Arc::new(RuntimeResources::default());
        let old = Arc::new(Control::new(Arc::new(AtomicBool::new(false))));
        old.update(|status| {
            status.run_id = "uncertain-run".into();
            status.phase = "commit_pending";
            status.output = Some(PathBuf::from("previous.wav"));
        });
        let worker = thread::spawn(|| {});
        let deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let mut recorder = ManualRecorder {
            data: PathBuf::new(),
            jobs: vec![Job { session:1, config_id:7, trigger:CaptureTrigger::Manual, capture_id:"uncertain-cap".into(),
                control:old, worker }],
            fleet: resources.resident_sources(),
            live_monitor: Arc::new(DevelopLiveMonitor::default()),
            saved_notify: Arc::new(AtomicBool::new(false)),
            wake_handle: crate::WakeHandle::default(),
            recovery_worker:None,
            scans: ScanLedger::default(),
            preview:None,
        };
        let (entered, observed) = sync_channel(1);
        let (release, resume) = sync_channel(1);
        recorder.enqueue(7, 1, CaptureTrigger::Manual, &resources, WorkorderSummary::default(), move |_, _, _, _| {
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(2)).unwrap();
            Ok(())
        }).unwrap();
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(recorder.jobs.len(), 2);
        assert_eq!(recorder.jobs[0].current_run_id(), "uncertain-run");
        assert!(recorder.jobs[0].has_uncertain_commit());
        release.send(()).unwrap();
        recorder.shutdown();
    }

    #[test]
    fn allows_overlapping_captures_on_same_config_up_to_max_recordings() {
        let resources = Arc::new(RuntimeResources::default());
        let mut recorder = ManualRecorder::new(resources.resident_sources(), PathBuf::new());
        let (entered_tx, entered_rx) = sync_channel(MAX_RECORDINGS);
        let mut releases = Vec::new();
        for _ in 0..MAX_RECORDINGS {
            let (release_tx, release_rx) = sync_channel(1);
            let entered = entered_tx.clone();
            releases.push(release_tx);
            recorder.enqueue(7, 1, CaptureTrigger::Manual, &resources, WorkorderSummary::default(), move |_, _, _, _| {
                let _ = entered.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                Ok(())
            }).unwrap();
        }
        for _ in 0..MAX_RECORDINGS {
            entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        let err = recorder.enqueue(7, 1, CaptureTrigger::Manual, &resources, WorkorderSummary::default(), |_, _, _, _| Ok(()))
            .unwrap_err();
        assert_eq!(err.0, "CAPTURE_BUSY");
        for release in releases {
            let _ = release.send(());
        }
        recorder.shutdown();
    }

    fn test_projected(start: u64, samples: &[f32]) -> ProjectedBlock {
        ProjectedBlock { start_frame: start, frames: samples.len() as u64, samples: Arc::from(samples) }
    }

    #[test]
    fn preparation_drains_original_blocks_and_joins_after_stop() {
        let failed = Arc::new(AtomicBool::new(false));
        let source_ended = Arc::new(AtomicBool::new(false));
        let (send_block, blocks) = sync_channel(4);
        let (received, observed) = sync_channel(4);
        let (started, prep_started) = sync_channel(1);
        let (release, prep_release) = sync_channel(1);
        let (finished, wait_finished) = sync_channel(1);
        let f = Arc::clone(&failed);
        let ended = Arc::clone(&source_ended);
        let waiter = thread::spawn(move || {
            let mut buffer = VecDeque::new();
            let result = prepare_while_draining(&f, &mut buffer, (64, 8),
                |timeout| { let item = blocks.recv_timeout(timeout); if item.is_ok() { received.send(()).unwrap(); } item },
                || ended.load(Ordering::Acquire),
                move || { started.send(()).unwrap(); prep_release.recv().unwrap(); 19 }).unwrap();
            finished.send((result, buffer)).unwrap();
        });
        prep_started.recv_timeout(Duration::from_secs(1)).unwrap();
        send_block.send(test_projected(12, &[1.0, -0.0])).unwrap();
        send_block.send(test_projected(14, &[3.0])).unwrap();
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        // An operator stop ends the source, but cannot abandon the still-live
        // prepare result or discard the two observed blocks.
        source_ended.store(true, Ordering::Release);
        drop(send_block);
        assert!(matches!(wait_finished.try_recv(), Err(TryRecvError::Empty)));
        release.send(()).unwrap();
        let ((result, exceeded), buffer) = wait_finished.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(result.unwrap(), 19);
        assert!(!exceeded && !failed.load(Ordering::Acquire));
        assert_eq!(buffer.len(), 2);
        assert_eq!(buffer[0].start_frame, 12);
        assert_eq!(buffer[0].samples[1].to_bits(), (-0.0f32).to_bits());
        assert_eq!(buffer[1].start_frame, 14);
        waiter.join().unwrap();
    }

    #[test]
    fn preparation_capacity_keeps_last_block_and_leaves_tail_in_feed() {
        let failed = Arc::new(AtomicBool::new(false));
        let (send_block, blocks) = sync_channel(1);
        let (started, prep_started) = sync_channel(1);
        let (release, prep_release) = sync_channel(1);
        let (finished, wait_finished) = sync_channel(1);
        let f = Arc::clone(&failed);
        let waiter = thread::spawn(move || {
            let mut buffer = VecDeque::new();
            let result = prepare_while_draining(&f, &mut buffer, (8, 2),
                |timeout| blocks.recv_timeout(timeout), || false,
                move || { started.send(()).unwrap(); prep_release.recv().unwrap(); 23 }).unwrap();
            finished.send((result, buffer, blocks)).unwrap();
        });
        prep_started.recv_timeout(Duration::from_secs(1)).unwrap();
        send_block.send(test_projected(100, &[1.0, 2.0, 3.0])).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !failed.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        send_block.send(test_projected(103, &[4.0])).unwrap();
        release.send(()).unwrap();
        let ((result, exceeded), buffer, blocks) = wait_finished.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(result.unwrap(), 23);
        assert!(exceeded);
        assert_eq!(buffer.len(), 1);
        assert_eq!(&*buffer[0].samples, &[1.0, 2.0, 3.0]);
        let tail = blocks.try_recv().unwrap();
        assert_eq!((tail.start_frame, &*tail.samples), (103, &[4.0][..]));
        waiter.join().unwrap();
    }

    #[test]
    fn completed_source_at_capacity_waits_without_inventing_failure() {
        let failed = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(true));
        let (send_block, blocks) = sync_channel(1);
        let (started, prep_started) = sync_channel(1);
        let (release, prep_release) = sync_channel(1);
        let (finished, wait_finished) = sync_channel(1);
        let (checked, boundary_seen) = sync_channel(1);
        let f = Arc::clone(&failed);
        let source_ended = Arc::clone(&ended);
        let waiter = thread::spawn(move || {
            let mut buffer = VecDeque::new();
            let result = prepare_while_draining(&f, &mut buffer, (8, 2),
                |timeout| blocks.recv_timeout(timeout), || { let _ = checked.try_send(()); source_ended.load(Ordering::Acquire) },
                move || { started.send(()).unwrap(); prep_release.recv().unwrap(); 42 }).unwrap();
            finished.send((result, buffer)).unwrap();
        });
        prep_started.recv_timeout(Duration::from_secs(1)).unwrap();
        send_block.send(test_projected(0, &[1.0, 2.0, 3.0])).unwrap();
        drop(send_block);
        boundary_seen.recv_timeout(Duration::from_secs(1)).unwrap();
        release.send(()).unwrap();
        let ((result, exceeded), buffer) = wait_finished.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(result.unwrap(), 42);
        assert!(!exceeded && !failed.load(Ordering::Acquire));
        assert_eq!(buffer.len(), 1);
        waiter.join().unwrap();
    }

    #[test]
    fn preparation_custody_is_released_only_after_original_samples_are_saved() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let control = Control::new(Arc::new(AtomicBool::new(false)));
        let owner = Arc::new(());
        let observed = Arc::downgrade(&owner);
        control.retain_preparation_custody(Some(PreparationCustody::Test(owner)));
        control.retain_recovery(
            RecoveryContext {
                data_dir: data.clone(),
                run_id: "c00d1400-7c99-42d6-8cf3-7ee579d9377e".into(),
                sample_rate: 48_000,
                source_channels: 1,
                columns: vec![0],
                generation: 1,
                window_start: 12,
                target: 2,
            },
            VolatileRecovery {
                projected: vec![ProjectedChunk { source_generation: 1, first_source_frame: 12, samples: Arc::from([1.0, -0.0]) }],
                raw_tail: None,
            },
        );
        assert!(control.persist_recovery().is_err());
        assert!(observed.upgrade().is_some());
        assert!(control.volatile_recovery.lock().unwrap().is_some());
        std::fs::create_dir(&data).unwrap();
        control.persist_recovery().unwrap();
        assert!(observed.upgrade().is_none());
        assert!(control.volatile_recovery.lock().unwrap().is_none());
        assert!(control.status.lock().unwrap().recovery_path.is_some());
        let empty_owner = Arc::new(());
        let empty_observed = Arc::downgrade(&empty_owner);
        control.retain_preparation_custody(Some(PreparationCustody::Test(empty_owner)));
        control.persist_recovery().unwrap();
        assert!(empty_observed.upgrade().is_none());
    }

    #[test]
    fn plc_origin_checks_the_exact_source_generation_and_canonical_observation() {
        let event = DetectedTrigger {
            id: TriggerId {
                generation: 9_007_199_254_740_993,
                sequence: u64::MAX - 1,
            },
            observed: TriggerQpc::new(i64::MAX - 1, 10_000_000).unwrap(),
            audio_generation: NonZeroU64::new(42),
        };
        assert!(CaptureOrigin::plc_observed_cursor(0, event, 8192).is_err());
        assert!(CaptureOrigin::plc_observed_cursor(
            11,
            DetectedTrigger {
                audio_generation: None,
                ..event
            },
            8192
        )
        .is_err());
        let origin = CaptureOrigin::plc_observed_cursor(11, event, 8192).unwrap();
        assert!(matches!(origin.capture_trigger(), CaptureTrigger::Plc));
        assert!(origin.trigger(8193).is_err());
        let frozen_config = json!({"config":{"plc_id":11}});
        let trigger = origin.trigger(8192).unwrap();
        assert_eq!(trigger["trigger_clock_verified"], false);
        assert_eq!(trigger["mode"], "plc_observed_cursor");
        let observed = &trigger["plc_observation"];
        assert_eq!(observed["trigger_generation"], "9007199254740993");
        assert_eq!(observed["trigger_sequence"], (u64::MAX - 1).to_string());
        assert_eq!(observed["qpc_ticks"], (i64::MAX - 1).to_string());
        assert_eq!(observed["audio_generation"], "42");
        let read = PlcObservedCursor::read(observed).unwrap();
        assert!(read.matches_run(&frozen_config, 42, 48000));
        assert!(!read.matches_run(&frozen_config, 43, 48000));
        assert!(!read.matches_run(&json!({"config":{"plc_id":12}}), 42, 48000));
        let mut ambiguous = observed.clone();
        ambiguous["trigger_sequence"] = json!(u64::MAX - 1);
        assert!(PlcObservedCursor::read(&ambiguous).is_none());
    }

    #[test]
    fn source_modes_bind_known_frame_domains_without_claiming_a_clock() {
        assert_eq!(
            CaptureOrigin::FreshStream.trigger(0).unwrap(),
            json!({"mode":"fresh_stream","trigger_clock_verified":false})
        );
        assert!(CaptureOrigin::FreshStream.trigger(8192).is_err());
        assert_eq!(
            CaptureOrigin::ResidentCursor.trigger(8192).unwrap(),
            json!({"mode":"resident_cursor","trigger_clock_verified":false})
        );
        assert_eq!(
            CaptureOrigin::ScannerCursor.trigger(8192).unwrap(),
            json!({"mode":"scanner_resident_cursor","trigger_clock_verified":false})
        );
        assert!(matches!(CaptureOrigin::ScannerCursor.capture_trigger(), CaptureTrigger::Scanner));
    }

    fn scanner_params() -> Value {
        json!({"config_id":"7", "config_generation":null, "scan_id":"scan-1", "workorder":{"sn":" SN-01 "}})
    }

    #[test]
    fn scanner_identity_is_bounded_and_requires_an_explicit_generation() {
        let params = scanner_params();
        let request = ScannerRequest::parse(&params).unwrap();
        assert_eq!(request.sn, "SN-01");
        assert_eq!(request.model, None);

        let with_model = json!({"config_id":"7", "config_generation":null, "scan_id":"scan-1",
            "workorder":{"sn":" SN-01 ", "model":" M-100 "}});
        assert_eq!(ScannerRequest::parse(&with_model).unwrap().model.as_deref(), Some("M-100"));

        let with_product_model = json!({"config_id":"7", "config_generation":null, "scan_id":"scan-1",
            "workorder":{"sn":" SN-01 ", "product_model":" PM-200 "}});
        assert_eq!(ScannerRequest::parse(&with_product_model).unwrap().model.as_deref(), Some("PM-200"));

        let empty_model = json!({"config_id":"7", "config_generation":null, "scan_id":"scan-1",
            "workorder":{"sn":" SN-01 ", "model":"   "}});
        assert_eq!(ScannerRequest::parse(&empty_model).unwrap().model, None);

        for bad in [
            json!({"config_id":"7","scan_id":"x","workorder":{"sn":"A"}}),
            json!({"config_id":"07","config_generation":null,"scan_id":"x","workorder":{"sn":"A"}}),
            json!({"config_id":"7","config_generation":null,"scan_id":"x/x","workorder":{"sn":"A"}}),
            json!({"config_id":"7","config_generation":null,"scan_id":"x","workorder":{"sn":"  "}}),
            json!({"config_id":"7","config_generation":null,"scan_id":"x","workorder":{"sn":"A\nB"}}),
            json!({"config_id":"7","config_generation":null,"scan_id":"x","workorder":{"sn":"A","model":"M\nB"}}),
            json!({"config_id":"7","config_generation":null,"scan_id":"x","workorder":{"sn":"A","model":123}}),
        ] {
            assert!(ScannerRequest::parse(&bad).is_err());
        }
    }

    #[test]
    fn scanner_session_reservation_never_replays_or_conflates_declarations() {
        let request = ScannerRequest::parse(&scanner_params()).unwrap();
        let mut ledger = ScanLedger::default();
        ledger.reserve(8, &request).unwrap();
        assert_eq!(ledger.reserve(8, &request).unwrap_err().0, "SCAN_OUTCOME_UNKNOWN");
        let mut different = scanner_params();
        different["workorder"]["sn"] = json!("SN-02");
        let different = ScannerRequest::parse(&different).unwrap();
        assert_eq!(ledger.reserve(8, &different).unwrap_err().0, "SCAN_ID_CONFLICT");

        let mut with_model = scanner_params();
        with_model["workorder"]["model"] = json!("MOD-1");
        let with_model = ScannerRequest::parse(&with_model).unwrap();
        assert_eq!(ledger.reserve(8, &with_model).unwrap_err().0, "SCAN_ID_CONFLICT");
        ledger.mark_started(8, "scan-1", "run-original");
        let duplicate = ledger.reserve(8, &request).unwrap_err();
        assert_eq!(duplicate.0, "SCAN_DUPLICATE");
        assert!(duplicate.1.contains("run-original"));
        // A new authenticated session deliberately starts a new bounded scope.
        ledger.reserve(9, &request).unwrap();
        assert_eq!(ledger.reserve(9, &request).unwrap_err().0, "SCAN_OUTCOME_UNKNOWN");
    }

    #[test]
    fn shutdown_requires_worker_completion_and_preserves_unwritten_samples() {
        let control = Arc::new(Control::new(Arc::new(AtomicBool::new(false))));
        control.update(|status| status.run_id = "test-run".into());
        let (release, wait) = sync_channel(0);
        let worker = thread::spawn(move || wait.recv().unwrap());
        let mut recorder = ManualRecorder {
            jobs: vec![Job {
                session: 1,
                config_id: 2,
                trigger: CaptureTrigger::Manual,
                capture_id: "test-cap".into(),
                control: Arc::clone(&control),
                worker,
            }],
            ..ManualRecorder::default()
        };
        assert_eq!(
            recorder.try_shutdown(Duration::ZERO).unwrap_err().0,
            "CAPTURE_SHUTDOWN_PENDING"
        );
        assert!(control.canceled.load(Ordering::Acquire));
        control.retain_recovery(
            RecoveryContext {
                data_dir: PathBuf::new(),
                run_id: "test-run".into(),
                sample_rate: 0,
                source_channels: 1,
                columns: vec![0],
                generation: 1,
                window_start: 0,
                target: 1,
            },
            VolatileRecovery {
                projected: vec![ProjectedChunk {
                    source_generation: 1,
                    first_source_frame: 0,
                    samples: Arc::from([0.25_f32]),
                }],
                raw_tail: None,
            },
        );
        release.send(()).unwrap();
        assert_eq!(
            recorder.try_shutdown(Duration::from_secs(1)).unwrap_err().0,
            "CAPTURE_RECOVERY_PENDING"
        );
        assert_eq!(recorder.runtime_phase(), "recovery_pending");
        assert_eq!(
            control
                .volatile_recovery
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .audio
                .projected[0]
                .samples
                .as_ref(),
            &[0.25]
        );
        control.volatile_recovery.lock().unwrap().take();
        recorder.try_shutdown(Duration::from_secs(1)).unwrap();
        recorder.shutdown();
    }

    #[test]
    fn reserve_enqueue_reports_backend_busy_until_reader_lease_drops() {
        let resources = Arc::new(RuntimeResources::default());
        let reader_lease = resources.begin(Work::DatabaseRead).unwrap();
        let recorder = ManualRecorder::default();
        assert_eq!(recorder.reserve_enqueue(7, &resources).err().unwrap().0, "BACKEND_BUSY");
        drop(reader_lease);
        let capture_lease = recorder.reserve_enqueue(7, &resources).unwrap();
        drop(capture_lease);
    }

    #[test]
    fn saved_notification_tracks_active_workers_and_saved_settlement() {
        let (release, wait) = sync_channel(0);
        let worker = thread::spawn(move || wait.recv().unwrap());
        let saved_notify = Arc::new(AtomicBool::new(false));
        let control = Arc::new(Control::new(Arc::clone(&saved_notify)));
        control.update(|status| status.run_id = "notify-run".into());
        let recorder = ManualRecorder {
            jobs: vec![Job {
                session: 1,
                config_id: 2,
                trigger: CaptureTrigger::Manual,
                capture_id: "notify-cap".into(),
                control: Arc::clone(&control),
                worker,
            }],
            saved_notify: Arc::clone(&saved_notify),
            ..ManualRecorder::default()
        };
        assert!(recorder.has_active_workers());
        assert!(!recorder.take_saved_notification());

        control.saved_notify.store(true, Ordering::Release);
        assert!(recorder.take_saved_notification());
        assert!(!recorder.take_saved_notification());

        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while recorder.has_active_workers() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(!recorder.has_active_workers());
    }
}
