use super::*;
use rusqlite::{Connection, TransactionBehavior};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

pub(super) const DEADLINE: Duration = Duration::from_secs(10);
pub(super) const CONFIG: &str = "9007199254740993";
const SAVE_BUSY: &str = "已有后台保存或导出任务正在执行，请稍后再试";
const READ_BUSY: &str = "已有后台查询或判定正在执行";
const POOL_BUSY: &str = "同时进行的后台查询过多，请稍后再试";

struct JobPause {
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

impl JobPause {
    fn hold(self) {
        let _ = self.entered.send(());
        assert!(
            !matches!(self.resume.recv_timeout(DEADLINE), Err(mpsc::RecvTimeoutError::Timeout)),
            "test never released the worker"
        );
    }
}

static AFTER_FIRST_ARCHIVE_COMMIT: Mutex<Option<(PathBuf, JobPause)>> = Mutex::new(None);

pub(super) fn hold_after_first_archive_commit(db_path: &Path) {
    let pause = {
        let mut barrier = AFTER_FIRST_ARCHIVE_COMMIT.lock().unwrap();
        if barrier.as_ref().is_some_and(|(path, _)| path == db_path) {
            barrier.take()
        } else {
            None
        }
    };
    if let Some((_, pause)) = pause {
        pause.hold();
    }
}

type PendingPauses = Arc<Mutex<VecDeque<JobPause>>>;
thread_local! {
    static PAUSES: RefCell<Option<PendingPauses>> = const { RefCell::new(None) };
}

// Control worker scheduling, not RPC behavior. Only a job submitted by this
// server can take a pause; it still runs its original closure with its permit.
pub(super) fn hold_scheduled_work<P, R>(run: impl FnOnce(P) -> R + Send) -> impl FnOnce(P) -> R + Send {
    let pause = PAUSES.with(|pauses| {
        pauses
            .borrow()
            .as_ref()
            .and_then(|p| p.lock().unwrap().pop_front())
    });
    move |permit| {
        if let Some(pause) = pause {
            pause.hold();
        }
        run(permit)
    }
}

struct PausedJob {
    id: u64,
    // Dropping the sender (including on panic) resumes the worker.
    _resume: mpsc::Sender<()>,
}

struct ReplyWriter {
    replies: mpsc::Sender<Value>,
    frame: Vec<u8>,
}

impl Write for ReplyWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.frame.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let reply = serde_json::from_slice(&self.frame).map_err(io::Error::other)?;
        self.frame.clear();
        self.replies.send(reply).map_err(io::Error::other)
    }
}

pub(super) struct RpcHarness {
    send: mpsc::Sender<MainEvent>,
    replies: mpsc::Receiver<Value>,
    server: Option<thread::JoinHandle<()>>,
    done: mpsc::Receiver<()>,
    next_id: u64,
    pauses: PendingPauses,
    resources: Arc<RuntimeResources>,
    gate: Arc<Mutex<DeviceWriteGate>>,
    layout: Arc<LimitLayoutCoordination>,
}

impl RpcHarness {
    fn new(db_path: &Path, data_dir: &Path) -> Self {
        let mut rpc = Self::start(db_path, data_dir);
        rpc.login();
        rpc
    }

    #[cfg(feature = "production-audio")]
    pub(super) fn with_monitor(fixture: &Fixture, monitor: Arc<develop_live_monitor::DevelopLiveMonitor>) -> Self {
        let mut rpc = Self::start_with(&fixture.db_path, &fixture.data_dir, |context| {
            context.live_monitor = Some(monitor);
        });
        rpc.login();
        rpc
    }

    fn start(db_path: &Path, data_dir: &Path) -> Self {
        Self::start_with(db_path, data_dir, |_| {})
    }

    fn start_with(db_path: &Path, data_dir: &Path, configure: impl FnOnce(&mut WindowsRpcContext)) -> Self {
        let (send, receiver) = mpsc::channel();
        let (reply, replies) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let input = InputChannel {
            receiver,
            slots: Arc::new(RpcSlotGate::new(4)),
        };
        let wake_handle = WakeHandle::default();
        wake_handle.attach(send.clone());
        let mut windows =
            WindowsRpcContext::new(input, wake_handle, Arc::default(), data_dir.to_owned())
                .unwrap();
        configure(&mut windows);
        let gate = Arc::clone(&windows.device_write_gate);
        let layout = Arc::clone(&windows.limit_layout);
        let pauses: PendingPauses = Arc::default();
        let worker_pauses = Arc::clone(&pauses);
        let resources = Arc::new(RuntimeResources::default());
        let server_resources = Arc::clone(&resources);
        let backend = Backend::new(db_path.to_owned());
        let server = thread::spawn(move || {
            PAUSES.with(|p| *p.borrow_mut() = Some(worker_pauses));
            let output = shared_output(ReplyWriter {
                replies: reply,
                frame: Vec::new(),
            });
            serve(backend, output, server_resources, windows);
            let _ = finished.send(());
        });
        Self {
            send,
            replies,
            server: Some(server),
            done,
            next_id: 0,
            pauses,
            resources,
            gate,
            layout,
        }
    }

    fn login(&mut self) {
        let auth = self.ok(
            "auth.login",
            json!({"username":"fixture","password":"fixture-pass","role":"Engineer"}),
        );
        assert_eq!(auth["role"], "工程师");
    }

    fn dispatch(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let request = json!({"id":self.next_id,"method":method,"params":params});
        // Inject decoded RPCs; the stdin reader's backpressure isn't under test.
        self.send
            .send(MainEvent::Rpc(IncomingRequest::Valid(request)))
            .unwrap();
        self.next_id
    }

    fn receive(&self) -> Value {
        self.replies
            .recv_timeout(DEADLINE)
            .expect("RPC reply did not arrive")
    }

    fn reply(&self, id: u64) -> Value {
        let reply = self.receive();
        assert_eq!(reply["id"], id, "unexpected reply: {reply}");
        reply
    }

    fn result(&self, id: u64) -> Value {
        let reply = self.reply(id);
        let result = reply
            .get("result")
            .unwrap_or_else(|| panic!("RPC failed: {reply}"))
            .clone();
        // The in-process writer wakes us before the worker returns from
        // publication. Don't race that brief gate hold with the next edit.
        let deadline = Instant::now() + DEADLINE;
        loop {
            match self.gate.try_lock() {
                Ok(_) => break,
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::yield_now()
                }
                Err(error) => panic!("gate still held after publishing reply {id}: {error}"),
            }
        }
        result
    }

    pub(super) fn ok(&mut self, method: &str, params: Value) -> Value {
        let id = self.dispatch(method, params);
        self.result(id)
    }

    fn error(&mut self, method: &str, params: Value, code: &str) -> Value {
        let id = self.dispatch(method, params);
        let reply = self.reply(id);
        assert_eq!(reply["error"]["code"], code, "{method}: {reply}");
        reply["error"]["message"].clone()
    }

    fn busy(&mut self, method: &str, params: Value, message: &str) {
        let id = self.dispatch(method, params);
        assert_eq!(
            self.reply(id),
            error_response(json!(id), "BACKEND_BUSY", message),
            "{method}"
        );
    }

    fn pause(&mut self, method: &str, params: Value) -> PausedJob {
        let (entered, started) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        self.pauses
            .lock()
            .unwrap()
            .push_back(JobPause { entered, resume });
        let id = self.dispatch(method, params);
        started.recv_timeout(DEADLINE).unwrap_or_else(|error| {
            panic!(
                "{method} did not start a job: {error}; reply: {:?}",
                self.replies.try_recv()
            );
        });
        PausedJob {
            id,
            _resume: release,
        }
    }

    fn finish(&self, job: PausedJob) -> Value {
        let id = job.id;
        drop(job);
        self.result(id)
    }
}

impl Drop for RpcHarness {
    fn drop(&mut self) {
        let _ = self.send.send(MainEvent::Closed);
        let stopped = self.done.recv_timeout(DEADLINE).is_ok();
        if !thread::panicking() {
            assert!(stopped, "RPC server did not finish");
            self.server.take().unwrap().join().unwrap();
        }
    }
}

fn configure_auth(db: &Connection) {
    let mac = auth::mac_address().unwrap();
    for (name, role) in [("fixture", "Engineer"), ("operator", "Operator")] {
        db.execute(
            "INSERT INTO users_table VALUES(?1,?2,?3)",
            rusqlite::params![name, role, auth::legacy_hash(&mac, name, "fixture-pass")],
        )
        .unwrap();
    }
}

fn add_plc(db: &Connection) {
    db.execute_batch(
        "CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT,
        plc_rack INTEGER, plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER,
        plc_reconnect_interval_ms INTEGER, plc_open_state INTEGER);
        CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY,current_value_offset TEXT);
        INSERT INTO plc_table VALUES(8,'原工位','127.0.0.1',0,1,1,200,3000,0);
        ALTER TABLE test_config_table ADD COLUMN plc_id INTEGER;
        UPDATE test_config_table SET plc_id=8;",
    )
    .unwrap();
}

pub(super) struct Fixture {
    _root: tempfile::TempDir,
    pub(super) db_path: PathBuf,
    pub(super) data_dir: PathBuf,
}

impl Fixture {
    pub(super) fn new(develop: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().canonicalize().unwrap();
        let db_path = data_dir.join("settings.db");
        let db = test_run_plan::tests::fixture();
        db.execute_batch(
            "CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
            CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,product_model TEXT);
            INSERT INTO audio_data_table VALUES('fixture','fixture-model');",
        )
        .unwrap();
        add_plc(&db);
        configure_auth(&db);
        if develop {
            db.execute_batch(
                "CREATE TABLE managed_audio_input_table(
                    hardware_id INTEGER PRIMARY KEY AUTOINCREMENT, alias TEXT NOT NULL UNIQUE,
                    hardware_revision INTEGER NOT NULL, stable_backend_uid TEXT UNIQUE,
                    descriptor_device_name TEXT NOT NULL, descriptor_hostapi_name TEXT NOT NULL,
                    descriptor_sample_rate_hz REAL NOT NULL, descriptor_input_channels INTEGER NOT NULL,
                    calibration_revision INTEGER NOT NULL, calibration_json TEXT NOT NULL,
                    created_time TEXT NOT NULL, updated_time TEXT NOT NULL
                );",
            )
            .unwrap();
        } else {
            db.execute(
                "UPDATE input_hardware_cpal_identity SET machine_fingerprint=?1",
                [auth::device_binding_fingerprint().unwrap()],
            )
            .unwrap();
            database::tests::complete_legacy_schema(&db);
        }
        db.execute("VACUUM INTO ?1", [db_path.to_str().unwrap()])
            .unwrap();
        Self {
            _root: root,
            db_path,
            data_dir,
        }
    }

    fn rpc(&self) -> RpcHarness {
        RpcHarness::new(&self.db_path, &self.data_dir)
    }
}

fn assert_fresh_develop_session(rpc: &mut RpcHarness) {
    assert_eq!(rpc.ok("test.today_statistics", json!({}))["total"], 0);
    assert_eq!(rpc.ok("runs.history", json!({"config_ids":[CONFIG]}))["available"], true);
    assert!(rpc.ok("devices.channel_workbench_get", json!({})).is_object());
    #[cfg(feature = "production-audio")]
    assert_eq!(rpc.ok("develop.analysis_status", json!({}))["phase"], "idle");
    assert!(rpc.ok("config.package_picker_ticket", json!({}))["ticket"].is_string());
}

#[cfg(feature = "production-audio")]
fn factory_limit_fixture() -> Fixture {
    use crate::develop_plc_contracts::tests::protocol_fixture;

    let root = tempfile::tempdir().unwrap();
    let data_dir = root.path().canonicalize().unwrap();
    let db_path = data_dir.join("settings.db");
    let conn = protocol_fixture(&data_dir, &[(1, 3, 5)]);
    conn.execute_batch("CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT)").unwrap();
    configure_auth(&conn);
    conn.execute("VACUUM INTO ?1", [db_path.to_str().unwrap()]).unwrap();
    Fixture { _root: root, db_path, data_dir }
}

#[cfg(feature = "production-audio")]
fn factory_limit_params(rpc: &mut RpcHarness) -> Value {
    let binding = rpc.ok("config.plc_status", json!({"config_id":"1"}));
    assert_eq!(binding["plc_id"], "3");
    json!({"config_id":"1","revision":binding["revision"],"request_id":"a".repeat(32)})
}

#[cfg(feature = "production-audio")]
#[test]
fn plc_pending_limit_blocks_factory_arm_without_publishing_protocol() {
    let fixture = factory_limit_fixture();
    let mut rpc = fixture.rpc();
    let params = factory_limit_params(&mut rpc);
    let limit = rpc.pause("plc.sync_limits", params);
    assert_eq!(rpc.result(limit.id)["job"]["phase"], "queued");
    assert_eq!(rpc.layout.in_flight_limit_preps.load(Ordering::Acquire), 1);

    rpc.error("develop.factory_arm", json!({"startup_only":true,"selections":[{"config_id":"1","plc_id":"3"}]}), "PLC_LIMIT_BUSY");
    assert_eq!(rpc.ok("develop.factory_status", json!({}))["phase"], "idle");
    assert!(!fixture.data_dir.join(develop_plc_layout::FILE_NAME).exists());
    assert!(!rpc.layout.layout_mutating());
}

#[cfg(feature = "production-audio")]
#[test]
fn plc_sync_limits_is_blocked_while_factory_arm_prepares() {
    let fixture = factory_limit_fixture();
    let mut rpc = fixture.rpc();
    let params = factory_limit_params(&mut rpc);
    let epoch = rpc.layout.prep_epoch().unwrap();
    rpc.error("develop.factory_arm", json!({"selections":[]}), "INVALID_ARGUMENT");
    assert_eq!(rpc.layout.prep_epoch(), Ok(epoch));

    let arm_params = json!({"startup_only":true,"selections":[{"config_id":"1","plc_id":"3"}]});
    let arm = rpc.pause("develop.factory_arm", arm_params.clone());
    assert_eq!(rpc.result(arm.id)["phase"], "preparing");
    rpc.error("plc.sync_limits", params.clone(), "PLC_LIMIT_BUSY");
    rpc.error("develop.factory_arm", arm_params, "FACTORY_BUSY");
    assert!(rpc.layout.layout_mutating());
    assert!(!fixture.data_dir.join(develop_plc_layout::FILE_NAME).exists());
    assert!(rpc.ok("plc.limit_status", params.clone())["job"].is_null());
    drop(arm);

    let fault = wait_for_factory_fault(&mut rpc);
    assert!(fault["detail"].as_str().unwrap().contains("未启用开机连接"), "{fault}");
    let installed = develop_plc_contracts::installed_status(&fixture.data_dir).unwrap();
    assert_eq!(installed["document"]["stations"][0]["revision"], "1");
    assert!(rpc.layout.prep_epoch().unwrap() > epoch);
    let request_id = params["request_id"].clone();
    let admitted = rpc.ok("plc.sync_limits", params);
    assert_eq!(admitted["job"]["request_id"], request_id, "{admitted}");
}

#[cfg(feature = "production-audio")]
#[test]
fn develop_factory_reports_protocol_publication_when_preparation_later_fails() {
    use crate::develop_factory_runtime::FactoryRuntime;
    use crate::develop_plc_standby::Standby;

    let fixture = factory_limit_fixture();
    develop_capture_store::ensure_initialized(&fixture.data_dir.join("run_v2.db")).unwrap();
    let db = Connection::open(&fixture.db_path).unwrap();
    let resources = Arc::new(RuntimeResources::default());
    let layout = Arc::new(LimitLayoutCoordination::default());
    let mut factory = FactoryRuntime::default();
    let mut standby = Standby::new(Arc::clone(&resources));
    let params = json!({"startup_only":true,"selections":[{"config_id":"1","plc_id":"3"}]});
    for (session, offset, changed, revision) in [
        (1, None, true, "1"), // First installation, then startup policy rejects arm.
        (2, None, false, "1"), // The pinned registry was reused.
        (3, Some("140.0"), true, "2"), // A changed address triggers replacement before retry.
        (4, Some("104.0"), false, "2"), // An overlapping address prevents publication.
    ] {
        if let Some(offset) = offset {
            db.execute("UPDATE plc_field_offset_table SET res_score_offset=?1", [offset]).unwrap();
        }
        let (settled, received) = mpsc::channel();
        let coordination = Arc::clone(&layout);
        factory.start(fixture.db_path.clone(), fixture.data_dir.clone(), &params, session, &resources, move || {
            let mutation = coordination.reserve_mutation();
            move |published| {
                assert!(coordination.layout_mutating());
                mutation.settle(published, || assert!(coordination.layout_mutating()));
                settled.send(published).unwrap();
            }
        }).unwrap();
        assert_eq!(received.recv_timeout(DEADLINE).unwrap(), changed, "session {session}");
        assert!(!layout.layout_mutating());
        assert!(factory.try_shutdown(&mut standby, DEADLINE));
        let installed = develop_plc_contracts::installed_status(&fixture.data_dir).unwrap();
        assert_eq!(installed["document"]["stations"][0]["revision"], revision);
    }
}

