//! Sidecar recording for production tests and opt-in diagnostics. A single job
//! owns the source and storage independently of the lifetime of an RPC reply.

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jingchen_backend::capture_manifest::{
    CaptureManifest, FreshSourceCommitError, JudgmentLabel, JudgmentSource, ManifestError,
    ManifestStore, StagedConfirmedPrefix, VerifiedPartialRecording,
};
use jingchen_backend::capture_pcm_archive::{
    self, LivePcmEvidence, LivePcmHandoff, PcmArchiveError, ProjectedPcmEvidence, RawPcmEvidence,
    RawPcmHandoff, UnknownCaptureCustody, UnknownCustodyBindError,
};
use jingchen_backend::capture_registry_v2::{
    CaptureRegistryV2, CaptureStartStatus, RegistryV2Error,
};
use jingchen_backend::capture_worker::{
    CaptureEvent, DiagnosticProjectedRecovery, LiveRecovery, PretriggerObservation, PretriggerOptions, RawRecoveryBatch,
    SourceRecoveryStatus,
};
use jingchen_backend::config_id_history::{SelectionGenerations, CONFIG_SELECTION_CHANGED};
use jingchen_backend::cpal_input::HostKind;
use jingchen_backend::legacy_config::parse_config_channel_roles;
use jingchen_backend::pretrigger_ring::GenerationTrigger;
use jingchen_backend::qpc_alignment::{QpcClock, TriggerQpc};
use jingchen_backend::reserved_capture_session::{
    PreparationFailure, PreparationFailureCause, PreparationRetirement, ReservedCaptureSession,
    ReservedCaptureSessionInput, ReservedLiveRecoverySnapshot, ReservedTerminalOwner, TriggerOutcome,
    UnknownTerminalOwner, VerifiedUnknownCustody,
};
use jingchen_backend::stream_generation_registry::GenerationReservation;
use serde_json::{json, Value};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

use crate::current_meter_io::MeterPlan;
use crate::current_meter_rpc::{self, CurrentView};
use crate::import_audio_rpc::{PartialReviewTarget, RecordedAiContext, RecordedReviewTarget};
use crate::live_monitor_rpc::{MonitorSetup, MonitorView};
use crate::live_preview_rpc::{self, LiveView, PreviewWorker};
use crate::partial_analysis_rpc::{self, PartialAnalysisWorker};
use crate::record_analysis_rpc::{AnalysisWorker, Progress};
use crate::runtime_resources::{Lease, RuntimeResources, Work};
use crate::spectrum_csv_rpc::SpectrumCsvRequest;
use crate::test_run_plan::{self, MonitorPlan, TestRunPlan, DEFAULT_CAPTURE_BUFFER_LIMITS};
use crate::{auth, config_check_request, database, factory_plan, Backend};

