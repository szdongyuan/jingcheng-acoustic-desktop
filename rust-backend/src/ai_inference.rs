//! Run an explicitly enabled local toolchain against an already committed WAV.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::ops::Range;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jingchen_backend::capture_manifest::{
    CaptureManifest, CommittedJudgment, JudgmentLabel, ManifestError, ManifestPhase, ManifestStore,
};
use jingchen_backend::record_analysis::{
    analysis_window_frames, CheckStatus, VerifiedCommittedRecording,
};
use rusqlite::{named_params, params, Transaction};
use serde::Serialize;
use serde_json::{json, Value};

use crate::ai_runtime::{CommandSpec, ExecutionMode, Supervisor};

const RAW_RESPONSE_LIMIT: usize = 256 * 1024;

#[derive(Clone, Serialize)]
pub(crate) struct Review {
    pub(crate) module_status: &'static str,
    ai_label: Option<String>,
    pub(crate) score: Option<f64>,
    summary: Option<String>,
    pub(crate) detail: Option<String>,
}

impl Review {
    pub(crate) fn state(module_status: &'static str, detail: Option<String>) -> Self {
        Self {
            module_status,
            ai_label: None,
            score: None,
            summary: None,
            detail,
        }
    }
}

#[derive(PartialEq, Eq, Serialize)]
struct Window {
    window_overridden: bool,
    default_window_offset_ms: u64,
    default_window_duration_ms: u64,
    final_window_offset_ms: u64,
    final_window_duration_ms: u64,
    start_frame: u64,
    end_frame: u64,
}

impl Window {
    fn configured(manifest: &CaptureManifest, frames: Range<u64>) -> Self {
        // This is the configured production window. Preserve the legacy
        // millisecond values alongside the actual frame interval. Converting
        // the floored frame back to ms can move a 44.1 kHz window earlier.
        let offset_ms = manifest.config_snapshot["analysis_window_offset_ms"]
            .as_f64()
            .unwrap_or(0.0) as u64;
        let duration_ms = (manifest.config_snapshot["analysis_duration"]
            .as_f64()
            .unwrap_or(0.0)
            * 1000.0) as u64;
        Self {
            window_overridden: false,
            default_window_offset_ms: offset_ms,
            default_window_duration_ms: duration_ms,
            final_window_offset_ms: offset_ms,
            final_window_duration_ms: duration_ms,
            start_frame: frames.start,
            end_frame: frames.end,
        }
    }

    fn from_review(manifest: &CaptureManifest, frames: Range<u64>) -> Result<Self, String> {
        if manifest.phase != ManifestPhase::MetadataCommitted
            || !manifest.audio_complete
            || !manifest.header_durable
            || manifest
                .payload_digest
                .is_none_or(|digest| digest.frames != manifest.durable_frames)
            || manifest.sample_rate == 0
            || manifest.source_channels.is_empty()
            || manifest.judgment_ai_required != Some(true)
        {
            return Err("当前录音缺少已入库且需要 AI 的冻结证据".into());
        }
        if frames.is_empty() || frames.end > manifest.durable_frames {
            return Err("AI 复核窗超出已保存录音或没有有效样本".into());
        }
        let configured = analysis_window_frames(
            &manifest.config_snapshot,
            manifest.sample_rate,
            manifest.durable_frames,
        )
        .map_err(|error| format!("无法核对原录音的默认分析窗：{error}"))?;
        let mut window = Self::configured(manifest, frames.clone());
        if frames != configured {
            // Legacy tools can consume the integer-ms envelope. Frame-aware
            // tools should use the exact half-open interval on the WAV clock.
            let rate = u128::from(manifest.sample_rate);
            let start_ms = u128::from(frames.start) * 1000 / rate;
            let end_ms = (u128::from(frames.end) * 1000).div_ceil(rate);
            if end_ms > i64::MAX as u128 {
                return Err("AI 复核窗无法表示为有效的毫秒范围".into());
            }
            window.window_overridden = true;
            window.final_window_offset_ms = start_ms as u64;
            window.final_window_duration_ms = (end_ms - start_ms) as u64;
        }
        Ok(window)
    }
}

pub(crate) struct Trial {
    request_id: String,
    toolchain_id: String,
    recording_id: String,
    test_run_id: String,
    started: f64,
    finished: f64,
    duration_ms: Option<i64>,
    exit_code: Option<i32>,
    stdout: Option<String>,
    stderr: Option<String>,
    error: Option<String>,
    name: Option<String>,
    version: Option<String>,
    work_dir: Option<PathBuf>,
    window: Window,
    review_manifest: Option<Box<CaptureManifest>>,
    parsed: Option<Output>,
    pub(crate) review: Review,
    pub(crate) check: CheckStatus,
}

struct Output {
    // The reported raw label is retained in `raw`; this is the decision label.
    label: Option<String>,
    module_status: &'static str,
    score: Option<f64>,
    confidence: Option<f64>,
    summary: Option<String>,
    name: Option<String>,
    version: Option<String>,
    raw: String,
    extra: String,
    artifacts: String,
    check: CheckStatus,
}