#[cfg(feature = "production-audio")]
#[test]
fn factory_reconcile_pending_requires_login_and_clears_the_pending_write_fault() {
    use crate::develop_plc_contracts::tests::protocol_fixture;
    use crate::develop_plc_effects::{tests::intent, ClaimResult, EffectKind, PlcEffectJournal};

    let root = tempfile::tempdir().unwrap();
    let data = root.path().canonicalize().unwrap();
    let config_path = data.join("settings.db");
    let conn = protocol_fixture(&data, &[(1, 3, 5)]);
    conn.execute_batch("CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT)").unwrap();
    configure_auth(&conn);
    conn.execute("VACUUM INTO ?1", [config_path.to_str().unwrap()]).unwrap();
    let document = develop_plc_contracts::draft(&conn, &data, json!({
        "schema":"develop-plc-protocols/v1", "stations":[{
            "config_id":"1", "config_generation":null, "plc_id":"3", "revision":"1",
            "protocol_reference":"Dispatcher test", "handshake":"held_request_until_reset_and_finish",
            "timing_authority":"host_observed_cursor", "error_encoding":{"kind":"int16"},
            "capacities":{"input_sn":15,"input_model":36,"output_sn":15,"output_model":null}
        }]
    })).unwrap();
    develop_plc_contracts::install_first(&conn, &data, &document).unwrap();
    let mut journal = PlcEffectJournal::open(&data).unwrap();
    let ClaimResult::New(claim) = journal.claim(intent(EffectKind::Reset)).unwrap() else { panic!("expected a new claim") };
    drop(claim);
    let mut other = intent(EffectKind::ResultCommit);
    other.endpoint.plc_id = 18;
    other.endpoint.db = 8;
    other.run_id = "e50b6ea4-a8bb-430a-a53b-6f34f09b44b6".into();
    let other_run = other.run_id.clone();
    let ClaimResult::New(claim) = journal.claim(other).unwrap() else { panic!("expected a second pending route") };
    drop(claim);
    drop(journal);
    // Require a protocol refresh, which must refuse to replace while any write is pending.
    rusqlite::Connection::open(&config_path).unwrap()
        .execute("UPDATE plc_field_offset_table SET res_score_offset='140.0'", []).unwrap();

    let mut rpc = RpcHarness::start(&config_path, &data);
    let reconcile = "develop.factory_reconcile_pending";
    rpc.error(reconcile, json!({}), "UNAUTHENTICATED");
    assert!(PlcEffectJournal::open(&data).unwrap().has_any_unresolved().unwrap());
    let operator = rpc.ok("auth.login", json!({"username":"operator","password":"fixture-pass","role":"Operator"}));
    assert_eq!(operator["role"], "操作员");
    // The process did not originate either write. Idle status still exposes both routes.
    let first_route = "127.0.0.1:102/0/1/5";
    let other_route = "127.0.0.1:102/0/1/8";
    let pending = json!([
        {"plc_id":"3", "route":first_route, "kind":"reset", "run_id":intent(EffectKind::Reset).run_id},
        {"plc_id":"18", "route":other_route, "kind":"result_commit", "run_id":other_run},
    ]);
    let initial = rpc.ok("develop.factory_status", json!({}));
    assert_eq!(initial["phase"], "idle");
    assert_eq!(initial["pending_receipts"], pending);
    let acknowledgment = json!({"expected_routes":[other_route, first_route, other_route]});
    assert_eq!(rpc.error(reconcile, acknowledgment.clone(), "FORBIDDEN"), "当前用户没有核对重置 PLC 写入状态的权限");
    assert_eq!(rpc.ok("develop.factory_status", json!({}))["pending_receipts"], pending);
    rpc.ok("auth.logout", json!({}));
    rpc.login();

    for invalid in [json!({}), json!({"expected_routes": []}), json!({"expected_routes": [first_route]}),
        json!({"expected_routes": [first_route, "stale-route"]}), json!({"expected_routes": [first_route, 8]})] {
        assert_eq!(rpc.error(reconcile, invalid, "PLC_RECEIPT_CHANGED"), "待核对的 PLC 路由已变化，请刷新后重新核对");
        assert_eq!(rpc.ok("develop.factory_status", json!({}))["pending_receipts"], pending);
    }
    let params = json!({"selections":[{"config_id":"1"}]});
    assert_eq!(rpc.ok("develop.factory_arm", params)["phase"], "preparing");
    let fault = wait_for_factory_fault(&mut rpc);
    assert!(fault["detail"].as_str().unwrap().contains("写入结果待核对"), "{fault}");
    assert_eq!(fault["pending_receipts"], pending);

    let status = rpc.ok(reconcile, acknowledgment.clone());
    assert_eq!(status["pending_receipts"], json!([]));
    assert_eq!(status["phase"], "idle");
    assert!(status["detail"].is_null());
    assert!(status.get("live_monitor").is_some());
    assert_eq!(rpc.ok("develop.factory_status", json!({})), status);
    assert!(!PlcEffectJournal::open(&data).unwrap().has_any_unresolved().unwrap());
    let archives = || std::fs::read_dir(&data).unwrap().flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("develop_plc_effects.reconciled-"))
        .count();
    assert_eq!(archives(), 1);
    rpc.error(reconcile, acknowledgment, "PLC_RECEIPT_CHANGED");
    assert_eq!(archives(), 1);

    // Start again with the same stale layout and a clean journal. The retry
    // must reach the startup policy check without opening a source or PLC.
    let params = json!({"startup_only":true,"selections":[{"config_id":"1","plc_id":"3"}]});
    assert_eq!(rpc.ok("develop.factory_arm", params)["phase"], "preparing");
    let fault = wait_for_factory_fault(&mut rpc);
    assert!(fault["detail"].as_str().unwrap().contains("未启用开机连接"), "{fault}");
    let installed = develop_plc_contracts::installed_status(&data).unwrap();
    assert_eq!(installed["document"]["stations"][0]["revision"], "2");
    assert_ne!(installed["document"]["stations"][0]["layout_sha256"], document["stations"][0]["layout_sha256"]);
}

#[cfg(feature = "production-audio")]
fn wait_for_factory_fault(rpc: &mut RpcHarness) -> Value {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let status = rpc.ok("develop.factory_status", json!({}));
        if status["phase"] == "faulted" {
            return status;
        }
        assert!(Instant::now() < deadline, "factory did not fault: {status}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(feature = "production-audio")]
#[test]
fn factory_arm_refreshes_optional_string_offsets_only_with_a_clean_journal() {
    use crate::develop_plc_contracts::{tests::protocol_fixture, ProtocolRegistry, RequestedStation};
    use crate::develop_plc_effects::{tests::intent, ClaimResult, EffectKind, PlcEffectJournal};

    let root = tempfile::tempdir().unwrap();
    let data = root.path().canonicalize().unwrap();
    let config_path = data.join("settings.db");
    let conn = protocol_fixture(&data, &[(1, 3, 5)]);
    conn.execute_batch("CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT)").unwrap();
    configure_auth(&conn);
    conn.execute("VACUUM INTO ?1", [config_path.to_str().unwrap()]).unwrap();
    ProtocolRegistry::load_or_auto_sync(&config_path, &data, &[RequestedStation {
        config_id: 1, config_generation: None,
    }]).unwrap();
    let db = Connection::open(&config_path).unwrap();
    let params = json!({"startup_only":true,"selections":[{"config_id":"1","plc_id":"3"}]});
    for (offset, capacity, revision) in [(Some("160.0"), json!(36), "2"), (None, Value::Null, "3")] {
        db.execute("UPDATE plc_field_offset_table SET res_product_model_offset=?1", [offset]).unwrap();
        let mut rpc = RpcHarness::new(&config_path, &data);
        assert_eq!(rpc.ok("develop.factory_arm", params.clone())["phase"], "preparing");
        let fault = wait_for_factory_fault(&mut rpc);
        // Preparation reached the policy check after refreshing, without opening PLC/audio.
        assert!(fault["detail"].as_str().unwrap().contains("未启用开机连接"), "{fault}");
        let installed = develop_plc_contracts::installed_status(&data).unwrap();
        let station = &installed["document"]["stations"][0];
        assert_eq!(station["revision"], revision);
        assert_eq!(station["capacities"]["output_model"], capacity);
    }

    let mut journal = PlcEffectJournal::open(&data).unwrap();
    let ClaimResult::New(claim) = journal.claim(intent(EffectKind::Reset)).unwrap() else {
        panic!("expected a pending receipt");
    };
    drop(claim);
    drop(journal);
    db.execute("UPDATE plc_field_offset_table SET res_product_model_offset='160.0'", []).unwrap();
    let mut rpc = RpcHarness::new(&config_path, &data);
    assert_eq!(rpc.ok("develop.factory_arm", params)["phase"], "preparing");
    let fault = wait_for_factory_fault(&mut rpc);
    assert!(fault["detail"].as_str().unwrap().contains("写入结果待核对"), "{fault}");
    let installed = develop_plc_contracts::installed_status(&data).unwrap();
    assert_eq!(installed["document"]["stations"][0]["revision"], "3");
}

#[test]
fn status_detects_a_develop_database_installed_after_startup() {
    let fixture = Fixture::new(true);
    let installed = fixture.data_dir.join("jingchen.db");
    let runs = fixture.data_dir.join("run_v2.db");
    let mut rpc = RpcHarness::start(&installed, &fixture.data_dir);
    assert_eq!(rpc.ok("system.status", json!({}))["database"]["ready"], false);
    assert!(!runs.exists());
    std::fs::rename(&fixture.db_path, &installed).unwrap();

    let status = rpc.ok("system.status", json!({}));
    assert_eq!(status["database"]["schema"], "develop");
    #[cfg(feature = "production-audio")]
    assert_eq!(status["recording"]["phase"], "idle");
    assert!(runs.is_file());
    rpc.login();
    assert_fresh_develop_session(&mut rpc);
}

#[test]
fn login_detects_a_develop_database_installed_after_startup_without_status() {
    let fixture = Fixture::new(true);
    let installed = fixture.data_dir.join("jingchen.db");
    let runs = fixture.data_dir.join("run_v2.db");
    let mut rpc = RpcHarness::start(&installed, &fixture.data_dir);
    // Synchronize with serve's entry without refreshing database status.
    rpc.ok("auth.logout", json!({}));
    assert!(!runs.exists());
    std::fs::rename(&fixture.db_path, &installed).unwrap();

    rpc.login();
    assert_fresh_develop_session(&mut rpc);
    assert!(runs.is_file());
}

#[test]
fn status_retries_develop_bootstrap_after_a_transient_storage_error() {
    let fixture = Fixture::new(true);
    let data = fixture.data_dir.join("separate-data");
    std::fs::write(&data, b"temporary obstruction").unwrap();
    let mut rpc = RpcHarness::start(&fixture.db_path, &data);
    let status = rpc.ok("system.status", json!({}));
    assert_eq!(status["database"]["schema"], "develop");
    std::fs::remove_file(&data).unwrap();
    rpc.ok("system.status", json!({}));
    assert!(data.join("run_v2.db").is_file());
}

#[test]
fn status_does_not_switch_database_modes_during_a_session() {
    let fixture = Fixture::new(false);
    let mut rpc = fixture.rpc();
    Connection::open(&fixture.db_path).unwrap()
        .execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);")
        .unwrap();

    let runs = fixture.data_dir.join("run_v2.db");
    let status = rpc.ok("system.status", json!({}));
    assert!(status["database"].get("schema").is_none());
    assert!(!status["capabilities"]["develop_channel_workbench"].as_bool().unwrap_or(false));
    assert_eq!(status["database"]["ready"], true);
    assert_eq!(status["database"]["schema_mismatch"], true);
    assert_eq!(status["database"]["live_schema"], "develop");
    assert!(!runs.exists());
    rpc.error("devices.channel_workbench_get", json!({}), "METHOD_NOT_FOUND");
    rpc.ok("auth.logout", json!({}));
    let status = rpc.ok("system.status", json!({}));
    assert_eq!(status["database"]["schema"], "develop");
    assert_eq!(status["capabilities"]["develop_channel_workbench"], true);
    assert!(status["database"].get("schema_mismatch").is_none());
    assert!(runs.is_file());
}

#[test]
fn develop_session_status_stays_develop_with_legacy_or_unavailable_database() {
    let fixture = Fixture::new(false);
    let db = Connection::open(&fixture.db_path).unwrap();
    db.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);").unwrap();
    let mut rpc = fixture.rpc();
    db.execute_batch("DROP TABLE managed_audio_input_table;").unwrap();
    let status = rpc.ok("system.status", json!({}));
    assert_eq!(status["database"]["schema"], "develop");
    assert_eq!(status["capabilities"]["develop_channel_workbench"], true);
    #[cfg(feature = "production-audio")]
    assert_eq!(status["recording"]["phase"], "idle");
    assert_eq!(status["database"]["ready"], true);
    assert_eq!(status["database"]["schema_mismatch"], true);
    assert_eq!(status["database"]["live_schema"], "legacy");
    assert!(rpc.ok("devices.channel_workbench_get", json!({})).is_object());
    let capture = Arc::clone(&rpc.resources).begin(Work::Capture).unwrap();
    let cached = rpc.ok("system.status", json!({}));
    assert_eq!(cached["database"]["cached"], true);
    assert_eq!(cached["database"]["schema"], "develop");
    assert_eq!(cached["database"]["live_schema"], "legacy");
    drop(capture);

    drop(db);
    std::fs::remove_file(&fixture.db_path).unwrap();
    let status = rpc.ok("system.status", json!({}));
    assert_eq!(status["database"]["schema"], "develop");
    assert_eq!(status["database"]["ready"], false);
    assert!(status["database"]["error"].is_string());
    assert!(status["database"].get("schema_mismatch").is_none());
}

#[test]
fn cached_status_uses_the_new_session_mode_before_the_first_authenticated_probe() {
    let fixture = Fixture::new(false);
    let mut rpc = RpcHarness::start(&fixture.db_path, &fixture.data_dir);
    assert!(rpc.ok("system.status", json!({}))["database"].get("schema").is_none());
    Connection::open(&fixture.db_path).unwrap()
        .execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);")
        .unwrap();
    rpc.login();
    let _capture = Arc::clone(&rpc.resources).begin(Work::Capture).unwrap();
    let status = rpc.ok("system.status", json!({}));
    assert_eq!(status["database"]["cached"], true);
    assert_eq!(status["database"]["schema"], "develop");
    assert_eq!(status["capabilities"]["develop_channel_workbench"], true);
}

#[test]
fn develop_configuration_packages_round_trip_through_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("jingchen.db");
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(include_str!("../tests/fixtures/develop_package_config.sql"))
        .unwrap();
    db.execute_batch("CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);")
        .unwrap();
    configure_auth(&db);
    drop(db);
    let data_dir = dir.path().canonicalize().unwrap();
    let mut rpc = RpcHarness::new(&db_path, &data_dir);
    let status = rpc.ok("system.status", json!({}));
    assert_eq!(status["database"]["schema"], "develop");
    assert_eq!(status["database"]["ready"], true);
    for capability in ["config_package_import", "config_package_golden_export", "config_package_ai"] {
        assert_eq!(status["capabilities"][capability], true, "{capability}");
    }
    let ticket = rpc.ok("config.package_picker_ticket", json!({}))["ticket"].clone();
    let package = data_dir.join("config.dy");
    assert_eq!(rpc.ok("config.export", json!({"config_id":"1","target_path":package,"ticket":ticket}))["cancelled"], false);
    Connection::open(&db_path).unwrap()
        .execute("UPDATE test_config_table SET config_name='Local config'", []).unwrap();
    let preview = rpc.ok("config.package_open_import", json!({"source_path":package,"ticket":ticket}));
    assert_eq!(preview["config_id"], Value::Null);
    let current = rpc.ok("config.package_status", json!({"token":preview["token"]}));
    assert_eq!(current["revision"], preview["revision"]);
    let result = rpc.ok("config.package_apply", json!({
        "token":preview["token"], "revision":current["revision"], "action":"create", "ai_action":"clear"
    }));
    assert_eq!(result["status"], "created");
    rpc.ok("config.package_release", json!({"token":preview["token"]}));
}

#[cfg(feature = "production-audio")]
#[test]
fn dyblue_system_status_uses_commissioned_protocol_from_rpc_context() {
    const CHILD: &str = "JINGCHEN_TEST_DYBLUE_ISOLATED_STATUS";
    if std::env::var_os(CHILD).is_none() {
        let default_root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "rpc_dispatch_tests::dyblue_system_status_uses_commissioned_protocol_from_rpc_context", "--nocapture"])
            .env(CHILD, "1")
            .env("JINGCHEN_BASE_DIR", default_root.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let fixture = Fixture::new(true);
    let mut rpc = fixture.rpc();
    let status = |rpc: &mut RpcHarness| {
        rpc.ok("system.status", json!({}))["capabilities"]["develop_factory_startup"].clone()
    };
    assert_eq!(status(&mut rpc), false);
    let protocol = json!({"schema":"develop-plc-protocols/v1","stations":[{
        "config_id":CONFIG,"config_generation":null,"plc_id":"8","revision":"1",
        "layout_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "protocol_reference":"loopback fixture","handshake":"held_request_until_reset_and_finish",
        "timing_authority":"host_observed_cursor","error_encoding":{"kind":"int16"},
        "capacities":{"input_sn":null,"input_model":null,"output_sn":null,"output_model":null}
    }]});
    std::fs::write(
        fixture.data_dir.join(develop_plc_layout::FILE_NAME),
        serde_json::to_vec(&protocol).unwrap(),
    )
    .unwrap();
    develop_plc_effects::PlcEffectJournal::initialize(&fixture.data_dir).unwrap();
    assert_eq!(
        develop_plc_contracts::installed_status(&fixture.data_dir).unwrap()["installed"],
        true
    );
    assert!(!develop_plc_contracts::site_protocol_present(
        &default_develop_data_dir()
    ));
    assert_eq!(status(&mut rpc), true);
}

