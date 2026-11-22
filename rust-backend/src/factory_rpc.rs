//! Each PLC connection has its own I/O owner. One sidecar scheduler owns
//! recording admission through judgment and result publication.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jingchen_backend::audio_generation::ActiveAudioGeneration;
use jingchen_backend::capture_manifest::JudgmentLabel;
use jingchen_backend::config_id_history::SelectionGenerations;
use jingchen_backend::plc_trigger::{
    DetectedTrigger, Observation, PlcTriggerTracker, ResetOutcome, Resolution, Submission,
    TriggerId, TriggerPhase,
};
use jingchen_backend::qpc_alignment::QpcClock;
use rusqlite::{types::ValueRef, OptionalExtension};
use serde_json::{json, Value};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

use crate::capture_rpc::{
    FactoryJudgment, FactoryObservation, FactoryResetPermit, FactoryWorkorder, RecordingController,
};
use crate::factory_plan;
use crate::plc_link::IdleLinks;
use crate::plc_profile::{
    ConnectionSettings, PlcProtocol, PlcWorkorder, Profile, PublishedResult, ResultMetrics, ResultValues,
};
use crate::plc_transport::{PlcTransport, S7Transport};
use crate::runtime_resources::{RuntimeResources, Work};
use crate::test_run_plan::TestRunPlan;
use crate::{auth, database, Backend};

type RpcError = (&'static str, String);

pub(crate) const TICK: Duration = Duration::from_millis(8);
const ADMISSION_RETRY: Duration = Duration::from_millis(24);
const ADMISSION_WAIT: Duration = Duration::from_secs(1);
const EXPIRED_OFFER: &str = "PLC 启动请求已超过录音准入时间，请复位后重发";

#[derive(Default)]
pub(crate) struct FactoryController {
    arm: Option<Arm>,
    idle_selection: IdleSelectionReader,
}

struct IdleSelectionKey {
    database: PathBuf,
    login: Arc<AtomicBool>,
    config_ids: Vec<i64>,
    generations: Option<SelectionGenerations>,
    check_revision: u64,
}

impl IdleSelectionKey {
    fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.login, &other.login)
            && self.database == other.database
            && self.config_ids == other.config_ids
            && self.generations == other.generations
            && self.check_revision == other.check_revision
    }
}

enum IdleBinding {
    Unbound,
    Invalid,
    ConfigMissing,
    StationMissing(i64),
    Station { id: i64, name: String, settings: Option<ConnectionSettings> },
}

type IdleSelectionResult = Result<Vec<IdleBinding>, ()>;

struct PendingIdleSelection {
    key: Arc<IdleSelectionKey>,
    capture_generation: u64,
    thread: JoinHandle<IdleSelectionResult>,
}

#[derive(Default)]
struct IdleSelectionReader {
    pending: Option<PendingIdleSelection>,
    readback: Option<(Arc<IdleSelectionKey>, IdleSelectionResult)>,
}

impl IdleSelectionReader {
    fn snapshot(&mut self, key: IdleSelectionKey, links: &IdleLinks, resources: &Arc<RuntimeResources>) -> Value {
        let generation = resources.capture_generation();
        if self.pending.as_ref().is_some_and(|read| read.thread.is_finished()) {
            let read = self.pending.take().expect("finished idle configuration read");
            let result = read.thread.join().unwrap_or(Err(()));
            if read.capture_generation == generation && read.key.matches(&key) {
                self.readback = Some((read.key, result));
            }
        }
        let key = Arc::new(key);
        let current = self.readback.as_ref().filter(|(saved, _)| saved.matches(&key));
        let bindings = current.and_then(|(_, result)| result.as_ref().ok());
        let rows: Vec<_> = key.config_ids.iter().enumerate().map(|(index, &id)| {
            idle_station_row(id, bindings.and_then(|rows| rows.get(index)), links)
        }).collect();
        if current.is_none() && self.pending.is_none() && generation % 2 == 0 {
            let worker_key = Arc::clone(&key);
            let worker_resources = Arc::clone(resources);
            match thread::Builder::new().name("plc-idle-selection".into()).spawn(move || {
                crate::runtime_resources::lower_current_thread_priority();
                let login = Arc::clone(&worker_key.login);
                let cancelled = move || !login.load(Ordering::Acquire)
                    || worker_resources.capture_generation() != generation;
                read_idle_bindings(&worker_key.database, &worker_key.config_ids, worker_key.generations.as_ref(), cancelled)
            }) {
                Ok(thread) => self.pending = Some(PendingIdleSelection { key: Arc::clone(&key), capture_generation:generation, thread }),
                Err(_) => self.readback = Some((Arc::clone(&key), Err(()))),
            }
        }
        json!({"check_revision":key.check_revision, "rows":rows})
    }
}

fn idle_station_row(config_id: i64, binding: Option<&IdleBinding>, links: &IdleLinks) -> Value {
    let (plc_id, station, phase) = match binding {
        None => (None, None, "unchecked"),
        Some(IdleBinding::Unbound) => (None, None, "unbound"),
        Some(IdleBinding::Invalid) => (None, None, "invalid"),
        Some(IdleBinding::ConfigMissing) => (None, None, "config_missing"),
        Some(IdleBinding::StationMissing(id)) => (Some(*id), None, "station_missing"),
        Some(IdleBinding::Station { id, name, settings }) => (Some(*id), Some(name),
            settings.as_ref().map_or("invalid", |settings| links.operator_phase(*id, settings))),
    };
    json!({"config_id":config_id.to_string(), "plc_id":plc_id.map(|id|id.to_string()), "station":station, "phase":phase})
}

