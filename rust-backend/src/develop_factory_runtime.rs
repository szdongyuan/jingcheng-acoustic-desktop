//! Dispatcher-side ownership of an armed develop station set. Preparation,
//! waveform storage, analysis, and S7 effects keep their own workers.

use crate::develop_analysis_rpc::{AnalysisInputPaths, AnalysisJobs, AnalysisMode};
use crate::develop_capture_rpc::{new_uuid, ManualRecorder};
use crate::develop_factory::{ActiveArm, PreparedArm, StationCompletion};
use crate::develop_plc_contracts::{ExpectedStation, ProtocolRegistry, RequestedStation};
use crate::develop_plc_standby::Standby;
use crate::develop_plc_trigger_input::ObservedWorkorder;
use crate::develop_station_plan::MAX_STATIONS;
use crate::develop_station_worker::{Phase, StationObservation};
use crate::runtime_resources::RuntimeResources;
use crate::DeviceWriteGate;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError},
    Arc, Mutex, OnceLock,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, (&'static str, String)>;

#[derive(Default)]
pub(crate) struct FactoryRuntime {
    pending: Option<Preparation>,
    active: Option<Running>,
    failure: Option<String>,
    startup_session: Option<u64>,
}

struct Preparation {
    id: String,
    session: u64,
    canceled: Arc<AtomicBool>,
    worker: JoinHandle<Result<(PreparedArm, ProtocolRegistry)>>,
}

const OFFER_RETRY_BUDGET: Duration = Duration::from_secs(4);

struct PendingOffer {
    offer: crate::develop_factory::StationOffer,
    arrived_at: Instant,
}

struct Running {
    id: String,
    session: u64,
    arm: ActiveArm,
    protocol: ProtocolRegistry,
    stopping: bool,
    runs: BTreeMap<i64, VecDeque<StationRun>>,
    pending_offers: VecDeque<PendingOffer>,
}

struct StationRun {
    capture_id: Option<String>,
    id: Option<String>,
    phase: &'static str,
    detail: Option<String>,
    analysis: Option<StationAnalysis>,
    completion: Option<SyncSender<StationCompletion>>,
    receipt: Option<Receiver<std::result::Result<(), String>>>,
    workorder: Arc<OnceLock<ObservedWorkorder>>,
}

struct StationAnalysis {
    audio_id: String,
    attempt_id: String,
}

impl FactoryRuntime {
    pub(crate) fn in_use(&self) -> bool {
        self.pending.is_some() || self.active.is_some()
    }

    pub(crate) fn clear_failure(&mut self) {
        self.failure = None;
    }

    pub(crate) fn permits_local_capture(&self, session: u64) -> bool {
        self.pending.is_none()
            && self.active.as_ref().is_some_and(|active| {
                active.session == session && active.permits_local_capture(&active.arm.observations())
            })
    }

    /// Reserve protocol mutation only after admission; the preparation worker
    /// settles it with whether automatic commissioning may have changed the layout.
    pub(crate) fn start<F>(
        &mut self,
        configuration: PathBuf,
        data: PathBuf,
        params: &Value,
        session: u64,
        resources: &Arc<RuntimeResources>,
        reserve_protocol_sync: impl FnOnce() -> F,
    ) -> Result<Value>
    where
        F: FnOnce(bool) + Send + 'static,
    {
        if self.in_use() {
            return Err(("FACTORY_BUSY", "请先停止当前自动检测工位".into()));
        }
        let request = arm_request(params)?;
        let startup_only = request.startup_only;
        if startup_only && self.startup_session == Some(session) {
            return Err(("PLC_STARTUP_ALREADY_ATTEMPTED", "本次登录已发起过 PLC 开机连接".into()));
        }
        let id = new_uuid()?;
        let canceled = Arc::new(AtomicBool::new(false));
        let worker_canceled = Arc::clone(&canceled);
        let resources = Arc::clone(resources);
        let settle_protocol_sync = reserve_protocol_sync();
        let run = move |()| {
            let mut published = false;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut registry = ProtocolRegistry::load_or_auto_sync_with_status(
                    &configuration, &data, &request.stations, &mut published,
                )?;
                let prepare = |registry: &ProtocolRegistry| {
                    PreparedArm::prepare_checked(
                        &configuration,
                        &data,
                        registry.selections(),
                        session,
                        &resources,
                        &worker_canceled,
                        |plans| {
                            registry.compare_plan(plans)?;
                            for (station, expected) in registry.expected_stations().iter().zip(&request.expected_plcs) {
                                if expected.is_some_and(|id| id != station.plc_id()) {
                                    return Err((
                                        "PLC_BINDING_CHANGED",
                                        format!("配置 {} 绑定的 PLC 已变化，请重新核对工位", station.config_id()),
                                    ));
                                }
                            }
                            if startup_only {
                                if let Some(station) = plans.stations().iter().find(|station| !station.plc().connect_on_startup) {
                                    return Err(("PLC_STARTUP_DISABLED", format!("PLC {} 未启用开机连接", station.plc().plc_id)));
                                }
                            }
                            Ok(())
                        },
                    )
                };
                let arm = match prepare(&registry) {
                    Err(("PLC_PROTOCOL_CHANGED" | "PLC_OUTPUT_INVALID", _)) => {
                        // Release the Windows file pin before attempting replacement.
                        drop(registry);
                        registry = ProtocolRegistry::refresh_for_requested_with_status(
                            &configuration, &data, &request.stations, &mut published,
                        )?;
                        prepare(&registry)?
                    }
                    result => result?,
                };
                Ok((arm, registry))
            }));
            // Match explicit commissioning: an unexpected panic cannot prove
            // that publication did not occur.
            settle_protocol_sync(published || result.is_err());
            result.unwrap_or_else(|_| Err(("FACTORY_WORKER", "工位准备异常结束".into())))
        };
        #[cfg(test)]
        let run = crate::rpc_dispatch_tests::hold_scheduled_work(run);
        let worker = thread::Builder::new()
            .name("develop-factory-preparation".into())
            .spawn(move || run(()))
            .map_err(|error| ("FACTORY_WORKER", error.to_string()))?;
        if startup_only {
            self.startup_session = Some(session);
        }
        self.clear_failure();
        self.pending = Some(Preparation {
            id,
            session,
            canceled,
            worker,
        });
        Ok(self.status(session))
    }

    pub(crate) fn disarm(&mut self, params: &Value, session: u64) -> Result<Value> {
        let id = params["arm_id"]
            .as_str()
            .ok_or(("FACTORY_STALE", "请选择当前自动检测任务".into()))?;
        let matches = self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session == session && pending.id == id)
            || self
                .active
                .as_ref()
                .is_some_and(|running| running.session == session && running.id == id);
        if !matches {
            return Err(("FACTORY_STALE", "自动检测任务已经变化".into()));
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| !active.stopping && !active.can_disarm())
        {
            return Err(("FACTORY_BUSY", "等待当前工位录音、分析和回传结束".into()));
        }
        self.request_stop();
        Ok(self.status(session))
    }

    pub(crate) fn request_stop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.canceled.store(true, Ordering::Release);
        }
        if let Some(active) = &mut self.active {
            active.stopping = true;
            active.arm.request_stop();
        }
    }

    pub(crate) fn advance(
        &mut self,
        session: Option<u64>,
        standby: &mut Standby,
        recorder: &mut ManualRecorder,
        analysis: &mut AnalysisJobs,
        paths: AnalysisInputPaths<'_>,
        resources: &Arc<RuntimeResources>,
        session_gate: &Arc<Mutex<DeviceWriteGate>>,
    ) {
        self.reap(session, standby);
        let Some(running) = self.active.as_mut() else {
            return;
        };
        if running.stopping || Some(running.session) != session {
            return;
        }
        let arrived_at = Instant::now();
        for offer in running.arm.take_offers() {
            running
                .pending_offers
                .push_back(PendingOffer { offer, arrived_at });
        }
        let mut deferred = VecDeque::new();
        while let Some(PendingOffer { offer, arrived_at }) = running.pending_offers.pop_front() {
            let config_id = offer.recording.station.capture().config_id;
            let completion = offer.completion;
            let workorder = offer.workorder;
            match recorder.try_start_plc(offer.recording, running.session, resources) {
                Ok(value) => {
                    running
                        .runs
                        .entry(config_id)
                        .or_default()
                        .push_back(StationRun::from_started(value, completion, workorder));
                }
                Err((Some(recording), _)) if arrived_at.elapsed() < OFFER_RETRY_BUDGET => {
                    deferred.push_back(PendingOffer {
                        offer: crate::develop_factory::StationOffer {
                            recording,
                            completion,
                            workorder,
                        },
                        arrived_at,
                    });
                }
                Err((_, (_, detail))) => {
                    running
                        .runs
                        .entry(config_id)
                        .or_default()
                        .push_back(StationRun::from_error(detail, completion, workorder));
                }
            }
        }
        running.pending_offers = deferred;
        if running.runs.is_empty() {
            return;
        }
        let recording = recorder.status(running.session).ok();
        let recordings = recording
            .as_ref()
            .and_then(|value| value["runs"].as_array());
        for queue in running.runs.values_mut() {
            for run in queue.iter_mut() {
                run.advance(
                    recordings,
                    analysis,
                    paths,
                    running.session,
                    resources,
                    session_gate,
                );
            }
            while queue.len() > 1 && queue.front().is_some_and(|run| run.phase == "confirmed") {
                queue.pop_front();
            }
        }
    }

    fn reap(&mut self, session: Option<u64>, standby: &mut Standby) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.worker.is_finished())
        {
            let pending = self.pending.take().expect("finished station preparation");
            let result = pending
                .worker
                .join()
                .unwrap_or_else(|_| Err(("FACTORY_WORKER", "工位准备异常结束".into())));
            if !pending.canceled.load(Ordering::Acquire) && Some(pending.session) == session {
                match result.and_then(|(prepared, registry)| {
                    prepared
                        .activate(standby, pending.session)
                        .map(|arm| (arm, registry))
                }) {
                    Ok((arm, registry)) => {
                        self.active = Some(Running {
                            id: pending.id,
                            session: pending.session,
                            arm,
                            protocol: registry,
                            stopping: false,
                            runs: BTreeMap::new(),
                            pending_offers: VecDeque::new(),
                        })
                    }
                    Err((_, detail)) => self.failure = Some(detail),
                }
            }
        }
        if let Some(active) = &mut self.active {
            if Some(active.session) != session {
                active.stopping = true;
                active.arm.request_stop();
            }
            if active.stopping && active.arm.finished() {
                let active = self.active.take().expect("stopped stations");
                active.arm.shutdown(standby);
            }
        }
    }

    pub(crate) fn try_shutdown(&mut self, standby: &mut Standby, timeout: Duration) -> bool {
        self.request_stop();
        let deadline = Instant::now() + timeout;
        while self.in_use() {
            self.reap(None, standby);
            if !self.in_use() {
                break;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(8));
        }
        true
    }

    pub(crate) fn shutdown(&mut self, standby: &mut Standby) {
        self.request_stop();
        if let Some(pending) = self.pending.take() {
            let _ = pending.worker.join();
        }
        if let Some(active) = self.active.take() {
            active.arm.shutdown(standby);
        }
    }

    pub(crate) fn status(&self, session: u64) -> Value {
        if let Some(pending) = self
            .pending
            .as_ref()
            .filter(|pending| pending.session == session)
        {
            let stopping = pending.canceled.load(Ordering::Acquire);
            return json!({"phase": if stopping { "disarming" } else { "preparing" },
                "arm_id":pending.id, "can_disarm":!stopping, "can_local_capture":false, "detail":null,"stations":[]});
        }
        if let Some(active) = self
            .active
            .as_ref()
            .filter(|active| active.session == session)
        {
            let observations = active.arm.observations();
            let can_local_capture = self.pending.is_none() && active.permits_local_capture(&observations);
            let stations: Vec<_> = observations.into_iter().map(|(config, view)| {
                let run = active.runs.get(&config).and_then(VecDeque::back);
                let site = active.protocol.expected_stations().iter().find(|entry| entry.config_id() == config);
                station_status(config, view, run, site, active.arm.waiting_finish_clear(config))
            }).collect();
            return json!({"phase":if active.stopping { "disarming" } else { "armed" },
                "arm_id":active.id,"can_disarm":active.can_disarm(),"can_local_capture":can_local_capture,"detail":null,"stations":stations,
                "protocol_registry_sha256":hex_sha256(active.protocol.content_sha256())});
        }
        json!({"phase":if self.failure.is_some() { "faulted" } else { "idle" },
            "arm_id":null,"can_disarm":false,"can_local_capture":false,"detail":self.failure,"stations":[]})
    }
}