#[test]
fn dyblue_rpc_endpoint_contract_and_admission() {
    let fixture = Fixture::new(true);
    let mut rpc = fixture.rpc();
    let default = json!({"version":1,"endpoints":[{"ip":"192.168.1.199","port":30431}]});
    assert_eq!(rpc.ok("devices.dyblue_endpoints_get", json!({})), default);
    let request = json!({"endpoints":[{"ip":"LOCALHOST"}]});
    for (work, code) in [
        #[cfg(all(windows, feature = "production-audio"))]
        (Work::DevelopArm, "FACTORY_DEVICE_BUSY"),
        (Work::Capture, "CAPTURE_BUSY"),
        (Work::CalibrationSave, "RESOURCE_BUSY"),
        (Work::NetworkDeviceScan, "RESOURCE_BUSY"),
        (Work::DeviceScan, "RESOURCE_BUSY"),
    ] {
        let lease = rpc.resources.begin(work).unwrap();
        rpc.error("devices.dyblue_endpoints_save", request.clone(), code);
        assert!(!fixture
            .data_dir
            .join("develop_dyblue_endpoints.json")
            .exists());
        drop(lease);
    }
    rpc.error(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[{"ip":"LOCALHOST"},{"ip":"localhost"}]}),
        "INVALID_ARGUMENT",
    );
    let expected = json!({"version":1,"endpoints":[{"ip":"localhost","port":30431}]});
    assert_eq!(rpc.ok("devices.dyblue_endpoints_save", request), expected);
    assert_eq!(rpc.ok("devices.dyblue_endpoints_get", json!({})), expected);
    assert_eq!(
        rpc.ok(
            "auth.login",
            json!({"username":"operator","password":"fixture-pass","role":"Operator"})
        )["role"],
        "操作员"
    );
    rpc.error(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[]}),
        "FORBIDDEN",
    );
    assert_eq!(
        jingchen_backend::dyblue_protocol::load_endpoints(&fixture.data_dir)
            .unwrap()
            .endpoints
            .len(),
        1
    );
}

#[test]
fn dyblue_rpc_classic_and_output_reject_before_driver_admission() {
    let fixture = Fixture::new(false);
    let mut rpc = fixture.rpc();
    let _driver = rpc.resources.begin(Work::DeviceScan).unwrap();
    for host in ["Dyblue", "DYBLUE", "dyblue"] {
        for method in [
            "devices.enumerate",
            "devices.add",
            "devices.bind",
            "devices.list",
            "devices.enumerate_output",
        ] {
            let detail = rpc.error(
                method,
                json!({"host":host,"binding_catalog":true}),
                "INVALID_ARGUMENT",
            );
            assert_eq!(
                detail,
                if method == "devices.enumerate_output" {
                    "输出设备仅支持 WASAPI 或 ASIO"
                } else {
                    "dyblue 仅支持采集硬件管理模式"
                }
            );
        }
    }
}

const RANGE_FILE: &str = "develop_dyblue_channel_ranges.json";
const BINDING_FILE: &str = "develop_cpal_bindings.db";
const LOOPBACK_ADC_PEAK: f64 = 50_000.0;
const LOOPBACK_SCALE_DIVISOR: f64 = 1_000_000.0;

struct LoopbackCard {
    endpoint: Value,
    configured_ranges: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    listener: Option<thread::JoinHandle<()>>,
}

impl LoopbackCard {
    fn new(machine_id: &'static str, geometry_delay: Duration) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = json!({"ip":"127.0.0.1","port":listener.local_addr().unwrap().port()});
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        let rate = Arc::new(std::sync::atomic::AtomicU32::new(8000));
        let configured_ranges = Arc::new(Mutex::new(Vec::new()));
        let ranges = configured_ranges.clone();
        let worker = thread::spawn(move || {
            while !quit.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let rate = rate.clone();
                        let ranges = ranges.clone();
                        thread::spawn(move || {
                            let _ = serve_card(stream, machine_id, geometry_delay, &rate, &ranges);
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(error) => panic!("loopback accept: {error}"),
                }
            }
        });
        Self {
            endpoint,
            configured_ranges,
            stop,
            listener: Some(worker),
        }
    }
}

impl Drop for LoopbackCard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.listener.take().unwrap().join().unwrap();
    }
}

fn serve_card(
    stream: std::net::TcpStream,
    machine_id: &str,
    geometry_delay: Duration,
    rate: &std::sync::atomic::AtomicU32,
    ranges: &Mutex<Vec<String>>,
) -> io::Result<()> {
    use std::io::{BufRead, BufReader, Read};
    use std::sync::atomic::Ordering::Relaxed;
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    let mut frame = 0_u32;
    let mut channels = HashMap::from([("voltage0", ("10.0".to_owned(), 0.05_f64))]);
    while stream.read_line(&mut line)? != 0 {
        let tokens: Vec<_> = line.split_ascii_whitespace().collect();
        match tokens.as_slice() {
            ["READ", _, .., attr] => {
                let channel = tokens.get(3).and_then(|&name| channels.get(name));
                let value = match (*attr, channel) {
                    ("MachineId", _) => machine_id.to_owned(),
                    ("Model", _) => "VE3668N".into(),
                    ("DeviceStatus", _) => "Available".into(),
                    ("InputType", Some(_)) => "IEPE".into(),
                    ("InputRange", Some((current_range, _))) => {
                        thread::sleep(geometry_delay); // The loopback has only voltage0.
                        current_range.clone()
                    }
                    ("SamplingFrequency", _) => rate.load(Relaxed).to_string(),
                    ("ScaleMultiplier", Some(_)) => "1".into(),
                    ("AccelSensitivity", Some((_, accel_sensitivity))) => {
                        format!("{accel_sensitivity:.10}")
                    }
                    ("ScaleDivisor", Some((_, accel_sensitivity))) => {
                        (LOOPBACK_SCALE_DIVISOR * accel_sensitivity).to_string()
                    }
                    _ => {
                        writeln!(stream.get_mut(), "-22")?;
                        line.clear();
                        continue;
                    }
                };
                write!(stream.get_mut(), "{}\n{value}\n", value.len())?;
            }
            ["WRITE", _, .., attr, len] => {
                let mut bytes = vec![0; len.parse().unwrap()];
                stream.read_exact(&mut bytes)?;
                let channel = tokens.get(3).and_then(|&name| channels.get_mut(name));
                match (*attr, channel) {
                    ("SamplingFrequency", _) => rate.store(
                        std::str::from_utf8(&bytes).unwrap().parse().unwrap(),
                        Relaxed,
                    ),
                    ("InputRange", Some((current_range, _))) => {
                        *current_range = String::from_utf8(bytes).unwrap();
                        ranges.lock().unwrap().push(current_range.clone());
                    }
                    ("AccelSensitivity", Some((_, accel_sensitivity))) => {
                        *accel_sensitivity = std::str::from_utf8(&bytes).unwrap().parse().unwrap();
                    }
                    _ => {}
                }
                writeln!(stream.get_mut(), "{len}")?;
            }
            ["OPEN2", _, _, "00000201", "CYCLIC"] => writeln!(stream.get_mut(), "0")?,
            ["READBUF2", _, n] => {
                let frames = (n.parse::<usize>().unwrap() / 8).min(128);
                thread::sleep(Duration::from_secs_f64(
                    frames as f64 / f64::from(rate.load(Relaxed)),
                ));
                write!(stream.get_mut(), "{}\n00000201\n", frames * 8)?;
                let mut payload = Vec::with_capacity(frames * 8);
                for _ in 0..frames {
                    let radians =
                        f64::from(frame % rate.load(Relaxed)) * std::f64::consts::TAU * 1000.0
                            / f64::from(rate.load(Relaxed));
                    payload.extend_from_slice(
                        &((radians.sin() * LOOPBACK_ADC_PEAK) as i32).to_le_bytes(),
                    );
                    payload.extend_from_slice(&0_u32.to_le_bytes());
                    frame += 1;
                }
                stream.get_mut().write_all(&payload)?;
            }
            ["CLOSE", _] => break, // immediate EOF is a valid CLOSE response
            _ => panic!("unexpected card command: {line}"),
        }
        line.clear();
    }
    Ok(())
}

fn register_card(rpc: &mut RpcHarness, host: &str, alias: &str, id: &str) -> Value {
    rpc.ok(
        "devices.register_managed_input",
        json!({"host":host,"alias":alias,"device_id":id,"sample_rate":8000,"channels":1}),
    )["managed_input"]
        .clone()
}

fn bind_card(rpc: &mut RpcHarness, asset: &Value, expected_binding_revision: Value) -> Value {
    bind_card_to(rpc, asset, expected_binding_revision, "dyblue:loopback")
}

pub(super) fn bind_card_to(
    rpc: &mut RpcHarness,
    asset: &Value,
    expected_binding_revision: Value,
    device_id: &str,
) -> Value {
    rpc.ok("devices.bind_native_input", json!({"host":"dyblue","hardware_id":asset["hardware_id"],
        "expected_hardware_revision":asset["hardware_revision"],"expected_binding_revision":expected_binding_revision,
        "device_id":device_id}))
}

fn range_doc(fixture: &Fixture) -> Value {
    serde_json::from_slice(&std::fs::read(fixture.data_dir.join(RANGE_FILE)).unwrap()).unwrap()
}

fn workbench(asset: &Value, values: &[f64]) -> Value {
    json!({"version":1,"known_hardware_ids":[asset["hardware_id"]],"rows":values.iter().enumerate().map(|(i,v)|
        json!({"id":format!("row-{i}"),"hardware_id":asset["hardware_id"],"physical_channel":1,"full_scale_v_peak":v,"notes":"kept"})).collect::<Vec<_>>()})
}

fn calibration(asset: &Value, target: f64, correction: Option<f64>) -> Value {
    json!({"hardware_id":asset["hardware_id"],"expected_hardware_revision":asset["hardware_revision"],
        "expected_calibration_revision":asset["calibration_revision"],"channel_index":0,
        "trusted":correction.is_some(),"correction_db":correction,"dyblue_full_scale_v_peak":target})
}

fn fault_once(path: &Path, stage: &'static str) {
    develop_channel_workbench::inject_fault(
        path,
        stage,
        Box::new(|| Err(io::Error::from(io::ErrorKind::PermissionDenied))),
    );
}

fn dyblue_input_type_fixture(fixture: &Fixture) -> (Value, Value) {
    let conn = Connection::open(&fixture.db_path).unwrap();
    let calibration = r#"{"version":2,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":3,"correction_db":120.0}]}"#;
    conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'Input',4,NULL,'Card','dyblue',48000,1,3,?1,'now','now')", [calibration]).unwrap();
    let mut rows = workbench(&json!({"hardware_id":"1"}), &[10.0, 10.0, 10.0]);
    rows["rows"][1]["input_type"] = Value::Null;
    rows["rows"][2]["input_type"] = json!("IEPE");
    std::fs::write(fixture.data_dir.join("develop_channel_workbench.json"), rows.to_string()).unwrap();
    std::fs::write(fixture.data_dir.join(RANGE_FILE), json!({"version":1,"assets":{"1":{"channels":[{
        "channel_index":0,"full_scale_v_peak":10.0,"trusted":true,"correction_db":120.0,
        "calibration_version":2,"channel_calibration_revision":3,"pending_update":null
    }]}}}).to_string()).unwrap();
    let request = json!({"hardware_id":"1","expected_hardware_revision":"4",
        "expected_calibration_revision":"3","channel_index":0,"range_only":true});
    (rows, request)
}

#[test]
fn dyblue_input_type_object_is_invalid_in_calibration_rpc() {
    let fixture = Fixture::new(true);
    let (_, mut request) = dyblue_input_type_fixture(&fixture);
    let mut rpc = fixture.rpc();
    let paths = [RANGE_FILE, "develop_channel_workbench.json"].map(|file| fixture.data_dir.join(file));
    let before = paths.each_ref().map(|path| std::fs::read(path).unwrap());
    request["dyblue_input_type"] = json!({"SingleEnded":null});
    rpc.error("devices.save_managed_calibration", request, "INVALID_ARGUMENT");
    assert_eq!(paths.each_ref().map(|path| std::fs::read(path).unwrap()), before);
}

#[test]
fn dyblue_input_type_object_is_invalid_in_workbench_rpc_and_disk() {
    let fixture = Fixture::new(true);
    let (mut candidate, _) = dyblue_input_type_fixture(&fixture);
    let mut rpc = fixture.rpc();
    let path = fixture.data_dir.join("develop_channel_workbench.json");
    let before = std::fs::read(&path).unwrap();
    candidate["rows"][0]["input_type"] = json!({"SingleEnded":null});
    rpc.error("devices.channel_workbench_save", candidate.clone(), "INVALID_ARGUMENT");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::write(&path, candidate.to_string()).unwrap();
    rpc.error("devices.channel_workbench_get", json!({}), "INVALID_ARGUMENT");
}

#[test]
fn dyblue_input_type_object_is_invalid_in_range_sidecar() {
    let fixture = Fixture::new(true);
    dyblue_input_type_fixture(&fixture);
    let mut rpc = fixture.rpc();
    let path = fixture.data_dir.join(RANGE_FILE);
    let mut doc = range_doc(&fixture);
    doc["assets"]["1"]["channels"][0]["input_type"] = json!({"SingleEnded":null});
    let malformed = serde_json::to_vec(&doc).unwrap();
    std::fs::write(&path, &malformed).unwrap();
    rpc.error("devices.managed_inputs", json!({}), "DYBLUE_RANGE_MISMATCH");
    assert_eq!(std::fs::read(&path).unwrap(), malformed);
}

#[test]
fn dyblue_input_type_legacy_defaults_and_workbench_conflicts() {
    use jingchen_backend::dyblue_protocol::DyblueInputType;
    let fixture = Fixture::new(true);
    let (legacy, mut request) = dyblue_input_type_fixture(&fixture);
    let mut rpc = fixture.rpc();
    let get = |rpc: &mut RpcHarness| rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone();
    let assert_mode = |rpc: &mut RpcHarness, mode| {
        let asset = get(rpc);
        assert_eq!(asset["channel_ranges"], asset["dyblue_channel_ranges"]);
        let channel = &asset["channel_ranges"][0];
        assert_eq!(channel["input_type"], mode);
        assert!(channel.get("workbench_conflict").is_none(), "{channel}");
    };
    assert_mode(&mut rpc, "IEPE");
    assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), legacy);
    rpc.ok("devices.channel_workbench_save", legacy.clone());

    let resolve = || {
        let conn = Connection::open(&fixture.db_path).unwrap();
        let assets = crate::develop_managed_inputs::read_inventory(&conn).unwrap();
        let files = develop_channel_workbench::lock(&fixture.data_dir).unwrap();
        files.reconcile(&assets).unwrap().resolve_channel_input_types(&assets[0])
    };
    assert_eq!(resolve().unwrap(), Some(vec![DyblueInputType::Iepe]));
    let before = range_doc(&fixture);
    for bad in [json!("Current"), json!("iepe"), json!(" IEPE "), json!(9), json!({})] {
        request["dyblue_input_type"] = bad.clone();
        rpc.error("devices.save_managed_calibration", request.clone(), "INVALID_ARGUMENT");
        let mut candidate = legacy.clone();
        candidate["rows"][0]["input_type"] = bad;
        rpc.error("devices.channel_workbench_save", candidate, "INVALID_ARGUMENT");
    }
    request["dyblue_input_type"] = Value::Null;
    rpc.error("devices.save_managed_calibration", request.clone(), "INVALID_ARGUMENT");
    let mut conflict = legacy.clone();
    conflict["rows"][0]["input_type"] = json!("Differential");
    rpc.error("devices.channel_workbench_save", conflict, "WORKBENCH_RANGE_CONFLICT");
    assert_eq!(range_doc(&fixture), before);
    assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), legacy);

    request["dyblue_input_type"] = json!("SingleEnded");
    rpc.ok("devices.save_managed_calibration", request);
    assert_mode(&mut rpc, "SingleEnded");
    let updated = rpc.ok("devices.channel_workbench_get", json!({}));
    for mode in [None, Some(Value::Null), Some(json!("IEPE")), Some(json!("Differential"))] {
        let mut candidate = updated.clone();
        match mode {
            Some(value) => candidate["rows"][0]["input_type"] = value,
            None => { candidate["rows"][0].as_object_mut().unwrap().remove("input_type"); }
        }
        rpc.error("devices.channel_workbench_save", candidate, "WORKBENCH_RANGE_CONFLICT");
    }
    // Simulate an out-of-band edit to the persisted workbench.
    let mut broken = updated;
    broken["rows"][0]["input_type"] = Value::Null;
    std::fs::write(fixture.data_dir.join("develop_channel_workbench.json"), broken.to_string()).unwrap();
    assert_eq!(get(&mut rpc)["channel_ranges"][0]["workbench_conflict"], true);
    assert_eq!(resolve().unwrap_err().0, "WORKBENCH_RANGE_CONFLICT");
    let before = range_doc(&fixture);
    let before_asset = get(&mut rpc);
    for range_only in [true, false] {
        rpc.error("devices.save_managed_calibration", json!({"hardware_id":"1",
            "expected_hardware_revision":"4","expected_calibration_revision":"3","channel_index":0,
            "range_only":range_only,"correction_db":125.0,"dyblue_input_type":"Differential"}),
            "WORKBENCH_RANGE_CONFLICT");
    }
    assert_eq!(range_doc(&fixture), before);
    assert_eq!(get(&mut rpc), before_asset);
}