fn read_idle_bindings(
    path: &Path,
    config_ids: &[i64],
    generations: Option<&SelectionGenerations>,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> IdleSelectionResult {
    if cancelled() { return Err(()); }
    let conn = database::open_plc_control(path).map_err(|_| ())?;
    let deadline = Instant::now() + Duration::from_millis(250);
    let deadline_reached = move || cancelled() || Instant::now() >= deadline;
    conn.progress_handler(500, Some(deadline_reached.clone()));
    read_idle_bindings_on(&conn, config_ids, generations, deadline_reached)
}

fn read_idle_bindings_on(
    conn: &rusqlite::Connection, config_ids: &[i64], generations: Option<&SelectionGenerations>,
    cancelled: impl Fn() -> bool,
) -> IdleSelectionResult {
    let tx = conn.unchecked_transaction().map_err(|_| ())?;
    if let Some(generations) = generations { generations.verify(&tx).map_err(|_| ())?; }
    let supports_binding: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('test_config_table', 'main') WHERE name='plc_id' COLLATE NOCASE)",
        [], |row| row.get(0),
    ).map_err(|_| ())?;
    let mut bindings = tx.prepare(if supports_binding {
        "SELECT plc_id FROM main.test_config_table WHERE config_id=?1 LIMIT 2"
    } else {
        "SELECT NULL FROM main.test_config_table WHERE config_id=?1 LIMIT 2"
    }).map_err(|_| ())?;
    let mut result = Vec::with_capacity(config_ids.len());
    for &id in config_ids {
        if cancelled() { return Err(()); }
        let mut rows = bindings.query([id]).map_err(|_| ())?;
        let plc_id = match rows.next().map_err(|_| ())? {
            None => { result.push(IdleBinding::ConfigMissing); continue; }
            Some(row) => match row.get_ref(0).map_err(|_| ())? {
                ValueRef::Null => Ok(None),
                ValueRef::Integer(id) if id > 0 => Ok(Some(id)),
                _ => Err(()),
            },
        };
        if rows.next().map_err(|_| ())?.is_some() { return Err(()); }
        result.push(match plc_id {
            Ok(None) => IdleBinding::Unbound,
            Err(()) => IdleBinding::Invalid,
            Ok(Some(id)) => read_idle_station(&tx, id)?,
        });
    }
    drop(bindings);
    tx.commit().map_err(|_| ())?;
    Ok(result)
}

fn read_idle_station(conn: &rusqlite::Connection, id: i64) -> Result<IdleBinding, ()> {
    conn.query_row(
        "SELECT CASE WHEN typeof(plc_name)='text' AND length(CAST(plc_name AS BLOB))<=4096 THEN plc_name END,
             plc_ip,plc_rack,plc_slot,plc_db_number,plc_poll_interval_ms,plc_reconnect_interval_ms
         FROM main.plc_table WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM main.plc_table WHERE id=?1 LIMIT 1 OFFSET 1)",
        [id], |row| {
            let name = row.get::<_, Option<String>>(0)?.filter(|value| !value.trim().is_empty() && !value.contains('\0'));
            Ok(IdleBinding::Station { id, name: name.unwrap_or_else(|| format!("PLC {id}")), settings:crate::plc_settings::read_link_settings(row).ok() })
        },
    ).optional().map(|station| station.unwrap_or(IdleBinding::StationMissing(id))).map_err(|_| ())
}

struct Arm {
    id: String,
    config_ids: Vec<i64>,
    config_generations: SelectionGenerations,
    db_path: PathBuf,
    _database: File,
    stations: Vec<Station>,
    active: Option<Run>,
    waiting_offer: Option<Offer>,
    last_admitted: Option<Admitted>,
    manual_work: bool,
    available_since: Instant,
    disarming: bool,
    disarm_after_review: bool,
}

struct Station {
    plan: TestRunPlan,
    plc_id: i64,
    name: String,
    worker: Worker,
    last_result: Option<PublishedResult>,
    fault: Option<String>,
}

struct Offer {
    station: usize,
    trigger: DetectedTrigger,
    reply: SyncSender<Command>,
    workorder: PlcWorkorder,
    offered: Instant,
}

struct Run {
    offer: Offer,
    job_id: Option<String>,
    retry_at: Instant,
    phase: RunPhase,
}

struct Admitted {
    station: usize,
    job_id: String,
    workorder: PlcWorkorder,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunPhase {
    Starting,
    Resetting,
    Recording,
    Reviewing { since: Instant },
    Publishing,
}

impl RunPhase {
    fn name(self) -> &'static str {
        match self {
            Self::Starting | Self::Resetting => "starting",
            Self::Recording => "recording",
            Self::Reviewing { .. } => "reviewing",
            Self::Publishing => "publishing",
        }
    }
}

struct Worker {
    thread: JoinHandle<()>,
    activate: Option<SyncSender<Option<Arc<AtomicBool>>>>,
    stopping: Arc<AtomicBool>,
    link: Arc<Mutex<LinkView>>,
    events: Receiver<Event>,
}

struct LinkView {
    phase: &'static str,
    detail: Option<String>,
}

enum Event {
    Trigger {
        trigger: DetectedTrigger,
        observed_at: Instant,
        order: PlcWorkorder,
        reply: SyncSender<Command>,
    },
    Acknowledged(TriggerId),
    Published(TriggerId, PublishedResult),
    Fault(String),
}

enum Command {
    Reset(FactoryResetPermit),
    Publish(ResultValues),
    Skip(String),
    Reject(String),
}

impl FactoryController {
    pub(crate) fn armed(&self) -> bool {
        self.arm.is_some()
    }