fn station_status(
    config: i64,
    view: StationObservation,
    run: Option<&StationRun>,
    site: Option<&ExpectedStation>,
    waiting_finish_clear: bool,
) -> Value {
    let order = run.filter(|run| run.id.is_some()).and_then(|run| run.workorder.get());
    let phase = match view.phase {
        Phase::Handoff => "handoff",
        Phase::Connecting => "connecting",
        Phase::WaitingForLow => "waiting_low",
        Phase::Ready => "ready",
        Phase::Pending => "pending",
        Phase::Faulted => "faulted",
        Phase::Stopped => "stopped",
    };
    let detail = view
        .detail
        .as_deref()
        .or_else(|| run.and_then(|run| run.detail.as_deref()))
        .or_else(|| waiting_finish_clear.then_some("等待 PLC 复位完成位"));
    json!({"config_id":config.to_string(),"phase":phase,
        "config_generation":site.and_then(|entry| entry.config_generation()),
        "plc_id":site.map(|entry|entry.plc_id().to_string()),
        "protocol_revision":site.map(|entry|entry.revision().to_string()),
        "layout_sha256":site.map(|entry|hex_sha256(entry.layout_sha256())),
        "protocol_reference":site.map(|entry|entry.protocol_reference()),
        "capture_id":run.and_then(|run|run.capture_id.as_ref()),
        "run_id":run.and_then(|run|run.id.as_ref()),"run_phase":run.map(|run|run.phase),
        "workorder":order.map(|order| json!({"sn":order.sn, "model":order.model,
            "rotation_speed":order.rotation_speed.map(f64::from),
            "torque":order.torque.map(f64::from),
            "torque_source":order.torque_source,
            "torque_status":order.torque_status})),
        "detail":detail,
        "trigger_sequence":view.pending.map(|pending| pending.event.id.sequence.to_string()),
        "observation_gap":view.gap.is_some(), "trigger_overflow":view.overflow.is_some()})
}