#[test]
fn dyblue_input_type_only_and_with_range_replay_without_recalibration() {
    for range in [None, Some(2.5)] {
        for fault in [None, Some("workbench_repair"), Some("range_clear")] {
            let fixture = Fixture::new(true);
            let (before_rows, mut request) = dyblue_input_type_fixture(&fixture);
            let mut rpc = fixture.rpc();
            let get = |rpc: &mut RpcHarness| rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone();
            let before = get(&mut rpc);
            request["dyblue_input_type"] = json!("SingleEnded");
            if let Some(range) = range {
                request["full_scale_v_peak"] = json!(range);
            }
            let target = range.unwrap_or(10.0);
            let mut expected = before_rows.clone();
            for row in expected["rows"].as_array_mut().unwrap() {
                row["full_scale_v_peak"] = json!(target);
                row["input_type"] = json!("SingleEnded");
            }
            let channel = || range_doc(&fixture)["assets"]["1"]["channels"][0].clone();
            let asset = if let Some(fault) = fault {
                fault_once(&fixture.data_dir, fault);
                rpc.error("devices.save_managed_calibration", request, "STORAGE_ERROR");
                assert_eq!(channel()["input_type"], "SingleEnded");
                assert_eq!(channel()["pending_update"]["expected_source_input_type"], "IEPE");
                assert_eq!(channel()["pending_update"]["input_type"], "SingleEnded");
                assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})),
                    if fault == "workbench_repair" { before_rows } else { expected.clone() });
                get(&mut rpc)
            } else {
                rpc.ok("devices.save_managed_calibration", request)["managed_input"].clone()
            };
            assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), expected);
            let active = channel();
            assert!(active["pending_update"].is_null());
            assert_eq!(active["input_type"], "SingleEnded");
            assert_eq!(active["full_scale_v_peak"], target);
            assert_eq!(active["channel_calibration_revision"], 3);
            assert_eq!(asset["channel_ranges"], asset["dyblue_channel_ranges"]);
            assert_eq!(asset["channel_ranges"][0]["input_type"], "SingleEnded");
            assert_eq!(asset["channel_ranges"][0]["full_scale_v_peak"], target);
            assert!(asset["channel_ranges"][0].get("workbench_conflict").is_none());
            for field in ["calibration", "hardware_revision", "calibration_revision", "calibration_sha256"] {
                assert_eq!(asset[field], before[field], "{field}: {fault:?}");
            }
        }
    }
}

#[test]
fn dyblue_input_type_survives_legacy_pending_update_and_null_rpc_mode() {
    let fixture = Fixture::new(true);
    let (mut rows, mut request) = dyblue_input_type_fixture(&fixture);
    let mut sidecar = range_doc(&fixture);
    let channel = &mut sidecar["assets"]["1"]["channels"][0];
    channel["input_type"] = json!("SingleEnded");
    channel["pending_update"] = json!({"full_scale_v_peak":2.5,"expected_source_range_v":10.0,
        "expected_source_revision":3,"expected_target_revision":3,"source_calibration_version":2,
        "target_calibration_version":2,"expected_trusted":true,"expected_correction_db":120.0});
    std::fs::write(fixture.data_dir.join(RANGE_FILE), sidecar.to_string()).unwrap();
    for row in rows["rows"].as_array_mut().unwrap() {
        row["input_type"] = json!("SingleEnded");
    }
    std::fs::write(fixture.data_dir.join("develop_channel_workbench.json"), rows.to_string()).unwrap();
    let mut rpc = fixture.rpc();
    for range in [2.5, 5.0] {
        let asset = if range == 2.5 {
            rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone()
        } else {
            request["full_scale_v_peak"] = json!(range);
            request["dyblue_input_type"] = Value::Null;
            rpc.ok("devices.save_managed_calibration", request.clone())["managed_input"].clone()
        };
        let active = range_doc(&fixture)["assets"]["1"]["channels"][0].clone();
        assert_eq!(active["input_type"], "SingleEnded");
        assert_eq!(active["full_scale_v_peak"], range);
        assert!(active["pending_update"].is_null());
        assert_eq!(asset["channel_ranges"][0]["input_type"], "SingleEnded");
        for row in rows["rows"].as_array_mut().unwrap() {
            row["full_scale_v_peak"] = json!(range);
        }
        assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), rows);
    }
}

#[test]
fn dyblue_input_type_replay_validates_persisted_mode_snapshots() {
    let fixture = Fixture::new(true);
    dyblue_input_type_fixture(&fixture);
    let mut rpc = fixture.rpc();
    let mut sidecar = range_doc(&fixture);
    sidecar["assets"]["1"]["channels"][0]["pending_update"] = json!({
        "full_scale_v_peak":10.0,"expected_source_range_v":10.0,
        "expected_source_revision":3,"expected_target_revision":3,"source_calibration_version":2,
        "target_calibration_version":2,"expected_trusted":true,"expected_correction_db":120.0,
        "input_type":"SingleEnded","expected_source_input_type":"IEPE"
    });
    let path = fixture.data_dir.join(RANGE_FILE);
    for bad in ["Current", "Differential"] {
        sidecar["assets"]["1"]["channels"][0]["input_type"] = json!(bad);
        let bytes = serde_json::to_vec(&sidecar).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        rpc.error("devices.managed_inputs", json!({}), "DYBLUE_RANGE_MISMATCH");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    // Derive an omitted source mode from the active channel before promotion.
    // It must remain available if the workbench write fails after promotion.
    let channel = &mut sidecar["assets"]["1"]["channels"][0];
    channel.as_object_mut().unwrap().remove("input_type");
    channel["pending_update"].as_object_mut().unwrap().remove("expected_source_input_type");
    std::fs::write(&path, sidecar.to_string()).unwrap();
    fault_once(&fixture.data_dir, "workbench_repair");
    rpc.error("devices.managed_inputs", json!({}), "STORAGE_ERROR");
    rpc.ok("devices.managed_inputs", json!({}));
    let workbench = rpc.ok("devices.channel_workbench_get", json!({}));
    for row in workbench["rows"].as_array().unwrap() {
        assert_eq!(row["input_type"], "SingleEnded");
    }
    assert!(range_doc(&fixture)["assets"]["1"]["channels"][0]["pending_update"].is_null());
}

#[test]
fn dyblue_input_type_combined_calibration_repairs_workbench_before_reply() {
    for fault in [None, Some("workbench_repair"), Some("range_clear")] {
        let fixture = Fixture::new(true);
        let (mut expected, mut request) = dyblue_input_type_fixture(&fixture);
        let mut rpc = fixture.rpc();
        request["range_only"] = json!(false);
        request["correction_db"] = json!(125.0);
        request["dyblue_input_type"] = json!("SingleEnded");
        let asset = if let Some(fault) = fault {
            fault_once(&fixture.data_dir, fault);
            rpc.error("devices.save_managed_calibration", request, "MANAGED_INPUT_COMMIT_UNCERTAIN");
            rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone()
        } else {
            // Read the workbench immediately, without an inventory-triggered replay.
            rpc.ok("devices.save_managed_calibration", request)["managed_input"].clone()
        };
        for row in expected["rows"].as_array_mut().unwrap() {
            row["input_type"] = json!("SingleEnded");
        }
        assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), expected);
        assert_eq!(asset["calibration"]["channels"][0]["correction_db"], 125.0);
        assert_eq!(asset["hardware_revision"], "5");
        assert_eq!(asset["calibration_revision"], "4");
        assert_eq!(asset["channel_ranges"][0]["input_type"], "SingleEnded");
        assert!(range_doc(&fixture)["assets"]["1"]["channels"][0]["pending_update"].is_null());
    }
}

#[test]
fn dyblue_input_type_preflights_workbench_size_before_staging() {
    let fixture = Fixture::new(true);
    let (mut rows, mut request) = dyblue_input_type_fixture(&fixture);
    let mut rpc = fixture.rpc();
    let size = serde_json::to_vec(&rows).unwrap().len();
    rows["rows"][0]["notes"] = json!("x".repeat("kept".len() + (256 * 1024 - size)));
    rpc.ok("devices.channel_workbench_save", rows.clone());
    let before = range_doc(&fixture);
    request["dyblue_input_type"] = json!("SingleEnded");
    rpc.error("devices.save_managed_calibration", request, "WORKBENCH_INVALID");
    assert_eq!(range_doc(&fixture), before);
    assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), rows);
}

#[test]
fn develop_channel_workbench_range_preflights_the_repaired_document_before_staging() {
    let fixture = Fixture::new(true);
    let mut rpc = fixture.rpc();
    let conn = Connection::open(&fixture.db_path).unwrap();
    let calibration = r#"{"version":2,"channels":[{"channel_index":0,"trusted":false,"channel_calibration_revision":0,"correction_db":null}]}"#;
    conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'Input',1,NULL,'USB','Windows WASAPI',48000,1,0,?1,'now','now')", [calibration]).unwrap();
    let mut old = workbench(&json!({"hardware_id":"1"}), &[1.0]);
    let size = serde_json::to_vec(&old).unwrap().len();
    old["rows"][0]["notes"] = json!("x".repeat("kept".len() + (256 * 1024 - size)));
    assert_eq!(serde_json::to_vec(&old).unwrap().len(), 256 * 1024);
    rpc.ok("devices.channel_workbench_save", old.clone());
    let request = json!({"hardware_id":"1",
        "expected_hardware_revision":"1","expected_calibration_revision":"0",
        "channel_index":0,"range_only":true,"full_scale_v_peak":2.625});
    rpc.error("devices.save_managed_calibration", request.clone(), "WORKBENCH_INVALID");
    let range_path = fixture.data_dir.join(RANGE_FILE);
    assert!(!range_path.exists());
    assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), old);

    // Materialize a valid initial range record without growing the workbench.
    let mut initial = request.clone();
    initial["full_scale_v_peak"] = json!(1.0);
    rpc.ok("devices.save_managed_calibration", initial);
    let original_range_doc = std::fs::read(&range_path).unwrap();
    let stored_calibration = || -> (i64, i64, String, String) {
        conn.query_row("SELECT hardware_revision, calibration_revision, calibration_json, updated_time
                        FROM managed_audio_input_table WHERE hardware_id=1", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        }).unwrap()
    };
    let before = stored_calibration();
    let mut combined = request;
    combined["range_only"] = json!(false);
    combined["correction_db"] = json!(120.0);
    rpc.error("devices.save_managed_calibration", combined, "WORKBENCH_INVALID");
    assert_eq!(stored_calibration(), before);
    assert_eq!(std::fs::read(range_path).unwrap(), original_range_doc);
    assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), old);
}

#[test]
fn dyblue_voltage_e2e_save_optional_standard_spl() {
    let fixture = Fixture::new(true);
    let mut rpc = fixture.rpc();
    let conn = Connection::open(&fixture.db_path).unwrap();
    let initial = r#"{"version":2,"channels":[{"channel_index":0,"trusted":false,"channel_calibration_revision":0,"correction_db":null}]}"#;
    conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'Input',1,NULL,'USB','Windows WASAPI',48000,1,0,?1,'now','now')", [initial]).unwrap();
    let get = |rpc: &mut RpcHarness| rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone();
    let mut request = json!({"hardware_id":"1","channel_index":0,"trusted":true,"correction_db":120.0,"snapshot_copy":true});
    for clear in [None, Some(Value::Null)] {
        let asset = get(&mut rpc);
        request["expected_hardware_revision"] = asset["hardware_revision"].clone();
        request["expected_calibration_revision"] = asset["calibration_revision"].clone();
        for invalid in [json!("94"), json!(0), json!(-94)] {
            request["standard_spl"] = invalid;
            rpc.error("devices.save_managed_calibration", request.clone(), "INVALID_ARGUMENT");
            assert_eq!(get(&mut rpc), asset);
        }
        request["standard_spl"] = json!(94);
        let saved = rpc.ok("devices.save_managed_calibration", request.clone())["managed_input"].clone();
        assert_eq!(saved["calibration"]["channels"][0]["standard_spl"], 94.0);
        assert_eq!(get(&mut rpc), saved);
        request["expected_hardware_revision"] = saved["hardware_revision"].clone();
        request["expected_calibration_revision"] = saved["calibration_revision"].clone();
        match clear {
            Some(null) => request["standard_spl"] = null,
            None => { request.as_object_mut().unwrap().remove("standard_spl"); }
        }
        let mut manual = request.clone();
        manual.as_object_mut().unwrap().remove("snapshot_copy");
        rpc.ok("devices.save_managed_calibration", manual);
        assert!(get(&mut rpc)["calibration"]["channels"][0]["standard_spl"].is_null());
    }
}

#[test]
fn managed_calibration_snapshot_copy_and_rollback_preserve_migrated_extreme() {
    const METHOD: &str = "devices.save_managed_calibration";
    let fixture = Fixture::new(true);
    let conn = Connection::open(&fixture.db_path).unwrap();
    let legacy = r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":3,"correction_db":400.0,"standard_spl":94.0}]}"#;
    let empty = r#"{"version":2,"channels":[{"channel_index":0,"trusted":false,"channel_calibration_revision":0,"correction_db":null}]}"#;
    conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'original',4,NULL,'USB','Windows WASAPI',48000,1,3,?1,'now','now'), (2,'replacement',1,NULL,'USB','Windows WASAPI',51200,1,0,?2,'now','now')", [legacy, empty]).unwrap();
    std::fs::write(fixture.data_dir.join("develop_channel_workbench.json"), workbench(&json!({"hardware_id":"1"}), &[1e-6]).to_string()).unwrap();
    let mut rpc = fixture.rpc();
    let get = |rpc: &mut RpcHarness, id: &str| rpc.ok("devices.managed_inputs", json!({}))["inputs"]
        .as_array().unwrap().iter().find(|asset| asset["hardware_id"] == id).unwrap().clone();
    let request = |asset: &Value, correction_db| json!({"hardware_id":asset["hardware_id"], "channel_index":0,
        "expected_hardware_revision":asset["hardware_revision"], "expected_calibration_revision":asset["calibration_revision"],
        "correction_db":correction_db, "full_scale_v_peak":1e-6});
    let original = get(&mut rpc, "1");
    let reference = &original["calibration"]["channels"][0];
    assert_eq!(original["calibration"]["version"], 2);
    assert_eq!(reference["correction_db"], 520.0);
    assert_eq!(reference["standard_spl"], 94.0);
    let replacement = get(&mut rpc, "2");
    rpc.error(METHOD, request(&replacement, 520.0), "INVALID_ARGUMENT");
    let mut copy = request(&replacement, 520.0);
    copy["snapshot_copy"] = json!(true);
    copy["standard_spl"] = reference["standard_spl"].clone();
    let saved = rpc.ok(METHOD, copy)["managed_input"].clone();
    assert_eq!(saved, get(&mut rpc, "2"));
    assert_eq!(saved["descriptor"]["sample_rate_hz"], 51200.0);
    let check_reference = |asset: &Value| {
        for key in ["trusted", "correction_db", "standard_spl"] {
            assert_eq!(asset["calibration"]["channels"][0][key], reference[key]);
        }
        assert_eq!(asset["channel_ranges"][0]["full_scale_v_peak"], 1e-6);
    };
    check_reference(&saved);
    assert_eq!(get(&mut rpc, "1"), original);

    // A failed workbench save must restore the original tuple, not a rounded value
    // derived from the workbench display, after the manual edit advanced revisions.
    let edited = rpc.ok(METHOD, request(&original, 400.0))["managed_input"].clone();
    assert!(edited["calibration"]["channels"][0]["standard_spl"].is_null());
    let mut restore = request(&edited, 520.0);
    restore["standard_spl"] = json!(94);
    restore["snapshot_copy"] = json!(true);
    rpc.ok(METHOD, restore);
    check_reference(&get(&mut rpc, "1"));

    let mut invalid = request(&saved, 120.0);
    invalid["standard_spl"] = json!(94);
    rpc.error(METHOD, invalid, "INVALID_ARGUMENT");
    for flag in [json!(null), json!("true")] {
        let mut invalid = request(&saved, 120.0);
        invalid["snapshot_copy"] = flag;
        rpc.error(METHOD, invalid, "INVALID_ARGUMENT");
    }
    for correction_db in [-520.001, 520.001] {
        let mut invalid = request(&saved, correction_db);
        invalid["snapshot_copy"] = json!(true);
        rpc.error(METHOD, invalid, "INVALID_ARGUMENT");
    }
    let mut negative = request(&saved, -520.0);
    negative["snapshot_copy"] = json!(true);
    negative["range_only"] = json!(true);
    rpc.error(METHOD, negative.clone(), "INVALID_ARGUMENT");
    assert_eq!(get(&mut rpc, "2"), saved);
    negative["range_only"] = json!(false);
    rpc.ok(METHOD, negative);
    assert_eq!(get(&mut rpc, "2")["calibration"]["channels"][0]["correction_db"], -520.0);
}