    pub(crate) fn call(
        &mut self,
        method: &str,
        backend: &Backend,
        params: &Value,
        resources: &Arc<RuntimeResources>,
        input_closed: &Arc<AtomicBool>,
        idle_links: &mut IdleLinks,
        before_arm: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        match method {
            "factory.status" => {
                let mut snapshot = self.snapshot();
                if self.arm.is_none() && params.get("config_ids").is_some() {
                    if let Some(login) = idle_links.operator_session().cloned() {
                        let config_ids = factory_plan::parse_ids(params)?;
                        let generations = SelectionGenerations::parse(params, &config_ids)?;
                        let check_revision = params.get("check_revision").and_then(Value::as_u64)
                            .filter(|&value| value <= 9_007_199_254_740_991).ok_or_else(|| {
                                ("INVALID_ARGUMENT", "PLC 状态核对版本无效".into())
                            })?;
                        snapshot["idle_selection"] = self.idle_selection.snapshot(IdleSelectionKey {
                            database:backend.db_path.clone(), login, config_ids, generations, check_revision,
                        }, idle_links, resources);
                    }
                }
                return Ok(snapshot);
            }
            "factory.arm" => self.arm(
                backend,
                params,
                resources,
                input_closed,
                idle_links,
                before_arm,
            )?,
            "factory.disarm" => {
                let arm = self
                    .arm
                    .as_mut()
                    .filter(|arm| params["arm_id"].as_str() == Some(&arm.id))
                    .ok_or_else(|| ("FACTORY_CHANGED", "PLC 监听会话已变化，请刷新状态".into()))?;
                if arm.disarming || arm.disarm_after_review {
                    return Ok(self.snapshot());
                }
                if arm.reviewing_ai().is_some() {
                    arm.disarm_after_review = true;
                    arm.skip_waiting_offer("PLC 监听正在停止，请复位后重发");
                } else if arm.active.is_some() {
                    return Err((
                        "FACTORY_BUSY",
                        "请等待当前 PLC 任务结束，或先停止测试".into(),
                    ));
                } else {
                    arm.stop_workers();
                }
            }
            _ => return Err(("METHOD_NOT_FOUND", "未知的 PLC 操作".into())),
        }
        Ok(self.snapshot())
    }

    fn arm(
        &mut self,
        backend: &Backend,
        params: &Value,
        resources: &Arc<RuntimeResources>,
        input_closed: &Arc<AtomicBool>,
        idle_links: &mut IdleLinks,
        before_arm: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        crate::authorize_test_configuration(backend)?;
        let config_ids = factory_plan::parse_ids(params)?;
        let expected = SelectionGenerations::parse(params, &config_ids)?;
        if let Some(arm) = &self.arm {
            if !arm.disarming && arm.config_ids == config_ids {
                if let Some(expected) = expected {
                    expected.verify_matches(&arm.config_generations)?;
                }
                return Ok(());
            }
            return Err(("FACTORY_ARMED", "请先停止当前 PLC 监听".into()));
        }
        before_arm()?;
        let _readiness = resources.begin(Work::Capture)?;
        let db_path = backend
            .db_path
            .canonicalize()
            .map_err(|error| ("DATABASE_ERROR", format!("无法定位数据库：{error}")))?;
        // Pin the database used by the frozen routes until every connection stops.
        let database = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&db_path)
            .map_err(|error| {
                (
                    "DATABASE_ERROR",
                    format!("无法保留监听使用的数据库：{error}"),
                )
            })?;
        let conn =
            database::open_config_check(&db_path).map_err(|message| ("DATABASE_ERROR", message))?;
        let fingerprint =
            auth::device_binding_fingerprint().map_err(|message| ("DEVICE_ERROR", message))?;
        let factory_plan::FrozenArm { routes: plans, generations } =
            factory_plan::load_arm(&conn, &config_ids, &fingerprint, expected.as_ref())?;
        let mut session = [0u8; 16];
        getrandom::fill(&mut session)
            .map_err(|error| ("FACTORY_ERROR", format!("无法创建 PLC 监听编号：{error}")))?;
        let id: String = session.iter().map(|byte| format!("{byte:02x}")).collect();
        let generation = u64::from_le_bytes(session[..8].try_into().expect("8 bytes"))
            .clamp(1, u64::MAX - plans.len() as u64);
        let clock =
            Arc::new(QpcClock::new().map_err(|error| ("FACTORY_ERROR", error.to_string()))?);
        let profiles: Arc<[Profile]> = plans.iter().map(|(_, profile)| profile.clone()).collect();
        let mut arm = Arm {
            id,
            config_ids,
            config_generations: generations,
            db_path,
            _database: database,
            stations: Vec::with_capacity(plans.len()),
            active: None,
            waiting_offer: None,
            last_admitted: None,
            manual_work: false,
            available_since: Instant::now(),
            disarming: false,
            disarm_after_review: false,
        };
        for (index, (plan, profile)) in plans.into_iter().enumerate() {
            match Worker::start(
                index,
                Arc::clone(&profiles),
                generation + index as u64,
                Arc::clone(&clock),
                Arc::clone(input_closed),
            ) {
                Ok(worker) => arm.stations.push(Station {
                    plan,
                    plc_id: profile.plc_id,
                    name: profile.station,
                    worker,
                    last_result: None,
                    fault: None,
                }),
                Err(error) => {
                    // No worker opens its socket before the complete arm
                    // exists. Dropping their gates aborts a partial launch.
                    arm.stop_workers();
                    arm.join_workers();
                    return Err(("FACTORY_ERROR", format!("无法启动 PLC 监听线程：{error}")));
                }
            }
        }
        let handoff = idle_links.park_for_factory(&profiles);
        for (station, profile) in arm.stations.iter_mut().zip(profiles.iter()) {
            station.worker.activate(handoff.closing_socket(profile));
        }
        self.arm = Some(arm);
        Ok(())
    }

    fn snapshot(&self) -> Value {
        self.arm.as_ref().map_or_else(
            || json!({
                "phase":"idle", "arm_id":null, "config_id":null, "config_ids":[], "plc_id":null,
                "station":null, "stations":[], "job_id":null, "workorder":null, "detail":null,
                "can_disarm":false, "can_start_manual":true, "plc_active":false, "last_result":null,
            }),
            Arm::snapshot,
        )
    }

    pub(crate) fn check_manual_start(&self, config_id: i64, params: &Value) -> Result<(), RpcError> {
        if let Some(arm) = &self.arm {
            if !arm.can_start_manual() {
                return Err((
                    "FACTORY_BUSY",
                    "工厂测试正在处理，请等待当前任务结束".into(),
                ));
            }
            if arm.config_ids.first() != Some(&config_id) {
                return Err((
                    "FACTORY_CHANGED",
                    "手动录音使用当前监听顺序的首选配置".into(),
                ));
            }
            if let Some(expected) = SelectionGenerations::parse(params, &[config_id])? {
                expected.verify_matches(&arm.config_generations)?;
            }
        }
        Ok(())
    }

    pub(crate) fn check_scan_start(
        &self,
        arm_id: Option<&str>,
        config_ids: &[i64],
        params: &Value,
    ) -> Result<Option<PathBuf>, RpcError> {
        match &self.arm {
            None if arm_id.is_none() => Ok(None),
            Some(arm) if arm_id == Some(arm.id.as_str()) && arm.config_ids == config_ids => {
                if arm.can_start_manual() {
                    if let Some(expected) = SelectionGenerations::parse(params, config_ids)? {
                        expected.verify_matches(&arm.config_generations)?;
                    }
                    Ok(Some(arm.db_path.clone()))
                } else {
                    Err((
                        "FACTORY_BUSY",
                        "工厂测试正在处理，请等待当前任务结束".into(),
                    ))
                }
            }
            _ => Err((
                "FACTORY_CHANGED",
                "PLC 监听会话或配置顺序已变化，请重新扫码".into(),
            )),
        }
    }

    pub(crate) fn local_started(&mut self) {
        if let Some(arm) = self.arm.as_mut() {
            arm.update_manual_work(true);
        }
    }

    /// Returns true when the recording supervisor takes ownership of an
    /// offered edge, independently of command or renderer polling.
    pub(crate) fn advance(
        &mut self,
        recording: &mut RecordingController,
        resources: &Arc<RuntimeResources>,
    ) -> bool {
        let Some(arm) = &mut self.arm else {
            return false;
        };
        if arm.disarming {
            if arm.workers_finished() {
                self.arm.take().expect("disarming arm").join_workers();
            }
            return false;
        }
        arm.update_manual_work(recording.manual_work_active());
        arm.receive_events();
        if arm.waiting_offer.is_some() || arm.disarm_after_review {
            if let Some(job_id) = arm
                .reviewing_ai()
                .and_then(|(run, _)| run.job_id.as_deref())
            {
                recording.request_factory_ai_yield(job_id);
            }
        }
        arm.advance(recording, resources)
    }

    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> bool {
        let Some(arm) = &mut self.arm else {
            return true;
        };
        if arm.active.is_some() {
            return false;
        }
        arm.stop_workers();
        let started = Instant::now();
        while !arm.workers_finished() {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(TICK));
        }
        self.arm.take().expect("stopped arm").join_workers();
        true
    }

    pub(crate) fn drain_on_disconnect(&mut self) {
        if let Some(mut arm) = self.arm.take() {
            arm.stop_workers();
            drop(arm.active.take());
            arm.join_workers();
        }
    }
}