type RpcError = (&'static str, String);

pub(crate) use crate::record_analysis_rpc::FactoryJudgment;

pub(crate) struct FactoryWorkorder {
    pub(crate) plc_id: i64,
    pub(crate) sn: String,
    pub(crate) model: String,
    pub(crate) arm_id: String,
    pub(crate) sequence: u64,
    pub(crate) observed_qpc: i64,
    pub(crate) qpc_frequency: i64,
}

impl FactoryWorkorder {
    fn into_snapshot(self, planned_plc_id: Option<i64>) -> Result<Value, RpcError> {
        if self.plc_id <= 0 || planned_plc_id != Some(self.plc_id) {
            return Err(("INVALID_ARGUMENT", "PLC 与冻结的录音配置不匹配".into()));
        }
        if self.sn.contains('\0') || self.model.contains('\0') {
            return Err(("INVALID_ARGUMENT", "PLC 工单条码或机种无效".into()));
        }
        if self.arm_id.len() != 32
            || !self
                .arm_id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            || self.sequence == 0
            || TriggerQpc::new(self.observed_qpc, self.qpc_frequency).is_err()
        {
            return Err(("INVALID_ARGUMENT", "PLC 触发观测标识无效".into()));
        }
        Ok(json!({
            "sn": self.sn,
            "model": self.model,
            "plc_id": self.plc_id,
            "trigger_source": "plc",
            "factory_start_request_id": format!("plc_{}_{}_{}", self.arm_id, self.plc_id, self.sequence),
            "trigger_observation": {
                "arm_id": self.arm_id,
                "plc_id": self.plc_id.to_string(),
                "sequence": self.sequence.to_string(),
                "observed_qpc": self.observed_qpc.to_string(),
                "qpc_frequency": self.qpc_frequency.to_string(),
            },
        }))
    }
}

#[derive(Debug)]
pub(crate) struct FactoryObservation {
    pub(crate) phase: &'static str,
    /// This latches when the first post-warmup PCM frame enters the recording ledger.
    pub(crate) admitted: bool,
    pub(crate) audio_data_id: Option<String>,
    pub(crate) judgment: FactoryJudgment,
    pub(crate) detail: Option<String>,
}

pub(crate) struct FactoryResetPermit {
    job: Arc<Job>,
    began: Cell<bool>,
}

impl FactoryResetPermit {
    pub(crate) fn may_reset(&self) -> bool {
        self.job.state().may_begin_factory_reset()
    }

    /// Claim the one outbound attempt just before issuing it. The state lock
    /// is released before the caller enters the PLC transport.
    pub(crate) fn begin_reset(&self) -> bool {
        let mut state = self.job.state();
        if !state.may_begin_factory_reset() {
            return false;
        }
        self.began.set(true);
        state.factory_reset = FactoryReset::InFlight(Instant::now() + FACTORY_RESET_WAIT);
        true
    }

    pub(crate) fn confirm_reset(&self) -> bool {
        self.finish_reset(true)
    }

    fn finish_reset(&self, acknowledged: bool) -> bool {
        if !self.began.get() {
            return false;
        }
        let mut state = self.job.state();
        let FactoryReset::InFlight(deadline) = state.factory_reset else {
            return acknowledged && state.factory_reset == FactoryReset::Confirmed;
        };
        let confirmed = acknowledged && Instant::now() <= deadline;
        state.factory_reset = if confirmed {
            FactoryReset::Confirmed
        } else {
            FactoryReset::Unknown
        };
        drop(state);
        self.job.factory_reset_changed.notify_one();
        confirmed
    }
}

impl Drop for FactoryResetPermit {
    fn drop(&mut self) {
        self.finish_reset(false);
    }
}

pub(crate) struct JudgmentTarget {
    job_id: String,
    request_id: String,
    audio_data_id: String,
    label: Option<JudgmentLabel>,
}

impl JudgmentTarget {
    pub(crate) fn execute(self, database_path: &Path) -> Result<Value, RpcError> {
        let Self {
            job_id,
            request_id,
            audio_data_id,
            label,
        } = self;
        let database_path = database_path
            .canonicalize()
            .map_err(|error| ("DATABASE_ERROR", format!("无法定位录音数据库：{error}")))?;
        let result = match label {
            Some(label) => ManifestStore::write_committed_judgment(
                &database_path,
                &request_id,
                &audio_data_id,
                label,
                JudgmentSource::Manual,
            ),
            None => ManifestStore::read_committed_judgment(&database_path, &request_id),
        }
        .map_err(|error| {
            let code = match error {
                ManifestError::DatabaseCommitUncertain(_) => "JUDGMENT_OUTCOME_UNKNOWN",
                _ => "JUDGMENT_ERROR",
            };
            (code, error.to_string())
        })?;
        if result.audio_data_id != audio_data_id {
            return Err(("RECORD_CHANGED", "查询到的录音与当前检测任务不符".into()));
        }
        Ok(
            json!({"job_id":job_id,"audio_data_id":audio_data_id,"label":result.label,
            "label_source":result.label_source}),
        )
    }
}
const POLL_INTERVAL: Duration = Duration::from_millis(2);
const STOP_WAIT_STEP: Duration = Duration::from_millis(100);
const INITIAL_VERIFICATION_RETRY: Duration = Duration::from_millis(250);
const MAX_VERIFICATION_RETRY: Duration = Duration::from_secs(8);
// The single PLC bit write has a two-second transport deadline.
const FACTORY_RESET_WAIT: Duration = Duration::from_secs(3);

pub(crate) fn enabled() -> bool {
    std::env::var("JINGCHEN_CAPTURE_DIAGNOSTICS").as_deref() == Ok("1")
}

pub(crate) const MANUAL_CAPTURE_AVAILABLE: bool = cfg!(feature = "production-audio");

pub(crate) fn lookup_saved(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value, RpcError> {
    let request_id = recovery_request_id(params)?;
    let verify_wav = match params.get("verify_wav") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or(("INVALID_ARGUMENT", "录音校验开关无效".into()))?,
    };
    let db_path = db_path
        .canonicalize()
        .map_err(|error| ("DATABASE_ERROR", format!("无法定位录音数据库：{error}")))?;
    let found = jingchen_backend::capture_manifest::ManifestStore::lookup_reserved_read_only_with_cancellation(
        &db_path, request_id, verify_wav, cancelled,
    )
    .map_err(|error| match error {
        jingchen_backend::capture_manifest::ManifestError::Cancelled => {
            ("RECOVERY_CANCELLED", "录音核验已取消，请稍后重试".into())
        }
        other => ("RECOVERY_LOOKUP_ERROR", other.to_string()),
    })?;
    let Some(receipt) = found else {
        return Ok(json!({"found":false, "request_id":request_id,
            "detail":"未找到该请求的录音预留收据。请核对流代数和遗留文件。"}));
    };
    Ok(
        json!({"found":true,"request_id":receipt.request_id,"audio_data_id":receipt.audio_data_id,
        "phase":receipt.phase,"expected_frames":receipt.expected_frames.to_string(),
        "received_frames":receipt.received_frames.to_string(),"written_frames":receipt.written_frames.to_string(),
        "durable_frames":receipt.durable_frames.to_string(),"header_durable":receipt.header_durable,
        "audio_complete":receipt.audio_complete,"manifest_path":receipt.manifest_path,
        "wav_path":receipt.wav_path,"failure":receipt.failure,"wav_verified":receipt.wav_verified,
        "prefix_wav_verified":receipt.prefix_wav_verified,
        "prefix_sha256":receipt.prefix_checkpoint.map(|digest| recovery_sha256(&digest.sha256)),
        "metadata_state":receipt.metadata_state,"review_available":receipt.review_available}),
    )
}

pub(crate) fn lookup_live_pcm(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value, RpcError> {
    lookup_archived_pcm(db_path, params,
        |database, request| capture_pcm_archive::lookup_live_pcm(database, request, cancelled),
        live_pcm_evidence)
}

pub(crate) fn lookup_raw_pcm(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value, RpcError> {
    lookup_archived_pcm(db_path, params,
        |database, request| capture_pcm_archive::lookup_raw_pcm(database, request, cancelled),
        raw_pcm_evidence)
}

pub(crate) fn lookup_projected_pcm(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value, RpcError> {
    lookup_archived_pcm(db_path, params,
        |database, request| capture_pcm_archive::lookup_projected_pcm(database, request, cancelled),
        projected_pcm_evidence)
}

fn lookup_archived_pcm<E>(
    db_path: &Path,
    params: &Value,
    lookup: impl FnOnce(&Path, &str) -> Result<Option<E>, PcmArchiveError>,
    describe: impl FnOnce(&E) -> Value,
) -> Result<Value, RpcError> {
    let request_id = recovery_request_id(params)?;
    let database = db_path
        .canonicalize()
        .map_err(|error| ("DATABASE_ERROR", format!("无法定位录音数据库：{error}")))?;
    let found = lookup(&database, request_id).map_err(pcm_lookup_error)?;
    match found {
        Some(evidence) => Ok(json!({"request_id":request_id,"found":true,"evidence":describe(&evidence)})),
        None => Ok(json!({"request_id":request_id,"found":false})),
    }
}

fn pcm_lookup_error(error: PcmArchiveError) -> RpcError {
    match error {
        PcmArchiveError::Cancelled => ("RECOVERY_CANCELLED", error.to_string()),
        _ => ("RECOVERY_LOOKUP_ERROR", error.to_string()),
    }
}

pub(crate) fn pending_recovery_page(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value, RpcError> {
    let cursor = match params.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) => Some(cursor.as_str()),
        Some(_) => return Err(("INVALID_ARGUMENT", "中断录音翻页位置无效".into())),
    };
    let include_committed = match params.get("include_committed") {
        None => false,
        Some(Value::Bool(include)) => *include,
        Some(_) => return Err(("INVALID_ARGUMENT", "提交凭证筛选开关无效".into())),
    };
    let database = db_path
        .canonicalize()
        .map_err(|error| ("DATABASE_ERROR", format!("无法定位录音数据库：{error}")))?;
    let page = CaptureRegistryV2::pending_recovery_candidates(
        &database, cursor, include_committed, cancelled.clone(),
    );
    if cancelled() {
        return Err(("RECOVERY_CANCELLED", "中断录音查询已取消".into()));
    }
    let page = page.map_err(|error| match error.code {
        "CURSOR_STALE" => ("CURSOR_STALE", "预留索引已变化，请重新读取第一页".into()),
        "INVALID_ARGUMENT" => ("INVALID_ARGUMENT", "中断录音翻页位置无效".into()),
        _ => (error.code, error.message),
    })?;
    serde_json::to_value(page)
        .map_err(|error| ("RECOVERY_LOOKUP_ERROR", format!("无法返回中断录音列表：{error}")))
}

fn recovery_request_id(params: &Value) -> Result<&str, RpcError> {
    params
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .ok_or(("INVALID_ARGUMENT", "预留请求 ID 无效".into()))
}

pub(crate) fn recovery_sha256(bytes: &[u8; 32]) -> String {
    recovery_hex(bytes)
}

fn recovery_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn live_pcm_evidence(evidence: &LivePcmEvidence) -> Value {
    json!({
        "request_id": evidence.request_id,
        "run_id": evidence.run_id,
        "audio_data_id": evidence.audio_data_id,
        "stream_generation": evidence.stream_generation.to_string(),
        "start_frame": evidence.start_frame.to_string(),
        "end_frame": (evidence.start_frame + evidence.frames).to_string(),
        "frames": evidence.frames.to_string(),
        "durable_frames": evidence.durable_frames.to_string(),
        "sample_rate": evidence.sample_rate,
        "source_channels": evidence.source_channels,
        "payload_sha256": recovery_sha256(&evidence.payload_sha256),
        "archive_sha256": recovery_sha256(&evidence.archive_sha256),
        "sync_confirmed": evidence.sync_confirmed,
        "archive_path": evidence.archive_path,
        "file_id": recovery_hex(&evidence.file_id),
    })
}

fn raw_pcm_evidence(evidence: &RawPcmEvidence) -> Value {
    json!({
        "request_id": evidence.request_id,
        "run_id": evidence.run_id,
        "audio_data_id": evidence.audio_data_id,
        "stream_generation": evidence.stream_generation.to_string(),
        "start_frame": evidence.start_frame.to_string(),
        "end_frame": evidence.end_frame.to_string(),
        "frames": evidence.frames.to_string(),
        "accepted_through": evidence.accepted_through.to_string(),
        "block_count": evidence.block_count,
        "sample_rate": evidence.sample_rate,
        "source_channels": evidence.source_channels,
        "commit_states": evidence.commit_states,
        "payload_sha256": recovery_sha256(&evidence.payload_sha256),
        "archive_sha256": recovery_sha256(&evidence.archive_sha256),
        "sync_confirmed": evidence.sync_confirmed,
        "archive_path": evidence.archive_path,
        "file_id": recovery_hex(&evidence.file_id),
    })
}

fn projected_pcm_evidence(evidence: &ProjectedPcmEvidence) -> Value {
    json!({
        "request_id": evidence.request_id,
        "run_id": evidence.run_id,
        "audio_data_id": evidence.audio_data_id,
        "stream_generation": evidence.stream_generation.to_string(),
        "sample_rate": evidence.sample_rate,
        "source_channels": evidence.source_channels,
        "block_count": evidence.block_count,
        "total_samples": evidence.total_samples.to_string(),
        "payload_sha256": recovery_sha256(&evidence.payload_sha256),
        "archive_sha256": recovery_sha256(&evidence.archive_sha256),
        "sync_confirmed": evidence.sync_confirmed,
        "archive_path": evidence.archive_path,
        "file_id": recovery_hex(&evidence.file_id),
    })
}

pub(crate) fn stage_recovered_prefix(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<StagedConfirmedPrefix, RpcError> {
    use jingchen_backend::wav_store::DurablePayloadDigest;

    let request_id = recovery_request_id(params)?;
    let frames = params["durable_frames"]
        .as_str()
        .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&frames| frames != 0)
        .ok_or(("INVALID_ARGUMENT", "已同步帧数无效，请重新查询录音".into()))?;
    let digest = params["sha256"]
        .as_str()
        .filter(|value| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(("INVALID_ARGUMENT", "已同步前缀摘要无效，请重新查询录音".into()))?;
    let mut sha256 = [0; 32];
    for (index, byte) in sha256.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16)
            .map_err(|_| ("INVALID_ARGUMENT", "已同步前缀摘要无效".into()))?;
    }
    let target = params["target_path"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or(("INVALID_ARGUMENT", "请为恢复副本选择绝对保存路径".into()))?;
    let database = db_path
        .canonicalize()
        .map_err(|error| ("DATABASE_ERROR", format!("无法定位录音数据库：{error}")))?;
    ManifestStore::stage_confirmed_prefix(
        &database,
        request_id,
        DurablePayloadDigest { frames, sha256 },
        target,
        cancelled,
    )
    .map_err(prefix_error)
}

pub(crate) fn prefix_error(error: ManifestError) -> RpcError {
    match error {
        ManifestError::Cancelled => ("RECOVERY_CANCELLED", "已取消恢复副本导出".into()),
        other => ("RECOVERY_PREFIX_ERROR", other.to_string()),
    }
}

#[derive(Default)]
pub(crate) struct RecordingController {
    next_id: u64,
    diagnostic: Option<Arc<Job>>,
    production: Option<Arc<Job>>,
    last_scan: Option<Arc<Job>>,
    factory: Option<Arc<Job>>,
    worker: Option<RecordingWorker>,
    analysis_worker: Option<AnalysisWorker>,
    partial_analysis_worker: Option<PartialAnalysisWorker>,
    preview_worker: Option<PreviewWorker>,
    current_worker: Option<current_meter_rpc::Submitter>,
}

struct RecordingWorker {
    job: Arc<Job>,
    capture: JoinHandle<Option<TerminalResult>>,
    finalize: JoinHandle<Option<TerminalResult>>,
}

impl RecordingWorker {
    fn is_finished(&self) -> bool {
        self.capture.is_finished() && self.finalize.is_finished()
    }

    fn join(self) {
        let capture = self.capture.join();
        let finalization = self.finalize.join();
        match (capture, finalization) {
            (Ok(Some(result)), Ok(None)) | (Ok(None), Ok(Some(result))) => match result {
                Ok(phase) => {
                    let mut state = self.job.state();
                    state.phase = phase;
                    state.recovery_verifying = false;
                }
                Err(detail) => self.job.set_phase("failed", Some(detail)),
            },
            _ => self
                .job
                .set_phase("recovery_pending", Some("录音线程未确认最终结果".into())),
        }
    }
}

struct Job {
    id: String,
    config_id: i64,
    start: CaptureStart,
    recorded_barcode: Option<String>,
    state: Mutex<State>,
    factory_reset_changed: Condvar,
    analysis: Arc<Progress>,
    partial_analysis: Arc<partial_analysis_rpc::Progress>,
    preview: Arc<LiveView>,
    current: Arc<CurrentView>,
    monitor: Arc<MonitorView>,
    review_cancelled: Arc<AtomicBool>,
}

pub(crate) struct PartialAnalysisStatus {
    job_id: String,
    config_id: i64,
    request_id: String,
    progress: Arc<partial_analysis_rpc::Progress>,
    current: Arc<CurrentView>,
}

pub(crate) struct RecordingSpectrumTarget {
    result: Arc<jingchen_backend::record_analysis::RecordAnalysis>,
    revoked: Arc<AtomicBool>,
}

impl RecordingSpectrumTarget {
    pub(crate) fn revalidate(&self, resources: &RuntimeResources) -> Result<(), RpcError> {
        if self.revoked.load(Ordering::Acquire) {
            return Err(("CAPTURE_NOT_FOUND", "当前录音分析已切换".into()));
        }
        if resources.capture_active() {
            return Err(("CAPTURE_BUSY", "录音结束后可导出图表".into()));
        }
        Ok(())
    }

    pub(crate) fn read(
        &self,
        request: &SpectrumCsvRequest,
        resources: &RuntimeResources,
    ) -> Result<Value, RpcError> {
        self.revalidate(resources)?;
        request.render(&self.result.channels, &|| {
            self.revoked.load(Ordering::Acquire) || resources.capture_active()
        })
    }
}

impl PartialAnalysisStatus {
    fn unavailable() -> RpcError {
        (
            "PARTIAL_ANALYSIS_NOT_READY",
            "当前录音没有该早停分析".into(),
        )
    }

    pub(crate) fn revalidate(&self) -> Result<(), RpcError> {
        self.progress
            .phase()
            .map(|_| ())
            .ok_or_else(Self::unavailable)
    }

    pub(crate) fn read(&self) -> Result<Value, RpcError> {
        let mut status = self
            .progress
            .snapshot(&self.job_id, self.config_id, &self.request_id)
            .ok_or_else(Self::unavailable)?;
        if let Some(current) = self.current.snapshot() {
            status["current"] = current;
        }
        Ok(status)
    }
}

enum CaptureStart {
    Immediate,
    Pretrigger(QpcClock),
    FirstSourceFrame,
    Manual,
    Scan(String),
    Factory,
}

impl CaptureStart {
    fn is_production(&self) -> bool {
        matches!(self, Self::Manual | Self::Scan(_) | Self::Factory)
    }

    fn is_local_production(&self) -> bool {
        matches!(self, Self::Manual | Self::Scan(_))
    }

    fn is_factory(&self) -> bool {
        matches!(self, Self::Factory)
    }

    fn origin(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scan(_) => "scan",
            Self::Factory => "plc",
            _ => "diagnostic",
        }
    }

    fn starts_at_first_sample(&self) -> bool {
        matches!(self, Self::FirstSourceFrame) || self.is_production()
    }

    fn scan_id(&self) -> Option<&str> {
        match self {
            Self::Scan(id) => Some(id),
            _ => None,
        }
    }

    fn clock(&self) -> Option<&QpcClock> {
        match self {
            Self::Pretrigger(clock) => Some(clock),
            _ => None,
        }
    }
}

enum PlanSource {
    Lookup {
        config_id: i64,
        generations: Option<SelectionGenerations>,
    },
    Frozen {
        plan: TestRunPlan,
        database_pin: Option<Arc<File>>,
    },
}

impl PlanSource {
    fn config_id(&self) -> i64 {
        match self {
            Self::Lookup { config_id, .. } => *config_id,
            Self::Frozen { plan, .. } => plan.config_id(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerEvent {
    Immediate(Instant),
    Pretrigger(PretriggerObservation),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FactoryReset {
    NotStarted,
    InFlight(Instant),
    Confirmed,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Operator,
    Cleanup,
}

struct State {
    phase: &'static str,
    recovery_verifying: bool,
    handoff_abandoned: bool,
    trigger: Option<TriggerEvent>,
    generation: Option<u64>,
    sample_rate: Option<u32>,
    stop: Option<StopReason>,
    admitted: bool,
    factory_reset: FactoryReset,
    received_frames: u64,
    durable_frames: u64,
    detail: Option<String>,
    error_code: Option<&'static str>,
    manifest_path: Option<PathBuf>,
    request_id: Option<String>,
    audio_data_id: Option<String>,
    partial_review: Option<Arc<VerifiedPartialRecording>>,
    planned_wav_path: Option<PathBuf>,
    input_error: Option<String>,
    writing_error: Option<String>,
    live_pcm: Option<Value>,
    raw_pcm: Option<Value>,
    projected_pcm: Option<Value>,
    source_boundary: Option<SourceRecoveryStatus>,
    dashboard: Option<Arc<FrozenDashboard>>,
}

impl State {
    fn stop_requested(&self) -> bool {
        self.stop.is_some()
    }

    fn halt_requested(&self) -> bool {
        self.stop_requested() || self.input_error.is_some() || self.writing_error.is_some()
    }

    fn may_begin_factory_reset(&self) -> bool {
        self.phase == "capturing"
            && self.admitted
            && !self.halt_requested()
            && self.factory_reset == FactoryReset::NotStarted
    }
}

enum CaptureExit {
    Finished(&'static str),
    ReadyToFinalize,
}

type TerminalResult = Result<&'static str, String>;

struct Finalization<O> {
    owner: O,
    // Release the original lease only after the owner and its file handles.
    _lease: Lease,
}

enum FinalizerRequest {
    Terminal(Finalization<ReservedTerminalOwner>),
    PreserveLive(LivePcmFinalization),
    PreserveRaw(RawPcmFinalization),
    ArchivedPartial(Finalization<ArchivedPartial>),
    RetiredUnknown(Finalization<UnknownTerminalOwner>),
}

struct LivePcmFinalization {
    database: PathBuf,
    generation: GenerationReservation,
    reservation_sha256: [u8; 32],
    recovery: LiveRecovery,
    report: mpsc::SyncSender<Option<Box<LivePcmHandoff>>>,
}

struct RawPcmFinalization {
    database: PathBuf,
    recovery: RawRecoveryBatch,
    projected: Option<DiagnosticProjectedRecovery>,
    report: Option<mpsc::SyncSender<Option<RawArchiveProof>>>,
}

enum RawArchiveProof {
    Known(Box<RawPcmHandoff>),
    Unknown(VerifiedUnknownCustody),
    UnpairedUnknown(Box<UnknownCustodyBindError>),
    UnverifiedUnknown { custody: Box<UnknownCaptureCustody>, error: ManifestError },
}

struct ArchivedPartial {
    recording: ReservedTerminalOwner,
    live: Option<Box<LivePcmHandoff>>,
    raw: Option<Box<RawPcmHandoff>>,
}

/// Kept outside the capture unwind boundary until the finalizer takes the
/// original files and any archives together with the capture lease.
#[derive(Default)]
struct CaptureHandoff {
    terminal: Option<ReservedTerminalOwner>,
    unknown_terminal: Option<UnknownTerminalOwner>,
    live: Option<Box<LivePcmHandoff>>,
    raw: Option<Box<RawPcmHandoff>>,
    raw_reply: Option<mpsc::Receiver<Option<RawArchiveProof>>>,
    pending_raw: Option<Box<RawPcmHandoff>>,
    unknown_custody: Option<VerifiedUnknownCustody>,
    unknown_retirement_blocked: bool,
    database: Option<PathBuf>,
    raw_submitted: bool,
    unknown_input: bool,
}

#[derive(Debug)]
enum FinalizationFailure<E> {
    Verification(E),
    Panicked,
}

fn verify_finalization<O, T, E>(
    mut work: Finalization<O>,
    verify: impl FnOnce(&mut O) -> Result<T, E>,
) -> Result<T, (FinalizationFailure<E>, Finalization<O>)> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| verify(&mut work.owner))) {
        Ok(Ok(phase)) => Ok(phase),
        Ok(Err(error)) => Err((FinalizationFailure::Verification(error), work)),
        Err(_) => Err((FinalizationFailure::Panicked, work)),
    }
}

fn verification_is_read_blocked(error: &ManifestError) -> bool {
    matches!(error, ManifestError::ReadBlocked { .. } | ManifestError::DatabaseReadBlocked(_))
}

/// Retry a blocked read while retaining the original owner and its lease.
/// Each attempt only verifies the recorded evidence.
fn retry_preserved_audio<O>(
    mut work: Finalization<O>,
    mut wait: impl FnMut(Duration),
    mut read: impl FnMut(&mut O) -> Result<(), ManifestError>,
) -> Result<(), (FinalizationFailure<ManifestError>, Finalization<O>)> {
    let mut delay = INITIAL_VERIFICATION_RETRY;
    loop {
        wait(delay);
        match verify_finalization(work, &mut read) {
            Err((FinalizationFailure::Verification(ref error), retained))
                if verification_is_read_blocked(error) => {
                work = retained;
                delay = (delay * 2).min(MAX_VERIFICATION_RETRY);
            }
            result => return result,
        }
    }
}

impl Job {
    fn new(id: String, config_id: i64, start: CaptureStart) -> Self {
        Self {
            id,
            config_id,
            start,
            recorded_barcode: None,
            factory_reset_changed: Condvar::new(),
            analysis: Arc::default(),
            partial_analysis: Arc::default(),
            preview: Arc::default(),
            current: Arc::default(),
            monitor: Arc::default(),
            review_cancelled: Arc::default(),
            state: Mutex::new(State {
                phase: "preparing",
                recovery_verifying: false,
                handoff_abandoned: false,
                trigger: None,
                generation: None,
                sample_rate: None,
                stop: None,
                admitted: false,
                factory_reset: FactoryReset::NotStarted,
                received_frames: 0,
                durable_frames: 0,
                detail: None,
                error_code: None,
                manifest_path: None,
                request_id: None,
                audio_data_id: None,
                partial_review: None,
                planned_wav_path: None,
                input_error: None,
                writing_error: None,
                live_pcm: None,
                raw_pcm: None,
                projected_pcm: None,
                source_boundary: None,
                dashboard: None,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn queue_trigger(
        &self,
        at: Instant,
        qpc: Option<(TriggerQpc, Duration)>,
    ) -> Result<Value, RpcError> {
        let mut state = self.state();
        if state.phase != "armed" || state.stop_requested() {
            return Err(("CAPTURE_NOT_ARMED", "当前录音没有等待触发".into()));
        }
        let trigger = match qpc {
            Some((qpc, clock_span)) => {
                let generation = state
                    .generation
                    .ok_or(("CAPTURE_NOT_ARMED", "预触发录音尚未绑定输入流".into()))?;
                let rate = state
                    .sample_rate
                    .filter(|rate| *rate != 0)
                    .ok_or(("CAPTURE_NOT_ARMED", "预触发采样率尚未确认".into()))?;
                if clock_span.as_nanos().saturating_mul(u128::from(rate)) > 1_000_000_000 {
                    return Err((
                        "CAPTURE_CLOCK_ERROR",
                        "双时钟取样间隔超过一帧，本次事件未投递".into(),
                    ));
                }
                TriggerEvent::Pretrigger(PretriggerObservation {
                    trigger: GenerationTrigger { generation, qpc },
                    observed_at: at,
                    assumed_errors: None,
                    max_adjacent_error_ns: 500_000,
                })
            }
            None => TriggerEvent::Immediate(at),
        };
        state.trigger = Some(trigger);
        state.phase = "trigger_queued";
        Ok(json!({"queued":true}))
    }

    #[cfg(test)]
    fn snapshot(&self) -> Value {
        self.snapshot_with_dashboard(false)
    }

    fn snapshot_with_dashboard(&self, include_dashboard: bool) -> Value {
        let state = self.state();
        let dashboard = if include_dashboard {
            state.dashboard.clone()
        } else {
            None
        };
        let source_boundary = state.source_boundary.map(|source| json!({
            "pending_start":source.pending_start.map(|sample| sample.to_string()),
            "first_unprojected_sample":source.first_unprojected_sample.map(|sample| sample.to_string()),
            "first_software_rejected_sample":source.first_software_rejected_sample.map(|sample| sample.to_string()),
            "backend_faults":source.backend_faults,
            "input_fault":source.input_fault.map(|fault| format!("{fault:?}")),
        }));
        let mut reply = json!({"job_id":self.id, "phase":state.phase, "stop_requested":state.stop_requested(),
            "recovery_verifying":state.recovery_verifying,
            "origin":self.start.origin(),"config_id":self.config_id.to_string(),
            "recorded_barcode":self.recorded_barcode,"scan_id":self.start.scan_id(),
            "monitor":self.monitor.snapshot(),
            "admitted":self.start.is_factory().then_some(state.admitted),
            "received_frames":state.received_frames.to_string(), "durable_frames":state.durable_frames.to_string(),
            "detail":state.detail, "manifest_path":state.manifest_path,
            "request_id":state.request_id, "planned_wav_path":state.planned_wav_path,
            "audio_data_id":state.audio_data_id.as_ref().filter(|_| state.phase == "record_committed"),
            "input_error":state.input_error, "writing_error":state.writing_error,
            "live_pcm":state.live_pcm,
            "raw_pcm":state.raw_pcm,
            "projected_pcm":state.projected_pcm,
            "source_boundary":source_boundary,"pretrigger":self.start.clock().is_some(),
            "start_from_first_sample":self.start.starts_at_first_sample()});
        if state.phase == "failed" {
            if let Some(code) = state.error_code {
                reply["error_code"] = json!(code);
            }
        }
        if state.phase == "partial" {
            if let Some(phase) = self.partial_analysis.phase() {
                reply["partial_analysis"] = json!(phase);
            }
            if state.partial_review.is_some() && !self.partial_analysis.revoked() {
                reply["partial_review_available"] = json!(true);
            }
        }
        drop(state);
        if let Some(dashboard) = dashboard {
            reply["dashboard_layout"] = dashboard.layout.clone();
            reply["dashboard_channels"] = dashboard.channels.clone();
        }
        reply
    }

    fn set_phase(&self, phase: &'static str, detail: Option<String>) {
        let mut state = self.state();
        state.phase = phase;
        state.recovery_verifying = false;
        if state.live_pcm.as_ref().is_some_and(|status| status["phase"] == "waiting") {
            state.live_pcm = None;
        } else if let Some(status) = &mut state.live_pcm {
            status["handoff_pending"] = json!(false);
        }
        if let Some(status) = &mut state.raw_pcm {
            status["handoff_pending"] = json!(false);
        }
        if let Some(status) = &mut state.projected_pcm {
            status["handoff_pending"] = json!(false);
        }
        state.detail = detail;
    }

    fn request_stop(&self, reason: StopReason) {
        {
            let mut state = self.state();
            match reason {
                StopReason::Cleanup => state.stop = Some(StopReason::Cleanup),
                StopReason::Operator => {
                    let reason = if self.start.is_production()
                        && matches!(state.phase, "preparing" | "starting" | "capturing")
                    {
                        StopReason::Operator
                    } else {
                        StopReason::Cleanup
                    };
                    state.stop.get_or_insert(reason);
                }
            }
        }
        self.monitor.stop();
        self.current.stop();
    }

    fn operator_stop_eligible(&self, state: &State) -> bool {
        self.start.is_production()
            && state.stop == Some(StopReason::Operator)
            && state.input_error.is_none()
            && state.writing_error.is_none()
            && (!self.start.is_factory()
                || (state.admitted && state.factory_reset == FactoryReset::Confirmed))
    }

    fn can_review_stopped_prefix(&self, state: &State) -> bool {
        self.operator_stop_eligible(state)
            && state.received_frames > 0
            && state.durable_frames == state.received_frames
            && state.source_boundary.is_some_and(|source| {
                source.source_quiescent == Some(true)
                    && source.input_fault.is_none()
                    && source.backend_faults == 0
                    && source.first_software_rejected_sample.is_none()
            })
    }

    fn revoke_partial_review(&self) {
        self.partial_analysis.cancel();
        let proof = self.state().partial_review.take();
        if proof.is_some() {
            self.review_cancelled.store(true, Ordering::Release);
        }
    }
}

impl RecordingController {
    /// Keep PLC offers outside a local recording, recovery or the
    /// associated automatic judgment. Reaping only joins an exited worker.
    pub(crate) fn manual_work_active(&mut self) -> bool {
        self.reap();
        let Some(job) = self
            .production
            .as_ref()
            .filter(|job| job.start.is_local_production())
        else {
            return false;
        };
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| Arc::ptr_eq(&worker.job, job))
        {
            return true;
        }
        let recorded = job.state().phase == "record_committed";
        recorded && !job.analysis.settled() && !job.analysis.ai_running()
    }

    pub(crate) fn judgment_target(
        &mut self,
        backend: &Backend,
        params: &Value,
        write: bool,
    ) -> Result<JudgmentTarget, RpcError> {
        if !MANUAL_CAPTURE_AVAILABLE {
            return Err(("FEATURE_UNAVAILABLE", "当前构建未启用人工判定".into()));
        }
        capture_role(backend)?;
        self.reap();
        let job = self.selected(params, true)?;
        let (request_id, audio_data_id) = {
            let state = job.state();
            match (&state.request_id, &state.audio_data_id) {
                (Some(request), Some(audio)) if state.phase == "record_committed" => {
                    (request.clone(), audio.clone())
                }
                _ => return Err(("JUDGMENT_NOT_READY", "录音尚未确认入库".into())),
            }
        };
        if !job.analysis.settled() {
            return Err(("JUDGMENT_NOT_READY", "请等待本次分析及自动判定结束".into()));
        }
        let label = if write {
            Some(match params.get("label").and_then(Value::as_str) {
                Some("OK") => JudgmentLabel::Ok,
                Some("NG") => JudgmentLabel::Ng,
                _ => return Err(("INVALID_ARGUMENT", "无效的人工判定标签".into())),
            })
        } else {
            None
        };
        Ok(JudgmentTarget {
            job_id: job.id.clone(),
            request_id,
            audio_data_id,
            label,
        })
    }

    pub(crate) fn partial_analysis_target(
        &mut self,
        backend: &Backend,
        params: &Value,
    ) -> Result<PartialAnalysisStatus, RpcError> {
        if !MANUAL_CAPTURE_AVAILABLE {
            return Err(("FEATURE_UNAVAILABLE", "当前构建未启用早停分析".into()));
        }
        capture_role(backend)?;
        self.reap();
        let job = self.selected(params, true)?;
        let request_id = params["request_id"]
            .as_str()
            .filter(|request| !request.is_empty())
            .ok_or(("INVALID_ARGUMENT", "早停录音请求 ID 无效".into()))?;
        {
            let state = job.state();
            if state.phase != "partial" || state.request_id.as_deref() != Some(request_id) {
                return Err(PartialAnalysisStatus::unavailable());
            }
        }
        let target = PartialAnalysisStatus {
            job_id: job.id.clone(),
            config_id: job.config_id,
            request_id: request_id.to_owned(),
            progress: Arc::clone(&job.partial_analysis),
            current: Arc::clone(&job.current),
        };
        target.revalidate()?;
        Ok(target)
    }

    pub(crate) fn spectrum_target(
        &mut self,
        backend: &Backend,
        params: &Value,
        resources: &RuntimeResources,
    ) -> Result<RecordingSpectrumTarget, RpcError> {
        if !MANUAL_CAPTURE_AVAILABLE {
            return Err(("FEATURE_UNAVAILABLE", "当前构建未启用录音分析".into()));
        }
        capture_role(backend)?;
        self.reap();
        let job = self.selected(params, true)?;
        let state = job.state();
        let result = match (params.get("audio_data_id"), params.get("request_id")) {
            (Some(Value::String(audio)), None)
                if state.phase == "record_committed"
                    && state.audio_data_id.as_ref() == Some(audio) =>
            {
                job.analysis.completed_result()
            }
            (None, Some(Value::String(request)))
                if state.phase == "partial" && state.request_id.as_ref() == Some(request) =>
            {
                job.partial_analysis.completed_result()
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(("CAPTURE_NOT_FOUND", "图表与当前录音任务不匹配".into()));
            }
            _ => return Err(("INVALID_ARGUMENT", "请指定完整录音或早停录音".into())),
        }
        .ok_or(("ANALYSIS_NOT_READY", "当前录音分析尚未完成".into()))?;
        let target = RecordingSpectrumTarget {
            result,
            revoked: Arc::clone(&job.review_cancelled),
        };
        target.revalidate(resources)?;
        Ok(target)
    }

    pub(crate) fn call(
        &mut self,
        method: &str,
        backend: &Backend,
        params: &Value,
        resources: &Arc<RuntimeResources>,
        before_capture: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        let production = matches!(
            method,
            "test.start_manual"
                | "test.capture_status"
                | "test.stop_manual"
                | "test.analysis_status"
                | "test.live_preview"
        );
        if production && !MANUAL_CAPTURE_AVAILABLE {
            return Err(("FEATURE_UNAVAILABLE", "当前构建未启用手动录音".into()));
        }
        if !production && !enabled() {
            return Err(("FEATURE_UNAVAILABLE", "录音诊断入口未启用".into()));
        }
        capture_role(backend)?;
        self.reap();
        match method {
            "test.live_preview" => {
                let job = self.selected(params, true)?;
                let after = params
                    .get("after")
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse().ok());
                let active = {
                    let state = job.state();
                    state.phase == "capturing" && !state.halt_requested()
                };
                let mut reply = job.preview.read(&job.id, job.config_id, active, after);
                if active {
                    // The separate meter follows the retained recording clock
                    // even if no new audio visualization is available.
                    reply["current"] = job.current.live_snapshot().unwrap_or(Value::Null);
                }
                Ok(reply)
            }
            "test.analysis_status" => {
                let job = self.selected(params, true)?;
                let audio_data_id = {
                    let state = job.state();
                    state
                        .audio_data_id
                        .clone()
                        .filter(|_| state.phase == "record_committed")
                        .ok_or(("ANALYSIS_NOT_READY", "录音尚未确认入库".into()))?
                };
                let mut status = job
                    .analysis
                    .snapshot(&job.id, job.config_id, &audio_data_id);
                if let Some(current) = job.current.snapshot() {
                    status["current"] = current;
                }
                Ok(status)
            }
            "test.start_manual" => {
                let config_id = config_check_request(backend, params)?;
                let generations = SelectionGenerations::parse(params, &[config_id])?;
                self.prepare(
                    PlanSource::Lookup {
                        config_id,
                        generations,
                    },
                    manual_workorder(params)?,
                    backend.db_path.clone(),
                    CaptureStart::Manual,
                    resources,
                    before_capture,
                )
                .map(|job| json!({"job_id":job.id}))
            }
            "capture.prepare" => {
                let config_id = config_check_request(backend, params)?;
                let workorder = params
                    .get("workorder")
                    .filter(|value| value.is_object())
                    .ok_or(("INVALID_ARGUMENT", "工单必须是对象".into()))?
                    .clone();
                let pretrigger = capture_option(params, "pretrigger", "预触发开关无效")?;
                let first_source_frame =
                    capture_option(params, "start_from_first_sample", "首帧启动开关无效")?;
                let start = match (pretrigger, first_source_frame) {
                    (true, true) => {
                        return Err(("INVALID_ARGUMENT", "预触发与首帧启动需分别使用".into()))
                    }
                    (true, false) => CaptureStart::Pretrigger(
                        QpcClock::new()
                            .map_err(|error| ("CAPTURE_CLOCK_ERROR", error.to_string()))?,
                    ),
                    (false, true) => CaptureStart::FirstSourceFrame,
                    (false, false) => CaptureStart::Immediate,
                };
                self.prepare(
                    PlanSource::Lookup {
                        config_id,
                        generations: None,
                    },
                    workorder,
                    backend.db_path.clone(),
                    start,
                    resources,
                    before_capture,
                )
                .map(|job| json!({"job_id":job.id}))
            }
            "capture.status" | "test.capture_status" => {
                let include_dashboard =
                    production && params["include_dashboard"].as_bool() == Some(true);
                let scan_id = if production {
                    params.get("scan_id").map(scan_id).transpose()?
                } else {
                    None
                };
                let visible = if let Some(id) = scan_id {
                    let job = self.scan_job(id);
                    if job.is_none() {
                        let _lease = resources.begin(Work::DatabaseRead)?;
                        let conn = database::open_device_settings(&backend.db_path, true)
                            .map_err(|message| ("DATABASE_ERROR", message))?;
                        // An older task may have no live snapshot. A durable
                        // reservation is evidence that it cannot be retried.
                        confirm_new_scan(id, |request| {
                            CaptureRegistryV2::start_status(&conn, request)
                        })?;
                    }
                    job
                } else {
                    self.visible(production).as_ref()
                };
                Ok(visible.map_or_else(
                    || json!({"job_id":null,"phase":"idle"}),
                    |job| job.snapshot_with_dashboard(include_dashboard),
                ))
            }
            "capture.trigger" => {
                let job = self.selected(params, false)?;
                let observed_at = Instant::now();
                let qpc = job
                    .start
                    .clock()
                    .map(|clock| {
                        let stamp = clock.stamp()?;
                        Ok::<_, jingchen_backend::qpc_alignment::AlignmentError>((
                            stamp,
                            observed_at.elapsed(),
                        ))
                    })
                    .transpose()
                    .map_err(|error| ("CAPTURE_CLOCK_ERROR", error.to_string()))?;
                job.queue_trigger(observed_at, qpc)
            }
            "capture.stop" | "test.stop_manual" => {
                let job = self.selected(params, production)?;
                let reason = if production {
                    StopReason::Operator
                } else {
                    StopReason::Cleanup
                };
                job.request_stop(reason);
                Ok(json!({"stop_requested":true}))
            }
            _ => Err(("METHOD_NOT_FOUND", "未知的录音操作".into())),
        }
    }

    fn visible(&self, production: bool) -> &Option<Arc<Job>> {
        if production {
            &self.production
        } else {
            &self.diagnostic
        }
    }

    fn scan_job(&self, id: &str) -> Option<&Arc<Job>> {
        self.production
            .iter()
            .chain(self.last_scan.iter())
            .find(|job| job.start.scan_id() == Some(id))
    }

    fn selected(&self, params: &Value, production: bool) -> Result<&Job, RpcError> {
        let id = params
            .get("job_id")
            .and_then(Value::as_str)
            .ok_or(("INVALID_ARGUMENT", "录音任务 ID 无效".into()))?;
        self.visible(production)
            .as_deref()
            .filter(|job| job.id == id)
            .ok_or(("CAPTURE_NOT_FOUND", "当前会话没有该录音任务".into()))
    }

    pub(crate) fn review_target(&self, params: &Value) -> Result<RecordedReviewTarget, RpcError> {
        let job = self.selected(params, true)?;
        let expected = params["audio_data_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(("INVALID_ARGUMENT", "录音记录 ID 无效".into()))?;
        let state = job.state();
        if state.phase != "record_committed" {
            return Err(("REVIEW_NOT_READY", "请等待完整录音入库后再复核".into()));
        }
        if state.audio_data_id.as_deref() != Some(expected) {
            return Err(("CAPTURE_NOT_FOUND", "录音记录与当前任务不匹配".into()));
        }
        let request_id = state
            .request_id
            .clone()
            .ok_or(("REVIEW_NOT_READY", "无法确认所选录音的提交凭证".into()))?;
        Ok(RecordedReviewTarget {
            job_id: job.id.clone(),
            audio_data_id: expected.into(),
            config_id: job.config_id,
            request_id,
            cancelled: Arc::clone(&job.review_cancelled),
            ai: self
                .analysis_worker
                .as_ref()
                .map(|worker| RecordedAiContext {
                    production: Arc::clone(&job.analysis),
                    submitter: worker.review_submitter(),
                }),
        })
    }

    pub(crate) fn partial_review_target(
        &mut self,
        params: &Value,
    ) -> Result<PartialReviewTarget, RpcError> {
        self.reap();
        let job = self.selected(params, true)?;
        let request_id = params["request_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(("INVALID_ARGUMENT", "早停录音请求 ID 无效".into()))?;
        let state = job.state();
        let proof = state
            .partial_review
            .as_ref()
            .filter(|_| state.phase == "partial" && !job.partial_analysis.revoked())
            .ok_or(("REVIEW_NOT_READY", "当前早停录音无法框选复核".into()))?;
        if state.request_id.as_deref() != Some(request_id) {
            return Err(("CAPTURE_NOT_FOUND", "早停录音请求与当前任务不匹配".into()));
        }
        Ok(PartialReviewTarget {
            job_id: job.id.clone(),
            config_id: job.config_id,
            request_id: request_id.to_owned(),
            proof: Arc::clone(proof),
            cancelled: Arc::clone(&job.review_cancelled),
        })
    }

    pub(crate) fn start_scan(
        &mut self,
        backend: &Backend,
        params: &Value,
        resources: &Arc<RuntimeResources>,
        check_factory: impl FnOnce(Option<&str>, &[i64]) -> Result<Option<PathBuf>, RpcError>,
        before_capture: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        if !MANUAL_CAPTURE_AVAILABLE {
            return Err(("FEATURE_UNAVAILABLE", "当前构建未启用扫码录音".into()));
        }
        capture_role(backend)?;
        self.reap();
        let id = scan_id(&params["scan_id"])?;
        if self.scan_job(id).is_some() {
            return Err((
                "SCAN_ALREADY_ACCEPTED",
                "此次扫码已受理，可查询原录音状态".into(),
            ));
        }
        if self.worker.is_some() {
            return Err(("CAPTURE_BUSY", "已有录音或恢复任务正在处理".into()));
        }
        let selected = factory_plan::parse_ids(params)?;
        let generations = SelectionGenerations::parse(params, &selected)?;
        let arm = match params.get("arm_id") {
            Some(Value::Null) => None,
            Some(value) => Some(crate::import_audio_rpc::identifier(
                value,
                "PLC 监听编号无效",
            )?),
            None => return Err(("INVALID_ARGUMENT", "缺少当前 PLC 监听编号".into())),
        };
        let workorder = scan_workorder(params, id)?;
        let db_path = match check_factory(arm, &selected)? {
            Some(database) => database,
            None => backend
                .db_path
                .canonicalize()
                .map_err(|error| ("DATABASE_ERROR", format!("无法定位扫码录音数据库：{error}")))?,
        };
        let (database_pin, plan) = {
            let _read = resources.begin(Work::DatabaseRead)?;
            // Keep identity stable between the flag lookup and WAV reservation.
            let pin = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&db_path)
                .map_err(|error| ("DATABASE_ERROR", format!("无法保留录音数据库：{error}")))?;
            let conn = database::open_device_settings(&db_path, true)
                .map_err(|message| ("DATABASE_ERROR", message))?;
            let fingerprint =
                auth::device_binding_fingerprint().map_err(|message| ("DEVICE_ERROR", message))?;
            (
                Arc::new(pin),
                factory_plan::load_scan(
                    &conn,
                    &selected,
                    &fingerprint,
                    generations.as_ref(),
                    |tx| {
                        confirm_new_scan(id, |request| {
                            CaptureRegistryV2::start_status_in_snapshot(tx, request)
                        })
                    },
                )?,
            )
        };
        self.prepare(
            PlanSource::Frozen {
                plan,
                database_pin: Some(database_pin),
            },
            workorder,
            db_path,
            CaptureStart::Scan(id.to_owned()),
            resources,
            before_capture,
        )
        .map(|job| json!({"job_id":job.id}))
    }

    pub(crate) fn start_factory(
        &mut self,
        db_path: PathBuf,
        plan: TestRunPlan,
        order: FactoryWorkorder,
        resources: &Arc<RuntimeResources>,
        before_capture: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<String, RpcError> {
        if !MANUAL_CAPTURE_AVAILABLE {
            return Err(("FEATURE_UNAVAILABLE", "当前构建未启用 PLC 生产录音".into()));
        }
        let workorder = order.into_snapshot(plan.normalized_config["plc_id"].as_i64())?;
        self.reap();
        if self.factory.as_ref().is_some_and(|job| {
            job.state().phase == "record_committed" && !job.analysis.prepare_next_factory_capture()
        }) {
            return Err(("CAPTURE_BUSY", "上一条 PLC 录音仍在完成判定".into()));
        }
        self.prepare(
            PlanSource::Frozen {
                plan,
                database_pin: None,
            },
            workorder,
            db_path,
            CaptureStart::Factory,
            resources,
            before_capture,
        )
        .map(|job| job.id.clone())
    }

    pub(crate) fn factory_observation(&mut self, job_id: &str) -> Option<FactoryObservation> {
        self.reap();
        let job = self.factory.as_ref().filter(|job| job.id == job_id)?;
        let worker_active = self
            .worker
            .as_ref()
            .is_some_and(|worker| Arc::ptr_eq(&worker.job, job));
        let (phase, admitted, audio_data_id, detail) = {
            let state = job.state();
            let stopping = state.halt_requested()
                && matches!(
                    state.phase,
                    "preparing" | "starting" | "capturing" | "finalizing"
                );
            // A recovery mode can still own the source, PCM and storage lease.
            // The PLC coordinator should wait for terminal evidence in that case.
            let phase = if stopping || (worker_active && state.phase == "recovery_pending") {
                "stopping"
            } else {
                state.phase
            };
            let audio_data_id = state
                .audio_data_id
                .as_ref()
                .filter(|_| state.phase == "record_committed")
                .cloned();
            (phase, state.admitted, audio_data_id, state.detail.clone())
        };
        let judgment = if audio_data_id.is_some() {
            job.analysis.factory_judgment()
        } else {
            FactoryJudgment::Pending
        };
        Some(FactoryObservation {
            phase,
            admitted,
            audio_data_id,
            judgment,
            detail,
        })
    }

    pub(crate) fn request_factory_ai_yield(&self, job_id: &str) {
        if let Some(job) = self.factory.as_ref().filter(|job| job.id == job_id) {
            if job.state().phase == "record_committed" {
                job.analysis.request_ai_yield();
            }
        }
    }

    pub(crate) fn factory_reset_permit(&self, job_id: &str) -> Option<FactoryResetPermit> {
        let job = self.factory.as_ref().filter(|job| job.id == job_id)?;
        let permit = FactoryResetPermit {
            job: Arc::clone(job),
            began: Cell::new(false),
        };
        permit.may_reset().then_some(permit)
    }

    fn prepare(
        &mut self,
        plan: PlanSource,
        workorder: Value,
        db_path: PathBuf,
        start: CaptureStart,
        resources: &Arc<RuntimeResources>,
        before_capture: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Arc<Job>, RpcError> {
        if self.worker.is_some() {
            return Err(("CAPTURE_BUSY", "已有录音或恢复任务正在处理".into()));
        }
        before_capture()?;
        self.yield_review_for_capture(crate::CAPTURE_RELEASE_TIMEOUT)?;
        let lease = resources.begin(Work::Capture)?;
        if let Some(id) = start.scan_id() {
            // The cross-process storage lease now excludes other producers
            // until this job and its finalizer have exited.
            let conn = database::open_device_settings(&db_path, true)
                .map_err(|message| ("DATABASE_ERROR", message))?;
            confirm_new_scan(id, |request| {
                CaptureRegistryV2::start_status(&conn, request)
            })?;
        }
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or(("CAPTURE_ERROR", "录音任务序号已用尽".into()))?;
        let mut job = Job::new(self.next_id.to_string(), plan.config_id(), start);
        if job.start.is_production() {
            job.recorded_barcode = workorder["sn"].as_str().map(str::to_owned);
        }
        let job = Arc::new(job);
        let analysis_submitter = if job.start.is_production() {
            if self.analysis_worker.is_none() {
                self.analysis_worker = AnalysisWorker::start(Arc::clone(resources)).ok();
            }
            self.analysis_worker.as_ref().map(AnalysisWorker::submitter)
        } else {
            None
        };
        let partial_analysis_submitter = if job.start.is_production() {
            if self.partial_analysis_worker.is_none() {
                self.partial_analysis_worker =
                    PartialAnalysisWorker::start(Arc::clone(resources)).ok();
            }
            self.partial_analysis_worker
                .as_ref()
                .map(PartialAnalysisWorker::submitter)
        } else {
            None
        };
        let preview_submitter = if job.start.is_production() {
            if self.preview_worker.is_none() {
                self.preview_worker = PreviewWorker::start().ok();
            }
            self.preview_worker.as_ref().map(PreviewWorker::submitter)
        } else {
            None
        };
        let current_submitter = if job.start.is_production() {
            if self.current_worker.is_none() {
                self.current_worker = current_meter_rpc::Submitter::spawn().ok();
            }
            self.current_worker.clone()
        } else {
            None
        };
        let analysis_database = db_path.clone();
        let database_pin = match &plan {
            PlanSource::Frozen { database_pin, .. } => database_pin.clone(),
            PlanSource::Lookup { .. } => None,
        };
        // Start the consumer before there can be a reserved WAV. A failure to
        // start this thread cannot strand the file owner after transfer.
        let (handoff, finalized) = mpsc::sync_channel::<FinalizerRequest>(2);
        let finalization_job = Arc::clone(&job);
        let finalize = thread::Builder::new()
            .name("reserved-capture-finalizer".into())
            .spawn(move || {
                let _database_pin = database_pin;
                let work = loop {
                    match finalized.recv().ok()? {
                        FinalizerRequest::Terminal(work) => break work,
                        FinalizerRequest::PreserveLive(work) => preserve_failed_writer_pcm(&finalization_job, work),
                        FinalizerRequest::PreserveRaw(work) => {
                            preserve_raw_input(&finalization_job, work);
                        }
                        FinalizerRequest::ArchivedPartial(work) => {
                            return Some(Ok(finalize_archived_partial(&finalization_job, work)));
                        }
                        FinalizerRequest::RetiredUnknown(work) => {
                            return Some(Ok(finalize_retired_unknown(&finalization_job, work)));
                        }
                    }
                };
                match verify_finalization(work, |owner| {
                    verify_terminal_audio(&finalization_job, owner)
                }) {
                    Ok((phase, partial)) => {
                        if phase == "record_committed" {
                            let request_id = finalization_job.state().request_id.clone();
                            if let (Some(submitter), Some(request_id)) =
                                (analysis_submitter, request_id)
                            {
                                submitter.submit(
                                    analysis_database,
                                    request_id,
                                    Arc::clone(&finalization_job.analysis),
                                );
                            } else {
                                finalization_job.analysis.fail("录音已入库，无法启动分析");
                            }
                        } else if let Some(proof) = partial {
                            queue_partial_analysis(
                                &finalization_job,
                                analysis_database,
                                partial_analysis_submitter,
                                proof,
                            );
                        }
                        Some(Ok(phase))
                    }
                    Err((FinalizationFailure::Verification(failure), retained)) => Some(Ok(
                        recover_terminal_verification(
                            &finalization_job, failure, retained, ReservedTerminalOwner::verify_preserved_audio,
                        ),
                    )),
                    Err((FinalizationFailure::Panicked, retained)) => retain_for_recovery(
                        &finalization_job, "录音收尾异常，文件完整性待确认".into(), retained,
                    ),
                }
            })
            .map_err(|error| ("CAPTURE_ERROR", format!("无法启动录音收尾线程：{error}")))?;
        let child_job = Arc::clone(&job);
        let capture = thread::Builder::new()
            .name("reserved-capture".into())
            .spawn(move || {
                let mut session = None;
                let mut owners = CaptureHandoff::default();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let result = capture_on_worker(
                        &child_job,
                        plan,
                        workorder,
                        &db_path,
                        preview_submitter,
                        current_submitter,
                        &handoff,
                        &mut session,
                        &mut owners,
                    );
                    // The source and its input/queue stay on this thread.
                    // Successful transfer has already proven quiescence.
                    drop(session.take());
                    result
                }));
                let side_effects_admitted = child_job.state().request_id.is_some();
                let result = match result {
                    Ok(result) => result,
                    Err(_) if side_effects_admitted => {
                        let stopped = session.as_mut().is_some_and(|session| {
                            let stopped = stop_after_panic(&child_job, session);
                            if stopped {
                                // A second fault in evidence collection cannot
                                // unwind through the retained source or lease.
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    queue_raw_preservation(&child_job, session, &handoff, &mut owners, false);
                                }));
                            }
                            stopped
                        });
                        let detail = if stopped {
                            "录音线程异常，已停止输入，预留或文件状态待确认"
                        } else {
                            "录音操作异常终止，停止状态和可能残留的录音数据待确认"
                        };
                        retain_for_recovery(
                            &child_job,
                            detail.into(),
                            (&session, &owners, &lease),
                        );
                    }
                    Err(_) => Err("录音计划准备异常终止".into()),
                };
                match result {
                    Ok(CaptureExit::ReadyToFinalize) => {
                        child_job.state().phase = "finalizing";
                        let request = if let Some(owner) = owners.unknown_terminal.take() {
                            FinalizerRequest::RetiredUnknown(Finalization { owner, _lease: lease })
                        } else {
                            let owner = owners.terminal.take().expect("terminal owner was staged");
                            match (owners.live.take(), owners.raw.take()) {
                                (None, None) => FinalizerRequest::Terminal(Finalization { owner, _lease: lease }),
                                (live, raw) => FinalizerRequest::ArchivedPartial(Finalization {
                                    owner: ArchivedPartial { recording: owner, live, raw },
                                    _lease: lease,
                                }),
                            }
                        };
                        if let Err(error) = handoff.try_send(request) {
                            let retained = match error {
                                mpsc::TrySendError::Disconnected(work)
                                | mpsc::TrySendError::Full(work) => work,
                            };
                            retain_for_recovery(
                                &child_job,
                                "录音收尾交接失败，原文件仍保留".into(),
                                retained,
                            );
                        }
                        None
                    }
                    Ok(CaptureExit::Finished(phase)) => {
                        drop(lease);
                        Some(Ok(phase))
                    }
                    Err(detail) => {
                        drop(lease);
                        Some(Err(detail))
                    }
                }
            });
        let capture = match capture {
            Ok(capture) => capture,
            Err(error) => {
                // The failed producer drops its sender, so the finalizer can
                // only observe a disconnected channel and exit.
                let _ = finalize.join();
                return Err(("CAPTURE_ERROR", format!("无法启动录音线程：{error}")));
            }
        };
        if let Some(previous) = &self.production {
            previous.revoke_partial_review();
        }
        if job.start.is_factory() {
            self.factory = Some(Arc::clone(&job));
        }
        if job.start.is_production() {
            if let Some(previous) = self.production.replace(Arc::clone(&job)) {
                previous.review_cancelled.store(true, Ordering::Release);
                if !previous.start.is_factory() {
                    previous.analysis.cancel();
                }
                previous.preview.finish();
                previous.current.stop();
                if previous.start.scan_id().is_some() {
                    self.last_scan = Some(previous);
                }
            }
        } else {
            self.diagnostic = Some(Arc::clone(&job));
        }
        self.worker = Some(RecordingWorker {
            job: Arc::clone(&job),
            capture,
            finalize,
        });
        Ok(job)
    }

    pub(crate) fn yield_review_for_capture(&self, timeout: Duration) -> Result<(), RpcError> {
        if let Some(worker) = &self.analysis_worker {
            worker.yield_review_for_capture(timeout)?;
        }
        Ok(())
    }

    pub(crate) fn end_login(&mut self) {
        if let Some(worker) = &self.analysis_worker {
            worker.end_session();
        }
        self.diagnostic = None;
        self.last_scan = None;
        if let Some(job) = &self.production {
            job.revoke_partial_review();
        }
        if self
            .production
            .as_ref()
            .is_some_and(|job| !job.start.is_factory())
        {
            if let Some(job) = self.production.take() {
                job.review_cancelled.store(true, Ordering::Release);
                job.analysis.cancel();
                job.preview.finish();
                job.current.stop();
            }
        }
        if let Some(worker) = self
            .worker
            .as_ref()
            .filter(|worker| !worker.job.start.is_factory())
        {
            worker.job.request_stop(StopReason::Cleanup);
        }
    }

    pub(crate) fn authorize_login_change(&mut self, timeout: Duration) -> Result<(), RpcError> {
        self.reap();
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.job.start.is_production())
        {
            return Err((
                "CAPTURE_SESSION_ACTIVE",
                "生产录音尚未结束，请等待录音保存后切换用户".into(),
            ));
        }
        if !self.try_shutdown(timeout) {
            return Err((
                "CAPTURE_SHUTDOWN_PENDING",
                "录音或恢复资料尚未完成交接，请在当前会话确认状态".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn runtime_phase(&mut self) -> &'static str {
        self.reap();
        self.worker
            .as_ref()
            .map_or("idle", |worker| worker.job.state().phase)
    }

    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> bool {
        self.request_stop_on_disconnect();
        let started = Instant::now();
        while self.worker.is_some() {
            self.reap();
            if self.worker.is_none() || started.elapsed() >= timeout {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
        self.worker.is_none()
    }

    pub(crate) fn request_stop_on_disconnect(&self) {
        if let Some(job) = &self.production {
            job.revoke_partial_review();
        }
        if let Some(worker) = &self.worker {
            worker.job.request_stop(StopReason::Cleanup);
        }
    }

    pub(crate) fn drain_on_disconnect(&mut self) {
        self.end_login();
        if let Some(worker) = self.worker.take() {
            // No normal exit while the worker still owns raw recovery data.
            worker.job.request_stop(StopReason::Cleanup);
            worker.join();
        }
        if let Some(worker) = self.analysis_worker.take() {
            worker.shutdown();
        }
        if let Some(worker) = self.partial_analysis_worker.take() {
            worker.shutdown();
        }
        if let Some(worker) = self.preview_worker.take() {
            worker.shutdown();
        }
        drop(self.current_worker.take());
    }

    fn reap(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(RecordingWorker::is_finished)
        {
            if let Some(worker) = self.worker.take() {
                worker.join();
            }
        }
    }
}

fn capture_option(params: &Value, key: &str, error: &str) -> Result<bool, RpcError> {
    match params.get(key) {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| ("INVALID_ARGUMENT", error.to_owned())),
    }
}

fn capture_role(backend: &Backend) -> Result<(), RpcError> {
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
        Some("管理员" | "工程师" | "操作员") => Ok(()),
        _ => Err(("FORBIDDEN", "当前用户没有操作录音的权限".into())),
    }
}

fn manual_workorder(params: &Value) -> Result<Value, RpcError> {
    local_workorder(params, "manual")
}

fn scan_id(value: &Value) -> Result<&str, RpcError> {
    value
        .as_str()
        .filter(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or(("INVALID_ARGUMENT", "扫码请求编号无效".into()))
}

fn scan_workorder(params: &Value, scan_id: &str) -> Result<Value, RpcError> {
    let mut workorder = local_workorder(params, "scan")?;
    if workorder["sn"] == "" {
        return Err(("INVALID_ARGUMENT", "扫码条码不能为空".into()));
    }
    workorder["scan_id"] = json!(scan_id);
    Ok(workorder)
}

fn scan_request_id(id: &str) -> String {
    format!("request_scan_{id}")
}

fn confirm_new_scan(
    id: &str,
    lookup: impl FnOnce(&str) -> Result<CaptureStartStatus, RegistryV2Error>,
) -> Result<(), RpcError> {
    let request = scan_request_id(id);
    match lookup(&request)
        .map_err(|error| ("DATABASE_ERROR", format!("无法核对扫码预留：{error}")))?
    {
        CaptureStartStatus::Unused => Ok(()),
        CaptureStartStatus::CaptureReserved => Err((
            "SCAN_ALREADY_ACCEPTED",
            format!("此次扫码已登记，请核对原录音，预留编号 {request}"),
        )),
        CaptureStartStatus::StreamReserved => Err((
            "SCAN_ADMISSION_INCOMPLETE",
            format!("此次扫码已登记输入代次，未发现 WAV 预留，编号 {request}"),
        )),
    }
}

fn local_workorder(params: &Value, origin: &str) -> Result<Value, RpcError> {
    let order = params
        .get("workorder")
        .and_then(Value::as_object)
        .ok_or(("INVALID_ARGUMENT", "工单必须是对象".into()))?;
    let text = |key, error: &str| match order.get(key) {
        None => Ok(""),
        Some(Value::String(text)) if !text.contains('\0') => Ok(text.trim()),
        _ => Err(("INVALID_ARGUMENT", error.to_owned())),
    };
    Ok(json!({"sn":text("barcode", "工单条码无效")?,
        "model":text("product_model", "工单产品型号无效")?, "trigger_source":origin}))
}

struct FrozenDashboard {
    layout: Value,
    channels: Value,
}

impl FrozenDashboard {
    fn from_manifest(manifest: &CaptureManifest) -> Result<Self, &'static str> {
        let roles = parse_config_channel_roles(&manifest.config_snapshot)?;
        Ok(Self {
            layout: manifest.config_snapshot.get("result_dashboard_layout").cloned()
                .unwrap_or_else(jingchen_backend::dashboard_layout::default_layout),
            channels: Value::Array(manifest.source_channels.iter().map(|&source| {
                let vibration = roles.vibration_channels.contains(&source);
                json!({
                    "source_channel": source,
                    "kind": if vibration { "vibration" } else { "acoustic" },
                    "primary_vibration": roles.primary_vibration == Some(source),
                })
            }).collect()),
        })
    }
}

struct PlannedCapture {
    input: ReservedCaptureSessionInput,
    wav_path: PathBuf,
    audio_data_id: String,
    preview_settings: Vec<live_preview_rpc::Settings>,
    current_meter: Result<Option<MeterPlan>, String>,
    monitor: Option<Result<MonitorPlan, String>>,
    dashboard: FrozenDashboard,
}

fn build_request(
    db_path: &Path,
    source: PlanSource,
    workorder: Value,
    job: &Job,
) -> Result<PlannedCapture, String> {
    let start = &job.start;
    let db_path = db_path
        .canonicalize()
        .map_err(|error| format!("无法定位录音数据库：{error}"))?;
    let db = database::open_config_check(&db_path)?;
    let plan = match source {
        PlanSource::Lookup {
            config_id,
            generations,
        } => {
            let fingerprint = auth::device_binding_fingerprint()?;
            let (plan, ()) = test_run_plan::prepare_with(
                &db,
                config_id,
                &fingerprint,
                generations.as_ref(),
                |_| Ok(()),
            )
            .map_err(|error| {
                let (code, detail) = RpcError::from(error);
                if code == CONFIG_SELECTION_CHANGED {
                    job.state().error_code = Some(code);
                }
                detail
            })?;
            plan
        }
        PlanSource::Frozen { plan, .. } => plan,
    };
    // The reservation binds preparation time. A verified business commit
    // freezes its own record date during finalization.
    let record_date = db
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%f+08:00','now','+8 hours')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("无法读取记录时间：{error}"))?;
    let output_dir = if start.is_production() {
        database::configured_base_directory()
            .canonicalize()
            .map_err(|error| format!("无法定位应用数据目录：{error}"))?
            .join("data")
            .join("audio")
    } else {
        db_path
            .parent()
            .ok_or("录音数据库没有父目录")?
            .join("recording-diagnostics")
    };
    let request = test_run_plan::prepare_capture_inputs(
        &plan,
        &output_dir,
        workorder,
        record_date,
        DEFAULT_CAPTURE_BUFFER_LIMITS,
    )
    .map_err(|error| RpcError::from(error).1)?;
    let manifest = request.manifest();
    let dashboard = FrozenDashboard::from_manifest(manifest)?;
    Ok(PlannedCapture {
        input: ReservedCaptureSessionInput {
            input: request.input_config().clone(),
            filter_policy: request.filter_policy(),
            database_path: db_path,
            // Bind one persistent reservation to a scanner event, even if
            // the client loses its reply or the sidecar restarts.
            request_id: start
                .scan_id()
                .map_or_else(|| request.request_id().to_owned(), scan_request_id),
            manifest_json: request.manifest_json().to_vec(),
            duration_seconds: request.duration_seconds(),
            channels: request.channels().to_vec(),
            writer_queue_capacity: 32,
        },
        wav_path: request.manifest().wav_path.clone(),
        audio_data_id: request.manifest().audio_data_id.clone(),
        preview_settings: live_preview_rpc::try_settings_for(&manifest.config_snapshot, &plan.channels)?,
        current_meter: plan.current_meter,
        monitor: plan.monitor,
        dashboard,
    })
}

fn prepare_output_directory(directory: &Path, production: bool) -> Result<(), String> {
    if !production {
        return std::fs::create_dir_all(directory)
            .map_err(|error| format!("无法创建录音诊断目录：{error}"));
    }
    use jingchen_backend::anchored_wav::AnchoredDirectory;
    let data = directory.parent().ok_or("缺少应用数据目录")?;
    let root = data.parent().ok_or("缺少应用目录")?;
    let create = |path: &Path| match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(format!("无法创建录音目录：{error}")),
    };
    let _root = AnchoredDirectory::open(root).map_err(|error| error.to_string())?;
    create(data)?;
    let _data = AnchoredDirectory::open(data).map_err(|error| error.to_string())?;
    create(directory)
}

fn capture_on_worker(
    job: &Job,
    plan: PlanSource,
    workorder: Value,
    db_path: &Path,
    preview_submitter: Option<live_preview_rpc::Submitter>,
    current_submitter: Option<current_meter_rpc::Submitter>,
    finalizer: &mpsc::SyncSender<FinalizerRequest>,
    retained: &mut Option<ReservedCaptureSession>,
    owners: &mut CaptureHandoff,
) -> Result<CaptureExit, String> {
    struct FinishTelemetry<'a>(&'a Job);
    impl Drop for FinishTelemetry<'_> {
        fn drop(&mut self) {
            self.0.monitor.stop();
            self.0.preview.finish();
            self.0.current.stop();
        }
    }
    let _finish_telemetry = FinishTelemetry(job);
    let production = job.start.is_production();
    let PlannedCapture {
        input,
        wav_path,
        audio_data_id,
        preview_settings,
        current_meter,
        monitor,
        dashboard,
    } = build_request(db_path, plan, workorder, job)?;
    let capture_database = input.database_path.clone();
    owners.database = Some(capture_database.clone());
    let sample_rate = input.input.sample_rate;
    let input_channels = usize::from(input.input.channels);
    let preview_format = preview_submitter
        .as_ref()
        .map(|_| (input.input.sample_rate, input.channels.clone()));
    let pretrigger = if job.start.clock().is_some() {
        if input.input.host != HostKind::Wasapi {
            return Err("预触发诊断需要 WASAPI 输入".into());
        }
        Some(PretriggerOptions {
            capacity_frames: usize::try_from(input.input.sample_rate.div_ceil(2))
                .map_err(|_| "无法计算预触发缓冲容量")?,
            max_packets: 512,
            max_pins: 4,
            memory_limit_bytes: 16 * 1024 * 1024,
            max_remembered_requests: 4,
        })
    } else {
        None
    };
    {
        let mut state = job.state();
        if state.stop_requested() {
            return Ok(CaptureExit::Finished("stopped"));
        }
        state.request_id = Some(input.request_id.clone());
        state.planned_wav_path = Some(wav_path.clone());
        state.audio_data_id = Some(audio_data_id);
        state.sample_rate = Some(input.input.sample_rate);
        state.dashboard = Some(Arc::new(dashboard));
    }
    prepare_output_directory(wav_path.parent().ok_or("录音目录缺失")?, production)?;
    let mut asio_sender = None;
    let mut wasapi_plan = None;
    let prepared = if let Some(options) = pretrigger {
        ReservedCaptureSession::prepare_with_pretrigger(input, options)
    } else if production {
        match job.monitor.prepare(monitor, &input.input) {
            MonitorSetup::Disabled => ReservedCaptureSession::prepare_recording(input),
            MonitorSetup::Wasapi(plan) => {
                wasapi_plan = Some(plan);
                ReservedCaptureSession::prepare_recording(input)
            }
            MonitorSetup::Asio {
                route,
                sender,
                receiver,
                control,
            } => ReservedCaptureSession::prepare_recording_with_asio_monitor(
                input, route, receiver, control,
            )
            .map(|(session, monitor_error)| {
                if let Some(error) = monitor_error {
                    job.monitor.fail(error);
                } else {
                    asio_sender = Some(sender);
                }
                session
            }),
        }
    } else {
        ReservedCaptureSession::prepare(input)
    };
    match prepared {
        Ok(session) => *retained = Some(session),
        Err(error) => return finish_preparation_failure(job, error),
    }
    let session = retained.as_mut().expect("prepared session exists");
    #[cfg(all(debug_assertions, feature = "capture-test-faults"))]
    if let Some(failure) = fixture_capture_failure(job, &capture_database) {
        let armed = match failure {
            FixtureCaptureFailure::Raw(frame) => session.set_test_uncommitted_failure_frame(frame),
            FixtureCaptureFailure::Mixed(frame) => session.set_test_mixed_admission_failure_frame(frame),
            FixtureCaptureFailure::Unknown(frame) => session.set_test_unknown_failure_frame(frame),
        };
        if let Err(error) = armed {
            retain_for_recovery(job, error, session);
        }
    }
    let preview =
        preview_submitter
            .zip(preview_format)
            .and_then(|(submitter, (rate, channels))| {
                let (sender, receiver) =
                    jingchen_backend::capture_worker::live_preview_channel(rate, &channels).ok()?;
                submitter
                    .submit(receiver, preview_settings, Arc::clone(&job.preview))
                    .then_some(sender)
            });
    if preview.is_none() {
        job.preview.finish();
    }
    let start_source = {
        let mut state = job.state();
        if state.stop_requested() {
            false
        } else {
            state.phase = "starting";
            true
        }
    };
    if start_source {
        let monitor = asio_sender.or_else(|| {
            wasapi_plan.and_then(|plan| {
                job.monitor
                    .start_wasapi(plan, session, sample_rate, input_channels)
            })
        });
        let collecting_current =
            production && job.current.start(current_meter, current_submitter.as_ref());
        let current_clock =
            collecting_current.then(|| (session.stream_clock_origin(), sample_rate));
        let (started, phase) = if job.start.starts_at_first_sample() {
            let started = match preview {
                Some(sender) => session.start_from_first_sample_with_preview(sender),
                None => session.start_from_first_sample(),
            };
            (started.map(|_| ()), "capturing")
        } else {
            (session.start(), "armed")
        };
        match started {
            Ok(()) => {
                if let Some(sender) = monitor {
                    if !session.attach_live_monitor(sender) {
                        job.monitor.fail("无法为本次录音订阅监听通道".into());
                    }
                }
                {
                    let mut state = job.state();
                    state.phase = phase;
                    state.generation = Some(session.generation().generation.get());
                }
                pump_until_stop(job, session, current_clock);
            }
            Err(error) => {
                job.state().detail = Some(error);
            }
        }
    }
    job.monitor.stop();
    job.preview.finish();
    job.current.stop();
    job.state().phase = "stopping";
    finish_capture(job, session, &capture_database, finalizer, owners)
}

fn finish_preparation_failure(job: &Job, mut error: PreparationFailure) -> Result<CaptureExit, String> {
    // Keep the original worker and reservation outside this unwind boundary.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let detail = error.to_string();
        let mut retirement = error.retire_unstarted(STOP_WAIT_STEP);
        if matches!(retirement, PreparationRetirement::Pending) {
            job.state().detail = Some("录音尚未开始，正在确认原生输入关闭".into());
            while matches!(retirement, PreparationRetirement::Pending) {
                thread::sleep(STOP_WAIT_STEP);
                retirement = error.retire_unstarted(STOP_WAIT_STEP);
            }
        }
        (detail, retirement)
    }));
    let (detail, retirement) = match outcome {
        Ok(result) => result,
        Err(_) => retain_for_recovery(job, "启动前的输入关闭异常，结果待核对".into(), error),
    };
    let detail = match retirement {
        PreparationRetirement::Released => {
            let diagnostic = error
                .retirement_stop_report()
                .filter(|report| !report.clean())
                .map(|report| format!("。设备关闭诊断（{report:?}）"))
                .unwrap_or_default();
            if matches!(
                error.cause(),
                PreparationFailureCause::PreparedOwner { .. } | PreparationFailureCause::Writer { .. }
            ) {
                // These outcomes carry the exact unused permit. Keep the
                // durable reservation for inspection and finish this job.
                return Err(format!("录音未开始。已保留预留凭证。{detail}{diagnostic}"));
            }
            format!("录音未开始。{detail}{diagnostic}")
        }
        PreparationRetirement::Unconfirmed(reason) => {
            retain_for_recovery(job, format!("{detail}。输入仍待核对（{reason}）"), error);
        }
        PreparationRetirement::Pending => unreachable!("input retirement is no longer pending"),
        PreparationRetirement::NotApplicable => detail,
    };
    if matches!(
        error.cause(),
        PreparationFailureCause::PreparedOwner { .. }
            | PreparationFailureCause::Writer { .. }
            | PreparationFailureCause::HistoryPreparation { .. }
    ) {
        retain_for_recovery(job, detail, error);
    }
    if error.requires_recovery() {
        // Only a durable reservation outcome remains to inspect.
        job.state().detail = Some(detail);
        return Ok(CaptureExit::Finished("recovery_pending"));
    }
    Err(detail)
}