#[test]
fn develop_channel_workbench_enriches_native_ranges_without_a_range_doc() {
    for host in ["Windows WASAPI", "ASIO"] {
        let fixture = Fixture::new(true);
        let mut rpc = fixture.rpc();
        let conn = Connection::open(&fixture.db_path).unwrap();
        let calibration = r#"{"version":2,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":3,"correction_db":120.0},{"channel_index":1,"trusted":false,"channel_calibration_revision":0,"correction_db":null}]}"#;
        conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'Input',4,NULL,'USB',?1,48000,2,3,?2,'now','now')", (host, calibration)).unwrap();
        rpc.ok("devices.channel_workbench_save", workbench(&json!({"hardware_id":"1"}), &[2.6]));
        let assets = rpc.ok("devices.managed_inputs", json!({}));
        assert_eq!(assets["inputs"][0]["channel_ranges"], json!([
            {"channel_index":0,"full_scale_v_peak":2.6,"trusted":true,"correction_db":120.0,"channel_calibration_revision":3},
            {"channel_index":1,"full_scale_v_peak":1.0,"trusted":false,"correction_db":null,"channel_calibration_revision":0}
        ]));
        assert!(assets["inputs"][0].get("dyblue_channel_ranges").is_none());
        assert!(!fixture.data_dir.join(RANGE_FILE).exists());
        let workbench_path = fixture.data_dir.join("develop_channel_workbench.json");
        let before = std::fs::read(&workbench_path).unwrap();
        for range_only in [false, true] {
            rpc.error("devices.save_managed_calibration", json!({"hardware_id":"1",
                "expected_hardware_revision":"4","expected_calibration_revision":"3","channel_index":0,
                "range_only":range_only,"full_scale_v_peak":2.5,"correction_db":125.0,
                "dyblue_input_type":"SingleEnded"}), "INVALID_ARGUMENT");
        }
        assert_eq!(rpc.ok("devices.managed_inputs", json!({})), assets);
        assert_eq!(std::fs::read(&workbench_path).unwrap(), before);
        assert!(!fixture.data_dir.join(RANGE_FILE).exists());
    }
}

#[test]
fn develop_channel_workbench_range_only_rpc_replays_without_recalibration() {
    for host in ["Windows WASAPI", "ASIO", "dyblue"] {
        let fixture = Fixture::new(true);
        let mut rpc = fixture.rpc();
        let conn = Connection::open(&fixture.db_path).unwrap();
        let legacy = r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":3,"correction_db":87.9588,"standard_spl":94.0}]}"#;
        conn.execute("INSERT INTO managed_audio_input_table VALUES (1,'Input',4,NULL,'Input',?1,48000,1,3,?2,'now','now')", (host, legacy)).unwrap();
        let old = workbench(&json!({"hardware_id":"1"}), &[0.5]);
        if host == "dyblue" {
            rpc.error("devices.managed_inputs", json!({}), "DYBLUE_RANGE_MISMATCH");
            std::fs::write(fixture.data_dir.join(RANGE_FILE), json!({"version":1,"assets":{"1":{"channels":[{
                "channel_index":0,"full_scale_v_peak":0.5,"trusted":true,"correction_db":87.9588,
                "channel_calibration_revision":3,"pending_update":null
            }]}}}).to_string()).unwrap();
        }
        if host != "dyblue" {
            let bad = workbench(&json!({"hardware_id":"1"}), &[1e-7]);
            rpc.error("devices.channel_workbench_save", bad, "WORKBENCH_RANGE_CONFLICT");
            assert!(!fixture.data_dir.join("develop_channel_workbench.json").exists());
            assert!(!fixture.data_dir.join(RANGE_FILE).exists());
        }
        rpc.ok("devices.channel_workbench_save", old.clone());
        let get = |rpc: &mut RpcHarness| rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone();
        let asset = get(&mut rpc);
        assert_eq!(asset["calibration"]["version"], 2);
        let migrated = asset["calibration"]["channels"][0]["correction_db"].as_f64().unwrap();
        assert!((migrated - (87.9588 - 20.0 * 0.5_f64.log10())).abs() < 1e-9);
        let mut edit = json!({"hardware_id":"1","expected_hardware_revision":"4",
            "expected_calibration_revision":"3","channel_index":0,"range_only":true,"full_scale_v_peak":2.5});
        let original = range_doc(&fixture);
        edit["full_scale_v_peak"] = json!(1e-7);
        rpc.error("devices.save_managed_calibration", edit.clone(), "INVALID_ARGUMENT");
        assert_eq!(range_doc(&fixture), original);
        edit["full_scale_v_peak"] = json!(2.5);
        let fault = if host == "ASIO" { "range_clear" } else { "workbench_repair" };
        fault_once(&fixture.data_dir, fault);
        let message = rpc.error("devices.save_managed_calibration", edit.clone(), "STORAGE_ERROR");
        assert!(message.as_str().unwrap().contains("将自动重试"), "{host}: {message}");
        let before_replay = rpc.ok("devices.channel_workbench_get", json!({}));
        if fault == "range_clear" {
            assert_eq!(before_replay["rows"][0]["full_scale_v_peak"], 2.5);
        } else {
            assert_eq!(before_replay, old);
        }
        let channel = |doc: Value| doc["assets"]["1"]["channels"][0].clone();
        assert!(channel(range_doc(&fixture))["pending_update"].is_object());
        let repaired = get(&mut rpc);
        for field in ["calibration", "hardware_revision", "calibration_revision", "calibration_sha256"] {
            assert_eq!(repaired[field], asset[field], "{host}: {field}");
        }
        assert_eq!(rpc.ok("devices.channel_workbench_get", json!({}))["rows"][0]["full_scale_v_peak"], 2.5);
        let active = channel(range_doc(&fixture));
        assert_eq!(active["full_scale_v_peak"], 2.5);
        assert_eq!(active["legacy_import_correction_db"], 87.9588);
        assert!(active["pending_update"].is_null());
        assert_eq!(repaired["channel_ranges"][0]["full_scale_v_peak"], 2.5);
        if host == "dyblue" {
            assert_eq!(repaired["channel_ranges"], repaired["dyblue_channel_ranges"]);
        } else {
            rpc.ok("devices.channel_workbench_save", workbench(&repaired, &[]));
            let detached = get(&mut rpc);
            assert_eq!(detached["channel_ranges"][0]["full_scale_v_peak"], 2.5);
            let mut rebound = workbench(&detached, &[2.5]);
            rebound["rows"][0]["id"] = json!("new-row");
            rpc.ok("devices.channel_workbench_save", rebound);
            assert_eq!(get(&mut rpc)["channel_ranges"], detached["channel_ranges"]);
        }
        let files = develop_channel_workbench::lock(&fixture.data_dir).unwrap();
        let assets = crate::develop_managed_inputs::read_inventory(&conn).unwrap();
        let ranges = files.reconcile(&assets).unwrap().resolve_channel_ranges(&assets[0]).unwrap();
        assert_eq!(ranges, [2.5]);
        #[cfg(feature = "production-audio")]
        if host != "dyblue" {
            use jingchen_backend::cpal_input::HostKind;
            let binding = crate::develop_native_binding::NativeBinding {
                hardware_id: 1, hardware_revision: 4, hardware_signature: String::new(), binding_revision: 1,
                host: if host == "ASIO" { HostKind::Asio } else { HostKind::Wasapi },
                device_id: "input".into(), device_name: "input".into(), sample_rate_hz: 48_000,
                channel_count: 1, sample_formats: vec!["F32".into()],
            };
            assert_eq!(crate::develop_capture_rpc::input_config(&fixture.data_dir, &binding, Some(ranges), None).unwrap().channel_scales_v, [2.5]);
        }
    }
}

#[test]
fn dyblue_rpc_enriched_rollback_and_no_row_range_survives() {
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("loopback", Duration::ZERO);
    let mut rpc = fixture.rpc();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_endpoint = json!({"ip":"127.0.0.1","port":silent.local_addr().unwrap().port()});
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint,silent_endpoint]}),
    );
    // A driver scan must not prevent TCP discovery, even with a silent peer.
    let _driver = rpc.resources.begin(Work::DeviceScan).unwrap();
    for host in ["Dyblue", "DYBLUE", "dyblue"] {
        let cards = rpc.ok("devices.enumerate", json!({"host":host}));
        assert_eq!(
            cards,
            json!([{"host":"Dyblue","id":"dyblue:loopback","name":format!("VE3668N (127.0.0.1:{})", card.endpoint["port"]),
            "formats":[{"channels":1,"min_sample_rate":4000,"max_sample_rate":102400,"sample_format":"F32"}]}])
        );
    }
    assert!(card.configured_ranges.lock().unwrap().is_empty());
    drop(_driver);
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[silent_endpoint]}),
    );
    assert_eq!(
        rpc.ok("devices.enumerate", json!({"host":"Dyblue"})),
        json!([])
    );
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = register_card(&mut rpc, "DYBLUE", "loopback", "dyblue:loopback");
    assert_eq!(asset["dyblue_channel_ranges"][0]["full_scale_v_peak"], 10.0);
    assert_eq!(asset["channel_ranges"][0]["input_type"], "IEPE");
    let id = asset["hardware_id"].as_str().unwrap();
    assert_eq!(range_doc(&fixture)["assets"][id]["channels"][0]["input_type"], "IEPE");
    assert!(asset["in_use"].is_boolean());
    let conn = Connection::open(&fixture.db_path).unwrap();
    conn.execute(
        "UPDATE test_config_table SET input_hardware_device_id=?1",
        [asset["hardware_id"].as_str().unwrap()],
    )
    .unwrap();
    let asset = rpc.ok("devices.rename_managed_input", json!({"hardware_id":asset["hardware_id"],
        "expected_hardware_revision":asset["hardware_revision"],"expected_alias":"loopback","alias":"renamed"}))["managed_input"].clone();
    assert_eq!(asset["in_use"], true);
    assert_eq!(asset["dyblue_channel_ranges"][0]["full_scale_v_peak"], 10.0);
    let bound = bind_card(&mut rpc, &asset, Value::Null);
    assert_eq!(bound["binding"]["host"], "Dyblue");
    let old = workbench(&asset, &[10.0]);
    assert_eq!(rpc.ok("devices.channel_workbench_save", old.clone()), old);
    fault_once(&fixture.data_dir, "range_stage");
    rpc.error(
        "devices.save_managed_calibration",
        calibration(&asset, 2.5, Some(130.0)),
        "STORAGE_ERROR",
    );
    assert!(
        range_doc(&fixture)["assets"][asset["hardware_id"].as_str().unwrap()]["channels"][0]
            ["pending_update"]
            .is_null()
    );
    let updated = rpc.ok(
        "devices.save_managed_calibration",
        calibration(&asset, 2.5, Some(130.0)),
    )["managed_input"]
        .clone();
    assert_eq!(updated["in_use"], true);
    assert_eq!(
        updated["dyblue_channel_ranges"][0]["full_scale_v_peak"],
        2.5
    );
    assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), old);
    fault_once(&fixture.data_dir, "range_clear");
    let next = workbench(&updated, &[2.5]);
    assert_eq!(rpc.ok("devices.channel_workbench_save", next.clone()), next);
    let id = asset["hardware_id"].as_str().unwrap();
    assert!(range_doc(&fixture)["assets"][id]["channels"][0]["pending_update"].is_object());
    let inventory = rpc.ok("devices.managed_inputs", json!({}));
    assert_eq!(inventory["source"], "managed_audio_input_table");
    assert_eq!(inventory["inputs"][0]["in_use"], true);
    assert!(range_doc(&fixture)["assets"][id]["channels"][0]["pending_update"].is_null());
    rpc.ok("devices.channel_workbench_save", workbench(&asset, &[]));
    let updated = rpc.ok(
        "devices.save_managed_calibration",
        calibration(&updated, 10.0, None),
    )["managed_input"]
        .clone();
    assert_eq!(updated["calibration"]["channels"][0]["trusted"], false);
    assert!(updated["calibration"]["channels"][0]["correction_db"].is_null());
    assert_eq!(
        updated["dyblue_channel_ranges"][0]["full_scale_v_peak"],
        10.0
    );
    let mut missing_null = calibration(&updated, 10.0, None);
    missing_null
        .as_object_mut()
        .unwrap()
        .remove("correction_db");
    rpc.error(
        "devices.save_managed_calibration",
        missing_null,
        "INVALID_ARGUMENT",
    );
    let updated = rpc.ok(
        "devices.save_managed_calibration",
        calibration(&updated, 2.5, Some(130.0)),
    )["managed_input"]
        .clone();
    let edited = rpc.ok(
        "devices.save_managed_calibration",
        calibration(&updated, 5.0, Some(117.0)),
    )["managed_input"]
        .clone();
    assert_eq!(edited["dyblue_channel_ranges"][0]["full_scale_v_peak"], 5.0);
    let updated = rpc.ok(
        "devices.save_managed_calibration",
        calibration(&edited, 2.5, Some(130.0)),
    )["managed_input"]
        .clone();
    assert_eq!(updated["calibration"]["channels"][0]["trusted"], true);
    assert_eq!(
        updated["calibration"]["channels"][0]["correction_db"],
        130.0
    );
    assert_eq!(
        updated["dyblue_channel_ranges"][0]["full_scale_v_peak"],
        2.5
    );
    assert_eq!(
        rpc.ok("devices.managed_inputs", json!({}))["inputs"][0],
        updated
    );
    rpc.error(
        "devices.remove_managed_input",
        json!({"hardware_id":id,"expected_hardware_revision":updated["hardware_revision"]}),
        "MANAGED_INPUT_IN_USE",
    );
}

#[test]
fn dyblue_rpc_replay_keeps_durable_intent_through_both_replacements() {
    for diverged in [false, true] {
        let fixture = Fixture::new(true);
        let card = LoopbackCard::new("loopback", Duration::ZERO);
        let mut rpc = fixture.rpc();
        rpc.ok(
            "devices.dyblue_endpoints_save",
            json!({"endpoints":[card.endpoint]}),
        );
        let asset = register_card(&mut rpc, "Dyblue", "loopback", "dyblue:loopback");
        let id = asset["hardware_id"].as_str().unwrap();
        bind_card(&mut rpc, &asset, Value::Null);
        let old = workbench(&asset, &[10.0, 5.0, 2.5]);
        // Simulate an out-of-band mismatch, not a valid workbench save.
        std::fs::write(
            fixture.data_dir.join("develop_channel_workbench.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        fault_once(&fixture.data_dir.join(BINDING_FILE), "binding_metadata");
        rpc.error(
            "devices.save_managed_calibration",
            calibration(&asset, 2.5, Some(125.0)),
            "MANAGED_INPUT_COMMIT_UNCERTAIN",
        );
        let channel = |doc: Value| doc["assets"][id]["channels"][0].clone();
        let active = channel(range_doc(&fixture));
        assert_eq!(active["full_scale_v_peak"], 10.0);
        assert!(active["pending_update"]["binding_sync"]["hardware_signature"].is_string());
        if diverged {
            Connection::open(&fixture.data_dir.join(BINDING_FILE))
                .unwrap()
                .execute(
                    "UPDATE native_input_binding SET hardware_signature=?1",
                    ["e".repeat(64)],
                )
                .unwrap();
        }
        fault_once(&fixture.data_dir, "workbench_repair");
        rpc.error("devices.managed_inputs", json!({}), "STORAGE_ERROR");
        let active = channel(range_doc(&fixture));
        assert_eq!(active["full_scale_v_peak"], 2.5);
        assert!(active["pending_update"].is_object());
        assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), old);
        fault_once(&fixture.data_dir, "range_clear");
        rpc.error("devices.managed_inputs", json!({}), "STORAGE_ERROR");
        let repaired = workbench(&asset, &[2.5, 5.0, 2.5]);
        assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), repaired);
        assert!(channel(range_doc(&fixture))["pending_update"].is_object());
        let inventory = rpc.ok("devices.managed_inputs", json!({}));
        let updated = &inventory["inputs"][0];
        assert_eq!(
            updated["dyblue_channel_ranges"][0]["workbench_conflict"],
            true
        );
        assert_eq!(rpc.ok("devices.channel_workbench_get", json!({})), repaired);
        assert!(channel(range_doc(&fixture))["pending_update"].is_null());
        let binding = rpc.ok("devices.native_binding", json!({"hardware_id":id}));
        assert_eq!(binding["state"], if diverged { "stale" } else { "bound" });
        if diverged {
            assert_eq!(
                bind_card(&mut rpc, updated, binding["binding_revision"].clone())["state"],
                "bound"
            );
        } else {
            assert_eq!(binding["binding_revision"], "2");
        }
        let params =
            json!({"hardware_id":id,"expected_hardware_revision":updated["hardware_revision"]});
        Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE test_config_table SET input_hardware_device_id=NULL",
                [],
            )
            .unwrap();
        fault_once(&fixture.data_dir, "range_prune");
        let removed = rpc.ok("devices.remove_managed_input", params);
        assert_eq!(removed["removed"], true);
        assert_eq!(removed["sidecar_cleanup_pending"], true);
        assert!(range_doc(&fixture)["assets"][id].is_object());
        assert_eq!(
            rpc.ok("devices.managed_inputs", json!({}))["inputs"],
            json!([])
        );
        assert!(range_doc(&fixture)["assets"].get(id).is_none());
    }
}

#[test]
fn dyblue_restart_replays_before_first_workbench_read() {
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("loopback", Duration::ZERO);
    let mut rpc = fixture.rpc();
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = register_card(&mut rpc, "Dyblue", "restart", "dyblue:loopback");
    rpc.ok("devices.channel_workbench_save", workbench(&asset, &[10.0]));
    // Unbound manual saves still manage the independent range sidecar.
    rpc.ok(
        "devices.save_managed_calibration",
        calibration(&asset, 2.5, Some(125.0)),
    );
    assert_eq!(
        rpc.ok("devices.channel_workbench_get", json!({})),
        workbench(&asset, &[10.0])
    );
    drop(rpc);
    let mut restarted = fixture.rpc();
    assert_eq!(
        restarted.ok("devices.channel_workbench_get", json!({})),
        workbench(&asset, &[2.5])
    );
}