impl Arm {
    fn reviewing_ai(&self) -> Option<(&Run, Instant)> {
        let run = self.active.as_ref()?;
        let RunPhase::Reviewing { since } = run.phase else {
            return None;
        };
        let station = &self.stations[run.offer.station];
        (station.fault.is_none() && station.plan.has_frozen_ai_tool()).then_some((run, since))
    }

    fn can_disarm(&self) -> bool {
        !self.disarming
            && !self.disarm_after_review
            && (self.active.is_none() || self.reviewing_ai().is_some())
    }

    fn skip_waiting_offer(&mut self, detail: &str) {
        if let Some(offer) = self.waiting_offer.take() {
            offer.skip(detail);
        }
    }

    fn can_start_manual(&self) -> bool {
        !self.disarming && !self.disarm_after_review && self.active.is_none() && !self.manual_work
    }

    fn update_manual_work(&mut self, busy: bool) {
        if busy && !self.manual_work {
            self.last_admitted = None;
        } else if !busy && self.manual_work {
            self.available_since = Instant::now();
        }
        self.manual_work = busy;
    }

    fn snapshot(&self) -> Value {
        let views: Vec<_> = self
            .stations
            .iter()
            .enumerate()
            .map(|(index, station)| {
                if self.disarming {
                    return ("disarming", None);
                }
                if station.fault.is_some() {
                    return ("fault", station.fault.clone());
                }
                if let Some(run) = self
                    .active
                    .as_ref()
                    .filter(|run| run.offer.station == index)
                {
                    return (run.phase.name(), None);
                }
                let view = station
                    .worker
                    .link
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                (view.phase, view.detail.clone())
            })
            .collect();
        let (focus, job_id, workorder) = if let Some(run) = &self.active {
            (
                run.offer.station,
                run.job_id.as_deref(),
                Some(&run.offer.workorder),
            )
        } else if let Some(last) = &self.last_admitted {
            (
                last.station,
                Some(last.job_id.as_str()),
                Some(&last.workorder),
            )
        } else {
            (0, None, None)
        };
        let station = &self.stations[focus];
        let phase = if self.disarm_after_review {
            "disarming"
        } else if self.disarming || self.active.is_some() {
            views[focus].0
        } else {
            ["ready", "waiting_low", "connecting"]
                .into_iter()
                .find(|phase| views.iter().any(|view| view.0 == *phase))
                .unwrap_or("fault")
        };
        let stations: Vec<_> = self.stations.iter().zip(&views).map(|(station, (phase, detail))| {
            json!({
                "config_id":station.plan.config_id().to_string(), "plc_id":station.plc_id.to_string(),
                "station":station.name, "phase":phase, "detail":detail, "last_result":station.last_result,
            })
        }).collect();
        json!({
            "phase":phase, "arm_id":self.id, "config_id":station.plan.config_id().to_string(),
            "config_ids":self.config_ids.iter().map(i64::to_string).collect::<Vec<_>>(),
            "plc_id":station.plc_id.to_string(), "station":station.name, "stations":stations,
            "job_id":job_id, "workorder":workorder, "detail":views[focus].1,
            "can_disarm":self.can_disarm(),
            "can_start_manual":self.can_start_manual(), "plc_active":self.active.is_some(),
            "last_result":station.last_result,
        })
    }