fn pump_until_stop(
    job: &Job,
    session: &mut ReservedCaptureSession,
    current_clock: Option<(Instant, u32)>,
) {
    let mut waiting = None;
    let mut awaiting_admission = job.start.is_factory();
    loop {
        let (trigger, stopping) = {
            let mut state = job.state();
            // A trigger acknowledged by RPC must be handed to the source
            // before stop. A previously bound waiting trigger already owns
            // its recorded history and is retained by session.stop().
            let queued = state.trigger.take();
            let trigger = if state.stop_requested() {
                queued
            } else {
                queued.or_else(|| waiting.take())
            };
            (trigger, state.stop_requested())
        };
        if let Some(trigger) = trigger {
            let outcome = match trigger {
                TriggerEvent::Immediate(at) => session.trigger_at(at),
                TriggerEvent::Pretrigger(event) => session.trigger_pretrigger(event),
            };
            match outcome {
                TriggerOutcome::Accepted { .. } => job.set_phase("capturing", None),
                TriggerOutcome::NeedMoreAudio => {
                    waiting = Some(trigger);
                    job.state().phase = "waiting_for_audio";
                }
                TriggerOutcome::Ambiguous { earliest, latest } => {
                    job.state().detail =
                        Some(format!("预触发对应多个候选帧（{earliest} 至 {latest}）"));
                    return;
                }
                TriggerOutcome::NotSubmitted { reason }
                | TriggerOutcome::InvalidState { reason }
                | TriggerOutcome::OutcomeUnknown { reason, .. } => {
                    job.state().detail = Some(reason);
                    return;
                }
            }
        }
        if stopping {
            return;
        }
        let end_window = observe_events(job, session.pump());
        if awaiting_admission || current_clock.is_some() {
            // This counter advances only after post-warmup PCM is projected
            // and retained in the bounded recording ledger. The same pump
            // also delivers source or writer faults before we accept it.
            if let Ok(Some(snapshot)) = session.snapshot() {
                if awaiting_admission {
                    awaiting_admission = !latch_factory_admission(job, snapshot.retained_frames);
                }
                if let Some(((origin, rate), bounds)) = current_clock.zip(snapshot.bounds) {
                    job.current
                        .observe_capture(origin, rate, bounds, snapshot.retained_frames);
                }
            }
        }
        if end_window {
            return;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn latch_factory_admission(job: &Job, retained_frames: u64) -> bool {
    if retained_frames == 0 {
        return false;
    }
    let mut state = job.state();
    if matches!(state.phase, "capturing" | "stopping") && !state.halt_requested() {
        state.admitted = true;
        state.received_frames = state.received_frames.max(retained_frames);
    }
    state.admitted
}

fn observe_events(job: &Job, events: Vec<CaptureEvent>) -> bool {
    let mut end_window = false;
    let mut state = job.state();
    for event in events {
        match event {
            CaptureEvent::AudioReceived { frames, .. }
            | CaptureEvent::PartialReceived { frames, .. } => {
                state.received_frames = frames;
                end_window = true;
            }
            CaptureEvent::JournaledProgress {
                frames,
                manifest_path,
                ..
            } => {
                // Every synchronized frame was already received. The next
                // source event with the exact receive count may be the end of
                // the window, so publish this lower bound in the meantime.
                state.received_frames = state.received_frames.max(frames);
                state.durable_frames = frames;
                state.manifest_path = Some(manifest_path);
            }
            CaptureEvent::JournaledDurable {
                report,
                manifest_path,
                ..
            }
            | CaptureEvent::JournaledPartial {
                report,
                manifest_path,
                ..
            } => {
                state.received_frames = report.received_frames;
                state.durable_frames = report.durable_frames;
                state.manifest_path = Some(manifest_path);
                end_window = true;
            }
            CaptureEvent::SourceFailed { reason } => {
                let reason: String = reason.chars().take(4096).collect();
                state.input_error.get_or_insert_with(|| reason.clone());
                state.detail.get_or_insert(reason);
                end_window = true;
            }
            CaptureEvent::StoreFailed { error, .. } => {
                let reason: String = error.to_string().chars().take(4096).collect();
                state.writing_error.get_or_insert_with(|| reason.clone());
                state.detail.get_or_insert(reason);
                end_window = true;
            }
            _ => {}
        }
    }
    if end_window && job.start.is_factory() && state.phase == "capturing" {
        state.phase = "stopping";
    }
    end_window
}

fn remember_source_boundary(job: &Job, session: &ReservedCaptureSession) {
    let source = session.source_status();
    if source.source_quiescent == Some(true) {
        job.state().source_boundary = Some(source);
    }
}

fn stop_after_panic(job: &Job, session: &mut ReservedCaptureSession) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    // Continue accounting for queued raw samples even when the normal
    // supervisor path unwinds. A second panic is still an unknown result.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        while Instant::now() < deadline {
            let report = session.stop(STOP_WAIT_STEP);
            observe_events(job, report.events);
            if report.source_quiescent == Some(true) {
                remember_source_boundary(job, session);
                return true;
            }
            thread::sleep(POLL_INTERVAL);
        }
        false
    }))
    .unwrap_or(false)
}