#[test]
fn dyblue_rpc_rejects_duplicate_identity_for_both_writes() {
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("loopback", Duration::ZERO);
    let mut rpc = fixture.rpc();
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = register_card(&mut rpc, "Dyblue", "loopback", "dyblue:loopback");
    let duplicate = LoopbackCard::new("loopback", Duration::from_millis(750));
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint,duplicate.endpoint]}),
    );
    for (method, params) in [
        (
            "devices.register_managed_input",
            json!({"alias":"duplicate","host":"dyblue","device_id":"dyblue:loopback","sample_rate":8000,"channels":1}),
        ),
        (
            "devices.bind_native_input",
            json!({"hardware_id":asset["hardware_id"],"expected_hardware_revision":"1","host":"DYBLUE","device_id":"dyblue:loopback"}),
        ),
    ] {
        let detail = rpc.error(method, params, "DEVICE_ERROR");
        assert!(
            detail
                .as_str()
                .unwrap()
                .contains("发现重复的 MachineId=loopback"),
            "{detail}"
        );
    }
    assert_eq!(
        rpc.ok("devices.enumerate", json!({"host":"Dyblue"})),
        json!([])
    );
}

#[cfg(feature = "production-audio")]
pub(super) fn poll(mut read: impl FnMut() -> Value, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let state = read();
        if done(&state) {
            return state;
        }
        assert!(Instant::now() < deadline, "last status: {state}");
        thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(feature = "production-audio")]
fn calibration_run(rpc: &mut RpcHarness, asset: &Value, binding: &Value, job_id: &str) -> Value {
    rpc.ok("devices.calibration_start", json!({"hardware_id":asset["hardware_id"], "job_id":job_id,
        "expected_hardware_revision":asset["hardware_revision"],"expected_calibration_revision":asset["calibration_revision"],
        "expected_binding_revision":binding["binding_revision"],"channel_index":0,"reference_db":94,"duration_s":2}));
    poll(
        || rpc.ok("devices.calibration_status", json!({"job_id":job_id})),
        |s| matches!(s["phase"].as_str(), Some("measured" | "failed")),
    )
}

#[cfg(feature = "production-audio")]
#[test]
fn dyblue_rpc_apply_rejects_measured_calibration_after_mode_change() {
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("loopback", Duration::ZERO);
    let mut rpc = fixture.rpc();
    rpc.ok("devices.dyblue_endpoints_save", json!({"endpoints":[card.endpoint]}));
    let asset = register_card(&mut rpc, "Dyblue", "measured", "dyblue:loopback");
    assert_eq!(asset["channel_ranges"][0]["input_type"], "IEPE");
    bind_card(&mut rpc, &asset, Value::Null);
    let id = &asset["hardware_id"];
    let binding = rpc.ok("devices.native_binding", json!({"hardware_id":id}));
    rpc.ok("devices.channel_workbench_save", workbench(&asset, &[10.0]));

    let job = "10000000000000000000000000000001";
    let measured = calibration_run(&mut rpc, &asset, &binding, job);
    assert_eq!(measured["phase"], "measured", "{measured}");
    let changed = rpc.ok("devices.save_managed_calibration", json!({"hardware_id":id,
        "expected_hardware_revision":asset["hardware_revision"], "expected_calibration_revision":asset["calibration_revision"],
        "channel_index":0, "range_only":true, "dyblue_input_type":"SingleEnded"}))["managed_input"].clone();
    assert_eq!(changed["channel_ranges"][0]["input_type"], "SingleEnded");
    for key in ["calibration", "hardware_revision", "calibration_revision"] {
        assert_eq!(changed[key], asset[key], "{key} changed on mode-only save");
    }
    let paths = [RANGE_FILE, "develop_channel_workbench.json"].map(|file| fixture.data_dir.join(file));
    let before_apply = paths.each_ref().map(|path| std::fs::read(path).unwrap());

    let applied = rpc.ok("devices.calibration_apply", json!({"job_id":job}));
    assert_eq!(applied["phase"], "failed");
    assert_eq!(applied["error"]["code"], "STALE_CALIBRATION_TARGET");
    assert_eq!(applied["error"]["message"], "受管输入通道输入模式已变化，请重新测量");
    assert_eq!(paths.each_ref().map(|path| std::fs::read(path).unwrap()), before_apply);
    assert_eq!(rpc.ok("devices.managed_inputs", json!({}))["inputs"][0], changed);
    assert_eq!(rpc.ok("devices.native_binding", json!({"hardware_id":id})), binding);
}

#[cfg(feature = "production-audio")]
#[test]
fn dyblue_rpc_measured_hold_rollback_and_uncertain_commit_replay() {
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("measured", Duration::ZERO);
    let mut rpc = fixture.rpc();
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = register_card(&mut rpc, "Dyblue", "measured", "dyblue:measured");
    bind_card_to(&mut rpc, &asset, Value::Null, "dyblue:measured");
    let asset = rpc.ok(
        "devices.save_managed_calibration",
        calibration(&asset, 2.5, None),
    )["managed_input"]
        .clone();
    let id = asset["hardware_id"].as_str().unwrap();
    let binding = rpc.ok("devices.native_binding", json!({"hardware_id":id}));
    let job = "10000000000000000000000000000001";
    let measured = calibration_run(&mut rpc, &asset, &binding, job);
    assert_eq!(measured["phase"], "measured", "{measured}");
    assert_eq!(
        card.configured_ranges.lock().unwrap().last().unwrap(),
        jingchen_backend::dyblue_protocol::canonical_range(2.5).unwrap()
    );
    let mut db = Connection::open(fixture.data_dir.join(BINDING_FILE)).unwrap();
    let competing_binding_writer = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    // Even cleanup can be interrupted; next read discards the staged update
    // against the still-unchanged managed SQLite tuple.
    fault_once(&fixture.data_dir, "range_abort");
    rpc.error(
        "devices.calibration_apply",
        json!({"job_id":job}),
        "NATIVE_BINDING_DATABASE",
    );
    drop(competing_binding_writer);
    let pending = || range_doc(&fixture)["assets"][id]["channels"][0]["pending_update"].clone();
    assert!(pending().is_object());
    assert_eq!(
        rpc.ok("devices.managed_inputs", json!({}))["inputs"][0],
        asset
    );
    assert!(pending().is_null());
    fault_once(&fixture.data_dir.join(BINDING_FILE), "held_commit");
    let uncertain = rpc.ok("devices.calibration_apply", json!({"job_id":job}));
    assert_eq!(uncertain["phase"], "save_uncertain", "{uncertain}");
    assert_eq!(uncertain["error"]["code"], "MANAGED_INPUT_COMMIT_UNCERTAIN");
    assert_eq!(
        pending()["binding_sync"]["hardware_signature"],
        binding["binding"]["hardware_signature"]
    );
    assert_eq!(
        rpc.ok("devices.native_binding", json!({"hardware_id":id}))["state"],
        "stale"
    );
    fault_once(&fixture.data_dir.join(BINDING_FILE), "binding_metadata");
    rpc.error(
        "devices.managed_inputs",
        json!({}),
        "NATIVE_BINDING_DATABASE",
    );
    assert!(pending()["binding_sync"].is_object());
    let updated = rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone();
    assert!(pending().is_null());
    assert_eq!(updated["hardware_revision"], "3");
    assert_eq!(updated["calibration"]["channels"][0]["trusted"], true);
    let binding = rpc.ok("devices.native_binding", json!({"hardware_id":id}));
    assert_eq!(binding["state"], "bound");
    assert_eq!(binding["binding_revision"], "3");
    let job = "10000000000000000000000000000002";
    assert_eq!(
        calibration_run(&mut rpc, &updated, &binding, job)["phase"],
        "measured"
    );
    let saved = rpc.ok("devices.calibration_apply", json!({"job_id":job}));
    assert_eq!(saved["phase"], "saved", "{saved}");
    assert_eq!(saved["managed_input"]["in_use"], true);
    assert_eq!(
        saved["managed_input"]["dyblue_channel_ranges"][0]["full_scale_v_peak"],
        2.5
    );
}

#[cfg(feature = "production-audio")]
pub(super) fn init_capture_fixture(fixture: &Fixture, hardware_id: &Value, record_seconds: f64) {
    let conn = Connection::open(&fixture.db_path).unwrap();
    conn.execute("UPDATE test_config_table SET input_hardware_device_id=?1, input_device_samplerate=8000,
        selected_channels='[0]',record_duration=?2,analysis_duration=0.2,analysis_window_offset_ms=0,
        vibration_view_channel_index=NULL,monitor_channel_index=0,monitor_gain_db=0", rusqlite::params![hardware_id.as_str(),record_seconds]).unwrap();
    conn.execute_batch(
        "DELETE FROM channel_config_table WHERE channel_index<>0;
        ALTER TABLE channel_config_table ADD COLUMN spl_upper_enabled INTEGER;
        ALTER TABLE channel_config_table ADD COLUMN spl_upper_limit REAL;
        ALTER TABLE channel_config_table ADD COLUMN spl_average_upper_enabled INTEGER;
        ALTER TABLE channel_config_table ADD COLUMN spl_average_upper_limit REAL;
        ALTER TABLE channel_config_table ADD COLUMN spl_weighting TEXT;
        ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT;
        UPDATE channel_config_table SET spl_upper_enabled=1,spl_upper_limit=150.0,
            spl_average_upper_enabled=1,spl_average_upper_limit=150.0,spl_weighting='Z',
            steady_segment_config_json='{\"enabled\":false}';
        ALTER TABLE test_config_ai_binding_table ADD COLUMN enabled INTEGER;
        ALTER TABLE test_config_ai_binding_table ADD COLUMN toolchain_id TEXT;
        ALTER TABLE test_config_ai_binding_table ADD COLUMN timeout_ms INTEGER;",
    )
    .unwrap();
    develop_capture_store::ensure_initialized(&fixture.data_dir.join("run_v2.db")).unwrap();
}

#[cfg(feature = "production-audio")]
fn manual_capture(rpc: &mut RpcHarness) -> Value {
    let accepted = rpc.ok("develop.capture_start", json!({"config_id":CONFIG}));
    let run_id = &accepted["run_id"];
    assert!(run_id.is_string(), "{accepted}");
    poll(
        || {
            rpc.ok("develop.capture_status", json!({}))["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["run_id"] == *run_id)
                .unwrap()
                .clone()
        },
        |r| {
            matches!(
                r["phase"].as_str(),
                Some("saved" | "failed" | "commit_pending")
            )
        },
    )
}

#[cfg(feature = "production-audio")]
fn assert_calibrated_loopback_spl(
    rpc: &mut RpcHarness,
    run: &Value,
    correction_db: f64,
) {
    let params = json!({"run_id":run["run_id"],"audio_id":run["audio_id"]});
    let analyzed = poll(
        || rpc.ok("develop.analysis_status", params.clone()),
        |a| {
            matches!(
                a["phase"].as_str(),
                Some("succeeded" | "failed" | "no_result" | "commit_pending")
            )
        },
    );
    assert_eq!(analyzed["phase"], "succeeded", "{analyzed}");
    // Analysis status only publishes identity/phase. Read the exact published
    // attempt through the historical dashboard, not a recomputed metric.
    let dashboard = rpc.ok(
        "runs.historical_dashboard",
        json!({"run_id":run["run_id"],"config_id":CONFIG,
        "expected":{"causal_revision":analyzed["causal_revision"],"manual_judgment_revision":null,
        "latest_successful_attempt_id":analyzed["attempt_id"]}}),
    );
    let rows = dashboard["review"]["summary_payload"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("missing published analysis: {dashboard}"));
    let average = rows
        .iter()
        .find(|row| row["item_key"] == "spl_average" && row["channel_index"] == 0)
        .and_then(|row| row["actual_value"].as_f64())
        .expect("missing channel 1 average SPL");
    // Unit scale multiplier and a Z-weighted sine in physical volts.
    let rms = LOOPBACK_ADC_PEAK / LOOPBACK_SCALE_DIVISOR / std::f64::consts::SQRT_2;
    let expected = correction_db + 20.0 * rms.log10();
    assert!(
        (average - expected).abs() <= 0.5,
        "published SPL {average:.3} dB, expected {expected:.3} dB"
    );
}

#[cfg(feature = "production-audio")]
#[test]
fn dyblue_rpc_capture_conflict_zero_rows_dsp_and_ambiguous_open() {
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("loopback", Duration::ZERO);
    let mut rpc = fixture.rpc();
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = register_card(&mut rpc, "Dyblue", "loopback", "dyblue:loopback");
    bind_card(&mut rpc, &asset, Value::Null);
    init_capture_fixture(&fixture, &asset["hardware_id"], 0.4);
    rpc.ok("devices.channel_workbench_save", workbench(&asset, &[10.0]));
    fault_once(&fixture.data_dir, "range_promote");
    rpc.error(
        "devices.save_managed_calibration",
        calibration(&asset, 2.5, Some(130.0)),
        "MANAGED_INPUT_COMMIT_UNCERTAIN",
    );
    let first = manual_capture(&mut rpc);
    assert_eq!(first["phase"], "saved", "{first}");
    assert_eq!(first["durable_frames"], 3200);
    assert_eq!(
        rpc.ok("devices.channel_workbench_get", json!({})),
        workbench(&asset, &[2.5])
    );
    assert_calibrated_loopback_spl(&mut rpc, &first, 130.0);
    let bad = workbench(&asset, &[2.5, 5.0]);
    rpc.error(
        "devices.channel_workbench_save",
        bad.clone(),
        "WORKBENCH_RANGE_CONFLICT",
    );
    // Persist out-of-band versions to exercise start admission, rather than
    // the stricter workbench save validation exercised above.
    let mut missing = workbench(&asset, &[2.5]);
    missing["rows"][0]
        .as_object_mut()
        .unwrap()
        .remove("full_scale_v_peak");
    for (index, (doc, expected)) in [
        (workbench(&asset, &[5.0]), "DYBLUE_RANGE_MISMATCH"),
        (bad, "WORKBENCH_RANGE_CONFLICT"),
        (workbench(&asset, &[0.0]), "WORKBENCH_RANGE_CONFLICT"),
        (missing, "WORKBENCH_RANGE_CONFLICT"),
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(
            fixture.data_dir.join("develop_channel_workbench.json"),
            serde_json::to_vec(&doc).unwrap(),
        )
        .unwrap();
        let current = rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone();
        assert_eq!(
            current["dyblue_channel_ranges"][0]["workbench_conflict"],
            true
        );
        let refused = manual_capture(&mut rpc);
        assert_eq!(refused["code"], expected, "{refused}");
        let binding = rpc.ok(
            "devices.native_binding",
            json!({"hardware_id":asset["hardware_id"]}),
        );
        let job_id = format!("{:032x}", index + 1);
        let refused = calibration_run(&mut rpc, &current, &binding, &job_id);
        assert_eq!(refused["error"]["code"], expected, "{refused}");
    }
    rpc.ok("devices.channel_workbench_save", workbench(&asset, &[]));
    let second = manual_capture(&mut rpc);
    assert_eq!(second["phase"], "saved", "{second}");
    assert_calibrated_loopback_spl(&mut rpc, &second, 130.0);
    assert_eq!(
        card.configured_ranges.lock().unwrap().last().unwrap(),
        jingchen_backend::dyblue_protocol::canonical_range(2.5).unwrap()
    );
    let duplicate = LoopbackCard::new("loopback", Duration::from_millis(750));
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint,duplicate.endpoint]}),
    );
    let refused = manual_capture(&mut rpc);
    assert_eq!(refused["phase"], "failed");
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("发现重复的 MachineId=loopback"),
        "{refused}"
    );
}