impl Trial {
    fn new(manifest: &CaptureManifest, window: Window, for_review: bool) -> Result<Self, String> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| "无法生成 AI 执行编号".to_owned())?;
        let started = wall_seconds();
        Ok(Self {
            request_id: format!("{:032x}", u128::from_le_bytes(random)),
            toolchain_id: manifest
                .frozen_ai_tool
                .as_ref()
                .map(|tool| tool.toolchain_id.clone())
                .unwrap_or_default(),
            recording_id: manifest.audio_data_id.clone(),
            test_run_id: manifest.run_id.clone(),
            started,
            finished: started,
            duration_ms: None,
            exit_code: None,
            stdout: None,
            stderr: None,
            error: None,
            name: None,
            version: None,
            work_dir: None,
            window,
            review_manifest: for_review.then(|| Box::new(manifest.clone())),
            parsed: None,
            review: Review::state("preflight_error", None),
            check: CheckStatus::Unavailable,
        })
    }

    fn fail(&mut self, status: &'static str, detail: &'static str, error: impl Into<String>) {
        self.review = Review::state(status, Some(detail.into()));
        self.error = Some(error.into());
    }

    fn accept_output(&mut self, parsed: Output) {
        self.check = parsed.check;
        if parsed.module_status == "missing_score" {
            self.error = Some("AI score must be a finite number between 0 and 1 for decision_threshold override".into());
        }
        self.review = Review {
            module_status: parsed.module_status,
            ai_label: parsed.label.clone(),
            score: parsed.score,
            summary: parsed.summary.clone(),
            detail: if parsed.module_status == "missing_score" {
                Some("已配置 AI 判定阈值，但分数缺失或不在 0 到 1 之间".into())
            } else {
                match (parsed.score, parsed.check) {
                    (None, CheckStatus::Unavailable) => Some("AI 回执未提供分数或可用于判定的标签".into()),
                    (None, _) => Some("AI 回执未提供分数，已使用标签判定".into()),
                    (_, CheckStatus::Unavailable) => Some("AI 回执缺少可用的判定结果".into()),
                    _ => None,
                }
            },
        };
        self.parsed = Some(parsed);
    }

    fn matches_recording(&self, manifest: &CaptureManifest) -> bool {
        self.recording_id == manifest.audio_data_id && self.test_run_id == manifest.run_id
    }

    pub(crate) fn persist(
        &self,
        database_path: &Path,
        capture_request: &str,
        original: &CaptureManifest,
        label: Option<JudgmentLabel>,
    ) -> Result<CommittedJudgment, ManifestError> {
        if self.review_manifest.is_some() || !self.matches_recording(original) {
            return Err(ManifestError::Conflict(
                "AI execution is not authorized to update this recording's judgment".into(),
            ));
        }
        ManifestStore::write_committed_ai_analysis(
            database_path,
            capture_request,
            &original.audio_data_id,
            label,
            |tx, manifest| {
                if manifest.run_id != original.run_id
                    || manifest.frozen_ai_tool != original.frozen_ai_tool
                {
                    return Err(ManifestError::Conflict(
                        "AI execution belongs to another recording or toolchain".into(),
                    ));
                }
                self.insert(tx, manifest)
            },
        )
    }

    /// Save only this execution receipt. The review worker holds the original
    /// digest-verified WAV throughout execution and this short transaction.
    pub(crate) fn persist_review(
        &self,
        database_path: &Path,
        capture_request: &str,
        original: &CaptureManifest,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<CommittedJudgment, ManifestError> {
        if cancelled() {
            return Err(ManifestError::Cancelled);
        }
        let witness = self.review_manifest.as_deref().ok_or_else(|| {
            ManifestError::Conflict("AI execution was not started as a recording review".into())
        })?;
        if original != witness
            || original.frozen_ai_tool.is_none()
            || Window::from_review(original, self.window.start_frame..self.window.end_frame)
                .map_err(ManifestError::Invalid)?
                != self.window
        {
            return Err(ManifestError::Conflict(
                "AI review belongs to another archived recording or frame window".into(),
            ));
        }
        self.persist_receipt(database_path, capture_request, original, cancelled)
    }

    pub(crate) fn persist_configured_receipt(
        &self,
        database_path: &Path,
        capture_request: &str,
        recording: &VerifiedCommittedRecording,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<CommittedJudgment, ManifestError> {
        let original = recording.manifest();
        if !self.matches_recording(original)
            || self.review_manifest.is_some()
            || Window::configured(original, recording.configured_frames()) != self.window
        {
            return Err(ManifestError::Conflict(
                "AI execution does not match the configured recording window".into(),
            ));
        }
        self.persist_receipt(database_path, capture_request, original, cancelled)
    }

    fn persist_receipt(
        &self,
        database_path: &Path,
        capture_request: &str,
        original: &CaptureManifest,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<CommittedJudgment, ManifestError> {
        ManifestStore::write_committed_ai_receipt(
            database_path,
            capture_request,
            &original.audio_data_id,
            cancelled,
            |tx, manifest| {
                if manifest != original {
                    return Err(ManifestError::Conflict(
                        "archived recording changed before saving the AI receipt".into(),
                    ));
                }
                self.insert(tx, manifest)
            },
        )
    }

    /// If a new capture or session takes priority, retain a scoped receipt in
    /// the already allocated run folder without contending for SQLite.
    pub(crate) fn retain_pending(&self, capture_request: &str, reason: &'static str) {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        let Some(directory) = &self.work_dir else {
            return;
        };
        if !fs::symlink_metadata(directory).is_ok_and(|metadata| {
            metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        }) {
            return;
        }
        let saved = OpenOptions::new().write(true).create_new(true).open(directory.join("pending-receipt.json"))
            .and_then(|mut file| {
                serde_json::to_writer(&mut file, &json!({"recording_request_id":capture_request,
                    "request_id":self.request_id,"toolchain_id":self.toolchain_id,"module_status":self.review.module_status,
                    "reason":reason})).map_err(std::io::Error::other)?;
                file.sync_data()
            });
        if saved.is_err() {
            eprintln!("AI 执行凭证待核对，保留本次工作目录");
        }
    }

    fn insert(
        &self,
        tx: &Transaction<'_>,
        manifest: &CaptureManifest,
    ) -> Result<(), ManifestError> {
        let config_id = config_id(manifest).map_err(ManifestError::Invalid)?;
        let before = tx.total_changes();
        let previous = tx
            .execute(
                "UPDATE OR ABORT main.ai_execution_table SET is_current_effective=0
             WHERE test_run_id=?1 COLLATE BINARY AND is_current_effective=1",
                params![manifest.run_id],
            )
            .map_err(audit_error)?;
        let name = self
            .parsed
            .as_ref()
            .and_then(|output| output.name.as_deref())
            .or(self.name.as_deref());
        let version = self
            .parsed
            .as_ref()
            .and_then(|output| output.version.as_deref())
            .or(self.version.as_deref());
        let request_path = self.artifact_path("request.json");
        let response_path = self.artifact_path("response.json");
        let artifacts_dir = self.artifact_path("artifacts");
        let output = self.parsed.as_ref();
        let inserted = tx.execute(
            "INSERT OR ABORT INTO main.ai_execution_table (
                request_id,test_run_id,config_id,toolchain_id,module_status,started_time,finished_time,
                duration_ms,exit_code,error_summary,stdout_excerpt,stderr_excerpt,toolchain_name,toolchain_version,
                protocol_version,window_overridden,default_window_offset_ms,default_window_duration_ms,
                final_window_offset_ms,final_window_duration_ms,is_current_effective,ai_label,score,summary,confidence,
                extra_json,artifacts_json,raw_response_json,request_json_path,response_json_path,artifacts_dir
            ) VALUES (
                :request,:run,:config,:tool,:status,strftime('%Y-%m-%dT%H:%M:%f',:start,'unixepoch','+8 hours') || '+08:00',
                strftime('%Y-%m-%dT%H:%M:%f',:finish,'unixepoch','+8 hours') || '+08:00',
                :duration,:exit,:error,:stdout,:stderr,:name,:version,1,:override,:default_offset,:default_duration,
                :final_offset,:final_duration,:effective,:label,:score,:summary,:confidence,:extra,:artifacts,:raw,
                :request_path,:response_path,:artifacts_dir
            )",
            named_params! {
                ":request": self.request_id, ":run": manifest.run_id, ":config": config_id, ":tool": self.toolchain_id,
                ":status": self.review.module_status, ":start": self.started, ":finish": self.finished,
                ":duration": self.duration_ms, ":exit": self.exit_code, ":error": self.error,
                ":stdout": self.stdout, ":stderr": self.stderr, ":name": name, ":version": version,
                ":override": self.window.window_overridden, ":default_offset": self.window.default_window_offset_ms,
                ":default_duration": self.window.default_window_duration_ms, ":final_offset": self.window.final_window_offset_ms,
                ":final_duration": self.window.final_window_duration_ms, ":effective": output.is_some_and(|value| value.module_status == "success"),
                ":label": self.review.ai_label, ":score": self.review.score, ":summary": self.review.summary,
                ":confidence": output.and_then(|output| output.confidence), ":extra": output.map(|output| &output.extra),
                ":artifacts": output.map(|output| &output.artifacts), ":raw": output.map(|output| &output.raw),
                ":request_path": request_path, ":response_path": response_path, ":artifacts_dir": artifacts_dir,
            },
        ).map_err(audit_error)?;
        if inserted != 1 || tx.total_changes().checked_sub(before) != Some(previous as u64 + 1) {
            return Err(ManifestError::Conflict(
                "AI receipt write affected unexpected rows".into(),
            ));
        }
        Ok(())
    }

    fn artifact_path(&self, leaf: &str) -> Option<String> {
        let path = self.work_dir.as_ref()?.join(leaf);
        path.to_str().map(str::to_owned)
    }
}

