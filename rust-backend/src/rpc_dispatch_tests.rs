use super::*;
use rusqlite::{Connection, TransactionBehavior};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(10);
const CONFIG: &str = "9007199254740993";
const SAVE_BUSY: &str = "已有后台保存或导出任务正在执行，请稍后再试";
const READ_BUSY: &str = "已有后台查询或判定正在执行";
const POOL_BUSY: &str = "同时进行的后台查询过多，请稍后再试";

struct JobPause {
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

type PendingPauses = Arc<Mutex<VecDeque<JobPause>>>;
thread_local! {
    static PAUSES: RefCell<Option<PendingPauses>> = const { RefCell::new(None) };
}

// Control worker scheduling, not RPC behavior. Only a job submitted by this
// server can take a pause; it still runs its original closure with its permit.
pub(super) fn hold_scheduled_work<P>(run: impl FnOnce(P) + Send) -> impl FnOnce(P) + Send {
    let pause = PAUSES.with(|pauses| {
        pauses
            .borrow()
            .as_ref()
            .and_then(|p| p.lock().unwrap().pop_front())
    });
    move |permit| {
        if let Some(pause) = pause {
            let _ = pause.entered.send(());
            assert!(
                !matches!(
                    pause.resume.recv_timeout(DEADLINE),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ),
                "test never released the worker"
            );
        }
        run(permit);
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

struct RpcHarness {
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
        let (send, receiver) = mpsc::channel();
        let (reply, replies) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let input = InputChannel {
            receiver,
            slots: Arc::new(RpcSlotGate::new(4)),
        };
        let wake_handle = WakeHandle::default();
        wake_handle.attach(send.clone());
        let windows =
            WindowsRpcContext::new(input, wake_handle, Arc::default(), data_dir.to_owned())
                .unwrap();
        let gate = Arc::clone(&windows.device_write_gate);
        let layout = Arc::clone(&windows.limit_layout);
        let pauses: PendingPauses = Arc::default();
        let worker_pauses = Arc::clone(&pauses);
        let resources = Arc::new(RuntimeResources::default());
        let server_resources = Arc::clone(&resources);
        let backend = Backend {
            db_path: db_path.to_owned(),
            user: None,
        };
        let server = thread::spawn(move || {
            PAUSES.with(|p| *p.borrow_mut() = Some(worker_pauses));
            let output = shared_output(ReplyWriter {
                replies: reply,
                frame: Vec::new(),
            });
            serve(backend, output, server_resources, windows);
            let _ = finished.send(());
        });
        let mut rpc = Self {
            send,
            replies,
            server: Some(server),
            done,
            next_id: 0,
            pauses,
            resources,
            gate,
            layout,
        };
        let auth = rpc.ok(
            "auth.login",
            json!({"username":"fixture","password":"fixture-pass","role":"Engineer"}),
        );
        assert_eq!(auth["role"], "工程师");
        rpc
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

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let id = self.dispatch(method, params);
        self.result(id)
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
    db.execute(
        "INSERT INTO users_table VALUES('fixture','Engineer',?1)",
        [auth::legacy_hash(&mac, "fixture", "fixture-pass")],
    )
    .unwrap();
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

struct Fixture {
    _root: tempfile::TempDir,
    db_path: PathBuf,
    data_dir: PathBuf,
}

impl Fixture {
    fn new(develop: bool) -> Self {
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
                "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);",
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
fn plc_develop_import_open_and_status_are_queries_but_save_owns_the_write_lane() {
    let fixture = develop_import_rpc::tests::fixture();
    let db = Connection::open(&fixture.config).unwrap();
    add_plc(&db);
    configure_auth(&db);
    drop(db);
    let mut rpc = RpcHarness::new(&fixture.config, fixture.run.parent().unwrap());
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
}