#[test]
fn dyblue_rpc_serializes_inventory_replay_against_registration() {
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("loopback", Duration::ZERO);
    let mut reader = fixture.rpc();
    let mut writer = fixture.rpc();
    Connection::open(&fixture.db_path)
        .unwrap()
        .execute_batch("PRAGMA journal_mode=WAL")
        .unwrap();
    reader.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = register_card(&mut writer, "Dyblue", "original", "dyblue:loopback");
    reader.ok("devices.channel_workbench_save", workbench(&asset, &[10.0]));
    reader.ok(
        "devices.save_managed_calibration",
        calibration(&asset, 2.5, Some(125.0)),
    );
    let (reading, entered) = mpsc::channel();
    let (release, finish) = mpsc::channel::<()>();
    develop_channel_workbench::inject_fault(
        &fixture.data_dir,
        "range_reconcile",
        Box::new(move || {
            reading.send(()).unwrap();
            // The failure/unwind path drops the sender too.
            assert!(!matches!(
                finish.recv_timeout(2 * DEADLINE),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            Ok(())
        }),
    );
    let (writing, attempting) = mpsc::channel();
    develop_channel_workbench::inject_fault(
        &fixture.data_dir,
        "range_register",
        Box::new(move || {
            writing.send(()).unwrap();
            Ok(())
        }),
    );
    let list_id = reader.dispatch("devices.managed_inputs", json!({}));
    entered.recv_timeout(DEADLINE).unwrap();
    let add_id = writer.dispatch(
        "devices.register_managed_input",
        json!({"host":"Dyblue","alias":"concurrent",
        "device_id":"dyblue:loopback","sample_rate":8000,"channels":1}),
    );
    attempting.recv_timeout(DEADLINE).unwrap();
    assert!(matches!(
        writer.replies.recv_timeout(Duration::from_millis(75)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    drop(release);
    assert_eq!(
        reader.result(list_id)["inputs"].as_array().unwrap().len(),
        1
    );
    let registered = writer.result(add_id)["managed_input"].clone();
    let doc = range_doc(&fixture);
    assert_eq!(
        doc["assets"][asset["hardware_id"].as_str().unwrap()]["channels"][0]["full_scale_v_peak"],
        2.5
    );
    assert_eq!(
        doc["assets"][registered["hardware_id"].as_str().unwrap()]["channels"][0]
            ["full_scale_v_peak"],
        10.0
    );
    assert_eq!(
        reader.ok("devices.channel_workbench_get", json!({})),
        workbench(&asset, &[2.5])
    );
}

#[cfg(feature = "production-audio")]
fn serve_plc(mut peer: std::net::TcpStream, flags: &std::sync::atomic::AtomicU8) -> io::Result<()> {
    use std::{io::Read, sync::atomic::Ordering::SeqCst};
    fn recv(peer: &mut std::net::TcpStream) -> io::Result<Vec<u8>> {
        let mut header = [0; 4];
        peer.read_exact(&mut header)?;
        assert_eq!(header[..2], [3, 0]);
        let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
        assert!((7..=487).contains(&len));
        let mut body = vec![0; len - 4];
        peer.read_exact(&mut body)?;
        Ok(body)
    }
    fn send(peer: &mut std::net::TcpStream, body: &[u8]) -> io::Result<()> {
        let [hi, lo] = ((body.len() + 4) as u16).to_be_bytes();
        peer.write_all(&[&[3, 0, hi, lo], body].concat())
    }
    peer.set_nonblocking(false)?;
    peer.set_nodelay(true)?;
    peer.set_read_timeout(Some(DEADLINE))?;
    let request = recv(&mut peer)?;
    assert_eq!(request[1], 0xe0);
    send(&mut peer, &[9, 0xd0, 0, 1, 0, 7, 0, 0xc0, 1, 10])?;
    loop {
        let request = recv(&mut peer)?;
        let params = &request[13..13 + usize::from(u16::from_be_bytes([request[9], request[10]]))];
        let data = &request[13 + params.len()..];
        let mut read = Vec::new();
        let (response, payload): (&[u8], &[u8]) = match params[0] {
            0xf0 => (params, &[]),
            4 => {
                let n = usize::from(u16::from_be_bytes([params[6], params[7]]));
                let offset =
                    (u32::from_be_bytes([0, params[11], params[12], params[13]]) / 8) as usize;
                let [hi, lo] = ((n * 8) as u16).to_be_bytes();
                read.extend_from_slice(&[0xff, 4, hi, lo]);
                read.extend((0..n).map(|i| {
                    if i + offset == 0 {
                        flags.load(SeqCst)
                    } else {
                        0
                    }
                }));
                (&[4, 1], &read)
            }
            5 => {
                assert_eq!(params[5], 1, "reset only writes S7 bits");
                let bit = 1 << params[13];
                assert!(matches!(bit, 4 | 8));
                if data[4] != 0 {
                    flags.fetch_or(bit, SeqCst);
                } else {
                    flags.fetch_and(!bit, SeqCst);
                }
                (&[5, 1], &[0xff])
            }
            op => panic!("unexpected S7 operation {op:#x}"),
        };
        let mut ack = vec![2, 0xf0, 0x80, 0x32, 3, 0, 0, request[7], request[8]];
        ack.extend_from_slice(&(response.len() as u16).to_be_bytes());
        ack.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        ack.extend_from_slice(&[0, 0]);
        ack.extend_from_slice(response);
        ack.extend_from_slice(payload);
        send(&mut peer, &ack)?;
    }
}

#[cfg(feature = "production-audio")]
#[test]
fn dyblue_armed_reset_station_waits_for_live_clean_prefix() {
    use crate::develop_plc_effects::PlcEffectJournal;
    use crate::{
        develop_factory::PreparedArm,
        develop_plc_output_plan::{DeclaredOutputContract, ErrorEncoding},
        develop_station_plan::{StationSelection, VersionedOutputContract},
        develop_station_worker::Phase,
    };
    use std::{
        num::NonZeroU64,
        sync::atomic::{AtomicU8, Ordering::SeqCst},
    };
    let fixture = Fixture::new(true);
    let card = LoopbackCard::new("plc-dyblue", Duration::ZERO);
    let mut rpc = fixture.rpc();
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = register_card(&mut rpc, "Dyblue", "reset station", "dyblue:plc-dyblue");
    bind_card_to(&mut rpc, &asset, Value::Null, "dyblue:plc-dyblue");
    rpc.ok(
        "devices.save_managed_calibration",
        calibration(&asset, 2.5, Some(130.0)),
    );
    init_capture_fixture(&fixture, &asset["hardware_id"], 1.5);
    let plc = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = plc.local_addr().unwrap();
    let flags = Arc::new(AtomicU8::new(0));
    let registers = flags.clone();
    let conn = Connection::open(&fixture.db_path).unwrap();
    conn.execute(
        "UPDATE plc_table SET plc_ip=?1, plc_poll_interval_ms=50",
        [address.to_string()],
    )
    .unwrap();
    for field in [
        "start_signal",
        "sn_code",
        "product_model",
        "rotation_speed",
        "res_testing_signal",
        "res_finish_signal",
        "res_error_code",
        "res_sn_code",
        "res_result",
        "res_score",
        "res_spl",
        "res_loudness",
        "res_vibrate_data",
        "res_ai_score",
        "res_product_model",
        "res_spl_limit_up",
        "res_spl_limit_down",
        "res_loudness_limit_up",
        "res_loudness_limit_down",
        "res_vibrate_limit_up",
        "res_vibrate_limit_down",
        "res_ai_score_limit_down",
    ] {
        conn.execute(
            &format!("ALTER TABLE plc_field_offset_table ADD COLUMN {field}_offset TEXT"),
            [],
        )
        .unwrap();
    }
    conn.execute("INSERT INTO plc_field_offset_table(plc_id,start_signal_offset,res_testing_signal_offset,
        res_finish_signal_offset,res_result_offset,res_error_code_offset) VALUES(8,'0.2','0.3','0.4','0.5','104.0')", []).unwrap();
    PlcEffectJournal::initialize(&fixture.data_dir).unwrap();
    let selection = [StationSelection {
        config_id: CONFIG.parse().unwrap(),
        expected_generation: None,
        output_contract: Some(VersionedOutputContract {
            revision: NonZeroU64::new(1).unwrap(),
            declared: DeclaredOutputContract {
                error_encoding: ErrorEncoding::Int16,
                input_sn_capacity: None,
                input_model_capacity: None,
                output_sn_capacity: None,
                output_model_capacity: None,
            },
        }),
    }];
    let resources = Arc::new(RuntimeResources::default());
    let prepared = PreparedArm::prepare(
        &fixture.db_path,
        &fixture.data_dir,
        &selection,
        1,
        &resources,
        &AtomicBool::new(false),
    )
    .unwrap();
    drop(rpc);
    plc.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + DEADLINE;
        let peer = loop {
            match plc.accept() {
                Ok((peer, _)) => break peer,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(e) => panic!("PLC test never received station connection: {e}"),
            }
        };
        let _ = serve_plc(peer, &registers);
    });
    let mut standby = develop_plc_standby::Standby::new(resources.clone());
    standby.start_session();
    let mut recorder = develop_capture_rpc::ManualRecorder::new(
        resources.resident_sources(),
        fixture.data_dir.clone(),
    );
    let arm = prepared.activate(&mut standby, 1).unwrap();
    let deadline = Instant::now() + DEADLINE;
    while arm.observations()[0].1.phase != Phase::Ready {
        assert!(Instant::now() < deadline, "{:?}", arm.observations());
        thread::sleep(Duration::from_millis(10));
    }
    flags.store(4, SeqCst);
    let admission = loop {
        if let Some(admission) = arm.admit(&mut recorder).pop() {
            break admission;
        }
        assert!(Instant::now() < deadline, "{:?}", arm.observations());
        thread::sleep(Duration::from_millis(10));
    };
    let id = admission.status.unwrap()["run_id"].clone();
    while flags.load(SeqCst) != 8 {
        assert!(
            Instant::now() < deadline,
            "{:?}; {}",
            arm.observations(),
            recorder.status(1).unwrap()
        );
        thread::sleep(Duration::from_millis(5));
    }
    let prefix = admission
        .checkpoint
        .get()
        .expect("reset needs a durable live prefix");
    assert!(prefix.frames() > 0 && prefix.frames() < 12000);
    assert_eq!(prefix.run_id(), id.as_str().unwrap());
    let captured = poll(
        || recorder.status(1).unwrap()["runs"][0].clone(),
        |r| matches!(r["phase"].as_str(), Some("saved" | "failed")),
    );
    assert_eq!(captured["phase"], "saved", "{captured}");
    assert_eq!(captured["trigger_source"], "PLC");
    assert_eq!(captured["durable_frames"], 12000);
    assert_eq!(
        card.configured_ranges.lock().unwrap().last().unwrap(),
        jingchen_backend::dyblue_protocol::canonical_range(2.5).unwrap()
    );
    arm.shutdown(&mut standby);
    recorder.try_shutdown(Duration::from_secs(2)).unwrap();
    standby.shutdown();
    server.join().unwrap();
}

#[cfg(feature = "production-audio")]
#[test]
fn dyblue_two_live_residents_share_wasapi_monitor_admission_and_exclude_asio() {
    use jingchen_backend::{
        audio_process_lease::AudioLeaseError,
        cpal_input::{DyblueOpenConfig, HostKind, InputConfig},
        dyblue_protocol::{DyblueEndpoint, DYBLUE_DEFAULT_INPUT_TYPE},
    };
    let data = tempfile::tempdir().unwrap();
    let cards = [
        LoopbackCard::new("Pair", Duration::ZERO),
        LoopbackCard::new("pair", Duration::ZERO),
    ];
    let endpoints: Vec<DyblueEndpoint> = cards
        .iter()
        .map(|c| serde_json::from_value(c.endpoint.clone()).unwrap())
        .collect();
    let fleet = develop_resident_actor::ResidentFleet::default();
    let canceled = AtomicBool::new(false);
    let open = |id: &str, range| {
        fleet.source(
            data.path(),
            &InputConfig {
                host: HostKind::Dyblue,
                device_id: format!("dyblue:{id}"),
                sample_rate: 8000,
                channels: 1,
                channel_scales_v: vec![1.0],
                max_callback_frames: 1024,
                queue_capacity: 16,
                dyblue: Some(DyblueOpenConfig {
                    channels: 1,
                    sample_rate: 8000,
                    channel_ranges_v: vec![range],
                    channel_input_types: vec![DYBLUE_DEFAULT_INPUT_TYPE],
                    endpoints: endpoints.clone(),
                }),
            },
            &["F32".into()],
            &develop_capture_rpc::new_uuid().unwrap(),
            &canceled,
        )
    };
    let first = open("Pair", 2.5).unwrap();
    let second = open("pair", 5.0).unwrap();
    assert_ne!(
        first.wait_ready(&canceled).unwrap(),
        second.wait_ready(&canceled).unwrap()
    );
    assert!(first.supports_live_certificate() && second.supports_live_certificate());
    let _monitor = first.try_share_wasapi_monitor().unwrap();
    assert!(matches!(
        AudioProcessLease::try_acquire(),
        Err(AudioLeaseError::Busy)
    ));
    assert_eq!(open("Pair", 10.0).err().unwrap().0, "CAPTURE_SOURCE_FORMAT");
    assert_eq!(
        cards[0].configured_ranges.lock().unwrap().as_slice(),
        [jingchen_backend::dyblue_protocol::canonical_range(2.5).unwrap()]
    );
    assert_eq!(
        cards[1].configured_ranges.lock().unwrap().as_slice(),
        [jingchen_backend::dyblue_protocol::canonical_range(5.0).unwrap()]
    );
}

fn plc_read_probes() -> [(&'static str, &'static str, Value); 4] {
    [
        ("plc.profile_status", "/profile/name", json!("原工位")),
        ("config.plc_status", "/plc_id", json!("8")),
        ("plc.torque_config_get", "/enabled", json!(false)),
        ("plc.process_settings", "/settings/process_ip", json!("")),
    ]
}

fn assert_reads(rpc: &mut RpcHarness, legacy: bool) {
    let params = json!({"config_id":CONFIG,"plc_id":"8"});
    let mut probes = plc_read_probes().to_vec();
    probes.extend([
        ("plc.profiles", "/profiles/0/name", json!("原工位")),
        ("plc.torque_rules_list", "/rules", json!([])),
    ]);
    if legacy {
        probes.push(("test.check_config", "/config_id", json!(CONFIG)));
    }
    for (method, pointer, expected) in probes {
        let value = rpc.ok(method, params.clone());
        assert_eq!(value.pointer(pointer), Some(&expected), "{method}: {value}");
    }
}

#[test]
fn plc_reads_dispatch_during_commit_and_recheck_the_session_at_publication() {
    for develop in [false, true] {
        for outcome in [None, Some("AUTH_SESSION_CHANGED"), Some("SHUTTING_DOWN")] {
            let fixture = Fixture::new(develop);
            if develop {
                develop_run_history::tests::run_fixture(&fixture.data_dir.join("run_v2.db"));
            }
            let mut writer = Connection::open(&fixture.db_path).unwrap();
            writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
            let mut rpc = fixture.rpc();
            let _storage = rpc.resources.begin(Work::Storage).unwrap();
            let gate = Arc::clone(&rpc.gate);
            let mut commit = gate.lock().unwrap();
            let mutation = rpc.layout.reserve_mutation();
            let tx = writer
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            tx.execute("UPDATE plc_table SET plc_name='新工位' WHERE id=8", [])
                .unwrap();

            let mut probes = plc_read_probes();
            if !develop {
                probes[2] = ("test.check_config", "/config_id", json!(CONFIG));
            }
            let mut expected = std::collections::HashMap::new();
            for (method, pointer, value) in probes {
                let id = rpc.dispatch(method, json!({"config_id":CONFIG,"plc_id":"8"}));
                expected.insert(id, (method, pointer, value));
            }
            if develop {
                let id = rpc.dispatch("runs.history", json!({"config_ids":[CONFIG]}));
                expected.insert(id, ("runs.history", "/entries", json!([])));
            }
            // This inline reply is a dispatch fence: all preceding RPCs must
            // have been admitted without replying, and the conflicting edit
            // must still observe the layout reservation rather than the gate.
            let edit = rpc.dispatch(
                "config.rename",
                json!({"config_id":CONFIG,"config_name":"conflict"}),
            );
            assert_eq!(rpc.reply(edit)["error"]["code"], "PLC_LIMIT_BUSY");
            assert!(matches!(
                rpc.replies.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            match outcome {
                Some("AUTH_SESSION_CHANGED") => commit.revoke_session().unwrap(),
                Some("SHUTTING_DOWN") => commit.close(),
                _ => {}
            }
            // Keep the SQL update uncommitted until readers have proved they
            // can publish the old, committed snapshot after the gate unlocks.
            mutation.settle(true, || {});
            drop(commit);
            while !expected.is_empty() {
                let reply = rpc.receive();
                let (method, pointer, value) =
                    expected.remove(&reply["id"].as_u64().unwrap()).unwrap();
                if let Some(code) = outcome {
                    assert_eq!(reply["error"]["code"], code, "{method}: {reply}");
                } else {
                    assert_eq!(
                        reply["result"].pointer(pointer),
                        Some(&value),
                        "{method}: {reply}"
                    );
                }
            }
            tx.commit().unwrap();
            if outcome.is_none() {
                assert_eq!(
                    rpc.ok("plc.profile_status", json!({"plc_id":"8"}))["profile"]["name"],
                    "新工位"
                );
            }
        }
    }
}

#[test]
fn plc_config_reads_stay_available_during_snapshot_write_and_report_query() {
    let fixture = Fixture::new(false);
    let mut rpc = fixture.rpc();
    let rename = json!({"config_id":CONFIG,"config_name":"renamed"});
    let write = rpc.pause("config.rename", rename.clone());
    assert_reads(&mut rpc, true);
    rpc.busy("records.report_models", json!({}), SAVE_BUSY);
    assert_eq!(rpc.finish(write)["changed"], true);
    assert_eq!(
        rpc.ok("test.check_config", json!({"config_id":CONFIG}))["config_name"],
        "renamed"
    );

    let read = rpc.pause("records.report_models", json!({}));
    assert_reads(&mut rpc, true);
    rpc.busy("config.rename", rename, READ_BUSY);
    assert_eq!(rpc.finish(read)["models"], json!(["fixture-model"]));
}

#[test]
fn plc_recovery_lane_reports_export_and_recovery_kinds_without_blocking_other_lanes() {
    let fixture = Fixture::new(true);
    let selection = develop_run_audio_export::tests::registered_audio_fixture(&fixture.data_dir);
    let target = fixture.data_dir.join("record.zip");
    let mut rpc = fixture.rpc();
    let recovery = json!({"run_id":selection.run_id});
    let mut export =
        json!({"run_id":selection.run_id,"audio_id":selection.audio_id,"target_zip":target});
    export["ticket"] = rpc.ok("develop.export_run_audio_ticket", export.clone())["ticket"].clone();

    let job = rpc.pause("develop.export_run_audio", export.clone());
    rpc.busy("runs.capture_recovery", recovery.clone(), SAVE_BUSY);
    assert_reads(&mut rpc, false);
    assert_eq!(
        rpc.ok(
            "config.rename",
            json!({"config_id":CONFIG,"config_name":"export kept running"})
        )["changed"],
        true
    );
    rpc.finish(job);
    assert!(target.is_file());

    let job = rpc.pause("runs.capture_recovery", recovery);
    rpc.busy("develop.export_run_audio", export, READ_BUSY);
    assert_reads(&mut rpc, false);
    assert_eq!(
        rpc.ok(
            "config.rename",
            json!({"config_id":CONFIG,"config_name":"recovery kept running"})
        )["changed"],
        true
    );
    assert_eq!(rpc.finish(job)["phase"], "sealed");
}

#[test]
fn plc_four_config_workers_leave_other_read_lanes_free_and_reject_the_fifth_read() {
    let fixture = Fixture::new(true);
    develop_run_history::tests::run_fixture(&fixture.data_dir.join("run_v2.db"));
    let mut rpc = fixture.rpc();
    let params = json!({"config_id":CONFIG,"plc_id":"8"});
    let probes = plc_read_probes();
    let jobs = probes
        .iter()
        .map(|(method, _, _)| rpc.pause(method, params.clone()))
        .collect::<Vec<_>>();
    rpc.busy("plc.profiles", json!({}), POOL_BUSY);

    let stats = rpc.pause("test.today_statistics", json!({}));
    let layout = rpc.pause("test.dashboard_layout", params.clone());
    rpc.busy("test.today_statistics", json!({}), READ_BUSY);
    rpc.busy("test.dashboard_layout", params, READ_BUSY);
    assert_eq!(rpc.finish(stats)["total"], 0);
    assert_eq!(rpc.finish(layout)["config_id"], CONFIG);

    for (job, (method, pointer, value)) in jobs.into_iter().zip(probes) {
        let reply = rpc.finish(job);
        assert_eq!(reply.pointer(pointer), Some(&value), "{method}: {reply}");
    }
    assert_reads(&mut rpc, false);
}

#[cfg(feature = "production-audio")]
#[test]
fn armed_archive_delete_rejects_active_capture_and_yields_to_a_new_capture() {
    let fixture = Fixture::new(true);
    develop_capture_store::ensure_initialized(&fixture.data_dir.join("run_v2.db")).unwrap();
    let mut rpc = fixture.rpc();
    let _arm = rpc.resources.begin(Work::DevelopArm).unwrap();
    let ids = json!(["00000000-0000-4000-8000-000000000001"]);
    let request = json!({"run_ids":ids});
    let capture = rpc.resources.begin(Work::ResidentCapture).unwrap();
    assert_eq!(rpc.error("runs.archive_delete", request.clone(), "CAPTURE_BUSY"),
        "当前正在录音，请等待录音结束后再删除记录");
    drop(capture);
    let job = rpc.pause("runs.archive_delete", request.clone());
    let capture = rpc.resources.begin(Work::ResidentCapture).unwrap();
    assert_eq!(rpc.finish(job)["unattempted_run_ids"], ids);
    drop(capture);
    assert_eq!(rpc.ok("runs.archive_delete", request)["not_found_run_ids"], ids);
}

fn seed_completed_archive_run(db: &Path, index: u32) -> (String, [PathBuf; 2]) {
    use jingchen_backend::wav_store::{FinishMode, WavSpec, WavStore};
    use rusqlite::params;

    let uuid = |suffix| format!("12345678-1234-4321-8234-{suffix:012}");
    let run_id = uuid(index);
    let audio_id = uuid(100 + index);
    let attempt_id = uuid(200 + index);
    let data = db.parent().unwrap();
    let audio_dir = data.join("run_audio");
    std::fs::create_dir_all(&audio_dir).unwrap();
    let wav_path = audio_dir.join(format!("{run_id}.wav"));
    let mut wav = WavStore::create_new(&wav_path, WavSpec {
        sample_rate: 8000, channels: 1, expected_frames: 8,
    }).unwrap();
    wav.append(&[index as f32 / 10.0; 8]).unwrap();
    assert!(wav.finish(FinishMode::Complete).error.is_none());
    drop(wav);
    let byte_size = std::fs::metadata(&wav_path).unwrap().len();

    let artifact = develop_analysis_artifacts::publish(db, &attempt_id, "PASS", &json!({
        "displayed_config_id": 1, "analysis_window": [0.0, 0.001],
        "summary_payload": {"overall_status":"pass"}, "chart_payload": {},
    }), &|| false).unwrap();
    let reference = artifact.reference_json().to_owned();
    let file = serde_json::from_str::<Value>(&reference).unwrap();
    let result_path = data.join("run_results").join(file["artifact_file"].as_str().unwrap());
    drop(artifact);

    let conn = Connection::open(db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    let time = "2026-01-01T01:00:00.000000Z";
    conn.execute("INSERT INTO run(run_id,ingress_kind,trigger_source,config_id,hardware_id,
        causal_revision,config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json,
        state,judgment,judgment_source,judged_at,terminal_code,accepted_at,terminal_at,updated_at)
        VALUES (?1,'CAPTURED','MANUAL',1,1,3,'{}','{}','{}','SUCCEEDED','PASS','AUTOMATIC',?2,'COMPLETED',?2,?2,?2)",
        params![run_id, time]).unwrap();
    conn.execute("INSERT INTO audio VALUES (?1,?2,?3,'CAPTURED_AUDIO',?3,1,?4,'WAV_IEEE_FLOAT',8000,1,8,1,?5,?6,?6)",
        params![audio_id, uuid(300 + index), run_id, wav_path.to_str().unwrap(), byte_size, time]).unwrap();
    conn.execute("INSERT INTO analysis_attempt VALUES (?1,?2,?3,'INITIAL','SUCCEEDED','PASS',?4,NULL,NULL,?5,?5,?5,?5)",
        params![attempt_id, run_id, audio_id, reference, time]).unwrap();
    (run_id, [wav_path, result_path])
}

#[test]
fn archive_delete_stops_between_committed_runs_when_resident_capture_starts() {
    let fixture = Fixture::new(true);
    let db_path = fixture.data_dir.join("run_v2.db");
    develop_capture_store::ensure_initialized(&db_path).unwrap();
    let (first, first_files) = seed_completed_archive_run(&db_path, 1);
    let (second, second_files) = seed_completed_archive_run(&db_path, 2);
    let second_bytes = second_files.each_ref().map(|path| std::fs::read(path).unwrap());
    let mut rpc = fixture.rpc();
    #[cfg(feature = "production-audio")]
    let _arm = rpc.resources.begin(Work::DevelopArm).unwrap();
    let (entered, at_commit) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    assert!(AFTER_FIRST_ARCHIVE_COMMIT.lock().unwrap().replace((
        db_path.clone(), JobPause { entered, resume: wait },
    )).is_none());
    let id = rpc.dispatch("runs.archive_delete", json!({"run_ids":[first, second]}));
    at_commit.recv_timeout(DEADLINE).expect("first archive item did not commit");
    let capture = rpc.resources.begin(Work::ResidentCapture).unwrap();
    drop(resume);
    let report = rpc.result(id);
    assert_eq!(report["deleted_run_ids"], json!([first]));
    assert_eq!(report["unattempted_run_ids"], json!([second]));
    assert_eq!(report["items"].as_array().unwrap().len(), 1);
    assert_eq!(report["items"][0]["database_committed"], true);
    drop(capture);

    let db = Connection::open(&db_path).unwrap();
    for table in ["run", "audio", "analysis_attempt"] {
        let run_ids = db.prepare(&format!("SELECT run_id FROM {table}"))
            .unwrap().query_map([], |row| row.get::<_, String>(0))
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(run_ids, [second.as_str()], "{table}");
    }
    assert!(first_files.iter().all(|path| !path.exists()));
    assert_eq!(second_files.each_ref().map(|path| std::fs::read(path).unwrap()), second_bytes);
}

#[test]
fn direct_operator_password_change_is_forbidden_before_resource_admission() {
    let fixture = Fixture::new(true);
    let mut rpc = RpcHarness::start(&fixture.db_path, &fixture.data_dir);
    assert_eq!(
        rpc.ok("auth.login", json!({"role":"操作员"})),
        json!({"username":"操作员","role":"操作员"})
    );
    let request = json!({"old_password":"old","new_password":"new"});
    for work in [Work::ResidentCapture, Work::Storage] {
        let _busy = rpc.resources.begin(work).unwrap();
        assert_eq!(
            rpc.error("auth.change_password", request.clone(), "FORBIDDEN"),
            "当前操作员会话未绑定数据库账号，不能修改密码"
        );
    }

    rpc.login();
    for (work, expected) in [
        (Work::ResidentCapture, "CAPTURE_BUSY"),
        (Work::Storage, "BACKEND_BUSY"),
    ] {
        let _busy = rpc.resources.begin(work).unwrap();
        rpc.error("auth.change_password", request.clone(), expected);
    }
}

#[cfg(feature = "production-audio")]
#[test]
fn develop_playback_blocks_asio_during_arm_preparation() {
    const CHILD: &str = "JINGCHEN_TEST_ARM_PREPARATION_PLAYBACK";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rpc_dispatch_tests::develop_playback_blocks_asio_during_arm_preparation",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // Only this subprocess seals native admission. If the RPC reaches the
    // ASIO lease, it fails with the shutdown error instead of the arm policy.
    assert_eq!(
        jingchen_backend::audio_process_lease::AudioProcessLease::seal_for_shutdown(),
        Ok(())
    );
    let fixture = Fixture::new(true);
    let (_root, run_db, conn, _) = develop_playback_input::tests::fixture();
    conn.execute(
        "UPDATE run SET config_snapshot_json=json_set(config_snapshot_json,
          '$.config.output_device_name','Archived ASIO device','$.config.output_device_hostapi','ASIO')",
        [],
    ).unwrap();
    drop(conn);
    let mut rpc = RpcHarness::new(&fixture.db_path, run_db.parent().unwrap());
    let _preparing = rpc.resources.begin(Work::DevelopArm).unwrap();
    assert!(!rpc.resources.capture_active());
    let request = json!({
        "run_id":develop_playback_input::tests::RUN,
        "audio_id":develop_playback_input::tests::AUDIO,
    });
    let id = rpc.dispatch("develop.playback_start", request.clone());
    let (first, second) = (rpc.receive(), rpc.receive());
    let (ack, event) = if first["id"] == id {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(ack["id"], id, "{ack}");
    assert_eq!(ack["result"]["run_id"], request["run_id"], "{ack}");
    assert_eq!(event["event"], "develop.playback_status", "{event}");
    assert_eq!(
        event["data"]["playback_id"],
        ack["result"]["playback_id"],
        "{event}"
    );
    assert_eq!(event["data"]["phase"], "failed", "{event}");
    assert_eq!(
        event["data"]["message"],
        "PLC 检测连接待命或准备期间仅支持 WASAPI 输出回放，请先断开检测连接后再使用 ASIO 回放"
    );
}

#[cfg(feature = "production-audio")]
#[test]
fn develop_playback_is_admitted_during_an_armed_resident_capture() {
    let fixture = Fixture::new(true);
    let mut rpc = fixture.rpc();
    let _arm = rpc.resources.begin(Work::DevelopArm).unwrap();
    let _capture = rpc.resources.begin(Work::ResidentCapture).unwrap();
    // No native sound device is needed: admission succeeds, then the worker
    // reports a missing recording while resolving these valid UUIDs.
    let request = json!({"run_id":"00000000-0000-4000-8000-000000000001",
        "audio_id":"00000000-0000-4000-8000-000000000002"});
    let id = rpc.dispatch("develop.playback_start", request.clone());
    let mut acknowledged = false;
    let mut failed = false;
    while !acknowledged || !failed {
        let reply = rpc.receive();
        if reply["id"] == id {
            assert_eq!(reply["result"]["run_id"], request["run_id"], "{reply}");
            acknowledged = true;
        } else {
            assert_eq!(reply["event"], "develop.playback_status", "{reply}");
            assert_eq!(reply["data"]["phase"], "failed", "{reply}");
            failed = true;
        }
    }
}

#[test]
fn archive_delete_and_develop_playback_refuse_the_same_run_in_both_directions() {
    let fixture = Fixture::new(true);
    let mut rpc = fixture.rpc();
    let run_id = "00000000-0000-4000-8000-000000000001";
    let ids = [run_id.to_owned()];
    let resources = Arc::clone(&rpc.resources);
    let playing = resources.lock_run_for_playback(run_id).unwrap();
    assert_eq!(rpc.error("runs.archive_delete", json!({"run_ids":ids}), "PLAYBACK_BUSY"),
        "所选运行正在回放录音，请先停止回放后再删除");
    drop(playing);
    let deleting = resources.lock_runs_for_delete(&ids).unwrap();
    rpc.error("develop.playback_start", json!({"run_id":run_id,
        "audio_id":"00000000-0000-4000-8000-000000000002"}), "RUN_DELETE_BUSY");
    drop(deleting);
    assert_eq!(rpc.ok("runs.archive_delete", json!({"run_ids":ids}))["not_found_run_ids"], json!(ids));
}

#[cfg(feature = "production-audio")]
#[test]
fn imported_initial_analysis_commits_while_armed_and_capturing() {
    let fixture = develop_import_rpc::tests::fixture();
    let db = Connection::open(&fixture.config).unwrap();
    add_plc(&db);
    configure_auth(&db);
    drop(db);
    std::fs::remove_file(&fixture.run).unwrap();
    develop_capture_store::ensure_initialized(&fixture.run).unwrap();
    // Seed a real import, then keep the run DB's write slot until the
    // dispatcher has logged in and a resident capture has started.
    let editor = develop_import_rpc::ImportSession::default();
    let source = editor.open(&fixture.config, &fixture.run, 1, None, &fixture.source, 7, &|| false).unwrap();
    let (saved, ()) = editor.save(&fixture.run, 7, &develop_import_rpc::tests::save_request(&source),
        &|| false, || Ok(())).unwrap();
    assert_eq!(saved["phase"], "registered");
    drop(editor);

    let mut writer = Connection::open(&fixture.run).unwrap();
    let write = writer.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
    let rpc_path = fixture.run.parent().unwrap();
    let mut rpc = RpcHarness::new(&fixture.config, rpc_path);
    let _arm = rpc.resources.begin(Work::DevelopArm).unwrap();
    let pair = json!({"run_id":source["run_id"],"audio_id":source["audio_id"]});
    let until = Instant::now() + DEADLINE;
    loop {
        let status = rpc.ok("develop.analysis_status", pair.clone());
        if status["phase"] == "commit_pending" {
            break;
        }
        assert!(matches!(status["phase"].as_str(), Some("idle" | "verifying"))
            && Instant::now() < until, "expected the imported analysis to wait on the DB: {status}");
        thread::sleep(Duration::from_millis(20));
    }
    let capture = rpc.resources.begin(Work::ResidentCapture).unwrap();
    drop(write);
    let until = Instant::now() + DEADLINE;
    loop {
        let status = rpc.ok("develop.analysis_status", pair.clone());
        if status["phase"] == "no_result" {
            break;
        }
        assert!(matches!(status["phase"].as_str(), Some("queued" | "running" | "commit_pending"))
            && Instant::now() < until, "imported analysis did not settle during capture: {status}");
        thread::sleep(Duration::from_millis(20));
    }
    let db = Connection::open(&fixture.run).unwrap();
    let attempt: (String, String) = db.query_row(
        "SELECT attempt_kind,state FROM analysis_attempt WHERE run_id=?1",
        [source["run_id"].as_str().unwrap()], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(attempt, ("INITIAL".into(), "NO_RESULT".into()));
    drop(db);
    drop(capture);
    let deleted = rpc.ok("runs.archive_delete", json!({"run_ids":[source["run_id"]]}));
    assert_eq!(deleted["deleted_run_ids"], json!([source["run_id"]]));
    assert!(fixture.source.is_file(), "the offline source is not owned by the archive");
}

#[cfg(feature = "production-audio")]
#[test]
fn plc_develop_import_open_and_status_are_queries_but_save_owns_the_write_lane() {
    let fixture = develop_import_rpc::tests::fixture();
    let db = Connection::open(&fixture.config).unwrap();
    add_plc(&db);
    configure_auth(&db);
    drop(db);
    let mut rpc = RpcHarness::new(&fixture.config, fixture.run.parent().unwrap());
    let _arm = rpc.resources.begin(Work::DevelopArm).unwrap();
    let mut params = json!({"config_id":"1","config_generation":null,"source_path":fixture.source});
    params["ticket"] =
        rpc.ok("develop.import_audio_picker_ticket", params.clone())["ticket"].clone();

    let open = rpc.pause("develop.import_audio_open_source", params.clone());
    rpc.busy("develop.import_audio_open_source", params, READ_BUSY);
    let source = rpc.finish(open);
    let status_params = json!({"source_token":source["source_token"]});
    let status = rpc.pause("develop.import_audio_status", status_params.clone());
    rpc.busy(
        "develop.import_audio_status",
        status_params.clone(),
        READ_BUSY,
    );
    assert_eq!(rpc.finish(status)["phase"], "selected");

    let save = rpc.pause(
        "develop.import_audio_save",
        develop_import_rpc::tests::save_request(&source),
    );
    rpc.busy("develop.import_audio_status", status_params, SAVE_BUSY);
    assert_eq!(
        rpc.ok("config.plc_status", json!({"config_id":"1"}))["plc_id"],
        "8"
    );
    assert_eq!(rpc.finish(save)["phase"], "registered");

    let token = json!({"source_token":source["source_token"]});
    let status = rpc.pause("develop.import_audio_status", token.clone());
    let _capture = rpc.resources.begin(Work::ResidentCapture).unwrap();
    assert_eq!(rpc.finish(status)["phase"], "registered");
    assert_eq!(rpc.ok("develop.import_audio_status", token.clone())["phase"], "registered");
    assert_eq!(rpc.error("develop.import_audio_picker_ticket", json!({"config_id":"1","config_generation":null}),
        "CAPTURE_BUSY"), "当前正在录音，请等待录音结束后再导入音频");
    assert_eq!(rpc.ok("develop.import_audio_release", token)["released"], true);
}