fn audit_error(error: rusqlite::Error) -> ManifestError {
    ManifestError::Conflict(format!("无法保存 AI 执行凭证：{error}"))
}

pub(crate) fn execute(
    supervisor: &mut Supervisor,
    database_path: &Path,
    runs_root: &Path,
    recording: &VerifiedCommittedRecording,
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<Trial, String> {
    let manifest = recording.manifest();
    if manifest.judgment_ai_required != Some(true) {
        return Err("录音未要求执行 AI".into());
    }
    let window = Window::configured(manifest, recording.configured_frames());
    let trial = Trial::new(manifest, window, false)?;
    run_trial(
        supervisor,
        database_path,
        runs_root,
        manifest,
        trial,
        cancelled,
    )
}

/// Re-run the frozen tool against the held, original WAV at exact source frames.
/// The caller must keep its verified read handle alive until receipt publication.
pub(crate) fn execute_review(
    supervisor: &mut Supervisor,
    database_path: &Path,
    runs_root: &Path,
    manifest: &CaptureManifest,
    frames: Range<u64>,
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<Trial, String> {
    let window = Window::from_review(manifest, frames)?;
    let trial = Trial::new(manifest, window, true)?;
    run_trial(
        supervisor,
        database_path,
        runs_root,
        manifest,
        trial,
        cancelled,
    )
}

fn run_trial(
    supervisor: &mut Supervisor,
    database_path: &Path,
    runs_root: &Path,
    manifest: &CaptureManifest,
    mut trial: Trial,
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<Trial, String> {
    let outcome = (|| -> Result<(), String> {
        if cancelled() {
            if trial.review_manifest.is_some() {
                return Err("复核已取消".into());
            }
            trial.fail(
                "cancelled",
                "AI 推理已让位",
                "AI task cancelled before launch",
            );
            return Ok(());
        }
        let frozen = manifest
            .frozen_ai_tool
            .as_ref()
            .ok_or("录音未冻结可用的本机 AI 工具链")?;
        let tool = {
            let conn = crate::database::open_device_settings(database_path, true)?;
            crate::ai_settings::load_frozen(&conn, frozen)?
        };
        let mode = match tool.execution_mode.as_str() {
            "oneshot_process" => ExecutionMode::Oneshot,
            "resident_process" => ExecutionMode::Resident,
            _ => return Err("已保存的 AI 进程模式不受支持".into()),
        };
        let request = request_payload(&trial, manifest, &tool.params)?;
        fs::create_dir_all(runs_root).map_err(|error| error.to_string())?;
        let work_dir = runs_root
            .canonicalize()
            .map_err(|error| error.to_string())?
            .join(&trial.request_id);
        fs::create_dir(&work_dir).map_err(|error| error.to_string())?;
        trial.work_dir = Some(work_dir.clone());
        trial.name = Some(tool.display_name);
        trial.version = Some(tool.version);
        let resident = matches!(mode, ExecutionMode::Resident);
        let command = CommandSpec {
            entrypoint: tool.entrypoint,
            package_dir: tool.package_dir,
            mode,
            identity: frozen.revision.clone(),
        };
        let outcome = supervisor.run(
            &command,
            &work_dir,
            &request,
            Duration::from_millis(frozen.timeout_ms),
            &cancelled,
        );
        trial.duration_ms = i64::try_from(outcome.duration_ms).ok();
        trial.exit_code = outcome.exit_code;
        trial.stdout = Some(outcome.stdout_excerpt);
        trial.stderr = Some(outcome.stderr_excerpt);
        let response = match outcome.response {
            Ok(response) => response,
            Err(error) => {
                let status = error.status();
                let detail = match status {
                    "timeout" => "AI 工具链超时",
                    "cancelled" => "AI 推理已让位",
                    "protocol_error" | "invalid_output" => "AI 工具链返回的回执无效",
                    _ => "AI 工具链运行失败",
                };
                trial.fail(status, detail, error.to_string());
                return Ok(());
            }
        };
        let parsed = match parse_output(&response, &trial.request_id, &tool.params, &work_dir) {
            Ok(parsed) => parsed,
            Err((status, error)) => {
                trial.fail(status, "AI 工具链返回的回执无效", error);
                return Ok(());
            }
        };
        if resident {
            if let Err(error) = save_resident_response(&work_dir, &parsed.raw) {
                trial.fail(
                    "persistence_error",
                    "无法保存驻留进程回执",
                    error.to_string(),
                );
                return Ok(());
            }
        }
        trial.accept_output(parsed);
        Ok(())
    })();
    if let Err(error) = outcome {
        if trial.review_manifest.is_some() {
            return Err(format!("无法启动 AI 复核：{error}"));
        }
        trial.fail("preflight_error", "录音冻结的 AI 工具链暂不可用", error);
    }
    trial.finished = wall_seconds();
    Ok(trial)
}

fn wall_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn config_id(manifest: &CaptureManifest) -> Result<i64, String> {
    let value = &manifest.config_snapshot["config_id"];
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| "录音清单缺少 AI 执行所需的配置编号".into())
}

fn request_payload(
    trial: &Trial,
    manifest: &CaptureManifest,
    params: &Value,
) -> Result<Value, String> {
    // Validate before starting a tool or creating its run directory.
    configured_threshold(params)?;
    let path = manifest
        .wav_path
        .to_str()
        .ok_or("AI 音频路径不是有效的 Unicode")?;
    let channels: Vec<_> = (0..manifest.source_channels.len()).collect();
    let channel_map: Vec<_> = manifest
        .source_channels
        .iter()
        .enumerate()
        .map(|(wav, physical)| json!({"logical_channel":wav,"source_channel":physical}))
        .collect();
    Ok(json!({
        "protocol_version":1,"request_id":trial.request_id,"test_run_id":manifest.run_id,
        "toolchain_id":trial.toolchain_id, "segments":[{
            "segment_id":manifest.audio_data_id,"role":"device_1","audio_path":path,"channels":channels,
            "source_channels":manifest.source_channels,"channel_map":channel_map,"sample_rate":manifest.sample_rate,
            "duration_ms":trial.window.final_window_duration_ms,"metadata":{}
        }], "context":{"config_id":config_id(manifest)?,"workorder":manifest.workorder_snapshot},
        "params":params,"window_info":trial.window
    }))
}

fn save_resident_response(directory: &Path, raw: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("response.json"))?;
    file.write_all(raw.as_bytes())?;
    file.sync_data()
}

pub(crate) type ResponseError = (&'static str, String);

pub(crate) struct V1ResponseFields {
    pub(crate) label: String,
    pub(crate) score: Option<f64>,
    pub(crate) summary: Option<String>,
    confidence: Option<f64>,
    name: Option<String>,
    version: Option<String>,
    raw: String,
    artifacts: String,
}

pub(crate) fn parse_v1_response_fields(
    response: &Value,
    request_id: &str,
    work_dir: &Path,
) -> Result<V1ResponseFields, ResponseError> {
    if response["protocol_version"].as_u64() != Some(1)
        || response["request_id"].as_str() != Some(request_id)
    {
        return Err((
            "protocol_error",
            "AI version or execution ID mismatch".into(),
        ));
    }
    let result = response["ai_result"]
        .as_object()
        .ok_or(("protocol_error", "missing AI result".into()))?;
    let label = text(result.get("ai_label"), "ai_label", 512)?
        .ok_or(("protocol_error", "missing AI label".into()))?;
    let score = number(result.get("score"), "score")?;
    let confidence = number(result.get("confidence"), "confidence")?;
    let summary = text(result.get("summary"), "summary", 4096)?;
    let name = text(response.get("toolchain_name"), "toolchain_name", 4096)?;
    let version = text(response.get("toolchain_version"), "toolchain_version", 512)?;
    let raw = response.to_string();
    if raw.len() > RAW_RESPONSE_LIMIT {
        return Err((
            "invalid_output",
            "AI response exceeds the audit size limit".into(),
        ));
    }
    let artifacts = normalize_artifacts(result.get("artifacts"), work_dir)?;
    Ok(V1ResponseFields {
        label,
        score,
        summary,
        confidence,
        name,
        version,
        raw,
        artifacts,
    })
}

fn parse_output(
    response: &Value,
    request_id: &str,
    params: &Value,
    work_dir: &Path,
) -> Result<Output, ResponseError> {
    let V1ResponseFields {
        label,
        score,
        summary,
        confidence,
        name,
        version,
        raw,
        artifacts,
    } = parse_v1_response_fields(response, request_id, work_dir)?;
    let extra = response["ai_result"]
        .get("extra")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let configured = configured_threshold(params).map_err(|error| ("configuration_error", error))?;
    let (label, score, passed, module_status) = if let Some(threshold) = configured {
        // Explicit settings override both the tool's label and response
        // metadata; a missing or invalid score cannot fall back to a label.
        let score = score.filter(|score| (0.0..=1.0).contains(score));
        let passed = score.map(|score| score >= threshold);
        let label = passed.map(|passed| (if passed { "PASS" } else { "FAIL" }).to_owned());
        let status = if passed.is_some() { "success" } else { "missing_score" };
        (label, score, passed, status)
    } else {
        let threshold = probability(&extra["decision_threshold"]).unwrap_or(0.5);
        let passed = legacy_decision(&label, score, threshold);
        (Some(label), score, passed, "success")
    };
    let check = match passed {
        Some(true) => CheckStatus::Ok,
        Some(false) => CheckStatus::Ng,
        None => CheckStatus::Unavailable,
    };
    Ok(Output {
        label,
        module_status,
        score,
        confidence,
        summary,
        name,
        version,
        raw,
        extra: extra.to_string(),
        artifacts,
        check,
    })
}

fn text(field: Option<&Value>, name: &str, limit: usize) -> Result<Option<String>, ResponseError> {
    field
        .map(|value| {
            value
                .as_str()
                .filter(|text| text.len() <= limit && !text.contains('\0'))
                .map(str::to_owned)
                .ok_or_else(|| ("invalid_output", format!("invalid {name}")))
        })
        .transpose()
}

fn number(field: Option<&Value>, name: &str) -> Result<Option<f64>, ResponseError> {
    field
        .map(|value| {
            value
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| ("invalid_output", format!("invalid {name}")))
        })
        .transpose()
}

fn probability(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
}

fn configured_threshold(params: &Value) -> Result<Option<f64>, String> {
    let params = params.as_object().ok_or("AI 参数必须是 JSON 对象")?;
    match params.get("decision_threshold") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => probability(value)
            .map(Some)
            .ok_or_else(|| "decision_threshold 必须是 0 到 1 之间的有限数字".into()),
    }
}