fn finish_capture(
    job: &Job,
    session: &mut ReservedCaptureSession,
    capture_database: &Path,
    finalizer: &mpsc::SyncSender<FinalizerRequest>,
    owners: &mut CaptureHandoff,
) -> Result<CaptureExit, String> {
    let started = Instant::now();
    let mut live_pcm_checked = !job.start.is_production();
    let mut live_reply = None;
    let mut live_covered = false;
    loop {
        let operator_stop = job.operator_stop_eligible(&job.state());
        let stop = if operator_stop {
            session.stop_for_operator(STOP_WAIT_STEP)
        } else {
            session.stop(STOP_WAIT_STEP)
        };
        observe_events(job, stop.events);
        if stop.source_quiescent == Some(true) {
            remember_source_boundary(job, session);
            let input_failed = job.state().input_error.is_some();
            if input_failed && !stop.writers_settled {
                queue_raw_preservation(job, session, finalizer, owners, true);
            }
        }
        if owners.raw_reply.is_some() {
            let proof = {
                let mut state = job.state();
                let status = if owners.unknown_input { &mut state.projected_pcm } else { &mut state.raw_pcm };
                receive_archive_proof(&mut owners.raw_reply, status)
            };
            if let Some(proof) = proof {
                match proof {
                    RawArchiveProof::Known(proof) => owners.pending_raw = Some(proof),
                    RawArchiveProof::Unknown(proof) => owners.unknown_custody = Some(proof),
                    RawArchiveProof::UnpairedUnknown(proof) => {
                        let detail = format!("样本已保全，原录音交接待核对。{}", proof.message);
                        retain_for_recovery(job, detail, (session, owners, proof));
                    }
                    RawArchiveProof::UnverifiedUnknown { custody, error } => {
                        let detail = format!("样本已保全，原录音交接待核对。{error}");
                        retain_for_recovery(job, detail, (session, owners, custody));
                    }
                }
            }
        }
        if owners.unknown_custody.is_some() && !owners.unknown_retirement_blocked
            && stop.source_quiescent == Some(true) && session.native_source_closed_for_handoff() {
            match session.retire_unknown_writer(&mut owners.unknown_custody) {
                Ok(Some(terminal)) => {
                    owners.unknown_terminal = Some(terminal);
                    return Ok(CaptureExit::ReadyToFinalize);
                }
                Ok(None) => {}
                Err(error) => {
                    owners.unknown_retirement_blocked = true;
                    archive_handoff_pending_review(&mut job.state().projected_pcm, &error);
                }
            }
        }
        let native_ready = stop.source_quiescent == Some(true) && stop.finalizer_held
            && (live_reply.is_some() || owners.pending_raw.is_some())
            && session.native_source_closed_for_handoff();
        if native_ready && owners.raw_reply.is_none() && live_reply.is_some() {
            let proof = receive_archive_proof(&mut live_reply, &mut job.state().live_pcm);
            if let Some(proof) = proof {
                if owners.raw_submitted && owners.pending_raw.is_none() {
                    archive_handoff_pending_review(&mut job.state().live_pcm, "原始输入凭据待核对");
                } else {
                    let retained = owners.live.insert(proof);
                    match session.consume_archived_live_pcm(retained) {
                        Ok(()) => live_covered = true,
                        Err(error) => {
                            owners.live = None;
                            archive_handoff_pending_review(&mut job.state().live_pcm, &error);
                        }
                    }
                }
            }
        }
        if let Some(proof) = owners.pending_raw.as_deref() {
            if live_covered && native_ready {
                match session.consume_archived_raw_pcm(proof) {
                    Ok(()) => owners.raw = owners.pending_raw.take(),
                    Err(error) => {
                        owners.pending_raw = None;
                        archive_handoff_pending_review(&mut job.state().raw_pcm, &error);
                    }
                }
            } else if live_pcm_checked && live_reply.is_none() && !live_covered {
                owners.pending_raw = None;
                archive_handoff_pending_review(&mut job.state().raw_pcm, "已投影样本覆盖待核对");
            }
        }
        if stop.source_quiescent == Some(true) && stop.writers_settled {
            if !live_pcm_checked {
                // A slow but successful writer may have displayed the wait
                // status before it settled without leaving live PCM behind.
                job.state().live_pcm = None;
                live_pcm_checked = true;
            }
            match session.take_finalizer() {
                Ok(Some(owner)) => {
                    owners.terminal = Some(owner);
                    return Ok(CaptureExit::ReadyToFinalize);
                }
                Err(error) => retain_for_recovery(job, error, (session, owners)),
                Ok(None) => {}
            }
            match session.take_unsubmitted() {
                Ok(Some(owner)) => {
                    drop(owner);
                    let mut state = job.state();
                    if let Some(detail) = state.detail.take() {
                        return Err(detail);
                    }
                    return Ok(CaptureExit::Finished("stopped"));
                }
                Err(error) => retain_for_recovery(job, error, (session, owners)),
                Ok(None) => {}
            }
        }
        if !live_pcm_checked && !owners.unknown_input
            && stop.source_quiescent == Some(true) && !stop.writers_settled {
            match session.snapshot_unsettled_live_recovery() {
                Ok(ReservedLiveRecoverySnapshot::Waiting) => {
                    let mut state = job.state();
                    state.live_pcm.get_or_insert_with(|| json!({"phase":"waiting"}));
                }
                Ok(ReservedLiveRecoverySnapshot::Empty) => {
                    live_pcm_checked = true;
                    live_covered = true;
                    job.state().live_pcm = None;
                }
                Ok(ReservedLiveRecoverySnapshot::Ready(recovery)) => {
                    live_pcm_checked = true;
                    job.state().live_pcm = Some(json!({"phase":"saving"}));
                    let (report, reply) = mpsc::sync_channel(1);
                    let submission = FinalizerRequest::PreserveLive(LivePcmFinalization {
                        database: capture_database.to_owned(),
                        generation: session.generation().clone(),
                        reservation_sha256: session.live_pcm_reservation_fingerprint(),
                        recovery,
                        report,
                    });
                    if finalizer.try_send(submission).is_err() {
                        job.state().live_pcm = Some(json!({"phase":"failed","detail":"录音样本保全线程不可用"}));
                    } else {
                        live_reply = Some(reply);
                    }
                }
                Err(detail) => {
                    live_pcm_checked = true;
                    job.state().live_pcm = Some(json!({"phase":"failed","detail":detail}));
                }
            }
        }
        if started.elapsed() >= Duration::from_secs(2) {
            let mut state = job.state();
            state.phase = "recovery_pending";
            if state.detail.is_none() {
                state.detail = stop
                    .finalizer_error
                    .or(Some("驱动或录音证据尚未完成交接".into()));
            }
        }
        thread::sleep(STOP_WAIT_STEP);
    }
}

