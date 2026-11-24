//! S7 sessions opened by the saved login preference or a hardware request.
//! Idle owners can publish configuration limits on demand. The factory owner
//! takes the socket boundary before interpreting handshake bits.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::plc_limit_sync::{Attempt, Prepared, Requests};
use crate::plc_profile::{ConnectionSettings, LimitWritePlan, Profile};
use crate::plc_settings::LinkProfile;
use crate::plc_transport::{IdleS7Peer, S7Transport};
use crate::runtime_resources::RuntimeResources;

type Key = (SocketAddrV4, u8, u8);
type RpcError = (&'static str, String);
const PEER_CHECK: Duration = Duration::from_secs(1);
// Allow one bounded S7 connection attempt plus background catalog refresh.
const BINDING_READY_TIMEOUT: Duration = Duration::from_secs(4);
const CAPTURE_YIELD: &str = "录音正在进行，已取消限值下发";
const LINK_CLOSING: &str = "工位连接正在关闭或交接";

#[derive(Default)]
pub(crate) struct IdleLinks {
    resources: Arc<RuntimeResources>,
    // The develop standby-only owner never accepts the legacy limit-write path;
    // develop_controlled allows idle limit writes while still sharing standby sockets.
    standby_only: bool,
    develop_controlled: bool,
    session: Option<Arc<AtomicBool>>,
    targets: BTreeMap<i64, Target>,
    workers: BTreeMap<Key, Worker>,
    paused: BTreeSet<Key>,
    detail: Option<String>,
    deferred_bindings: Vec<(Arc<LimitTask>, Instant)>,
    pub(crate) limits: Requests,
}

struct Target {
    settings: Result<ConnectionSettings, String>,
    requested: bool,
    failure: Option<String>,
}

struct Worker {
    thread: JoinHandle<()>,
    stopping: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    reconnect_ms: Arc<AtomicU64>,
    view: Arc<Mutex<LinkView>>,
}

struct LinkView {
    phase: &'static str,
    detail: Option<String>,
    limits: VecDeque<Arc<LimitTask>>,
    active_limit: Option<Arc<LimitTask>>,
}

impl LinkView {
    fn take_limit(&mut self) -> Option<Arc<LimitTask>> {
        // The dispatcher must always see this command in the mailbox or
        // marked active, even before the worker has checked its socket.
        debug_assert!(self.active_limit.is_none());
        self.active_limit = self.limits.pop_front();
        self.active_limit.clone()
    }
}

struct LimitTask {
    plan: LimitWritePlan,
    attempt: Arc<Attempt>,
}

struct LiveConnection(Arc<AtomicBool>);

impl Drop for LiveConnection {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct Handoff(BTreeMap<Key, Arc<AtomicBool>>);

impl Handoff {
    pub(crate) fn closing_socket(&self, profile: &Profile) -> Option<Arc<AtomicBool>> {
        self.0.get(&factory_key(profile)).cloned()
    }

    pub(crate) fn closing_endpoint(
        &self,
        settings: &ConnectionSettings,
    ) -> Option<Arc<AtomicBool>> {
        self.0.get(&link_key(settings)).cloned()
    }
}

fn factory_key(profile: &Profile) -> Key {
    (profile.endpoint, profile.rack, profile.slot)
}

fn link_key(settings: &ConnectionSettings) -> Key {
    (settings.endpoint, settings.rack, settings.slot)
}

impl IdleLinks {
    pub(crate) fn new(resources: Arc<RuntimeResources>) -> Self {
        Self {
            resources,
            ..Self::default()
        }
    }

    pub(crate) fn new_standby_only(resources: Arc<RuntimeResources>) -> Self {
        Self {
            resources,
            standby_only: true,
            ..Self::default()
        }
    }

    pub(crate) fn new_develop_controlled(resources: Arc<RuntimeResources>) -> Self {
        Self {
            resources,
            develop_controlled: true,
            ..Self::default()
        }
    }

    /// Replace the selected standby catalog without restarting unchanged sockets.
    pub(crate) fn sync_standby_catalog(
        &mut self,
        catalog: Vec<LinkProfile>,
    ) -> Result<(), &'static str> {
        if (!self.standby_only && !self.develop_controlled) || self.session.is_none() {
            return Err("PLC 待机会话不可用");
        }
        let mut targets = BTreeMap::new();
        for profile in catalog {
            if targets
                .insert(
                    profile.plc_id,
                    Target::new(profile.settings, profile.connect_on_startup),
                )
                .is_some()
            {
                return Err("PLC 待机身份重复");
            }
        }
        self.targets = targets;
        self.reconcile();
        Ok(())
    }

    pub(crate) fn start_session(&mut self, catalog: Result<Vec<LinkProfile>, RpcError>) {
        self.end_session();
        self.session = Some(Arc::new(AtomicBool::new(true)));
        match catalog {
            Ok(catalog) => {
                self.targets = catalog
                    .into_iter()
                    .map(|profile| {
                        let id = profile.plc_id;
                        let requested = profile.connect_on_startup;
                        (id, Target::new(profile.settings, requested))
                    })
                    .collect();
                self.reconcile();
            }
            Err((_, detail)) => self.detail = Some(detail),
        }
    }

    pub(crate) fn end_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.store(false, Ordering::Release);
        }
        self.limits.end_session();
        self.deferred_bindings.clear();
        self.targets.clear();
        self.paused.clear();
        self.detail = None;
        for worker in self.workers.values() {
            worker.stop();
        }
    }

    pub(crate) fn profile_saved(&mut self, profile: LinkProfile) {
        // The login preference is evaluated on login. A live request belongs
        // to its saved connection parameters and cannot move to a new target.
        if self
            .targets
            .get(&profile.plc_id)
            .is_some_and(|target| target.settings == profile.settings)
        {
            return;
        }
        self.limits.cancel_profile(profile.plc_id);
        self.targets
            .insert(profile.plc_id, Target::new(profile.settings, false));
        self.reconcile();
    }

    pub(crate) fn profile_removed(&mut self, plc_id: i64) {
        self.limits.cancel_profile(plc_id);
        self.targets.remove(&plc_id);
        self.reconcile();
    }

    pub(crate) fn set_link(
        &mut self,
        profile: LinkProfile,
        connected: bool,
    ) -> Result<Value, RpcError> {
        if connected {
            profile
                .settings
                .as_ref()
                .map_err(|detail| ("PLC_CONFIG_INVALID", detail.clone()))?;
        }
        if !connected {
            self.limits.cancel_profile(profile.plc_id);
        }
        self.targets
            .insert(profile.plc_id, Target::new(profile.settings, connected));
        self.reconcile();
        Ok(self.snapshot())
    }

    pub(crate) fn apply_automatic_limits(&mut self, config_id: i64, prepared: Prepared) {
        self.automatic_limits(config_id, prepared, false);
    }

    pub(crate) fn apply_binding_limits(&mut self, config_id: i64, prepared: Prepared) {
        self.automatic_limits(config_id, prepared, true);
    }

    fn automatic_limits(&mut self, config_id: i64, prepared: Prepared, wait_for_catalog: bool) {
        if matches!(&prepared, Ok(None)) {
            self.limits.unbound(config_id);
            return;
        }
        let attempt = match self.limits.automatic(config_id) {
            Ok(attempt) => attempt,
            Err(detail) => return eprintln!("{detail}"),
        };
        if wait_for_catalog {
            if let Some(task) = self.limit_task(attempt, prepared) {
                // Install the frozen task before releasing the prep reservation:
                // busy checks now see its target and every protected DB peer.
                self.deferred_bindings
                    .retain(|(task, _)| task.attempt.queued());
                self.deferred_bindings
                    .push((task, Instant::now() + BINDING_READY_TIMEOUT));
            }
        } else {
            self.offer_limits(attempt, prepared);
        }
    }

    pub(crate) fn has_deferred_binding_limits(&self) -> bool {
        !self.deferred_bindings.is_empty()
    }

    pub(crate) fn advance_binding_limits(&mut self, catalog_ready: bool) {
        for (task, deadline) in std::mem::take(&mut self.deferred_bindings) {
            if Instant::now() >= deadline {
                task.attempt.finish("offline", "PLC 尚未建立空闲连接");
            } else if self.dispatch_limit(&task, catalog_ready).is_err() {
                self.deferred_bindings.push((task, deadline));
            }
        }
    }

    pub(crate) fn offer_limits(&self, attempt: Arc<Attempt>, prepared: Prepared) {
        if let Some(task) = self.limit_task(attempt, prepared) {
            if let Err(detail) = self.dispatch_limit(&task, true) {
                task.attempt.finish("offline", detail);
            }
        }
    }

    fn limit_task(&self, attempt: Arc<Attempt>, prepared: Prepared) -> Option<Arc<LimitTask>> {
        if self.standby_only {
            attempt.cancel("PLC 待机连接不允许下发限值");
            return None;
        }
        let plan = match prepared {
            Ok(Some(plan)) => plan,
            Ok(None) => {
                attempt.finish("failed", "配置尚未绑定 PLC");
                return None;
            }
            Err((code, detail)) => {
                attempt.finish_error(code, detail);
                return None;
            }
        };
        attempt.set_profile(plan.plc_id);
        if !attempt.queued() {
            return None;
        }
        if !plan.has_writable_fields() {
            attempt.finish("no_offsets", "工位尚未配置可下发的地址");
            return None;
        }
        if self.resources.capture_active() {
            attempt.cancel(CAPTURE_YIELD);
            return None;
        }
        Some(Arc::new(LimitTask { plan, attempt }))
    }

    // An error means the task has not been submitted, so a binding change can
    // wait for readiness. Once submitted, the worker owns the final receipt.
    fn dispatch_limit(
        &self,
        task: &Arc<LimitTask>,
        catalog_ready: bool,
    ) -> Result<(), &'static str> {
        let LimitTask { plan, attempt } = task.as_ref();
        if !attempt.queued() {
            return Ok(());
        }
        if self.resources.capture_active() {
            attempt.cancel(CAPTURE_YIELD);
            return Ok(());
        }
        let key = link_key(&plan.connection);
        if self.paused.contains(&key) {
            attempt.cancel("工位已交给产线监听");
            return Ok(());
        }
        if !catalog_ready
            || self.targets.get(&plan.plc_id).is_none_or(|target| {
                !target.requested || target.settings.as_ref() != Ok(&plan.connection)
            })
        {
            return Err("当前绑定的 PLC 未连接或连接设置已变化");
        }
        if self
            .workers
            .get(&key)
            .is_some_and(|worker| worker.offer_limits(Arc::clone(task)))
        {
            Ok(())
        } else {
            Err("PLC 尚未建立空闲连接")
        }
    }

    pub(crate) fn limit_config_busy(&self, config_id: i64) -> bool {
        self.has_limit_work(|task| task.attempt.config_id() == config_id)
            || self.limits.has_pending(|id, _| id == config_id)
    }

    pub(crate) fn any_limit_busy(&self) -> bool {
        self.has_limit_work(|_| true) || self.limits.has_pending(|_, _| true)
    }

    pub(crate) fn limit_profile_busy(
        &self,
        plc_id: Option<i64>,
        proposed: Option<&ConnectionSettings>,
    ) -> bool {
        let target = plc_id.and_then(|id| self.targets.get(&id));
        // Develop standby only knows selected PLCs. Without a saved or
        // proposed route, an edit may be targeting an unselected DB peer.
        if plc_id.is_some() && target.is_none() && proposed.is_none() {
            return self.any_limit_busy();
        }
        let current = target.and_then(|target| target.settings.as_ref().ok());
        let shares = |connection: &ConnectionSettings| {
            [current, proposed]
                .into_iter()
                .flatten()
                .any(|route| connection.shares_database(route))
        };
        self.has_limit_work(|task| {
            plc_id.is_some_and(|id| task.plan.protects_plc(id)) || shares(&task.plan.connection)
        }) || self.limits.has_pending(|_, id| {
            id.is_none()
                || plc_id == id
                || id
                    .and_then(|id| self.targets.get(&id))
                    .and_then(|target| target.settings.as_ref().ok())
                    .is_some_and(shares)
        })
    }

    fn has_limit_work(&self, predicate: impl Fn(&LimitTask) -> bool) -> bool {
        self.deferred_bindings
            .iter()
            .any(|(task, _)| task.attempt.queued() && predicate(task))
            || self.workers.values().any(|worker| {
                let view = worker
                    .view
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                view.active_limit.as_deref().is_some_and(&predicate)
                    || view
                        .limits
                        .iter()
                        .any(|task| task.attempt.queued() && predicate(task))
            })
    }

    pub(crate) fn park_for_factory(&mut self, profiles: &[Profile]) -> Handoff {
        self.park(profiles.iter().map(factory_key))
    }

    pub(crate) fn park_for_develop<'a>(
        &mut self,
        settings: impl IntoIterator<Item = &'a ConnectionSettings>,
    ) -> Handoff {
        self.park(settings.into_iter().map(link_key))
    }

    fn park(&mut self, keys: impl IntoIterator<Item = Key>) -> Handoff {
        self.paused = keys.into_iter().collect();
        for (task, _) in &self.deferred_bindings {
            if self.paused.contains(&link_key(&task.plan.connection)) {
                task.attempt.cancel("工位已交给产线监听");
            }
        }
        let mut retiring = BTreeMap::new();
        for key in &self.paused {
            if let Some(worker) = self.workers.get(key) {
                worker.stop();
                retiring.insert(*key, Arc::clone(&worker.alive));
            }
        }
        Handoff(retiring)
    }

    pub(crate) fn resume(&mut self) {
        if !self.paused.is_empty() {
            self.paused.clear();
            self.reconcile();
        }
    }

    pub(crate) fn needs_maintenance(&self) -> bool {
        self.has_deferred_binding_limits()
            || self
                .workers
                .values()
                .any(|worker| worker.stopping.load(Ordering::Acquire))
    }

    pub(crate) fn reap(&mut self) {
        let keys: Vec<_> = self
            .workers
            .iter()
            .filter_map(|(&key, worker)| worker.thread.is_finished().then_some(key))
            .collect();
        if keys.is_empty() {
            return;
        }
        for key in keys {
            if let Some(worker) = self.workers.remove(&key) {
                let _ = worker.thread.join();
            }
        }
        self.reconcile();
    }

    pub(crate) fn shutdown(&mut self) {
        self.end_session();
        for (_, worker) in std::mem::take(&mut self.workers) {
            let _ = worker.thread.join();
        }
    }

    pub(crate) fn snapshot(&self) -> Value {
        let links: Vec<_> = self
            .targets
            .iter()
            .filter_map(|(&id, target)| {
                let status = |phase, detail: Option<&str>| {
                    json!({
                        "plc_id":id.to_string(), "phase":phase, "detail":detail,
                    })
                };
                if let Some(detail) = &target.failure {
                    return Some(status("disconnected", Some(detail)));
                }
                let key = link_key(target.settings.as_ref().ok()?);
                if self.paused.contains(&key) {
                    return Some(status("factory", None));
                }
                let worker = self.workers.get(&key)?;
                if worker.stopping.load(Ordering::Acquire) {
                    let phase = if target.requested {
                        "connecting"
                    } else {
                        "disconnecting"
                    };
                    return Some(status(phase, None));
                }
                if !target.requested {
                    return None;
                }
                let view = worker
                    .view
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                Some(status(view.phase, view.detail.as_deref()))
            })
            .collect();
        json!({"links":links, "detail":self.detail})
    }

    pub(crate) fn operator_session(&self) -> Option<&Arc<AtomicBool>> {
        self.session.as_ref()
    }

    /// Observe the already-owned socket view without starting a connection or
    /// waiting for the network worker. A saved settings change invalidates it.
    pub(crate) fn operator_phase(&self, id: i64, settings: &ConnectionSettings) -> &'static str {
        let Some(target) = self.targets.get(&id) else {
            return "unchecked";
        };
        if target.settings.as_ref() != Ok(settings) {
            return "unchecked";
        }
        let key = link_key(settings);
        if self.paused.contains(&key) {
            return "factory";
        }
        if target.failure.is_some() {
            return "disconnected";
        }
        let worker = self.workers.get(&key);
        if worker.is_some_and(|worker| worker.stopping.load(Ordering::Acquire)) {
            return if target.requested {
                "connecting"
            } else {
                "disconnecting"
            };
        }
        if !target.requested {
            return "disconnected";
        }
        worker
            .and_then(|worker| worker.view.try_lock().ok())
            .map_or("unchecked", |view| view.phase)
    }

    fn reconcile(&mut self) {
        let mut wanted = BTreeMap::<Key, Duration>::new();
        for target in self.targets.values() {
            if let Ok(settings) = &target.settings {
                let key = link_key(settings);
                if target.requested && !self.paused.contains(&key) {
                    wanted
                        .entry(key)
                        .and_modify(|delay| *delay = (*delay).min(settings.reconnect))
                        .or_insert(settings.reconnect);
                }
            }
        }
        for (key, worker) in &self.workers {
            match wanted.remove(key) {
                Some(reconnect) => worker.set_reconnect(reconnect),
                None => worker.stop(),
            }
        }
        for (key, reconnect) in wanted {
            let park_on_capture = self.standby_only || self.develop_controlled;
            match Worker::spawn(
                key,
                reconnect,
                Arc::clone(&self.resources),
                park_on_capture,
                self.standby_only,
            ) {
                Ok(worker) => {
                    self.workers.insert(key, worker);
                }
                Err(error) => {
                    let detail = format!("无法启动 PLC 连接线程：{error}");
                    for target in self.targets.values_mut().filter(|target| {
                        target.requested
                            && target
                                .settings
                                .as_ref()
                                .is_ok_and(|settings| link_key(settings) == key)
                    }) {
                        target.failure = Some(detail.clone());
                        target.requested = false;
                    }
                }
            }
        }
    }
}