pub(crate) fn legacy_decision(label: &str, score: Option<f64>, threshold: f64) -> Option<bool> {
    let label = label.trim();
    if label
        .chars()
        .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
        && score.is_some()
    {
        return Some(matches!(label, "通过" | "合格" | "正常"));
    }
    if let Some(score) = score {
        return Some(score >= threshold);
    }
    // V1 defines a label-only fallback for PASS and FAIL. Aliases and
    // localized labels without a score cannot establish a business result.
    match label.to_ascii_uppercase().as_str() {
        "PASS" => Some(true),
        "FAIL" => Some(false),
        _ => None,
    }
}

fn normalize_artifacts(value: Option<&Value>, work_dir: &Path) -> Result<String, ResponseError> {
    let paths: &[Value] = match value {
        None => &[],
        Some(value) => value
            .as_array()
            .ok_or(("invalid_output", "AI artifacts must be an array".into()))?,
    };
    let mut normalized = Vec::with_capacity(paths.len());
    let root = work_dir.join("artifacts");
    for artifact in paths {
        let original = artifact["relative_path"]
            .as_str()
            .filter(|path| path.len() <= 4096)
            .ok_or(("invalid_output", "missing AI artifact path".into()))?;
        let relative = original.replace('\\', "/");
        if relative
            .split('/')
            .any(|part| part.is_empty() || part.ends_with(['.', ' ']))
            || relative.contains([':', '\0'])
        {
            return Err((
                "invalid_output",
                "AI artifact path escapes its output directory".into(),
            ));
        }
        let file = artifact_file(work_dir, &root, &relative)?;
        normalized
            .push(json!({"type":artifact["type"],"relative_path":original,"absolute_path":file}));
    }
    let encoded = serde_json::to_string(&normalized)
        .map_err(|error| ("invalid_output", error.to_string()))?;
    if encoded.len() > RAW_RESPONSE_LIMIT {
        return Err((
            "invalid_output",
            "AI artifact listing exceeds the audit size limit".into(),
        ));
    }
    Ok(encoded)
}