fn receive_archive_proof<P>(
    reply: &mut Option<mpsc::Receiver<Option<P>>>,
    status: &mut Option<Value>,
) -> Option<P> {
    match reply.as_ref()?.try_recv() {
        Ok(proof) => {
            *reply = None;
            proof
        }
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => {
            *reply = None;
            if status.as_ref().is_some_and(|value| value["phase"] == "saving") {
                *status = Some(json!({"phase":"failed","detail":"样本保全线程已退出"}));
            } else {
                archive_handoff_pending_review(status, "样本保全线程已退出");
            }
            None
        }
    }
}

fn archive_handoff_pending_review(status: &mut Option<Value>, detail: &str) {
    if let Some(status) = status {
        status["handoff_pending"] = json!(false);
        status["detail"] = json!(format!("原录音交接待核对。{detail}"));
    }
}

fn preserve_failed_writer_pcm(job: &Job, work: LivePcmFinalization) {
    let _background = crate::runtime_resources::BackgroundIo::enter();
    let LivePcmFinalization { database, generation, reservation_sha256, recovery, report } = work;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        capture_pcm_archive::preserve_live_pcm(&database, &generation, reservation_sha256, recovery)
            .map_err(|error| error.to_string())
    }));
    let (status, proof) = match result {
        Ok(Ok(backup)) => {
            let phase = if backup.receipt_error.is_none() { "saved" } else { "unindexed" };
            (json!({"phase":phase,"evidence":live_pcm_evidence(&backup.evidence),
                "handoff_pending":backup.handoff.is_some(),
                "detail":backup.receipt_error.map(|error| error.to_string())}),
                backup.handoff.map(Box::new))
        }
        Ok(Err(detail)) => (json!({"phase":"failed","detail":detail}), None),
        Err(_) => (json!({"phase":"failed","detail":"录音样本保全异常终止"}), None),
    };
    job.state().live_pcm = Some(status);
    if report.try_send(proof).is_err() {
        archive_handoff_pending_review(&mut job.state().live_pcm, "交接线程已退出");
    }
}