fn hex_sha256(hash: [u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Running {
    fn can_disarm(&self) -> bool {
        !self.stopping
            && self.pending_offers.is_empty()
            && self
                .runs
                .values()
                .flatten()
                .all(|run| !matches!(run.phase, "capturing" | "analyzing" | "sending_result"))
    }

    fn permits_local_capture(&self, stations: &[(i64, StationObservation)]) -> bool {
        !self.stopping
            && self.pending_offers.is_empty()
            && self.runs.values().flatten().all(|run| run.phase == "confirmed")
            && !stations.is_empty()
            && stations.iter().all(|(_, station)| {
                station.phase == Phase::Ready
                    && station.pending.is_none()
                    && station.gap.is_none()
                    && station.overflow.is_none()
            })
    }
}

impl StationRun {
    fn from_started(
        value: Value,
        completion: Option<SyncSender<StationCompletion>>,
        workorder: Arc<OnceLock<ObservedWorkorder>>,
    ) -> Self {
        Self {
            capture_id: value["capture_id"].as_str().map(str::to_owned),
            id: value["run_id"].as_str().map(str::to_owned),
            phase: "capturing",
            detail: None,
            analysis: None,
            completion,
            receipt: None,
            workorder,
        }
    }

    fn from_error(
        detail: String,
        _completion: Option<SyncSender<StationCompletion>>,
        workorder: Arc<OnceLock<ObservedWorkorder>>,
    ) -> Self {
        Self {
            capture_id: None,
            id: None,
            phase: "faulted",
            detail: Some(detail),
            analysis: None,
            completion: None,
            receipt: None,
            workorder,
        }
    }

    fn fail(&mut self, detail: String) {
        self.phase = "faulted";
        self.detail = Some(detail);
        self.completion.take();
        self.receipt.take();
    }

    fn advance(
        &mut self,
        recordings: Option<&Vec<Value>>,
        analysis: &mut AnalysisJobs,
        paths: AnalysisInputPaths<'_>,
        session: u64,
        resources: &Arc<RuntimeResources>,
        session_gate: &Arc<Mutex<DeviceWriteGate>>,
    ) {
        match self.phase {
            "capturing" => {
                if self.capture_id.is_none() && self.id.is_none() {
                    return;
                }
                let Some(recording) = recordings.and_then(|runs| {
                    if let Some(cid) = self.capture_id.as_deref() {
                        runs.iter()
                            .find(|run| run["capture_id"].as_str() == Some(cid))
                            .or_else(|| {
                                self.id.as_deref().and_then(|rid| {
                                    runs.iter().find(|run| run["run_id"].as_str() == Some(rid))
                                })
                            })
                    } else {
                        let rid = self.id.as_deref()?;
                        runs.iter().find(|run| run["run_id"].as_str() == Some(rid))
                    }
                }) else {
                    return;
                };
                if let Some(latest_run_id) = recording["run_id"].as_str().filter(|id| !id.is_empty()) {
                    if self.id.as_deref() != Some(latest_run_id) {
                        self.id = Some(latest_run_id.to_owned());
                    }
                }
                let Some(run_id) = self.id.clone() else {
                    return;
                };
                match recording["phase"].as_str() {
                    Some("saved") => {
                        let Some(audio_id) = recording["audio_id"].as_str() else {
                            self.fail("原始录音缺少音频登记编号".into());
                            return;
                        };
                        let params = json!({"run_id":run_id,"audio_id":audio_id});
                        match analysis.start(
                            paths,
                            &params,
                            session,
                            Arc::clone(session_gate),
                            resources,
                            AnalysisMode::Factory,
                        ) {
                            Ok(value) => {
                                let Some(attempt_id) = value["attempt_id"].as_str().filter(|_| {
                                    value["run_id"] == run_id.as_str() && value["audio_id"] == audio_id
                                }) else {
                                    self.fail("初次分析回执与工位录音不一致".into());
                                    return;
                                };
                                self.analysis = Some(StationAnalysis { audio_id: audio_id.into(), attempt_id: attempt_id.into() });
                                self.phase = "analyzing";
                            }
                            Err(("ANALYSIS_BUSY" | "CAPTURE_BUSY", _)) => {}
                            Err((_, detail)) => self.fail(detail),
                        }
                    }
                    Some("failed" | "canceled" | "commit_pending") => self.fail(
                        recording["detail"]
                            .as_str()
                            .unwrap_or("原始录音未封存")
                            .into(),
                    ),
                    _ => {}
                }
            }
            "analyzing" => {
                let Some(run_id) = self.id.as_deref() else {
                    return;
                };
                let Some(expected) = &self.analysis else {
                    self.fail("缺少工位初次分析回执".into());
                    return;
                };
                let result = analysis.status_for_run(session, &json!(run_id), &json!(expected.audio_id)).ok();
                let Some(result) = result.filter(|result| {
                    result["run_id"] == run_id
                        && result["audio_id"] == expected.audio_id
                        && result["attempt_id"] == expected.attempt_id
                }) else {
                    self.fail("初次分析任务身份变化，结果待核对".into());
                    return;
                };
                match result["phase"].as_str() {
                    Some("succeeded") => {
                        let facts = result["audio_id"]
                            .as_str()
                            .zip(result["attempt_id"].as_str())
                            .zip(
                                result["causal_revision"]
                                    .as_str()
                                    .and_then(|value| value.parse::<i64>().ok()),
                            );
                        let Some(((audio_id, attempt_id), causal_revision)) = facts else {
                            self.fail("保存的分析缺少对应 PLC 结果事实".into());
                            return;
                        };
                        let Some(sender) = self.completion.take() else {
                            self.phase = "confirmed";
                            return;
                        };
                        let (receipt, received) = mpsc::sync_channel(1);
                        let completion = StationCompletion {
                            run_id: run_id.into(),
                            audio_id: audio_id.into(),
                            attempt_id: attempt_id.into(),
                            causal_revision,
                            receipt,
                        };
                        if sender.try_send(completion).is_ok() {
                            self.phase = "sending_result";
                            self.receipt = Some(received);
                        } else {
                            self.fail("工位未接纳已保存的分析结果".into());
                        }
                    }
                    Some("failed" | "canceled" | "interrupted" | "no_result" | "outcome_unknown") => {
                        self.fail(result["detail"].as_str().unwrap_or("初次分析未完成").into())
                    }
                    _ => {}
                }
            }
            "sending_result" => {
                match self
                    .receipt
                    .as_ref()
                    .expect("in-flight result receipt")
                    .try_recv()
                {
                    Ok(Ok(())) => {
                        self.receipt.take();
                        self.phase = "confirmed";
                    }
                    Ok(Err(detail)) => self.fail(detail),
                    Err(TryRecvError::Disconnected) => self.fail("PLC 结果回执尚未确认".into()),
                    Err(TryRecvError::Empty) => {}
                }
            }
            _ => {}
        }
    }
}

struct ArmRequest {
    startup_only: bool,
    stations: Vec<RequestedStation>,
    expected_plcs: Vec<Option<i64>>,
}

fn arm_request(params: &Value) -> Result<ArmRequest> {
    let invalid = || ("INVALID_ARGUMENT", "请选择对应配置代数的检测工位".into());
    let fields = params.as_object().filter(|fields| fields.keys().all(|key| matches!(key.as_str(), "selections" | "startup_only"))).ok_or_else(invalid)?;
    let startup_only = fields.get("startup_only").map(|value| value.as_bool().ok_or_else(invalid)).transpose()?.unwrap_or(false);
    let (stations, expected_plcs) = params["selections"]
        .as_array()
        .filter(|selections| (1..=MAX_STATIONS).contains(&selections.len()))
        .ok_or_else(invalid)?
        .iter()
        .map(|value| {
            let object = value
                .as_object()
                .filter(|value| {
                    value
                        .keys()
                        .all(|key| matches!(key.as_str(), "config_id" | "config_generation" | "plc_id"))
                })
                .ok_or_else(invalid)?;
            let config_id = positive_id(object.get("config_id").unwrap_or(&Value::Null)).ok_or_else(invalid)?;
            let config_generation = object
                .get("config_generation")
                .map(|value| value.as_str().map(str::to_owned).ok_or_else(invalid))
                .transpose()?;
            let plc_id = object
                .get("plc_id")
                .map(|value| positive_id(value).ok_or_else(invalid))
                .transpose()?;
            if startup_only && plc_id.is_none() {
                return Err(("INVALID_ARGUMENT", "开机连接需要明确已核对的 PLC 编号".into()));
            }
            Ok((RequestedStation { config_id, config_generation }, plc_id))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    Ok(ArmRequest { startup_only, stations, expected_plcs })
}

fn positive_id(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    text.parse::<i64>().ok().filter(|id| *id > 0 && id.to_string() == text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_request_requires_an_exact_plc_id_for_every_station() {
        let manual = arm_request(&json!({"selections":[{"config_id":"2"}]})).unwrap();
        assert!(!manual.startup_only);
        assert_eq!(manual.expected_plcs, [None]);
        let startup = arm_request(&json!({"startup_only":true,"selections":[
            {"config_id":"2","plc_id":"7","config_generation":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
            {"config_id":"3","plc_id":"8"}
        ]})).unwrap();
        assert!(startup.startup_only);
        assert_eq!(startup.expected_plcs, [Some(7), Some(8)]);
        assert_eq!(startup.stations[0].config_generation.as_deref(), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        for malformed in [
            json!({"startup_only":true,"selections":[{"config_id":"2","plc_id":"7"},{"config_id":"3"}]}),
            json!({"startup_only":"true","selections":[{"config_id":"2","plc_id":"7"}]}),
            json!({"startup_only":true,"selections":[{"config_id":"2","plc_id":"07"}]}),
            json!({"startup_only":true,"unexpected":true,"selections":[{"config_id":"2","plc_id":"7"}]}),
        ] {
            assert!(arm_request(&malformed).is_err());
        }
    }

    #[test]
    fn failed_startup_cannot_replay_in_one_session_or_block_manual_connection() {
        let data = tempfile::tempdir().unwrap();
        let settings = data.path().join("unused-settings.db");
        let resources = Arc::new(RuntimeResources::default());
        let mut standby = Standby::new(Arc::clone(&resources));
        let mut runtime = FactoryRuntime::default();
        let startup = json!({"startup_only":true,"selections":[{"config_id":"1","plc_id":"2"}]});
        let manual = json!({"selections":[{"config_id":"1","plc_id":"2"}]});
        // Every activation is confined to a temporary directory without a
        // protocol declaration, so no code here can acquire a PLC or CPAL device.
        assert_eq!(runtime.start(settings.clone(), data.path().into(), &startup, 11, &resources, || |_| {}).unwrap()["phase"], "preparing");
        let deadline = Instant::now() + Duration::from_secs(2);
        while runtime.in_use() && Instant::now() < deadline {
            runtime.reap(Some(11), &mut standby);
            std::thread::yield_now();
        }
        assert_eq!(runtime.status(11)["phase"], "faulted");
        assert_eq!(runtime.start(settings.clone(), data.path().into(), &startup, 11, &resources, || |_| {}).unwrap_err().0, "PLC_STARTUP_ALREADY_ATTEMPTED");
        assert_eq!(runtime.start(settings.clone(), data.path().into(), &manual, 11, &resources, || |_| {}).unwrap()["phase"], "preparing");
        assert!(runtime.try_shutdown(&mut standby, Duration::from_secs(2)));
        assert_eq!(runtime.start(settings, data.path().into(), &startup, 12, &resources, || |_| {}).unwrap()["phase"], "preparing");
        assert!(runtime.try_shutdown(&mut standby, Duration::from_secs(2)));
    }

    #[test]
    fn station_status_reports_finish_wait_without_replacing_station_or_run_details() {
        let mut view = StationObservation {
            phase: Phase::Pending, pending: None, gap: None, overflow: None, detail: None,
        };
        let mut run = StationRun::from_started(json!({"run_id":"run-1"}), None, Arc::new(OnceLock::new()));
        for run in [None, Some(&run)] {
            let status = station_status(1, view.clone(), run, None, true);
            assert_eq!(status["detail"], "等待 PLC 复位完成位");
            assert_eq!(status["run_phase"], json!(run.map(|r| r.phase)));
        }
        run.phase = "sending_result";
        assert_eq!(station_status(1, view.clone(), Some(&run), None, true)["detail"], "等待 PLC 复位完成位");
        assert!(station_status(1, view.clone(), Some(&run), None, false)["detail"].is_null());
        run.detail = Some("run detail".into());
        assert_eq!(station_status(1, view.clone(), Some(&run), None, true)["detail"], "run detail");
        view.detail = Some("station detail".into());
        assert_eq!(station_status(1, view, Some(&run), None, true)["detail"], "station detail");
    }

    #[test]
    fn station_status_serializes_integral_speed_as_a_float() {
        use jingchen_backend::{
            plc_trigger::{DetectedTrigger, TriggerId},
            qpc_alignment::TriggerQpc,
        };

        let workorder = Arc::new(OnceLock::from(ObservedWorkorder {
            trigger: DetectedTrigger {
                id: TriggerId {
                    generation: 1,
                    sequence: 1,
                },
                observed: TriggerQpc::new(10, 1000).unwrap(),
                audio_generation: None,
            },
            config_id: 1,
            plc_id: 2,
            sn: None,
            model: None,
            rotation_speed: Some(1500.0),
            torque: None,
            torque_source: None,
            torque_status: None,
        }));
        let run = StationRun::from_started(json!({"run_id":"run-1"}), None, workorder);
        let view = StationObservation {
            phase: Phase::Pending,
            pending: None,
            gap: None,
            overflow: None,
            detail: None,
        };
        let status = station_status(1, view, Some(&run), None, false);
        assert_eq!(status["workorder"]["rotation_speed"].to_string(), "1500.0");
    }

    #[test]
    fn pending_offers_block_disarm_and_fifo_queue_keeps_latest_while_pruning_confirmed() {
        let workorder = Arc::new(OnceLock::new());
        let mut queue = VecDeque::from([
            StationRun::from_error("err".into(), None, Arc::clone(&workorder)),
            StationRun {
                capture_id: None,
                id: Some("run-1".into()),
                phase: "confirmed",
                detail: None,
                analysis: None,
                completion: None,
                receipt: None,
                workorder: Arc::clone(&workorder),
            },
            StationRun {
                capture_id: None,
                id: Some("run-2".into()),
                phase: "capturing",
                detail: None,
                analysis: None,
                completion: None,
                receipt: None,
                workorder,
            },
        ]);
        queue[0].phase = "confirmed";
        while queue.len() > 1 && queue.front().is_some_and(|run| run.phase == "confirmed") {
            queue.pop_front();
        }
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.front().unwrap().id.as_deref(), Some("run-2"));
        assert_eq!(queue.front().unwrap().phase, "capturing");
    }

    #[test]
    fn station_run_tracks_stable_capture_id_across_deferred_plc_sn_resolution() {
        let capture_id = "11111111-1111-4111-8111-111111111111";
        let initial_run_id = "NOSN_20261203_083015_AAAAAA";
        let final_run_id = "PLC-SN-8899_20261203_083016_BBBBBB";
        let audio_id = "22222222-2222-4222-8222-222222222222";
        let workorder = Arc::new(OnceLock::new());
        let (tx, _rx) = mpsc::sync_channel(1);
        let mut run = StationRun::from_started(
            json!({"capture_id": capture_id, "run_id": initial_run_id}),
            Some(tx),
            workorder,
        );
        assert_eq!(run.capture_id.as_deref(), Some(capture_id));
        assert_eq!(run.id.as_deref(), Some(initial_run_id));

        let temp = tempfile::tempdir().unwrap();
        let cfg_path = temp.path().join("cfg.db");
        let run_path = temp.path().join("run_v2.db");
        let mut analysis = AnalysisJobs::default();
        let resources = Arc::new(RuntimeResources::default());
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        let paths = AnalysisInputPaths {
            configuration: &cfg_path,
            runs: &run_path,
        };

        // Mid-capture: S7 workorder resolves PLC-SN-8899, changing recording["run_id"] while keeping capture_id!
        let mid_capture = vec![json!({
            "capture_id": capture_id,
            "run_id": final_run_id,
            "phase": "capturing",
        })];
        run.advance(Some(&mid_capture), &mut analysis, paths, 1, &resources, &gate);
        assert_eq!(run.phase, "capturing");
        assert_eq!(run.id.as_deref(), Some(final_run_id));

        let view = StationObservation {
            phase: Phase::Pending,
            pending: None,
            gap: None,
            overflow: None,
            detail: None,
        };
        let status = station_status(1, view, Some(&run), None, false);
        assert_eq!(status["capture_id"], capture_id);
        assert_eq!(status["run_id"], final_run_id);

        // Saved: latches final_run_id and starts initial analysis with final_run_id + audio_id
        let saved = vec![json!({
            "capture_id": capture_id,
            "run_id": final_run_id,
            "audio_id": audio_id,
            "phase": "saved",
        })];
        run.advance(Some(&saved), &mut analysis, paths, 1, &resources, &gate);
        assert_eq!(run.id.as_deref(), Some(final_run_id));
        assert_eq!(run.phase, "analyzing");
        assert_eq!(run.analysis.as_ref().unwrap().audio_id, audio_id);
        analysis.shutdown();
    }
}