    fn stop_workers(&mut self) {
        self.disarming = true;
        self.disarm_after_review = false;
        self.skip_waiting_offer("PLC 监听正在停止，请复位后重发");
        for station in &mut self.stations {
            station.worker.stop();
        }
    }

    fn workers_finished(&self) -> bool {
        self.stations
            .iter()
            .all(|station| station.worker.thread.is_finished())
    }

    fn join_workers(self) {
        for station in self.stations {
            let _ = station.worker.thread.join();
        }
    }

    fn receive_events(&mut self) {
        if self.waiting_offer.as_ref().is_some_and(Offer::expired) {
            self.skip_waiting_offer(EXPIRED_OFFER);
        }
        let mut next: Option<Offer> = None;
        for index in 0..self.stations.len() {
            while let Ok(event) = self.stations[index].worker.events.try_recv() {
                match event {
                    Event::Trigger {
                        trigger,
                        observed_at,
                        order,
                        reply,
                    } => {
                        let offer = Offer {
                            station: index,
                            trigger,
                            workorder: order,
                            offered: observed_at,
                            reply,
                        };
                        let can_wait = self
                            .reviewing_ai()
                            .is_some_and(|(run, since)| offer.competing_during(run, since));
                        if let Some(detail) = &self.stations[index].fault {
                            let _ = offer.reply.try_send(Command::Reject(detail.clone()));
                        } else if self.disarming || self.disarm_after_review {
                            offer.skip("PLC 监听正在停止，请复位后重发");
                        } else if (self.active.is_some() && !can_wait)
                            || self.waiting_offer.is_some()
                            || self.manual_work
                            || offer.offered < self.available_since
                        {
                            offer.skip("有其他测试正在处理，请拉低开始位后重新触发");
                        } else if offer.expired() {
                            offer.skip(EXPIRED_OFFER);
                        } else {
                            offer.compete(&mut next);
                        }
                    }
                    Event::Acknowledged(id) => {
                        if let Some(run) = self.active.as_mut().filter(|run| {
                            run.matches(index, id) && run.phase == RunPhase::Resetting
                        }) {
                            run.phase = RunPhase::Recording;
                        }
                    }
                    Event::Published(id, result) => {
                        if self.active.as_ref().is_some_and(|run| {
                            run.matches(index, id) && run.phase == RunPhase::Publishing
                        }) {
                            self.stations[index].last_result = Some(result);
                            self.release_run();
                            if self.disarm_after_review {
                                self.stop_workers();
                            } else if let Some(waiting) = self.waiting_offer.take() {
                                // This offer was qualified during review and
                                // keeps the original observation and deadline.
                                if waiting.expired() {
                                    waiting.skip(EXPIRED_OFFER);
                                } else {
                                    waiting.compete(&mut next);
                                }
                            }
                        }
                    }
                    Event::Fault(detail) => self.stations[index].fault = Some(detail),
                }
            }
            let station = &mut self.stations[index];
            if station.worker.thread.is_finished() {
                station
                    .fault
                    .get_or_insert_with(|| "PLC 监听线程已退出，请核对工位状态".into());
            }
        }
        if self
            .waiting_offer
            .as_ref()
            .is_some_and(|offer| self.stations[offer.station].fault.is_some())
        {
            self.skip_waiting_offer("等待录音的 PLC 工位已停止，请核对工位状态");
        }
        if let Some(offer) = next {
            if self.disarming || self.disarm_after_review {
                offer.skip("PLC 监听正在停止，请复位后重发");
            } else if let Some(detail) = &self.stations[offer.station].fault {
                let _ = offer.reply.try_send(Command::Reject(detail.clone()));
            } else if offer.expired() {
                offer.skip(EXPIRED_OFFER);
            } else if self.active.is_some() {
                self.waiting_offer = Some(offer);
            } else {
                self.active = Some(Run {
                    offer,
                    job_id: None,
                    retry_at: Instant::now(),
                    phase: RunPhase::Starting,
                });
            }
        }
    }

    fn advance(
        &mut self,
        recording: &mut RecordingController,
        resources: &Arc<RuntimeResources>,
    ) -> bool {
        let Some(run) = self.active.as_mut() else {
            return false;
        };
        let station = &mut self.stations[run.offer.station];
        if station.fault.is_some() {
            if run
                .job_id
                .as_deref()
                .and_then(|id| recording.factory_observation(id))
                .is_none_or(|observation| !capture_active(observation.phase))
            {
                self.skip_waiting_offer("上一工位 PLC 结果尚未确认，请复位后重发");
                self.disarm_after_review = false;
                self.release_run();
            }
            return false;
        }

        let Some(job_id) = run.job_id.as_deref() else {
            if run.offer.expired() {
                let run = self.release_run().expect("waiting admission");
                run.offer.skip(EXPIRED_OFFER);
                return false;
            }
            if Instant::now() < run.retry_at {
                return false;
            }
            let workorder = FactoryWorkorder {
                plc_id: station.plc_id,
                sn: run.offer.workorder.sn.clone(),
                model: run.offer.workorder.model.clone(),
                arm_id: self.id.clone(),
                sequence: run.offer.trigger.id.sequence,
                observed_qpc: run.offer.trigger.observed.ticks(),
                qpc_frequency: run.offer.trigger.observed.frequency_hz(),
            };
            match recording.start_factory(
                self.db_path.clone(),
                station.plan.clone(),
                workorder,
                resources,
                || Ok(()),
            ) {
                Ok(job_id) => {
                    self.last_admitted = Some(Admitted {
                        station: run.offer.station,
                        job_id: job_id.clone(),
                        workorder: run.offer.workorder.clone(),
                    });
                    run.job_id = Some(job_id);
                    return true;
                }
                Err(("BACKEND_BUSY" | "STORAGE_BUSY" | "CAPTURE_BUSY", _)) => {
                    run.retry_at = Instant::now() + ADMISSION_RETRY;
                }
                Err((_, detail)) => self.fault_run(detail),
            }
            return false;
        };

        let Some(observation) = recording.factory_observation(job_id) else {
            self.fault_run("PLC 录音任务待核对".into());
            return false;
        };
        if run.phase == RunPhase::Starting {
            if let Some(permit) = recording.factory_reset_permit(job_id) {
                run.phase = RunPhase::Resetting;
                if run.offer.reply.try_send(Command::Reset(permit)).is_err() {
                    station.fault = Some("PLC 开始位复位尚未确认".into());
                }
            } else if !capture_active(observation.phase) {
                self.fault_run(
                    observation
                        .detail
                        .unwrap_or_else(|| "录音未能在 PLC 确认前进入采样".into()),
                );
            }
        } else if matches!(run.phase, RunPhase::Recording | RunPhase::Reviewing { .. })
            && !capture_active(observation.phase)
        {
            if let Some(values) = result_values(observation) {
                run.phase = RunPhase::Publishing;
                if run.offer.reply.try_send(Command::Publish(values)).is_err() {
                    station.fault = Some("PLC 结果传递待核对".into());
                }
            } else if run.phase == RunPhase::Recording {
                run.phase = RunPhase::Reviewing {
                    since: Instant::now(),
                };
            }
        }
        false
    }