fn queue_raw_preservation(
    job: &Job,
    session: &mut ReservedCaptureSession,
    finalizer: &mpsc::SyncSender<FinalizerRequest>,
    owners: &mut CaptureHandoff,
    allow_handoff: bool,
) {
    if !allow_handoff {
        // An archive proof already en route must stay in the parked owner's queue.
        job.state().handoff_abandoned = true;
    }
    if owners.raw_submitted {
        return;
    }
    let Some(database) = &owners.database else { return; };
    let recovery = match session.freeze_raw_recovery() {
        Ok(Some(recovery)) => recovery,
        Ok(None) => return,
        Err(detail) => {
            owners.raw_submitted = true;
            job.state().raw_pcm = Some(json!({"phase":"failed","detail":detail}));
            return;
        }
    };
    owners.unknown_input = recovery.has_unknown_commit();
    let projected = if owners.unknown_input {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session.snapshot_unknown_projected_pcm(&recovery)
        })).unwrap_or_else(|_| Err("读取投影账本异常终止".into()))
    } else {
        Ok(None)
    };
    let (projected, projected_status) = match projected {
        Ok(Some(snapshot)) => (Some(snapshot), Some(json!({"phase":"saving"}))),
        Ok(None) => (None, None),
        Err(detail) => (None, Some(json!({"phase":"failed","detail":detail}))),
    };
    let projected_pending = projected.is_some();
    let allow_handoff = allow_handoff && (!owners.unknown_input || projected_pending);
    {
        let mut state = job.state();
        state.raw_pcm = Some(json!({"phase":"saving"}));
        state.projected_pcm = projected_status;
        if owners.unknown_input {
            state.live_pcm = None;
        }
    }
    let (report, reply) = mpsc::sync_channel(1);
    let work = RawPcmFinalization {
        database: database.clone(),
        recovery,
        projected,
        report: allow_handoff.then_some(report),
    };
    match finalizer.try_send(FinalizerRequest::PreserveRaw(work)) {
        Ok(()) => {
            owners.raw_submitted = true;
            owners.raw_reply = allow_handoff.then_some(reply);
        }
        Err(error) => {
            let status = match error {
                mpsc::TrySendError::Full(_) => json!({"phase":"waiting"}),
                mpsc::TrySendError::Disconnected(_) => {
                    owners.raw_submitted = true;
                    json!({"phase":"failed","detail":"样本保全线程不可用"})
                }
            };
            let mut state = job.state();
            if projected_pending {
                state.projected_pcm = Some(status.clone());
            }
            state.raw_pcm = Some(status);
        }
    }
}

fn preserve_raw_input(job: &Job, work: RawPcmFinalization) {
    let _background = crate::runtime_resources::BackgroundIo::enter();
    let RawPcmFinalization { database, recovery, projected, report } = work;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        capture_pcm_archive::preserve_raw_pcm(&database, &recovery)
    }));
    let (mut status, mut proof, mut raw_custody) = match result {
        Ok(Ok(backup)) => {
            let phase = if backup.receipt_error.is_none() { "saved" } else { "unindexed" };
            (json!({"phase":phase,"evidence":raw_pcm_evidence(&backup.evidence),
                "handoff_pending":report.is_some() && backup.handoff.is_some(),
                "detail":backup.receipt_error.map(|error| error.to_string())}),
                backup.handoff.map(|proof| RawArchiveProof::Known(Box::new(proof))),
                backup.diagnostic_custody)
        }
        Ok(Err(error)) => (json!({"phase":"failed","detail":error.to_string()}), None, None),
        Err(_) => (json!({"phase":"failed","detail":"原始样本保全异常终止"}), None, None),
    };
    {
        let mut state = job.state();
        if state.handoff_abandoned { status["handoff_pending"] = json!(false); }
        state.raw_pcm = Some(status);
    }
    let mut projected_custody = None;
    if let Some(projected) = projected {
        let mut paired_custody = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            capture_pcm_archive::preserve_projected_pcm_with_custody(&database, Arc::new(projected))
        }));
        let mut status = match result {
            Ok(Ok(backup)) => {
                let phase = if backup.receipt_error.is_none() { "saved" } else { "unindexed" };
                let mut detail = backup.receipt_error.map(|error| error.to_string());
                projected_custody = backup.diagnostic_custody;
                if report.is_some() && raw_custody.is_some() && projected_custody.is_some() {
                    let raw = raw_custody.take().expect("checked raw custody");
                    let projected = projected_custody.take().expect("checked projected custody");
                    match UnknownCaptureCustody::new(raw, projected) {
                        Ok(custody) => paired_custody = Some(Box::new(custody)),
                        Err(error) => {
                            detail = Some(error.message.clone());
                            proof = Some(RawArchiveProof::UnpairedUnknown(Box::new(error)));
                        }
                    }
                }
                json!({"phase":phase,"evidence":projected_pcm_evidence(&backup.evidence),
                    "handoff_pending":paired_custody.is_some(), "detail":detail})
            }
            Ok(Err(error)) => json!({"phase":"failed","detail":error.to_string()}),
            Err(_) => json!({"phase":"failed","detail":"投影样本保全异常终止"}),
        };
        {
            let mut state = job.state();
            if state.handoff_abandoned { status["handoff_pending"] = json!(false); }
            state.projected_pcm = Some(status);
        }
        if let Some(custody) = paired_custody {
            proof = Some(verify_unknown_retirement_evidence(job, custody));
        }
    }
    if raw_custody.is_some() || projected_custody.is_some() {
        retain_for_recovery(job, "写入器交接凭据待核对".into(), (raw_custody, projected_custody));
    }
    if let Some(report) = report {
        let unknown = matches!(&proof, Some(RawArchiveProof::Unknown(_)
            | RawArchiveProof::UnpairedUnknown(_) | RawArchiveProof::UnverifiedUnknown { .. }));
        if let Err(error) = report.try_send(proof) {
            let returned = match error {
                mpsc::TrySendError::Disconnected(proof) | mpsc::TrySendError::Full(proof) => proof,
            };
            if unknown {
                retain_for_recovery(job, "写入器交接线程不可用，保全凭据待核对".into(), returned);
            }
            archive_handoff_pending_review(&mut job.state().raw_pcm, "交接线程已退出");
        }
    }
}

fn verify_unknown_retirement_evidence(job: &Job, mut custody: Box<UnknownCaptureCustody>) -> RawArchiveProof {
    let mut delay = INITIAL_VERIFICATION_RETRY;
    loop {
        if job.state().handoff_abandoned {
            return RawArchiveProof::UnverifiedUnknown {
                custody, error: ManifestError::Conflict("录音已停留在原所有者待核对状态".into()),
            };
        }
        match VerifiedUnknownCustody::verify(custody) {
            Ok(proof) => {
                if let Some(status) = &mut job.state().projected_pcm {
                    status["detail"] = Value::Null;
                }
                return RawArchiveProof::Unknown(proof);
            }
            Err((error, retained)) if verification_is_read_blocked(&error) => {
                custody = retained;
                if let Some(status) = &mut job.state().projected_pcm {
                    status["detail"] = json!(format!("等待保全凭据复验。{error}"));
                }
                thread::sleep(delay);
                delay = (delay * 2).min(MAX_VERIFICATION_RETRY);
            }
            Err((error, custody)) => return RawArchiveProof::UnverifiedUnknown { custody, error },
        }
    }
}

#[cfg(all(debug_assertions, feature = "capture-test-faults"))]
enum FixtureCaptureFailure {
    Raw(u64),
    Mixed(u64),
    Unknown(u64),
}

#[cfg(all(debug_assertions, feature = "capture-test-faults"))]
fn fixture_capture_failure(job: &Job, database: &Path) -> Option<FixtureCaptureFailure> {
    if !matches!(job.start, CaptureStart::Manual)
        || std::env::var("JINGCHEN_E2E_FIXTURE").as_deref() != Ok("1")
    {
        return None;
    }
    let sqlite = database.parent()?;
    let dongyuan = sqlite.parent()?;
    let root = dongyuan.parent()?;
    if database.file_name()?.to_str()? != "fixture.db"
        || sqlite.file_name()?.to_str()? != "sqlite"
        || dongyuan.file_name()?.to_str()? != "dongyuan"
        || !root.file_name()?.to_str()?.starts_with("jingchen-playwright-")
    {
        return None;
    }
    let barcode = job.recorded_barcode.as_deref()?;
    let frame_for = |barcode_key, frame_key| {
        if std::env::var(barcode_key).as_deref() != Ok(barcode) {
            return None;
        }
        std::env::var(frame_key).ok()?.parse::<u64>().ok()
    };
    frame_for("JINGCHEN_TEST_MIXED_FAIL_BARCODE", "JINGCHEN_TEST_MIXED_FAIL_AT_FRAME")
        .filter(|&frame| frame != 0)
        .map(FixtureCaptureFailure::Mixed)
        .or_else(|| frame_for("JINGCHEN_TEST_UNKNOWN_FAIL_BARCODE", "JINGCHEN_TEST_UNKNOWN_FAIL_AT_FRAME")
            .map(FixtureCaptureFailure::Unknown))
        .or_else(|| frame_for("JINGCHEN_TEST_RAW_REJECT_BARCODE", "JINGCHEN_TEST_RAW_REJECT_AT_FRAME")
            .map(FixtureCaptureFailure::Raw))
}

fn verify_archived_partial(job: &Job, owner: &mut ArchivedPartial) -> Result<(), ManifestError> {
    let (durable, projected) = owner.recording.verify_archived_partial_pcm(
        owner.live.as_deref(), owner.raw.as_deref(),
    )?;
    let report = owner.recording.report();
    if durable > report.wav.received_frames
        || durable > report.wav.written_frames
        || durable > report.wav.durable_frames
    {
        return Err(ManifestError::Conflict("原写入线程的帧计数与已同步前缀不匹配".into()));
    }
    job.current.seal(durable);
    let mut state = job.state();
    state.received_frames = report.wav.received_frames.max(projected);
    state.durable_frames = durable;
    state.manifest_path = Some(report.manifest_path);
    state.detail = Some(if projected == 0 {
        "采集在首个录音帧前失败，原始输入已保全".into()
    } else if owner.raw.is_some() {
        "已核验原录音前缀和独立保存的原始输入".into()
    } else {
        "已核验原 WAV 同步前缀及独立保全片段".into()
    });
    if let Some(status) = &mut state.live_pcm {
        status["handoff_pending"] = json!(false);
    }
    if let Some(status) = &mut state.raw_pcm {
        status["handoff_pending"] = json!(false);
    }
    Ok(())
}

fn finalize_archived_partial(job: &Job, work: Finalization<ArchivedPartial>) -> &'static str {
    let has_audio = work.owner.recording.archived_projected_frames().is_some_and(|frames| frames > 0);
    let preserved_phase = preserved_terminal_phase(job.start.is_production(), false, has_audio, false);
    finalize_preserved_capture(job, work, preserved_phase, verify_archived_partial)
}

fn verify_retired_unknown(job: &Job, owner: &mut UnknownTerminalOwner) -> Result<(), ManifestError> {
    let durable = owner.verify_preserved_audio()?;
    let report = owner.report();
    job.current.seal(durable);
    let mut state = job.state();
    let failure = owner.writer_failure();
    if let Some(failure) = failure {
        state.writing_error.get_or_insert_with(|| failure.to_owned());
        state.received_frames = state.received_frames.max(durable);
    } else {
        state.received_frames = report.wav.received_frames;
    }
    state.durable_frames = durable;
    state.manifest_path = Some(report.manifest_path);
    state.detail = Some(if failure.is_some() {
        "已核验原 WAV 的同步前缀和两份样本保全凭据，提交状态待核对".into()
    } else if durable == 0 {
        "已核验空 WAV 和两份样本保全凭据，提交状态待核对".into()
    } else {
        "已核验原 WAV 和两份样本保全凭据，提交状态待核对".into()
    });
    if let Some(status) = &mut state.projected_pcm {
        status["handoff_pending"] = json!(false);
    }
    Ok(())
}

fn finalize_retired_unknown(job: &Job, work: Finalization<UnknownTerminalOwner>) -> &'static str {
    let has_audio = work.owner.writer_failure().is_some() || work.owner.report().wav.durable_frames != 0;
    let preserved_phase = preserved_terminal_phase(job.start.is_production(), false, has_audio, false);
    finalize_preserved_capture(job, work, preserved_phase, verify_retired_unknown)
}

fn finalize_preserved_capture<O>(
    job: &Job,
    work: Finalization<O>,
    preserved_phase: &'static str,
    verify: impl Fn(&Job, &mut O) -> Result<(), ManifestError>,
) -> &'static str {
    let _background = crate::runtime_resources::BackgroundIo::enter();
    match verify_finalization(work, |owner| verify(job, owner)) {
        Ok(()) => preserved_phase,
        Err((FinalizationFailure::Verification(error), retained)) => recover_terminal_verification(
            job,
            TerminalVerificationFailure {
                error,
                context: Some("录音样本已保全，原文件交接待核对".into()),
                preserved_phase,
            },
            retained,
            |owner| verify(job, owner),
        ),
        Err((FinalizationFailure::Panicked, retained)) => {
            retain_for_recovery(job, "录音样本已保全，交接异常待核对".into(), retained)
        }
    }
}

fn wait_for_factory_reset(job: &Job) -> Result<(), &'static str> {
    let state = job.state();
    let mut state = match state.factory_reset {
        FactoryReset::InFlight(deadline) => {
            job.factory_reset_changed
                .wait_timeout_while(
                    state,
                    deadline.saturating_duration_since(Instant::now()),
                    |state| matches!(state.factory_reset, FactoryReset::InFlight(_)),
                )
                .unwrap_or_else(|error| error.into_inner())
                .0
        }
        _ => state,
    };
    match state.factory_reset {
        FactoryReset::Confirmed => Ok(()),
        FactoryReset::NotStarted => Err("PLC 开始位未确认复位"),
        FactoryReset::Unknown => Err("PLC 开始位复位结果不确定"),
        FactoryReset::InFlight(_) => {
            state.factory_reset = FactoryReset::Unknown;
            Err("等待 PLC 开始位复位确认超时")
        }
    }
}

type VerifiedTerminal = (&'static str, Option<VerifiedPartialRecording>);

struct TerminalVerificationFailure {
    error: ManifestError,
    context: Option<String>,
    preserved_phase: &'static str,
}

impl TerminalVerificationFailure {
    fn detail(&self) -> String {
        match &self.context {
            Some(context) => format!("{context}。{}", self.error),
            None => self.error.to_string(),
        }
    }
}

fn preserved_terminal_phase(
    production: bool,
    complete: bool,
    has_audio: bool,
    stopped: bool,
) -> &'static str {
    match (production, complete, has_audio, stopped) {
        (true, true, _, _) => "commit_pending",
        (false, true, _, _) => "audio_durable",
        (_, false, true, _) => "partial",
        (_, false, false, true) => "stopped",
        (_, false, false, false) => "failed",
    }
}

fn verify_terminal_audio(
    job: &Job,
    owner: &mut ReservedTerminalOwner,
) -> Result<VerifiedTerminal, TerminalVerificationFailure> {
    let report = owner.report();
    let complete = owner.is_audio_complete();
    let has_audio = report.wav.received_frames != 0 || report.wav.durable_frames != 0;
    job.current
        .seal(report.wav.durable_frames.min(report.wav.received_frames));
    let (preserved_phase, review) = {
        let mut state = job.state();
        state.received_frames = report.wav.received_frames;
        state.durable_frames = report.wav.durable_frames;
        state.manifest_path = Some(report.manifest_path);
        if let Some(error) = report.wav.error {
            state.writing_error.get_or_insert_with(|| error.clone());
            state.detail.get_or_insert(error);
        }
        let stopped = state.stop_requested()
            && state.input_error.is_none()
            && state.writing_error.is_none();
        if let Some(detail) = report.failure {
            if stopped {
                let summary = if report.wav.durable_frames == 0 {
                    "录音已停止，尚未接收到可保存的音频"
                } else {
                    "已停止，已同步的录音已保存"
                };
                state.detail.get_or_insert_with(|| summary.into());
            } else {
                state.detail.get_or_insert(detail);
            }
        }
        (
            preserved_terminal_phase(job.start.is_production(), complete, has_audio, stopped),
            !complete && job.can_review_stopped_prefix(&state),
        )
    };
    let failure = |error, context| TerminalVerificationFailure {
        error,
        context,
        preserved_phase,
    };
    if job.start.is_production() && complete {
        if job.start.is_factory() {
            if let Err(detail) = wait_for_factory_reset(job) {
                owner
                    .verify_preserved_audio()
                    .map_err(|error| failure(error, Some(detail.into())))?;
                job.state().detail = Some(format!("{detail}。完整录音已保留，业务入库待核对"));
                return Ok(("commit_pending", None));
            }
        }
        match owner.commit_fresh_source_metadata() {
            Ok(_) => return Ok(("record_committed", None)),
            Err(FreshSourceCommitError::AudioVerification(error)) => {
                return Err(failure(error, None));
            }
            Err(FreshSourceCommitError::Metadata(error)) => {
                // The source is settled. If its full WAV and checkpoint are
                // still verified, the persisted request can be investigated
                // without blocking the next storage operation indefinitely.
                owner.verify_preserved_audio().map_err(|verification_error| {
                    failure(verification_error, Some(format!("业务入库待核对（{error}）")))
                })?;
                job.state().detail = Some(format!("录音已保存，业务入库待核对：{error}"));
                return Ok(("commit_pending", None));
            }
        }
    }
    let partial = if review {
        owner.verify_partial_for_review()
    } else {
        owner.verify_preserved_audio().map(|()| None)
    }
    .map_err(|error| failure(error, None))?;
    if !complete && !has_audio {
        job.state()
            .detail
            .get_or_insert_with(|| "未接收到录音样本".into());
    }
    Ok((preserved_phase, partial))
}