fn artifact_file(
    work_dir: &Path,
    root: &Path,
    relative: &str,
) -> Result<Option<PathBuf>, ResponseError> {
    fn metadata(path: &Path) -> Result<Option<fs::Metadata>, ResponseError> {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(("invalid_output", error.to_string())),
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err((
                "invalid_output",
                "AI artifact uses a redirected path".into(),
            ));
        }
        Ok(Some(metadata))
    }
    for directory in [work_dir, root] {
        if !metadata(directory)?.is_some_and(|metadata| metadata.is_dir()) {
            return Ok(None);
        }
    }
    let mut path = root.to_owned();
    let mut file = false;
    for part in relative.split('/') {
        if file {
            return Ok(None);
        }
        path.push(part);
        let Some(metadata) = metadata(&path)? else {
            return Ok(None);
        };
        file = metadata.is_file();
    }
    Ok(file.then_some(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::capture_manifest::{FrozenAiTool, LegacyMetadata};
    use jingchen_backend::wav_store::DurablePayloadDigest;
    use rusqlite::Connection;

    fn archived_manifest() -> CaptureManifest {
        let mut manifest = CaptureManifest::new(
            "run".into(),
            "audio".into(),
            PathBuf::from(r"C:\take.wav"),
            44_100,
            vec![5, 0],
            132_300,
            LegacyMetadata {
                product_model: "test".into(),
                record_date: "fixture".into(),
                barcode: None,
                analyse_config: None,
            },
            json!({"config_id":1,"analysis_window_offset_ms":25,"analysis_duration":1.0}),
            json!({"barcode":"frozen"}),
            json!({}),
        )
        .unwrap();
        manifest.phase = ManifestPhase::MetadataCommitted;
        manifest.audio_complete = true;
        manifest.header_durable = true;
        manifest.received_frames = manifest.expected_frames;
        manifest.written_frames = manifest.expected_frames;
        manifest.durable_frames = manifest.expected_frames;
        manifest.payload_digest = Some(DurablePayloadDigest {
            frames: manifest.expected_frames,
            sha256: [2; 32],
        });
        manifest.judgment_ai_required = Some(true);
        manifest.frozen_ai_tool = Some(FrozenAiTool {
            toolchain_id: "frozen-tool".into(),
            revision: "a".repeat(64),
            timeout_ms: 700,
        });
        manifest
    }

    fn review_trial(manifest: &CaptureManifest, frames: Range<u64>) -> Trial {
        Trial::new(
            manifest,
            Window::from_review(manifest, frames).unwrap(),
            true,
        )
        .unwrap()
    }

    #[test]
    fn ai_protocol_checks_scope_and_applies_legacy_threshold_and_binary_labels() {
        let rooted = Path::new(r"C:\test\ai");
        let response =
            |result| json!({"protocol_version":1,"request_id":"run-a","ai_result":result});
        let params = json!({});
        let explicit = response(json!({"ai_label":"合格","score":0.1}));
        assert_eq!(
            parse_output(&explicit, "run-a", &params, rooted)
                .unwrap()
                .check,
            CheckStatus::Ok
        );
        let score =
            response(json!({"ai_label":"PASS","score":0.6,"extra":{"decision_threshold":0.5}}));
        assert_eq!(
            parse_output(&score, "run-a", &params, rooted)
                .unwrap()
                .check,
            CheckStatus::Ok
        );
        assert!(parse_output(&score, "run-b", &params, rooted).is_err());
        let unknown = response(json!({"ai_label":"undetermined"}));
        assert_eq!(
            parse_output(&unknown, "run-a", &params, rooted)
                .unwrap()
                .check,
            CheckStatus::Unavailable
        );
        let escapes =
            response(json!({"ai_label":"PASS","artifacts":[{"relative_path":"..\\secret"}]}));
        assert!(parse_output(&escapes, "run-a", &params, rooted).is_err());
    }

    #[test]
    fn v1_missing_score_accepts_only_legacy_binary_labels() {
        let rooted = Path::new(r"C:\test\ai");
        let response = |result| json!({"protocol_version":1,"request_id":"run-a","ai_result":result});
        let params = json!({});
        for (label, check) in [
            (" PASS ", CheckStatus::Ok),
            ("fAiL", CheckStatus::Ng),
            ("OK", CheckStatus::Unavailable),
            ("NG", CheckStatus::Unavailable),
            ("通过", CheckStatus::Unavailable),
            ("合格", CheckStatus::Unavailable),
            ("正常", CheckStatus::Unavailable),
            ("不通过", CheckStatus::Unavailable),
            ("不合格", CheckStatus::Unavailable),
            ("异常", CheckStatus::Unavailable),
        ] {
            let output = response(json!({"ai_label":label}));
            let parsed = parse_output(&output, "run-a", &params, rooted).unwrap();
            assert_eq!(parsed.score, None, "{label}");
            assert_eq!(parsed.check, check, "{label}");
        }
        for (label, score, check) in [
            ("PASS", 0.2, CheckStatus::Ng),
            ("FAIL", 0.9, CheckStatus::Ok),
            ("OK", 0.2, CheckStatus::Ng),
            ("NG", 0.9, CheckStatus::Ok),
            ("合格", 0.1, CheckStatus::Ok),
            ("异常", 0.9, CheckStatus::Ng),
        ] {
            let output = response(json!({"ai_label":label,"score":score}));
            assert_eq!(parse_output(&output, "run-a", &params, rooted).unwrap().check, check, "{label}");
        }
        for score in [Value::Null, json!(true), json!("0.5")] {
            let output = response(json!({"ai_label":"PASS","score":score}));
            assert!(matches!(parse_output(&output, "run-a", &params, rooted), Err(("invalid_output", _))));
        }
    }

    #[test]
    fn configured_threshold_overrides_response_threshold_and_any_label() {
        let rooted = Path::new(r"C:\test\ai");
        for (score, threshold, label, expected_label, expected_check) in [
            (0.7, 0.6, "不合格", "PASS", CheckStatus::Ok),
            (0.7, 0.8, "合格", "FAIL", CheckStatus::Ng),
            (0.7, 0.7, "FAIL", "PASS", CheckStatus::Ok),
            (0.0, 0.0, "NG", "PASS", CheckStatus::Ok),
            (1.0, 1.0, "FAIL", "PASS", CheckStatus::Ok),
        ] {
            let response = json!({"protocol_version":1,"request_id":"run-a",
                "ai_result":{"ai_label":label,"score":score,"extra":{"decision_threshold":0.5}}});
            let output = parse_output(&response, "run-a", &json!({"decision_threshold":threshold}), rooted).unwrap();
            assert_eq!(output.module_status, "success");
            assert_eq!(output.label.as_deref(), Some(expected_label));
            assert_eq!(output.score, Some(score));
            assert_eq!(output.check, expected_check);
            assert_eq!(serde_json::from_str::<Value>(&output.raw).unwrap(), response);
        }
    }

    #[test]
    fn configured_threshold_requires_valid_score_and_does_not_use_label_fallback() {
        let rooted = Path::new(r"C:\test\ai");
        let params = json!({"decision_threshold":0.8});
        for result in [
            json!({"ai_label":"PASS"}),
            json!({"ai_label":"PASS","score":-0.1}),
            json!({"ai_label":"PASS","score":1.1}),
        ] {
            let response = json!({"protocol_version":1,"request_id":"run-a","ai_result":result});
            let output = parse_output(&response, "run-a", &params, rooted).unwrap();
            assert_eq!(output.module_status, "missing_score");
            assert_eq!(output.label, None);
            assert_eq!(output.score, None);
            assert_eq!(output.check, CheckStatus::Unavailable);
            assert_eq!(serde_json::from_str::<Value>(&output.raw).unwrap(), response);
        }
        // V1 validation rejects nonnumeric fields before decision-making.
        for score in [Value::Null, json!(true), json!("0.9")] {
            let response = json!({"protocol_version":1,"request_id":"run-a",
                "ai_result":{"ai_label":"PASS","score":score}});
            assert!(matches!(parse_output(&response, "run-a", &params, rooted), Err(("invalid_output", _))));
        }
    }

    #[test]
    fn configured_missing_score_stays_unavailable_in_trial_review() {
        let manifest = archived_manifest();
        let mut trial = review_trial(&manifest, 1102..1103);
        let response = json!({"protocol_version":1,"request_id":trial.request_id,
            "ai_result":{"ai_label":"PASS","score":1.1}});
        let parsed = parse_output(
            &response,
            &trial.request_id,
            &json!({"decision_threshold":0.8}),
            Path::new(r"C:\test\ai"),
        ).unwrap();
        trial.accept_output(parsed);
        assert_eq!(trial.check, CheckStatus::Unavailable);
        assert_eq!(trial.review.module_status, "missing_score");
        assert_eq!(trial.review.ai_label, None);
        assert_eq!(trial.review.score, None);
        assert!(trial.error.as_deref().unwrap().contains("decision_threshold"));
        assert_eq!(
            serde_json::from_str::<Value>(&trial.parsed.as_ref().unwrap().raw).unwrap(),
            response
        );
    }

    #[test]
    fn threshold_settings_are_validated_before_request_and_null_keeps_legacy_behavior() {
        let manifest = archived_manifest();
        let trial = review_trial(&manifest, 1102..45_202);
        let rooted = Path::new(r"C:\test\ai");
        let response = json!({"protocol_version":1,"request_id":"run-a",
            "ai_result":{"ai_label":"PASS","score":0.6,"extra":{"decision_threshold":0.8}}});
        let frozen_params = json!({"decision_threshold":0.6,"mode":"frozen"});
        assert_eq!(request_payload(&trial, &manifest, &frozen_params).unwrap()["params"], frozen_params);
        for value in [json!(true), json!(false), json!("0.5"), json!(-0.1), json!(1.1), json!([]), json!({})] {
            let params = json!({"decision_threshold":value});
            assert!(request_payload(&trial, &manifest, &params).is_err());
            assert!(matches!(parse_output(&response, "run-a", &params, rooted), Err(("configuration_error", _))));
        }
        for params in [json!({}), json!({"decision_threshold":null})] {
            let output = parse_output(&response, "run-a", &params, rooted).unwrap();
            assert_eq!(output.module_status, "success");
            assert_eq!(output.check, CheckStatus::Ng); // response extra wins if unconfigured
            assert_eq!(output.label.as_deref(), Some("PASS")); // legacy label preserved
        }
        let response_with_bad_extra = json!({"protocol_version":1,"request_id":"run-a",
            "ai_result":{"ai_label":"PASS","score":0.6,"extra":{"decision_threshold":true}}});
        let output = parse_output(&response_with_bad_extra, "run-a", &json!({}), rooted).unwrap();
        assert_eq!(output.check, CheckStatus::Ok); // invalid response threshold uses default 0.5
    }

    #[test]
    fn legacy_window_ms_and_exact_frames_keep_the_same_configured_offset() {
        let manifest = archived_manifest();
        let frames = analysis_window_frames(
            &manifest.config_snapshot,
            manifest.sample_rate,
            manifest.durable_frames,
        )
        .unwrap();
        let window = Window::configured(&manifest, frames);
        assert_eq!(
            (
                window.final_window_offset_ms,
                window.final_window_duration_ms,
                window.start_frame,
                window.end_frame
            ),
            (25, 1000, 1102, 45_202)
        );
    }

    #[test]
    fn fractional_review_keeps_original_wav_mapping_and_exact_frames_with_v1_ms_envelope() {
        let manifest = archived_manifest();
        let configured = review_trial(&manifest, 1102..45_202);
        assert_eq!(
            serde_json::to_value(configured.window).unwrap(),
            json!({
                "window_overridden":false,"default_window_offset_ms":25,"default_window_duration_ms":1000,
                "final_window_offset_ms":25,"final_window_duration_ms":1000,"start_frame":1102,"end_frame":45202
            })
        );
        // This single sample starts before the 25 ms boundary and ends after it.
        let review = review_trial(&manifest, 1102..1103);
        let request = request_payload(&review, &manifest, &json!({"preset":"frozen"})).unwrap();
        assert_ne!(configured.request_id, review.request_id);
        assert_eq!(
            request["window_info"],
            json!({
                "window_overridden":true,"default_window_offset_ms":25,"default_window_duration_ms":1000,
                "final_window_offset_ms":24,"final_window_duration_ms":2,"start_frame":1102,"end_frame":1103
            })
        );
        assert_eq!(
            request["segments"][0],
            json!({
                "segment_id":"audio","role":"device_1","audio_path":r"C:\take.wav","channels":[0,1],
                "source_channels":[5,0],"channel_map":[
                    {"logical_channel":0,"source_channel":5},{"logical_channel":1,"source_channel":0}
                ],"sample_rate":44100,"duration_ms":2,"metadata":{}
            })
        );
        assert_eq!(request["context"]["workorder"], manifest.workorder_snapshot);
        assert_eq!(request["test_run_id"], "run");
        assert_eq!(request["toolchain_id"], "frozen-tool");
        let off_by_one = Window::from_review(&manifest, 1103..45_201).unwrap();
        assert!(off_by_one.window_overridden);
        assert_eq!(
            (
                off_by_one.final_window_offset_ms,
                off_by_one.final_window_duration_ms
            ),
            (25, 1000)
        );
    }

    #[test]
    fn invalid_review_authority_and_prelaunch_failure_do_not_admit_a_process_or_run_directory() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("unused.db");
        let runs = dir.path().join("unopened");
        let mut supervisor = Supervisor::default();
        let mut manifest = archived_manifest();
        for frames in [44..44, manifest.durable_frames..manifest.durable_frames + 1] {
            assert!(
                execute_review(&mut supervisor, &db, &runs, &manifest, frames, || false)
                    .err()
                    .unwrap()
                    .contains("AI 复核窗")
            );
        }
        manifest.phase = ManifestPhase::Partial;
        assert!(
            execute_review(&mut supervisor, &db, &runs, &manifest, 44..45, || false)
                .err()
                .unwrap()
                .contains("冻结证据")
        );
        manifest.phase = ManifestPhase::MetadataCommitted;
        manifest.frozen_ai_tool = None;
        assert!(
            execute_review(&mut supervisor, &db, &runs, &manifest, 44..45, || false)
                .err()
                .unwrap()
                .contains("未冻结可用的本机 AI 工具链")
        );
        assert!(
            execute_review(&mut supervisor, &db, &runs, &manifest, 44..45, || true)
                .err()
                .unwrap()
                .contains("复核已取消")
        );
        assert!(!runs.exists());
        assert!(!db.exists());
    }

    #[test]
    fn review_receipt_cannot_cross_the_recording_scope_or_automatic_label_path() {
        let archive = archived_manifest();
        let db = Path::new("unused.db");
        let mut trial = review_trial(&archive, 1102..1103);
        assert!(matches!(
            trial.persist(db, "request", &archive, Some(JudgmentLabel::Ng)),
            Err(ManifestError::Conflict(_))
        ));
        assert!(matches!(
            trial.persist_review(db, "request", &archive, || true),
            Err(ManifestError::Cancelled)
        ));

        let mut other = archive.clone();
        other.workorder_snapshot["barcode"] = json!("replaced");
        assert!(matches!(
            trial.persist_review(db, "request", &other, || false),
            Err(ManifestError::Conflict(_))
        ));
        trial.window.end_frame = trial.window.start_frame;
        assert!(matches!(
            trial.persist_review(db, "request", &archive, || false),
            Err(ManifestError::Invalid(_))
        ));
    }

    #[test]
    fn definitive_failure_records_the_override_and_demotes_only_the_original_test_run() {
        let manifest = archived_manifest();
        let mut trial = review_trial(&manifest, 1102..1103);
        trial.fail("timeout", "AI 工具链超时", "fixture timeout");
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE ai_execution_table (
            request_id TEXT PRIMARY KEY, test_run_id TEXT, config_id INTEGER, toolchain_id TEXT,
            module_status TEXT, started_time TEXT, finished_time TEXT, duration_ms INTEGER,
            exit_code INTEGER, error_summary TEXT, stdout_excerpt TEXT, stderr_excerpt TEXT,
            toolchain_name TEXT, toolchain_version TEXT, protocol_version INTEGER,
            window_overridden INTEGER, default_window_offset_ms INTEGER, default_window_duration_ms INTEGER,
            final_window_offset_ms INTEGER, final_window_duration_ms INTEGER, is_current_effective INTEGER,
            ai_label TEXT, score REAL, summary TEXT, confidence REAL, extra_json TEXT, artifacts_json TEXT,
            raw_response_json TEXT, request_json_path TEXT, response_json_path TEXT, artifacts_dir TEXT
        ); INSERT INTO ai_execution_table(request_id,test_run_id,is_current_effective) VALUES
            ('original','run',1),('other','neighbor',1);").unwrap();
        let tx = db.transaction().unwrap();
        trial.insert(&tx, &manifest).unwrap();
        tx.commit().unwrap();
        let execution: (String, bool, i64, i64, bool) = db.query_row(
            "SELECT module_status,window_overridden,final_window_offset_ms,final_window_duration_ms,is_current_effective
             FROM ai_execution_table WHERE request_id=?1", [&trial.request_id],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        ).unwrap();
        assert_eq!(execution, ("timeout".into(), true, 24, 2, false));
        let effective: String = db
            .query_row(
                "SELECT request_id FROM ai_execution_table WHERE is_current_effective=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(effective, "other");
    }
}