    fn fault_run(&mut self, detail: String) {
        if let Some(run) = &self.active {
            let _ = run.offer.reply.try_send(Command::Reject(detail.clone()));
            self.stations[run.offer.station].fault = Some(detail);
        }
    }

    fn release_run(&mut self) -> Option<Run> {
        self.available_since = Instant::now();
        self.active.take()
    }
}

impl Offer {
    fn competing_during(&self, run: &Run, review_started: Instant) -> bool {
        self.station != run.offer.station && self.offered >= review_started
    }

    fn expired(&self) -> bool {
        self.offered.elapsed() >= ADMISSION_WAIT
    }

    fn compete(self, next: &mut Option<Self>) {
        let detail = "另一工位的启动信号已获准，请复位后重发";
        if next.as_ref().is_none_or(|previous| {
            (self.offered, self.station) < (previous.offered, previous.station)
        }) {
            if let Some(previous) = next.replace(self) {
                previous.skip(detail);
            }
        } else {
            self.skip(detail);
        }
    }

    fn skip(self, detail: &str) {
        let _ = self.reply.try_send(Command::Skip(detail.to_owned()));
    }
}

impl Run {
    fn matches(&self, station: usize, id: TriggerId) -> bool {
        self.offer.station == station && self.offer.trigger.id == id
    }
}

fn capture_active(phase: &str) -> bool {
    matches!(
        phase,
        "preparing" | "starting" | "capturing" | "stopping" | "finalizing"
    )
}

fn result_values(observation: FactoryObservation) -> Option<ResultValues> {
    let (outcome, error_code, metrics) =
        if observation.phase != "record_committed" || !observation.admitted {
            ("error", "1", ResultMetrics::default())
        } else {
            match observation.judgment {
                FactoryJudgment::Pending => return None,
                FactoryJudgment::Unavailable(_) => ("error", "2", ResultMetrics::default()),
                FactoryJudgment::Persisted { label, metrics } => {
                    let outcome = match label {
                        JudgmentLabel::Ok => "ok",
                        JudgmentLabel::Ng => "ng",
                    };
                    (outcome, "0", metrics)
                }
            }
        };
    Some(ResultValues {
        summary: PublishedResult {
            outcome,
            audio_data_id: observation.audio_data_id,
            error_code,
        },
        metrics,
    })
}

impl Worker {
    fn start(
        index: usize,
        profiles: Arc<[Profile]>,
        generation: u64,
        clock: Arc<QpcClock>,
        input_closed: Arc<AtomicBool>,
    ) -> std::io::Result<Self> {
        let stopping = Arc::new(AtomicBool::new(false));
        let link = Arc::new(Mutex::new(LinkView {
            phase: "connecting",
            detail: None,
        }));
        let (event_sender, events) = mpsc::sync_channel(4);
        let (activate, activation) = mpsc::sync_channel::<Option<Arc<AtomicBool>>>(1);
        let thread = {
            let stopping = Arc::clone(&stopping);
            let link = Arc::clone(&link);
            thread::Builder::new()
                .name("plc-station".into())
                .spawn(move || {
                    let Ok(retiring) = activation.recv() else {
                        return;
                    };
                    if let Some(retiring) = retiring {
                        while retiring.load(Ordering::Acquire) {
                            if stopping.load(Ordering::Acquire)
                                || input_closed.load(Ordering::Acquire)
                            {
                                return;
                            }
                            thread::park_timeout(TICK);
                        }
                    }
                    let observer = ActiveAudioGeneration::new(0);
                    let mut tracker =
                        PlcTriggerTracker::new(generation).expect("nonzero station generation");
                    let station = LinkWorker {
                        events: &event_sender,
                        stopping: &stopping,
                        input_closed: &input_closed,
                        link: &link,
                        observer,
                        clock,
                    };
                    station.connect_and_run(&profiles[index], &profiles, &mut tracker);
                })?
        };
        Ok(Self {
            thread,
            activate: Some(activate),
            stopping,
            link,
            events,
        })
    }

    fn activate(&mut self, retiring: Option<Arc<AtomicBool>>) {
        if let Some(activate) = self.activate.take() {
            let _ = activate.try_send(retiring);
        }
    }

    fn stop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        // Close an unused launch gate as well as waking an active worker.
        drop(self.activate.take());
        self.thread.thread().unpark();
    }
}

struct LinkWorker<'a> {
    events: &'a SyncSender<Event>,
    stopping: &'a AtomicBool,
    input_closed: &'a AtomicBool,
    link: &'a Mutex<LinkView>,
    observer: ActiveAudioGeneration,
    clock: Arc<QpcClock>,
}

enum LinkEnd {
    Disconnected(String),
    Fault(String),
    Stopped,
}

enum TriggerEnd {
    Published,
    Skipped(String),
}