fn recover_terminal_verification<O>(
    job: &Job,
    failure: TerminalVerificationFailure,
    retained: Finalization<O>,
    read: impl FnMut(&mut O) -> Result<(), ManifestError>,
) -> &'static str {
    let detail = failure.detail();
    if !verification_is_read_blocked(&failure.error) {
        retain_for_recovery(job, detail, retained);
    }
    {
        let mut state = job.state();
        state.phase = "recovery_pending";
        state.recovery_verifying = true;
        state.detail = Some(format!("{detail}。正在后台重新核验原录音"));
    }
    let _background = crate::runtime_resources::BackgroundIo::enter();
    match retry_preserved_audio(retained, thread::sleep, read) {
        Ok(()) => {
            let confirmation = match failure.preserved_phase {
                "commit_pending" => "录音文件复验通过，业务入库待核对",
                "failed" => "录音故障证据已通过复验",
                _ => "原录音和清单已通过复验",
            };
            job.state().detail = Some(format!("{confirmation}。首次核验结果为{detail}"));
            // The verifier has dropped the owner and then its lease. Only
            // reaping this finalizer will publish the new terminal phase.
            failure.preserved_phase
        }
        Err((failure, retained)) => {
            let later = match failure {
                FinalizationFailure::Verification(error) => error.to_string(),
                FinalizationFailure::Panicked => "再次核验录音时发生异常".into(),
            };
            retain_for_recovery(job, format!("{detail}。再次核验失败（{later}）"), retained);
        }
    }
}

fn queue_partial_analysis(
    job: &Job,
    database_path: PathBuf,
    submitter: Option<partial_analysis_rpc::Submitter>,
    proof: VerifiedPartialRecording,
) {
    // verify_finalization has already dropped the terminal owner and then
    // the capture lease. Neither configuration inspection nor DSP can hold them.
    let manifest = proof.manifest();
    if manifest.config_snapshot["allow_incomplete_recording_analysis"].as_bool() != Some(true) {
        return;
    }
    if !jingchen_backend::record_analysis::analysis_window_frames(
        &manifest.config_snapshot,
        manifest.sample_rate,
        manifest.durable_frames,
    )
    .is_ok_and(|range| !range.is_empty())
    {
        job.state().detail = Some("已保存部分录音，已同步音频未覆盖配置的分析窗口".into());
        return;
    }
    let proof = Arc::new(proof);
    {
        let mut state = job.state();
        if job.partial_analysis.revoked() {
            return;
        }
        state.partial_review = Some(Arc::clone(&proof));
    }
    if let Some(submitter) = submitter {
        submitter.submit(database_path, proof, Arc::clone(&job.partial_analysis));
    } else {
        job.partial_analysis
            .fail("部分录音已保存，早停分析线程不可用");
    }
}