impl Target {
    fn new(settings: Result<ConnectionSettings, String>, requested: bool) -> Self {
        let failure = if requested {
            settings.as_ref().err().cloned()
        } else {
            None
        };
        Self {
            settings,
            requested: requested && failure.is_none(),
            failure,
        }
    }
}

impl Worker {
    fn spawn(
        (endpoint, rack, slot): Key,
        reconnect: Duration,
        resources: Arc<RuntimeResources>,
        park_on_capture: bool,
        standby_only: bool,
    ) -> std::io::Result<Self> {
        let stopping = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let reconnect_ms = Arc::new(AtomicU64::new(reconnect.as_millis() as u64));
        let view = Arc::new(Mutex::new(LinkView {
            phase: "connecting",
            detail: None,
            limits: VecDeque::new(),
            active_limit: None,
        }));
        let thread = {
            let stopping = Arc::clone(&stopping);
            let alive = Arc::clone(&alive);
            let reconnect_ms = Arc::clone(&reconnect_ms);
            let view = Arc::clone(&view);
            thread::Builder::new()
                .name("plc-idle-link".into())
                .spawn(move || {
                    crate::runtime_resources::lower_current_thread_priority();
                    // The liveness marker clears only after the socket is dropped.
                    let _live = LiveConnection(alive);
                    let host = endpoint.ip().to_string();
                    while !stopping.load(Ordering::Acquire) {
                        // Starting a new connection is not necessary for an
                        // active recording. Existing calls remain bounded and
                        // run only on this background thread.
                        if park_on_capture && resources.capture_generation() % 2 != 0 {
                            thread::park_timeout(Duration::from_millis(250));
                            continue;
                        }
                        let result = S7Transport::connect(&host, endpoint.port(), rack, slot)
                            .and_then(S7Transport::into_idle_peer)
                            .and_then(|peer| {
                                serve_idle(peer, &stopping, &view, &resources, standby_only)
                            });
                        if let Err(detail) = result {
                            finish_queued(&view, "connecting", Some(detail), |attempt| {
                                attempt.finish("offline", "PLC 连接已中断，请核对后重新下发")
                            });
                            if !stopping.load(Ordering::Acquire) {
                                let delay =
                                    Duration::from_millis(reconnect_ms.load(Ordering::Acquire));
                                thread::park_timeout(delay);
                            }
                        }
                    }
                    finish_queued(&view, "disconnecting", None, |attempt| {
                        attempt.cancel(LINK_CLOSING)
                    });
                })?
        };
        Ok(Self {
            thread,
            stopping,
            alive,
            reconnect_ms,
            view,
        })
    }

    fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.thread.thread().unpark();
    }

    fn offer_limits(&self, task: Arc<LimitTask>) -> bool {
        let mut view = self.view.lock().unwrap_or_else(|error| error.into_inner());
        if view.phase != "connected" || self.stopping.load(Ordering::Acquire) {
            return false;
        }
        view.limits.retain(|task| task.attempt.queued());
        view.limits.push_back(task);
        drop(view);
        self.thread.thread().unpark();
        true
    }

    fn set_reconnect(&self, reconnect: Duration) {
        let ms = reconnect.as_millis() as u64;
        if self.reconnect_ms.swap(ms, Ordering::AcqRel) != ms {
            self.thread.thread().unpark();
        }
    }
}

fn serve_idle(
    mut peer: IdleS7Peer,
    stopping: &AtomicBool,
    view: &Mutex<LinkView>,
    resources: &RuntimeResources,
    standby_only: bool,
) -> Result<(), String> {
    {
        let mut state = view.lock().unwrap_or_else(|error| error.into_inner());
        state.phase = "connected";
        state.detail = None;
    }
    while !stopping.load(Ordering::Acquire) {
        let task = view
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take_limit();
        if let Some(task) = task {
            if standby_only {
                task.attempt.cancel("PLC 待机连接不允许下发限值");
                view.lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .active_limit = None;
                continue;
            }
            let result = publish_limits(&mut peer, &task, stopping, resources);
            view.lock()
                .unwrap_or_else(|error| error.into_inner())
                .active_limit = None;
            result?;
        } else {
            thread::park_timeout(PEER_CHECK);
            // An already-established standby socket remains passive while
            // recording: check() performs a nonblocking TCP peek, not an S7
            // request. Keep detecting disconnects without starting a new
            // connection or sending any PLC DB traffic.
            if !stopping.load(Ordering::Acquire) {
                peer.check()?;
            }
        }
    }
    Ok(())
}