impl LinkWorker<'_> {
    fn connect_and_run(
        &self,
        profile: &Profile,
        profiles: &[Profile],
        tracker: &mut PlcTriggerTracker,
    ) {
        while !self.is_stopping() {
            let result = S7Transport::connect(
                &profile.endpoint.ip().to_string(),
                profile.endpoint.port(),
                profile.rack,
                profile.slot,
            )
            .and_then(|mut io| {
                profile
                    .bind_for_arm(&mut io, profiles, || self.is_stopping())
                    .map(|protocol| (io, protocol))
            });
            let end = match result {
                Ok((mut io, protocol)) => self.poll(&protocol, &mut io, tracker, profile.poll),
                Err(detail) => LinkEnd::Disconnected(detail),
            };
            match end {
                LinkEnd::Disconnected(detail) => {
                    tracker.disconnected();
                    self.view("connecting", Some(detail));
                    self.wait(profile.reconnect);
                }
                LinkEnd::Fault(detail) => {
                    let _ = self.emit(Event::Fault(detail));
                    return;
                }
                LinkEnd::Stopped => return,
            }
        }
    }

    fn poll(
        &self,
        protocol: &PlcProtocol,
        io: &mut impl PlcTransport,
        tracker: &mut PlcTriggerTracker,
        interval: Duration,
    ) -> LinkEnd {
        let mut ready = false;
        self.view("waiting_low", None);
        while !self.is_stopping() {
            let level = match protocol.start(io) {
                Ok(level) => level,
                Err(detail) => return LinkEnd::Disconnected(detail),
            };
            let stamp = match self.observer.stamp_plc_level(level, &self.clock) {
                Ok(stamp) => stamp,
                Err(error) => return LinkEnd::Fault(format!("无法记录 PLC 观测时间：{error}")),
            };
            let observed_at = Instant::now();
            if !ready {
                match protocol.finish(io) {
                    Ok(false) if !level => {
                        ready = true;
                        self.view("ready", None);
                    }
                    Ok(_) => {
                        self.wait(interval);
                        continue;
                    }
                    Err(detail) => return LinkEnd::Disconnected(detail),
                }
            }
            match tracker.observe_bound(stamp) {
                Ok(Observation::Detected(trigger)) => {
                    let detail = match self.run_trigger(protocol, io, tracker, trigger, observed_at)
                    {
                        Ok(TriggerEnd::Published) => None,
                        Ok(TriggerEnd::Skipped(detail)) => Some(detail),
                        Err(_) if self.is_stopping() => return LinkEnd::Stopped,
                        Err(detail) => return LinkEnd::Fault(detail),
                    };
                    // A completion or a rejected offer both require a fresh
                    // low handshake before another rising edge is eligible.
                    ready = false;
                    self.view("waiting_low", detail);
                }
                Ok(_) => {}
                Err(error) => return LinkEnd::Fault(format!("PLC 触发跟踪异常：{error:?}")),
            }
            if !level {
                if let Some(pending) = tracker
                    .pending()
                    .filter(|pending| pending.phase == TriggerPhase::Rejected)
                {
                    if let Err(error) = tracker.acknowledge_rejection(pending.event.id) {
                        return LinkEnd::Fault(format!("无法确认已跳过的 PLC 请求：{error:?}"));
                    }
                }
            }
            self.wait(interval);
        }
        LinkEnd::Stopped
    }

    fn run_trigger(
        &self,
        protocol: &PlcProtocol,
        io: &mut impl PlcTransport,
        tracker: &mut PlcTriggerTracker,
        trigger: DetectedTrigger,
        observed_at: Instant,
    ) -> Result<TriggerEnd, String> {
        let order = protocol.workorder(io)?;
        if self.is_stopping() || protocol.finish(io)? || !protocol.start(io)? {
            return Err("PLC 未保持开始请求或上次结果尚未取走".into());
        }
        let (reply, commands) = mpsc::sync_channel(1);
        let id = trigger.id;
        let result = tracker
            .submit(id, |trigger| {
                if self
                    .emit(Event::Trigger {
                        trigger,
                        observed_at,
                        order: order.clone(),
                        reply,
                    })
                    .is_ok()
                {
                    Submission::Submitted
                } else {
                    Submission::NotSubmitted
                }
            })
            .map_err(|error| format!("无法提交 PLC 触发：{error:?}"))?;
        if result != Submission::Submitted {
            return Err("录音调度未接收 PLC 请求".into());
        }
        let permit = match self.command(&commands)? {
            Command::Reset(permit) => permit,
            Command::Skip(detail) => {
                tracker
                    .resolve(id, Resolution::Rejected)
                    .map_err(|error| format!("无法跳过 PLC 请求：{error:?}"))?;
                return Ok(TriggerEnd::Skipped(detail));
            }
            Command::Reject(detail) => {
                let _ = tracker.resolve(id, Resolution::Rejected);
                return Err(detail);
            }
            Command::Publish(_) => return Err("PLC 请求复位前收到结果".into()),
        };
        protocol.verify_reset_layout(io, || self.is_stopping())?;
        if protocol.workorder(io)? != order || protocol.finish(io)? || !protocol.start(io)? {
            return Err("PLC 等待录音期间修改了当前工单或握手位".into());
        }
        if self.is_stopping() || !permit.begin_reset() {
            return Err("写入开始位前，当前录音已停止或出现故障".into());
        }
        tracker
            .resolve(id, Resolution::Accepted)
            .map_err(|error| format!("无法确认 PLC 触发：{error:?}"))?;
        let mut failed = None;
        let reset = tracker
            .try_reset(id, || match protocol.reset_start(io) {
                Ok(()) => ResetOutcome::Confirmed,
                Err(detail) => {
                    failed = Some(detail);
                    ResetOutcome::OutcomeUnknown
                }
            })
            .map_err(|error| format!("PLC 复位状态待核对：{error:?}"))?;
        if reset != ResetOutcome::Confirmed {
            return Err(format!(
                "PLC 开始位复位结果待核对：{}",
                failed.unwrap_or_default()
            ));
        }
        if !permit.confirm_reset() {
            return Err("PLC 已回复开始位复位，录音确认期限已过".into());
        }
        drop(permit);
        self.emit(Event::Acknowledged(id))?;
        let values = match self.command(&commands)? {
            Command::Publish(values) => values,
            Command::Skip(_) => return Err("PLC 开始位已复位，无法跳过当前请求".into()),
            Command::Reject(detail) => return Err(detail),
            Command::Reset(_) => return Err("PLC 开始位已复位，请核对重复命令".into()),
        };
        let result = protocol
            .publish(io, &order, values, || self.is_stopping())
            .map_err(|detail| format!("PLC 结果回写待核对：{detail}"))?;
        self.view("waiting_low", None);
        self.emit(Event::Published(id, result))?;
        Ok(TriggerEnd::Published)
    }

    fn command(&self, commands: &Receiver<Command>) -> Result<Command, String> {
        while !self.is_stopping() {
            match commands.recv_timeout(Duration::from_millis(20)) {
                Ok(command) => return Ok(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err("录音调度已关闭".into()),
            }
        }
        Err("PLC 监听正在停止".into())
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire) || self.input_closed.load(Ordering::Acquire)
    }

    fn wait(&self, duration: Duration) {
        if !self.is_stopping() {
            thread::park_timeout(duration);
        }
    }

    fn view(&self, phase: &'static str, detail: Option<String>) {
        let mut view = self.link.lock().unwrap_or_else(|error| error.into_inner());
        *view = LinkView { phase, detail };
    }

    fn emit(&self, event: Event) -> Result<(), String> {
        self.events
            .try_send(event)
            .map_err(|_| "录音调度 PLC 事件通道不可用".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::qpc_alignment::TriggerQpc;

    #[test]
    fn idle_selection_keeps_order_and_only_discloses_station_status() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, plc_id INTEGER);
             INSERT INTO test_config_table VALUES (1,7),(2,NULL),(3,17),(4,'invalid');
             CREATE TABLE plc_table (id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT,
                 plc_rack INTEGER, plc_slot INTEGER, plc_db_number INTEGER,
                 plc_poll_interval_ms INTEGER, plc_reconnect_interval_ms INTEGER);
             INSERT INTO plc_table VALUES (7,'旧工位','192.0.2.7',0,1,2,250,2500);",
        ).unwrap();
        let ids = [3, 1, 2, 4, 999];
        let rows = read_idle_bindings_on(&conn, &ids, None, || false).unwrap();
        let IdleBinding::Station { settings: Some(settings), .. } = &rows[1] else {
            panic!("first configuration not bound to a readable station");
        };
        let mut links = IdleLinks::default();
        links.start_session(Ok(vec![crate::plc_settings::LinkProfile {
            plc_id: 7, settings: Ok(settings.clone()), connect_on_startup: false,
        }]));
        let view: Vec<_> = ids.iter().zip(&rows).map(|(&id, row)| idle_station_row(id, Some(row), &links)).collect();
        assert_eq!(view, vec![
            json!({"config_id":"3","plc_id":"17","station":null,"phase":"station_missing"}),
            json!({"config_id":"1","plc_id":"7","station":"旧工位","phase":"disconnected"}),
            json!({"config_id":"2","plc_id":null,"station":null,"phase":"unbound"}),
            json!({"config_id":"4","plc_id":null,"station":null,"phase":"invalid"}),
            json!({"config_id":"999","plc_id":null,"station":null,"phase":"config_missing"}),
        ]);
        conn.execute("UPDATE plc_table SET plc_ip='192.0.2.8'", []).unwrap();
        let changed = read_idle_bindings_on(&conn, &[1], None, || false).unwrap();
        assert_eq!(idle_station_row(1, changed.first(), &links)["phase"], "unchecked");
        let checks = std::cell::Cell::new(0);
        assert!(read_idle_bindings_on(&conn, &ids, None, || {
            checks.set(checks.get() + 1);
            checks.get() >= 2
        }).is_err());
        links.shutdown();
    }

    fn offer(station: usize, sequence: u64, offered: Instant) -> (Offer, Receiver<Command>) {
        let (reply, commands) = mpsc::sync_channel(1);
        let offer = Offer {
            station,
            trigger: DetectedTrigger {
                id: TriggerId {
                    generation: 11,
                    sequence,
                },
                observed: TriggerQpc::new(sequence as i64, 1000).expect("valid QPC"),
                audio_generation: None,
            },
            reply,
            workorder: PlcWorkorder {
                sn: format!("SN-{sequence}"),
                model: "model".into(),
            },
            offered,
        };
        (offer, commands)
    }

    #[test]
    fn only_another_station_observed_during_review_can_compete() {
        let observed = Instant::now();
        let since = observed + Duration::from_millis(10);
        let (owner, _commands) = offer(0, 1, observed);
        let owner = Run {
            offer: owner,
            job_id: Some("committed-job".into()),
            retry_at: observed,
            phase: RunPhase::Reviewing { since },
        };
        assert!(!offer(1, 2, observed).0.competing_during(&owner, since));
        assert!(!offer(0, 3, since).0.competing_during(&owner, since));
        assert!(offer(1, 4, since).0.competing_during(&owner, since));
    }

    #[test]
    fn selected_competitor_keeps_its_observation_workorder_and_reply() {
        let now = Instant::now();
        let observed = now - ADMISSION_WAIT;
        let (later, later_commands) = offer(0, 7, now);
        let (earlier, earlier_commands) = offer(1, 8, observed);
        let trigger = earlier.trigger;
        let mut next = Some(later);
        earlier.compete(&mut next);
        assert!(matches!(later_commands.try_recv(), Ok(Command::Skip(_))));

        let chosen = next.expect("earlier offer wins");
        assert_eq!(chosen.trigger, trigger);
        assert_eq!(chosen.workorder.sn, "SN-8");
        assert_eq!(chosen.offered, observed);
        assert!(chosen.expired());
        chosen.skip(EXPIRED_OFFER);
        assert!(matches!(
            earlier_commands.try_recv(),
            Ok(Command::Skip(detail)) if detail == EXPIRED_OFFER
        ));
    }
}