fn retain_for_recovery(job: &Job, detail: String, owner: impl Sized) -> ! {
    job.state().handoff_abandoned = true;
    job.set_phase("recovery_pending", Some(detail));
    loop {
        // Keep the original source/lease and any in-memory samples reachable.
        // Forcing the process to exit is not a confirmed capture shutdown.
        std::hint::black_box(&owner);
        thread::park_timeout(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_dashboard_keeps_six_physical_slots_and_marks_only_the_designated_primary() {
        use jingchen_backend::capture_manifest::LegacyMetadata;
        let temp = tempfile::tempdir().unwrap();
        let ordered = vec![7, 3, 6, 2, 1, 0];
        let manifest = CaptureManifest::new(
            "run-1".into(), "audio-1".into(), temp.path().join("audio.wav"), 48_000,
            ordered.clone(), 48_000,
            LegacyMetadata { product_model: String::new(), record_date: "2026-11-20".into(), barcode: None, analyse_config: None },
            json!({"config_id": 1, "selected_channels": ordered,
                "vibration_channel_indices": [3, 2], "vibration_view_channel_index": 2}),
            json!({}), json!({}),
        ).unwrap();
        let job = Job::new("20".into(), 1, CaptureStart::Manual);
        job.state().dashboard = Some(Arc::new(FrozenDashboard::from_manifest(&manifest).unwrap()));
        let reply = job.snapshot_with_dashboard(true);
        assert_eq!(reply["dashboard_channels"], json!([
            {"source_channel":7, "kind":"acoustic", "primary_vibration":false},
            {"source_channel":3, "kind":"vibration", "primary_vibration":false},
            {"source_channel":6, "kind":"acoustic", "primary_vibration":false},
            {"source_channel":2, "kind":"vibration", "primary_vibration":true},
            {"source_channel":1, "kind":"acoustic", "primary_vibration":false},
            {"source_channel":0, "kind":"acoustic", "primary_vibration":false},
        ]));
    }

    #[test]
    fn factory_workorder_preserves_exact_legacy_fields_and_edge_identity() {
        let arm = "a1".repeat(16);
        let order = || FactoryWorkorder {
            plc_id: 7,
            sn: "  SN/零件 ".into(),
            model: " 型号.1 ".into(),
            arm_id: arm.clone(),
            sequence: 9_007_199_254_740_995,
            observed_qpc: 9_007_199_254_740_993,
            qpc_frequency: 10_000_000,
        };
        assert!(matches!(
            order().into_snapshot(Some(8)),
            Err(("INVALID_ARGUMENT", _))
        ));
        let mut invalid = order();
        invalid.qpc_frequency = 0;
        assert!(matches!(
            invalid.into_snapshot(Some(7)),
            Err(("INVALID_ARGUMENT", _))
        ));
        let snapshot = order().into_snapshot(Some(7)).unwrap();
        assert_eq!(
            snapshot,
            json!({
                "sn":"  SN/零件 ", "model":" 型号.1 ", "plc_id":7, "trigger_source":"plc",
                "factory_start_request_id":format!("plc_{arm}_7_9007199254740995"),
                "trigger_observation":{"arm_id":arm,"plc_id":"7","sequence":"9007199254740995",
                    "observed_qpc":"9007199254740993","qpc_frequency":"10000000"},
            })
        );
    }

    #[test]
    fn factory_observation_requires_retained_pcm_and_a_committed_record() {
        let mut job = Job::new("20".into(), 9_007_199_254_740_993, CaptureStart::Factory);
        job.recorded_barcode = Some("  SN1 ".into());
        let job = Arc::new(job);
        let mut controller = RecordingController {
            factory: Some(Arc::clone(&job)),
            production: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        assert!(controller.factory_observation("19").is_none());
        let initial = job.snapshot();
        assert_eq!(initial["origin"], "plc");
        assert_eq!(initial["config_id"], "9007199254740993");
        assert_eq!(initial["recorded_barcode"], "  SN1 ");
        assert!(!latch_factory_admission(&job, 1));
        job.state().phase = "capturing";
        assert!(!latch_factory_admission(&job, 0));
        assert!(!controller.factory_observation("20").unwrap().admitted);
        assert!(controller.factory_reset_permit("20").is_none());
        job.state().stop = Some(StopReason::Cleanup);
        assert!(!latch_factory_admission(&job, 1));
        assert_eq!(
            controller.factory_observation("20").unwrap().phase,
            "stopping"
        );
        job.state().stop = None;
        observe_events(
            &job,
            vec![CaptureEvent::SourceFailed {
                reason: "input lost".into(),
            }],
        );
        assert!(!latch_factory_admission(&job, 1));
        assert_eq!(
            controller.factory_observation("20").unwrap().phase,
            "stopping"
        );
        {
            let mut state = job.state();
            state.phase = "capturing";
            state.input_error = None;
        }
        assert!(latch_factory_admission(&job, 1));
        let receiving = controller.factory_observation("20").unwrap();
        assert_eq!(receiving.phase, "capturing");
        assert!(receiving.admitted);
        let permit = controller.factory_reset_permit("20").unwrap();
        assert!(permit.may_reset());
        assert!(controller.factory_reset_permit("19").is_none());
        job.state().stop = Some(StopReason::Cleanup);
        let stopping = controller.factory_observation("20").unwrap();
        assert_eq!(stopping.phase, "stopping");
        assert!(stopping.admitted);
        assert!(!permit.may_reset());
        assert!(controller.factory_reset_permit("20").is_none());
        job.state().stop = None;
        job.state().writing_error = Some("无法写入样本".into());
        assert!(!permit.may_reset());
        job.state().writing_error = None;
        {
            let mut state = job.state();
            assert_eq!(state.received_frames, 1);
            state.phase = "finalizing";
            state.audio_data_id = Some("audio_pcm".into());
        }
        let settling = controller.factory_observation("20").unwrap();
        assert!(settling.admitted);
        assert_eq!(settling.phase, "finalizing");
        assert!(settling.audio_data_id.is_none());
        assert_eq!(settling.judgment, FactoryJudgment::Pending);
        assert!(!permit.may_reset());
        job.state().phase = "record_committed";
        job.analysis.fail("判定缺失");
        controller.end_login();
        let committed = controller.factory_observation("20").unwrap();
        assert_eq!(committed.audio_data_id.as_deref(), Some("audio_pcm"));
        assert_eq!(
            committed.judgment,
            FactoryJudgment::Unavailable("判定缺失".into())
        );
    }

    #[test]
    fn factory_reset_cannot_begin_after_the_last_retained_frame() {
        let job = Arc::new(Job::new("21".into(), 1, CaptureStart::Factory));
        job.state().phase = "capturing";
        assert!(latch_factory_admission(&job, 1));
        let mut controller = RecordingController {
            factory: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        let permit = controller.factory_reset_permit("21").unwrap();
        assert!(observe_events(
            &job,
            vec![CaptureEvent::AudioReceived { id: 1, frames: 2 }]
        ));
        let observation = controller.factory_observation("21").unwrap();
        assert_eq!(observation.phase, "stopping");
        assert!(observation.admitted);
        assert!(!permit.begin_reset());
        assert!(!permit.confirm_reset());
        assert_eq!(wait_for_factory_reset(&job), Err("PLC 开始位未确认复位"));
    }

    #[test]
    fn factory_finalization_waits_for_the_one_reset_owner() {
        let job = Arc::new(Job::new("21".into(), 1, CaptureStart::Factory));
        job.state().phase = "capturing";
        assert!(latch_factory_admission(&job, 1));
        let controller = RecordingController {
            factory: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        let permit = controller.factory_reset_permit("21").unwrap();
        let competing = controller.factory_reset_permit("21").unwrap();
        assert!(permit.begin_reset());
        assert!(!permit.begin_reset());
        assert!(!competing.begin_reset());
        drop(competing);
        job.state().phase = "finalizing";

        let waiter = Arc::clone(&job);
        let (result, observed) = mpsc::channel();
        let finalize = thread::spawn(move || result.send(wait_for_factory_reset(&waiter)).unwrap());
        assert!(matches!(
            observed.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(permit.confirm_reset());
        assert_eq!(
            observed.recv_timeout(Duration::from_secs(2)).unwrap(),
            Ok(())
        );
        finalize.join().unwrap();
        drop(permit);
        assert_eq!(wait_for_factory_reset(&job), Ok(()));
    }

    #[test]
    fn dropped_or_expired_factory_reset_can_never_authorize_commit() {
        for expire in [false, true] {
            let job = Arc::new(Job::new("21".into(), 1, CaptureStart::Factory));
            job.state().phase = "capturing";
            assert!(latch_factory_admission(&job, 1));
            let controller = RecordingController {
                factory: Some(Arc::clone(&job)),
                ..RecordingController::default()
            };
            let permit = controller.factory_reset_permit("21").unwrap();
            assert!(permit.begin_reset());
            job.state().phase = "finalizing";
            if expire {
                job.state().factory_reset = FactoryReset::InFlight(Instant::now());
                assert_eq!(
                    wait_for_factory_reset(&job),
                    Err("等待 PLC 开始位复位确认超时")
                );
                assert!(!permit.confirm_reset());
            } else {
                drop(permit);
            }
            assert_eq!(
                wait_for_factory_reset(&job),
                Err("PLC 开始位复位结果不确定")
            );
        }
    }

    #[test]
    fn factory_owned_recovery_is_active_until_the_worker_has_exited() {
        let job = Arc::new(Job::new("21".into(), 1, CaptureStart::Factory));
        job.set_phase("recovery_pending", Some("录音证据尚未交接".into()));
        let (finish, wait) = mpsc::channel();
        let capture = thread::spawn(move || {
            wait.recv().unwrap();
            Some(Ok("recovery_pending"))
        });
        let finalize = thread::spawn(|| None);
        let mut controller = RecordingController {
            factory: Some(Arc::clone(&job)),
            worker: Some(RecordingWorker {
                job,
                capture,
                finalize,
            }),
            ..RecordingController::default()
        };
        let unsettled = controller.factory_observation("21").unwrap();
        assert_eq!(unsettled.phase, "stopping");
        assert_eq!(unsettled.detail.as_deref(), Some("录音证据尚未交接"));
        assert_eq!(unsettled.judgment, FactoryJudgment::Pending);
        finish.send(()).unwrap();
        controller.worker.take().unwrap().join();
        assert_eq!(
            controller.factory_observation("21").unwrap().phase,
            "recovery_pending"
        );
    }

    #[test]
    fn capture_shutdown_waits_for_the_finalizer_and_its_original_lease() {
        let resources = Arc::new(RuntimeResources::default());
        let lease = resources.begin(Work::Capture).unwrap();
        let job = Arc::new(Job::new("10".into(), 1, CaptureStart::Immediate));
        job.state().phase = "finalizing";
        let (handoff, work) = mpsc::sync_channel(1);
        let (started, wait_for_finalizer) = mpsc::channel();
        let (continue_verification, finish_verification) = mpsc::channel();
        let (verified, wait_for_verification) = mpsc::channel();
        let (allow_exit, finish_thread) = mpsc::channel();
        let finalize = thread::spawn(move || {
            let result = verify_finalization(work.recv().unwrap(), |owner: &mut String| {
                assert_eq!(owner, "original owner");
                started.send(()).unwrap();
                finish_verification.recv().unwrap();
                Ok::<_, String>("audio_durable")
            });
            verified.send(()).unwrap();
            finish_thread.recv().unwrap();
            Some(Ok(result.ok().unwrap()))
        });
        let capture = thread::spawn(move || {
            assert!(handoff
                .try_send(Finalization {
                    owner: "original owner".into(),
                    _lease: lease
                })
                .is_ok());
            None
        });
        let mut diagnostics = RecordingController {
            diagnostic: Some(Arc::clone(&job)),
            worker: Some(RecordingWorker {
                job,
                capture,
                finalize,
            }),
            ..RecordingController::default()
        };
        wait_for_finalizer
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(!diagnostics.try_shutdown(Duration::ZERO));
        assert!(matches!(
            resources.begin(Work::Storage),
            Err(("CAPTURE_BUSY", _))
        ));
        continue_verification.send(()).unwrap();
        wait_for_verification
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            diagnostics.diagnostic.as_ref().unwrap().state().phase,
            "finalizing"
        );
        assert!(!diagnostics.try_shutdown(Duration::ZERO));
        allow_exit.send(()).unwrap();
        assert!(diagnostics.try_shutdown(Duration::from_secs(2)));
        assert!(resources.begin(Work::Storage).is_ok());
        assert_eq!(
            diagnostics.diagnostic.as_ref().unwrap().state().phase,
            "audio_durable"
        );
    }

    #[test]
    fn manual_order_preserves_the_legacy_fields_and_trims_text() {
        assert_eq!(
            manual_workorder(&json!({"workorder":{
                "barcode":" SN/A  ", "product_model":"  M1", "trigger_source":"plc", "sn":"other"
            }}))
            .unwrap(),
            json!({"sn":"SN/A","model":"M1","trigger_source":"manual"})
        );
        assert_eq!(
            manual_workorder(&json!({"workorder":{}})).unwrap(),
            json!({"sn":"","model":"","trigger_source":"manual"})
        );
        assert_eq!(
            manual_workorder(&json!({"workorder":{"barcode":17}}))
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
    }

    #[test]
    fn scanned_order_keeps_the_barcode_and_cannot_accept_an_empty_scan() {
        let id = "345678901234567890123456789012ab";
        let params = json!({"workorder":{"barcode":"  SN/扫码  ", "product_model":" M-2 ",
            "trigger_source":"manual", "scan_id":"another"}, "scan_id":id});
        assert_eq!(
            scan_workorder(&params, scan_id(&params["scan_id"]).unwrap()).unwrap(),
            json!({"sn":"SN/扫码","model":"M-2","trigger_source":"scan","scan_id":id})
        );
        assert_eq!(
            scan_workorder(&json!({"workorder":{"barcode":"  "}}), id)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            scan_id(&json!(id.to_ascii_uppercase())).unwrap_err().0,
            "INVALID_ARGUMENT"
        );
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn current_scan_can_be_reconciled_and_cannot_be_launched_again() {
        let id = "baba901234567890123456789012abcd";
        let job = Arc::new(Job::new(
            "25".into(),
            9_007_199_254_740_993,
            CaptureStart::Scan(id.into()),
        ));
        job.set_phase("record_committed", None);
        let mut recording = RecordingController {
            production: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        let database = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(database.path())
            .unwrap()
            .execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY)")
            .unwrap();
        let backend = Backend {
            user: Some(("fixture".into(), "操作员".into())),
            ..Backend::new(database.path().to_path_buf())
        };
        let resources = Arc::new(RuntimeResources::default());
        let query = |recording: &mut RecordingController, scan_id: &str| {
            recording
                .call(
                    "test.capture_status",
                    &backend,
                    &json!({"scan_id":scan_id}),
                    &resources,
                    || panic!("status must not admit a capture"),
                )
                .unwrap()
        };
        let current = query(&mut recording, id);
        assert_eq!(current["job_id"], "25");
        assert_eq!(current["config_id"], "9007199254740993");
        assert_eq!(current["origin"], "scan");
        assert_eq!(current["scan_id"], id);
        assert!(recording.manual_work_active());
        assert_eq!(
            query(&mut recording, "aaba901234567890123456789012abcd"),
            json!({"job_id":null,"phase":"idle"})
        );
        recording.last_scan = recording.production.take();
        recording.production = Some(Arc::new(Job::new("26".into(), 2, CaptureStart::Factory)));
        assert_eq!(query(&mut recording, id)["job_id"], "25");
        assert_eq!(
            recording
                .start_scan(
                    &backend,
                    &json!({"scan_id":id}),
                    &resources,
                    |_, _| panic!("scan already accepted"),
                    || panic!("scan already accepted")
                )
                .unwrap_err()
                .0,
            "SCAN_ALREADY_ACCEPTED"
        );
        recording.end_login();
        assert_eq!(
            query(&mut recording, id),
            json!({"job_id":null,"phase":"idle"})
        );
    }

    #[test]
    fn manual_and_diagnostic_job_ids_cannot_control_each_other() {
        let mut controller = RecordingController {
            diagnostic: Some(Arc::new(Job::new(
                "1".into(),
                1,
                CaptureStart::FirstSourceFrame,
            ))),
            production: Some(Arc::new(Job::new("2".into(), 1, CaptureStart::Manual))),
            ..RecordingController::default()
        };
        assert!(controller.selected(&json!({"job_id":"1"}), true).is_err());
        assert!(controller.selected(&json!({"job_id":"2"}), false).is_err());
        assert!(controller.selected(&json!({"job_id":"2"}), true).is_ok());
        controller.end_login();
        assert!(controller.selected(&json!({"job_id":"2"}), true).is_err());
    }

    #[test]
    fn recorded_review_requires_the_exact_committed_job_and_shares_its_lifetime() {
        let job = Arc::new(Job::new(
            "2".into(),
            9_007_199_254_740_993,
            CaptureStart::Manual,
        ));
        let mut controller = RecordingController {
            production: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        let expected = json!({"job_id":"2","audio_data_id":"audio_fixture"});
        job.state().phase = "partial";
        assert!(matches!(
            controller.review_target(&expected),
            Err(("REVIEW_NOT_READY", _))
        ));
        {
            let mut state = job.state();
            state.phase = "record_committed";
            state.audio_data_id = Some("audio_fixture".into());
            state.request_id = Some("request_fixture".into());
        }
        for params in [
            json!({"job_id":"1","audio_data_id":"audio_fixture"}),
            json!({"job_id":"2","audio_data_id":"another_record"}),
        ] {
            assert!(matches!(
                controller.review_target(&params),
                Err(("CAPTURE_NOT_FOUND", _))
            ));
        }
        let target = controller.review_target(&expected).unwrap();
        assert_eq!(target.config_id, 9_007_199_254_740_993);
        assert_eq!(target.request_id, "request_fixture");
        assert!(!target.cancelled.load(Ordering::Acquire));
        controller.end_login();
        assert!(target.cancelled.load(Ordering::Acquire));
        assert!(controller.review_target(&expected).is_err());
    }

    #[test]
    fn interim_checkpoint_reports_at_least_as_many_received_as_durable_frames() {
        let job = Job::new("3".into(), 1, CaptureStart::Manual);
        assert!(!observe_events(
            &job,
            vec![CaptureEvent::JournaledProgress {
                id: 1,
                frames: 96_000,
                manifest_path: "example.capture.json".into(),
            }]
        ));
        assert_eq!(job.snapshot()["received_frames"], "96000");
        assert_eq!(job.snapshot()["durable_frames"], "96000");
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn live_current_updates_without_an_audio_snapshot_and_ends_with_capture() {
        let resources = Arc::new(RuntimeResources::default());
        let backend = Backend {
            user: Some(("fixture".into(), "操作员".into())),
            ..Backend::new("unused.sqlite".into())
        };
        let job = Arc::new(Job::new("3".into(), 1, CaptureStart::Manual));
        job.state().phase = "capturing";
        let mut controller = RecordingController {
            production: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        let mut read = || {
            controller
                .call(
                    "test.live_preview",
                    &backend,
                    &json!({"job_id":"3","after":"7"}),
                    &resources,
                    || panic!("preview status must not start capture"),
                )
                .unwrap()
        };
        let initial = read();
        assert_eq!(initial["phase"], "capturing");
        assert!(initial["snapshot"].is_null());
        assert_eq!(initial.get("current"), Some(&Value::Null));

        assert!(!job.current.start(Err("电流表未连接".into()), None));
        let changed = read();
        assert_eq!(changed["revision"], initial["revision"]);
        assert!(changed["snapshot"].is_null());
        assert_eq!(changed["current"]["detail"], "电流表未连接");

        job.preview.finish();
        let unavailable = read();
        assert_eq!(unavailable["phase"], "unavailable");
        assert_eq!(unavailable["current"], changed["current"]);

        job.state().input_error = Some("音频输入终止".into());
        let ended = read();
        assert_eq!(ended["phase"], "ended");
        assert!(ended.get("current").is_none());
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn a_committed_job_exposes_current_while_analysis_is_queued() {
        let resources = Arc::new(RuntimeResources::default());
        let backend = Backend {
            user: Some(("fixture".into(), "操作员".into())),
            ..Backend::new("unused.sqlite".into())
        };
        let job = Arc::new(Job::new("3".into(), 1, CaptureStart::Manual));
        assert!(!job.current.start(Err("电流表未连接".into()), None));
        job.current.seal(100);
        {
            let mut state = job.state();
            state.phase = "record_committed";
            state.audio_data_id = Some("audio_fixture".into());
        }
        let mut controller = RecordingController {
            production: Some(job),
            ..RecordingController::default()
        };
        let status = controller
            .call(
                "test.analysis_status",
                &backend,
                &json!({"job_id":"3"}),
                &resources,
                || panic!("analysis status must not start capture"),
            )
            .unwrap();
        assert_eq!(status["phase"], "queued");
        assert_eq!(status["current"]["phase"], "unavailable");
        assert_eq!(status["current"]["detail"], "电流表未连接");
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn analysis_status_belongs_to_the_committed_recording_and_current_session() {
        let resources = Arc::new(RuntimeResources::default());
        let before_capture = || panic!("query must not prepare to acquire the audio device");
        let backend = Backend {
            user: Some(("fixture".into(), "操作员".into())),
            ..Backend::new("unused.sqlite".into())
        };
        let job = Arc::new(Job::new(
            "3".into(),
            9_007_199_254_740_993,
            CaptureStart::Manual,
        ));
        let mut controller = RecordingController {
            production: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        let args = json!({"job_id":"3"});
        assert_eq!(
            controller
                .call(
                    "test.analysis_status",
                    &backend,
                    &args,
                    &resources,
                    before_capture
                )
                .unwrap_err()
                .0,
            "ANALYSIS_NOT_READY"
        );
        {
            let mut state = job.state();
            state.phase = "record_committed";
            state.audio_data_id = Some("audio_test".into());
            state.request_id = Some("request_test".into());
        }
        assert!(matches!(
            controller.judgment_target(&backend, &args, false),
            Err(("JUDGMENT_NOT_READY", _))
        ));
        job.analysis.fail("analysis failed");
        assert_eq!(
            controller
                .call(
                    "test.analysis_status",
                    &backend,
                    &args,
                    &resources,
                    before_capture
                )
                .unwrap(),
            json!({"job_id":"3","audio_data_id":"audio_test","config_id":"9007199254740993","phase":"failed","detail":"analysis failed"})
        );
        assert_eq!(job.snapshot()["phase"], "record_committed");
        let target = controller
            .judgment_target(&backend, &json!({"job_id":"3","label":"NG"}), true)
            .unwrap();
        assert_eq!(target.audio_data_id, "audio_test");
        assert!(matches!(target.label, Some(JudgmentLabel::Ng)));
        assert!(matches!(
            controller.judgment_target(&backend, &json!({"job_id":"3","label":"other"}), true),
            Err(("INVALID_ARGUMENT", _))
        ));
        controller.end_login();
        assert!(matches!(
            controller.judgment_target(&backend, &args, false),
            Err(("CAPTURE_NOT_FOUND", _))
        ));
        assert_eq!(
            controller
                .call(
                    "test.analysis_status",
                    &backend,
                    &args,
                    &resources,
                    before_capture
                )
                .unwrap_err()
                .0,
            "CAPTURE_NOT_FOUND"
        );
    }

    #[test]
    fn stopped_prefix_requires_an_operator_and_clean_terminal_source() {
        let clean = SourceRecoveryStatus {
            source_quiescent: Some(true),
            pending_start: None,
            first_unprojected_sample: None,
            first_software_rejected_sample: None,
            backend_faults: 0,
            input_fault: None,
        };
        let prepare = |start| {
            let job = Job::new("stopping-fixture".into(), 1, start);
            {
                let mut state = job.state();
                state.phase = "capturing";
                state.received_frames = 14_400;
                state.durable_frames = 14_400;
                state.source_boundary = Some(clean);
            }
            job
        };
        let manual = prepare(CaptureStart::Manual);
        assert!(!manual.can_review_stopped_prefix(&manual.state()));
        manual.request_stop(StopReason::Operator);
        assert!(manual.can_review_stopped_prefix(&manual.state()));
        manual.state().durable_frames -= 1;
        assert!(!manual.can_review_stopped_prefix(&manual.state()));
        manual.state().durable_frames += 1;
        manual.state().input_error = Some("input fault".into());
        assert!(!manual.can_review_stopped_prefix(&manual.state()));
        manual.state().input_error = None;
        manual.state().source_boundary = Some(SourceRecoveryStatus {
            backend_faults: 1,
            ..clean
        });
        assert!(!manual.can_review_stopped_prefix(&manual.state()));
        manual.state().source_boundary = Some(SourceRecoveryStatus {
            first_software_rejected_sample: Some(14_401),
            ..clean
        });
        assert!(!manual.can_review_stopped_prefix(&manual.state()));
        manual.state().source_boundary = Some(clean);
        manual.request_stop(StopReason::Cleanup);
        manual.request_stop(StopReason::Operator);
        assert!(!manual.can_review_stopped_prefix(&manual.state()));

        let scanned = prepare(CaptureStart::Scan("fixture-scan".into()));
        scanned.request_stop(StopReason::Operator);
        assert!(scanned.can_review_stopped_prefix(&scanned.state()));
        let factory = prepare(CaptureStart::Factory);
        factory.request_stop(StopReason::Operator);
        factory.state().admitted = true;
        assert!(!factory.can_review_stopped_prefix(&factory.state()));
        factory.state().factory_reset = FactoryReset::Confirmed;
        assert!(factory.can_review_stopped_prefix(&factory.state()));
        let diagnostic = prepare(CaptureStart::Immediate);
        diagnostic.request_stop(StopReason::Operator);
        assert!(!diagnostic.can_review_stopped_prefix(&diagnostic.state()));
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn partial_analysis_status_requires_the_exact_request_and_retires_on_login_change() {
        let resources = Arc::new(RuntimeResources::default());
        let backend = Backend {
            user: Some(("fixture".into(), "操作员".into())),
            ..Backend::new("unused.sqlite".into())
        };
        let job = Arc::new(Job::new(
            "55".into(),
            9_007_199_254_740_993,
            CaptureStart::Factory,
        ));
        {
            let mut state = job.state();
            state.phase = "partial";
            state.audio_data_id = Some("reserved_id".into());
            state.request_id = Some("stopped_request".into());
        }
        let mut controller = RecordingController {
            production: Some(Arc::clone(&job)),
            ..RecordingController::default()
        };
        let args = json!({"job_id":"55","request_id":"stopped_request"});
        let read = |controller: &mut RecordingController, params: &Value| {
            controller.partial_analysis_target(&backend, params)?.read()
        };
        assert_eq!(
            read(&mut controller, &args).unwrap_err().0,
            "PARTIAL_ANALYSIS_NOT_READY",
        );
        job.partial_analysis
            .fail("部分录音已保存，早停分析线程不可用");
        let target = controller.partial_analysis_target(&backend, &args).unwrap();
        let status = target.read().unwrap();
        assert_eq!(
            status,
            json!({"job_id":"55","request_id":"stopped_request",
            "config_id":"9007199254740993","phase":"failed","detail":"部分录音已保存，早停分析线程不可用"})
        );
        assert_eq!(job.snapshot()["partial_analysis"], "failed");
        assert!(job.snapshot()["audio_data_id"].is_null());
        assert_eq!(
            read(
                &mut controller,
                &json!({"job_id":"55","request_id":"different"})
            )
            .unwrap_err()
            .0,
            "PARTIAL_ANALYSIS_NOT_READY",
        );
        assert_eq!(
            controller
                .call("test.analysis_status", &backend, &args, &resources, || {
                    panic!("status cannot reserve capture")
                })
                .unwrap_err()
                .0,
            "ANALYSIS_NOT_READY",
        );
        assert!(matches!(
            controller.judgment_target(&backend, &args, true),
            Err(("JUDGMENT_NOT_READY", _))
        ));
        controller.end_login();
        assert!(job.snapshot().get("partial_analysis").is_none());
        assert_eq!(
            read(&mut controller, &args).unwrap_err().0,
            "PARTIAL_ANALYSIS_NOT_READY",
        );
        assert!(target.revalidate().is_err() && target.read().is_err());
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn manual_start_validates_the_workorder_before_requesting_audio_ownership() {
        let resources = Arc::new(RuntimeResources::default());
        let backend = Backend {
            user: Some(("fixture".into(), "操作员".into())),
            ..Backend::new("unused.sqlite".into())
        };
        let mut controller = RecordingController::default();
        let audio_releasing = || Err(("PLAYBACK_STOPPING", "output stream is closing".into()));
        for (workorder, expected) in [
            (json!({"barcode": 123}), "INVALID_ARGUMENT"),
            (json!({"barcode": "fixture"}), "PLAYBACK_STOPPING"),
        ] {
            let error = controller
                .call(
                    "test.start_manual",
                    &backend,
                    &json!({"config_id": "1", "workorder": workorder}),
                    &resources,
                    audio_releasing,
                )
                .unwrap_err();
            assert_eq!(error.0, expected);
            assert!(controller.worker.is_none());
            assert!(!resources.capture_active());
        }
    }

    #[test]
    fn verification_failure_or_panic_retains_the_owner_and_lease() {
        for panics in [false, true] {
            let resources = Arc::new(RuntimeResources::default());
            let lease = resources.begin(Work::Capture).unwrap();
            let work = Finalization {
                owner: vec![12, 34],
                _lease: lease,
            };
            let (failure, retained) =
                verify_finalization(work, |_| -> Result<&'static str, String> {
                    assert!(!panics, "injected verifier panic");
                    Err("digest mismatch".into())
                })
                .unwrap_err();
            match failure {
                FinalizationFailure::Panicked => assert!(panics),
                FinalizationFailure::Verification(detail) => {
                    assert!(!panics);
                    assert_eq!(detail, "digest mismatch");
                }
            }
            assert_eq!(retained.owner, [12, 34]);
            assert!(matches!(
                resources.begin(Work::Storage),
                Err(("CAPTURE_BUSY", _))
            ));
            drop(retained);
            assert!(resources.begin(Work::Storage).is_ok());
        }
    }

    #[test]
    fn blocked_terminal_reads_retry_on_the_same_owner_until_a_verified_release() {
        let resources = Arc::new(RuntimeResources::default());
        let lease = resources.begin(Work::Capture).unwrap();
        let mut waits = Vec::new();
        let mut attempts = 0;
        let work = Finalization { owner: vec![12, 34], _lease: lease };
        let result = retry_preserved_audio(
            work,
            |delay| waits.push(delay),
            |owner| {
                assert!(resources.capture_active());
                assert_eq!(owner.as_slice(), [12, 34]);
                attempts += 1;
                if attempts == 2 {
                    return Err(ManifestError::DatabaseReadBlocked("held by another connection".into()));
                }
                if attempts <= 8 {
                    return Err(ManifestError::ReadBlocked { os_code: 33, detail: "locked frame".into() });
                }
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(attempts, 9);
        assert_eq!(waits[0], INITIAL_VERIFICATION_RETRY);
        assert_eq!(waits[1], INITIAL_VERIFICATION_RETRY * 2);
        assert_eq!(waits[8], MAX_VERIFICATION_RETRY);
        assert!(resources.begin(Work::Storage).is_ok());
    }

    #[test]
    fn a_failed_reread_or_panic_never_releases_the_terminal_owner() {
        for panics in [false, true] {
            let resources = Arc::new(RuntimeResources::default());
            let lease = resources.begin(Work::Capture).unwrap();
            let work = Finalization { owner: vec![12, 34], _lease: lease };
            let mut attempts = 0;
            let result = retry_preserved_audio(work, |_| {}, |_| {
                attempts += 1;
                assert!(!panics, "injected reread panic");
                Err(ManifestError::Conflict("the pinned evidence differs".into()))
            });
            let (failure, retained) = result.err().expect("unverified owner remains held");
            match failure {
                FinalizationFailure::Panicked => assert!(panics),
                FinalizationFailure::Verification(ManifestError::Conflict(_)) => assert!(!panics),
                other => panic!("unexpected failure {other:?}"),
            }
            assert_eq!(attempts, 1);
            assert_eq!(retained.owner, [12, 34]);
            assert!(resources.capture_active());
        }
    }

    #[test]
    fn preservation_alone_never_returns_a_business_commit() {
        assert_eq!(preserved_terminal_phase(true, true, true, false), "commit_pending");
        assert_eq!(preserved_terminal_phase(false, true, true, false), "audio_durable");
        assert_eq!(preserved_terminal_phase(true, false, true, true), "partial");
        assert_eq!(preserved_terminal_phase(true, false, false, true), "stopped");
        assert_eq!(preserved_terminal_phase(true, false, false, false), "failed");
    }

    #[test]
    fn trigger_is_queued_with_the_original_instant_once_and_stop_wins() {
        let job = Job::new("7".into(), 1, CaptureStart::Immediate);
        let observed = Instant::now();
        assert_eq!(
            job.queue_trigger(observed, None).unwrap_err().0,
            "CAPTURE_NOT_ARMED"
        );
        job.state().phase = "armed";
        assert_eq!(
            job.queue_trigger(observed, None).unwrap(),
            json!({"queued":true})
        );
        assert_eq!(job.state().trigger, Some(TriggerEvent::Immediate(observed)));
        assert_eq!(
            job.queue_trigger(Instant::now(), None).unwrap_err().0,
            "CAPTURE_NOT_ARMED"
        );
        let mut state = job.state();
        state.phase = "armed";
        state.stop = Some(StopReason::Cleanup);
        drop(state);
        assert!(job.queue_trigger(Instant::now(), None).is_err());
    }

    #[test]
    fn a_pretrigger_observation_keeps_the_source_generation_and_clock_pair() {
        let job = Job::new(
            "9".into(),
            1,
            CaptureStart::Pretrigger(QpcClock::new().unwrap()),
        );
        job.state().phase = "armed";
        let at = Instant::now();
        let qpc = job.start.clock().unwrap().stamp().unwrap();
        assert!(job.queue_trigger(at, Some((qpc, Duration::ZERO))).is_err());
        job.state().generation = Some(41);
        job.state().sample_rate = Some(48_000);
        assert_eq!(
            job.queue_trigger(at, Some((qpc, Duration::from_millis(1))))
                .unwrap_err()
                .0,
            "CAPTURE_CLOCK_ERROR"
        );
        job.queue_trigger(at, Some((qpc, Duration::from_micros(1))))
            .unwrap();
        let Some(TriggerEvent::Pretrigger(event)) = job.state().trigger else {
            panic!("pretrigger must preserve the complete observation");
        };
        assert_eq!(event.observed_at, at);
        assert_eq!(
            event.trigger,
            GenerationTrigger {
                generation: 41,
                qpc
            }
        );
    }

    #[test]
    fn source_and_writer_failures_are_reported_separately() {
        let job = Job::new("8".into(), 1, CaptureStart::Immediate);
        assert!(observe_events(
            &job,
            vec![
                CaptureEvent::SourceFailed {
                    reason: "input gap".into()
                },
                CaptureEvent::StoreFailed {
                    id: 1,
                    error: jingchen_backend::wav_store::WavError {
                        path: None,
                        message: "write failed".into(),
                    }
                },
            ]
        ));
        let snapshot = job.snapshot();
        assert_eq!(snapshot["detail"], "input gap");
        assert_eq!(snapshot["input_error"], "input gap");
        assert_eq!(snapshot["writing_error"], "write failed");
    }
}