fn publish_limits(
    peer: &mut IdleS7Peer,
    task: &LimitTask,
    stopping: &AtomicBool,
    resources: &RuntimeResources,
) -> Result<(), String> {
    let LimitTask { plan, attempt } = task;
    let cancelled = || {
        if stopping.load(Ordering::Acquire) {
            attempt.cancel(LINK_CLOSING);
        } else if resources.capture_active() {
            attempt.cancel(CAPTURE_YIELD);
        }
        attempt.cancelled()
    };
    if cancelled() || !attempt.begin() {
        return Ok(());
    }
    if let Err(error) = peer.check() {
        attempt.finish("offline", error.clone());
        return Err(error);
    }
    attempt.settle(plan.publish(peer.transport(), cancelled));
    peer.check()
}

fn finish_queued(
    view: &Mutex<LinkView>,
    phase: &'static str,
    detail: Option<String>,
    finish: impl Fn(&Attempt),
) {
    let queue = {
        let mut state = view.lock().unwrap_or_else(|error| error.into_inner());
        state.phase = phase;
        state.detail = detail;
        std::mem::take(&mut state.limits)
    };
    for task in queue {
        finish(&task.attempt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_resources::Work;
    use rusqlite::Connection;

    fn limit_plan(address: Option<&str>) -> LimitWritePlan {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE plc_table (id INTEGER PRIMARY KEY, plc_ip TEXT, plc_db_number INTEGER);
             CREATE TABLE plc_field_offset_table (plc_id INTEGER PRIMARY KEY, res_spl_limit_up_offset TEXT);
             CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, plc_id INTEGER, config_name TEXT);
             CREATE TABLE channel_config_table (config_id INTEGER, channel_index INTEGER);
             INSERT INTO plc_table VALUES (1,'127.0.0.1',7),(3,'127.0.0.1:102',7);
             INSERT INTO test_config_table VALUES (10,1,'Model');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plc_field_offset_table VALUES (1,?1)",
            [address],
        )
        .unwrap();
        let values = crate::plc_limit_values::load(&conn, 10).unwrap().unwrap();
        LimitWritePlan::load(&conn, values).unwrap()
    }

    #[test]
    fn limit_busy_covers_queued_and_superseded_active_work_until_io_settles() {
        let mut links = IdleLinks::default();
        let plan = limit_plan(Some("40"));
        let (attempt, _) = links.limits.manual(10, "old").unwrap();
        attempt.set_profile(1);
        let key = link_key(&plan.connection);
        let view = Arc::new(Mutex::new(LinkView {
            phase: "connected",
            detail: None,
            limits: VecDeque::from([Arc::new(LimitTask {
                plan,
                attempt: Arc::clone(&attempt),
            })]),
            active_limit: None,
        }));
        links.workers.insert(
            key,
            Worker {
                thread: thread::spawn(|| {}),
                stopping: Arc::new(AtomicBool::new(false)),
                alive: Arc::new(AtomicBool::new(false)),
                reconnect_ms: Arc::new(AtomicU64::new(0)),
                view: Arc::clone(&view),
            },
        );
        let same_db = ConnectionSettings::parse("127.0.0.1:102", 0, 1, 7, 250, 2500).unwrap();
        let other_db = ConnectionSettings::parse("127.0.0.1:102", 0, 1, 8, 250, 2500).unwrap();
        links
            .targets
            .insert(1, Target::new(Ok(same_db.clone()), true));
        links
            .targets
            .insert(2, Target::new(Ok(same_db.clone()), false));
        assert!(links.limit_config_busy(10));
        assert!(!links.limit_config_busy(11));
        assert!(links.limit_profile_busy(Some(1), None));
        assert!(links.limit_profile_busy(Some(2), Some(&other_db)));
        assert!(
            links.limit_profile_busy(Some(3), Some(&other_db)),
            "frozen peer, absent from targets"
        );
        assert!(links.limit_profile_busy(None, Some(&same_db)));
        assert!(!links.limit_profile_busy(None, Some(&other_db)));

        let check_edits = || {
            let coordination = crate::LimitLayoutCoordination::default();
            assert_eq!(
                crate::check_plc_limit_edit(
                    &coordination,
                    &links,
                    "develop.factory_update_protocol",
                    &json!({}),
                ),
                Err(crate::plc_limit_busy())
            );
            for id in [
                json!("1"),
                json!(" 1 \t"),
                json!(1),
                json!("3"),
                json!(" 3 \t"),
                json!(3),
            ] {
                assert_eq!(
                    crate::check_plc_limit_edit(
                        &coordination,
                        &links,
                        "plc.torque_config_save",
                        &json!({"plc_id":id}),
                    ),
                    Err(crate::plc_limit_busy()),
                    "torque save ID: {id}"
                );
            }
        };
        check_edits(); // queued
        let active = view.lock().unwrap().take_limit().unwrap();
        assert!(active.attempt.begin());
        check_edits(); // publishing
        let (_, _) = links.limits.manual(10, "new").unwrap();
        assert!(active.attempt.cancelled());
        assert!(links.any_limit_busy());
        active.attempt.finish("uncertain", "写入回执未确认");
        assert!(links.limit_config_busy(10));
        view.lock().unwrap().active_limit = None;
        assert!(
            links.any_limit_busy(),
            "the newer request is still preparing"
        );
        assert!(
            links.limit_profile_busy(Some(99), None),
            "an unselected peer may share this DB"
        );
        links.limits.unbound(10);
        assert!(!links.any_limit_busy());
        links.reap();
    }

    #[test]
    fn no_offsets_settles_offline_and_capture_cancels_before_any_offer() {
        let resources = Arc::<RuntimeResources>::default();
        let mut links = IdleLinks::new(Arc::clone(&resources));
        let (empty, _) = links.limits.manual(10, "empty").unwrap();
        links.offer_limits(empty, Ok(Some(limit_plan(None))));
        assert_eq!(
            links.limits.status(10, Some("empty"))["job"]["phase"],
            "no_offsets"
        );
        let _capture = resources.begin(Work::Capture).unwrap();
        let (deferred, _) = links.limits.manual(10, "capture").unwrap();
        links.offer_limits(deferred, Ok(Some(limit_plan(Some("40")))));
        assert_eq!(
            links.limits.status(10, Some("capture"))["job"]["phase"],
            "cancelled"
        );
        assert!(!links.any_limit_busy());
    }

    #[test]
    fn standby_owner_refuses_limit_write_even_with_a_valid_plan() {
        let mut links = IdleLinks::new_standby_only(Arc::default());
        let (attempt, _) = links.limits.manual(10, "standby").unwrap();
        links.offer_limits(attempt, Ok(Some(limit_plan(Some("40")))));
        assert_eq!(
            links.limits.status(10, Some("standby"))["job"]["phase"],
            "cancelled"
        );
        assert!(!links.any_limit_busy());
    }

    #[test]
    fn plc_binding_commit_can_prepare_and_publish_automatic_limits_then_publish_manual_limits() {
        use crate::plc_transport::{PlcTransport, PlcWriteError};
        use crate::{
            apply_plc_changes, check_plc_limit_edit, config_plc, prepare_plc_limits, LimitDelivery,
            LimitLayoutCoordination, PlcChange,
        };
        use std::sync::mpsc;

        struct RecordingPlc(Vec<(u16, u32, Vec<u8>)>);
        impl PlcTransport for RecordingPlc {
            fn read_bytes(&mut self, _: u16, _: u32, _: usize) -> Result<Vec<u8>, String> {
                unreachable!("INT16 has no STRING header")
            }
            fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
                unreachable!()
            }
            fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
                unreachable!()
            }
            fn write_bytes_confirmed(
                &mut self,
                db: u16,
                byte: u32,
                data: &[u8],
            ) -> Result<(), PlcWriteError> {
                self.0.push((db, byte, data.to_vec()));
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("config.db");
        Connection::open(&db_path).unwrap().execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,plc_id INTEGER,config_name TEXT);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
             CREATE TABLE plc_table(id INTEGER PRIMARY KEY,plc_name TEXT,plc_ip TEXT,
                plc_rack INTEGER,plc_slot INTEGER,plc_db_number INTEGER,plc_poll_interval_ms INTEGER,plc_reconnect_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY,res_error_code_offset TEXT,res_spl_limit_up_offset TEXT);
             INSERT INTO test_config_table VALUES(10,NULL,'Model');
             INSERT INTO plc_table VALUES(1,'PLC','127.0.0.1',0,1,7,200,3000);
             INSERT INTO plc_field_offset_table VALUES(1,'10.0','34.0');"
        ).unwrap();
        let resources = Arc::default();
        let mut links = IdleLinks::new_develop_controlled(Arc::clone(&resources));
        let settings = ConnectionSettings::parse("127.0.0.1", 0, 1, 7, 200, 3000).unwrap();
        let key = link_key(&settings);
        let view = Arc::new(Mutex::new(LinkView {
            phase: "connected",
            detail: None,
            limits: VecDeque::new(),
            active_limit: None,
        }));
        links.workers.insert(
            key,
            Worker {
                thread: thread::spawn(|| {}),
                stopping: Arc::default(),
                alive: Arc::default(),
                reconnect_ms: Arc::default(),
                view: Arc::clone(&view),
            },
        );
        links.targets.insert(1, Target::new(Ok(settings), true));
        let coord = Arc::new(LimitLayoutCoordination::default());
        let (tx, rx) = mpsc::channel();
        let before =
            config_plc::call_develop("config.plc_status", &db_path, &json!({"config_id":"10"}))
                .unwrap();
        let params = json!({"config_id":"10", "plc_id":"1", "revision":before["revision"]});
        assert!(check_plc_limit_edit(&coord, &links, "config.update_plc", &params).is_ok());
        let mutation = coord.reserve_mutation();
        let reservation = coord.reserve_prep();
        let saved = config_plc::call_develop("config.update_plc", &db_path, &params).unwrap();
        assert_eq!(saved["changed"], true);
        mutation.settle(true, || {
            tx.send((1, PlcChange::LimitLayoutChanged(None))).unwrap()
        });
        let delivery = LimitDelivery::prepare(reservation, || {
            prepare_plc_limits(&resources, &db_path, 10, None, dir.path())
        });
        tx.send((1, PlcChange::AutomaticLimits(10, delivery)))
            .unwrap();
        assert!(check_plc_limit_edit(
            &coord,
            &links,
            "develop.factory_update_protocol",
            &json!({})
        )
        .is_err());
        apply_plc_changes(&mut links, &rx, Some(1));
        assert_eq!(coord.in_flight_limit_preps.load(Ordering::Acquire), 0);

        let settle = || {
            let task = view
                .lock()
                .unwrap()
                .take_limit()
                .expect("limit write reached worker");
            assert!(task.attempt.begin());
            let mut plc = RecordingPlc(Vec::new());
            task.attempt.settle(task.plan.publish(&mut plc, || false));
            assert_eq!(plc.0, [(7, 34, (-1.0f32).to_be_bytes().to_vec())]);
            view.lock().unwrap().active_limit = None;
        };
        settle();
        assert_eq!(links.limits.status(10, None)["job"]["phase"], "published");
        let (attempt, _) = links.limits.manual(10, "manual").unwrap();
        let delivery = LimitDelivery::prepare(coord.reserve_prep(), || {
            prepare_plc_limits(
                &resources,
                &db_path,
                10,
                saved["revision"].as_str(),
                dir.path(),
            )
        });
        tx.send((1, PlcChange::RequestedLimits(attempt, delivery)))
            .unwrap();
        apply_plc_changes(&mut links, &rx, Some(1));
        settle();
        assert_eq!(
            links.limits.status(10, Some("manual"))["job"]["phase"],
            "published"
        );
    }

    fn assert_new_binding_delivery(healthy_peer: bool) {
        use crate::{
            apply_plc_changes, check_plc_limit_edit, config_plc, prepare_plc_limits, LimitDelivery,
            LimitLayoutCoordination, PlcChange,
        };
        use std::{net::TcpListener, sync::mpsc};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.db");
        let host = listener.local_addr().unwrap().to_string();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
             CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,plc_id INTEGER,config_name TEXT);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
             CREATE TABLE plc_table(id INTEGER PRIMARY KEY,plc_name TEXT,plc_ip TEXT,
                plc_rack INTEGER,plc_slot INTEGER,plc_db_number INTEGER,plc_poll_interval_ms INTEGER,
                plc_reconnect_interval_ms INTEGER,plc_open_state INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY,res_error_code_offset TEXT,res_spl_limit_up_offset TEXT);
             INSERT INTO test_config_table VALUES(10,NULL,'Model');
             INSERT INTO plc_field_offset_table VALUES(1,'10.0','34.0');",
        ).unwrap();
        db.execute(
            "INSERT INTO plc_table VALUES(1,'PLC',?1,0,1,7,200,3000,1)",
            [&host],
        )
        .unwrap();
        let resources = Arc::default();
        let mut standby = crate::develop_plc_standby::Standby::new(Arc::clone(&resources));
        standby.start_session();
        let selection = json!({"selections":[{"config_id":"10"}]});
        let initial_deadline = Instant::now() + Duration::from_secs(3);
        while standby.snapshot(&path, &selection).unwrap()["rows"][0]["phase"] != "unbound" {
            assert!(
                Instant::now() < initial_deadline,
                "initial catalog did not load"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let settings = ConnectionSettings::parse(&host, 0, 1, 7, 200, 3000).unwrap();
        assert_eq!(standby.links().operator_phase(1, &settings), "unchecked");

        let (allow_handshake, handshake_gate) = mpsc::channel();
        let peer = thread::spawn(move || {
            use std::io::{Read, Write};
            let accept_deadline = Instant::now() + Duration::from_secs(6);
            listener.set_nonblocking(true).unwrap();
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(peer) => break peer,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < accept_deadline, "standby never connected");
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            handshake_gate.recv_timeout(Duration::from_secs(5)).unwrap();
            if !healthy_peer {
                return; // TCP was reachable, but the peer disconnected before negotiation.
            }
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut exchange = |reply: &[u8]| {
                let mut header = [0; 4];
                stream.read_exact(&mut header).unwrap();
                let mut body = vec![0; usize::from(u16::from_be_bytes([header[2], header[3]])) - 4];
                stream.read_exact(&mut body).unwrap();
                stream
                    .write_all(&[3, 0, 0, (reply.len() + 4) as u8])
                    .unwrap();
                stream.write_all(reply).unwrap();
                body
            };
            assert_eq!(exchange(&[9, 0xd0, 0, 1, 0, 7, 0, 0xc0, 1, 10])[1], 0xe0);
            assert_eq!(
                exchange(&[
                    2, 0xf0, 0x80, 0x32, 3, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0, 0xf0, 0, 0, 1, 0, 1, 1,
                    224
                ])[13],
                0xf0
            );
            let write = exchange(&[
                2, 0xf0, 0x80, 0x32, 3, 0, 0, 0, 2, 0, 2, 0, 1, 0, 0, 5, 1, 0xff,
            ]);
            assert_eq!(
                &write[13..],
                &[
                    5, 1, 0x12, 0x0a, 0x10, 2, 0, 4, 0, 7, 0x84, 0, 1, 16, 0, 4, 0, 32, 0xbf, 0x80,
                    0, 0
                ]
            );
        });
        let coord = Arc::new(LimitLayoutCoordination::default());
        let (tx, rx) = mpsc::channel();
        let before =
            config_plc::call_develop("config.plc_status", &path, &json!({"config_id":"10"}))
                .unwrap();
        let params = json!({"config_id":"10","plc_id":"1","revision":before["revision"]});
        check_plc_limit_edit(&coord, standby.links(), "config.update_plc", &params).unwrap();
        let mutation = coord.reserve_mutation();
        let reservation = coord.reserve_prep();
        let saved = config_plc::call_develop("config.update_plc", &path, &params).unwrap();
        assert_eq!(saved["changed"], true);
        mutation.settle(true, || {
            tx.send((1, PlcChange::LimitLayoutChanged(None))).unwrap()
        });
        let delivery = LimitDelivery::prepare(reservation, || {
            prepare_plc_limits(&resources, &path, 10, None, dir.path())
        });
        tx.send((
            1,
            PlcChange::automatic_limits("config.update_plc", true, 10, delivery),
        ))
        .unwrap();
        apply_plc_changes(standby.links_mut(), &rx, Some(1));
        standby.invalidate_catalog();
        let receipt = |standby: &crate::develop_plc_standby::Standby| {
            standby.links().limits.status(10, None)["job"].clone()
        };
        assert_eq!(
            receipt(&standby)["phase"],
            "queued",
            "binding delivery arrived before standby refresh"
        );
        assert_eq!(coord.in_flight_limit_preps.load(Ordering::Acquire), 0);
        assert_eq!(
            check_plc_limit_edit(
                &coord,
                standby.links(),
                "develop.factory_update_protocol",
                &json!({})
            ),
            Err(crate::plc_limit_busy())
        );
        let deadline = Instant::now() + Duration::from_secs(6);
        while standby.links().operator_phase(1, &settings) != "connecting" {
            standby.maintain();
            assert!(
                Instant::now() < deadline,
                "committed target never reached the catalog"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(receipt(&standby)["phase"], "queued");
        allow_handshake.send(()).unwrap();
        let job = loop {
            // The backend drives the handoff; the UI need not poll standby again.
            standby.maintain();
            let job = receipt(&standby);
            if job["phase"] != "queued" && job["phase"] != "writing" {
                break job;
            }
            assert!(
                Instant::now() < deadline,
                "binding delivery never settled: {job}"
            );
            thread::sleep(Duration::from_millis(10));
        };
        let expected_phase = if healthy_peer { "published" } else { "offline" };
        assert_eq!(job["phase"], expected_phase, "{job}");
        assert_eq!(job["acknowledged"], usize::from(healthy_peer));
        // Publishing marks the receipt just before the worker clears its active slot.
        while standby.links().any_limit_busy() {
            assert!(
                Instant::now() < deadline,
                "binding delivery left busy work behind"
            );
            thread::yield_now();
        }
        standby.shutdown();
        peer.join().unwrap();
    }

    #[test]
    fn plc_binding_delivery_waits_for_new_standby_target_and_socket() {
        assert_new_binding_delivery(true);
    }

    #[test]
    fn plc_binding_delivery_settles_offline_when_new_peer_disconnects() {
        assert_new_binding_delivery(false);
    }

    #[test]
    fn develop_controlled_owner_syncs_catalog_and_accepts_limit_offers_while_idle() {
        let mut links = IdleLinks::new_develop_controlled(Arc::default());
        links.start_session(Ok(Vec::new()));
        links.sync_standby_catalog(Vec::new()).unwrap();
        let (attempt, _) = links.limits.manual(10, "develop-idle").unwrap();
        links.offer_limits(attempt, Ok(Some(limit_plan(Some("40")))));
        // Target is not connected in this unit test, so offer_limits settles as offline
        // rather than being refused as standby_only.
        assert_eq!(
            links.limits.status(10, Some("develop-idle"))["job"]["phase"],
            "offline"
        );
        assert!(!links.any_limit_busy());
    }
}
