//! The legacy process PLC has its own read-only connection and saved layout.
//! Socket progress is independent of capture and dispatch.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::plc_transport::{PlcTransport, S7Transport};
use crate::process_plc_settings::{Profile, Snapshot};
use crate::runtime_resources::lower_current_thread_priority;

type RpcError = (&'static str, String);
const HEARTBEAT: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct ProcessStation {
    target: Option<Target>,
    worker: Option<Worker>,
    detail: Option<String>,
}

struct Target {
    revision: String,
    profile: Result<Option<Profile>, String>,
    requested: bool,
}

struct Worker {
    revision: String,
    stop: Arc<AtomicBool>,
    reads: mpsc::SyncSender<String>,
    state: Arc<Mutex<View>>,
    thread: JoinHandle<()>,
}

struct View {
    phase: &'static str,
    detail: Option<String>,
    read: Option<Read>,
}

struct Read {
    id: String,
    result: Option<Result<Value, String>>,
}

impl ProcessStation {
    pub(crate) fn begin_session(&mut self, snapshot: Result<Snapshot, RpcError>) {
        self.end_session();
        match snapshot {
            Ok(snapshot) => {
                let requested = matches!(&snapshot.profile, Ok(Some(_)));
                self.set_target(snapshot, requested);
            }
            Err((_, error)) => self.detail = Some(error),
        }
    }

    pub(crate) fn end_session(&mut self) {
        self.target = None;
        self.detail = None;
        self.retire();
    }

    pub(crate) fn configuration_uncertain(&mut self) {
        self.end_session();
        self.detail = Some("工艺 PLC 设置保存结果待核对，请重新读取设置后连接".into());
    }

    pub(crate) fn saved(&mut self, snapshot: Snapshot) {
        let requested = self.target.as_ref().is_some_and(|target| target.requested)
            && matches!(&snapshot.profile, Ok(Some(_)));
        self.set_target(snapshot, requested);
    }

    pub(crate) fn set_connected(
        &mut self,
        snapshot: Snapshot,
        revision: &str,
        connected: bool,
    ) -> Result<Value, RpcError> {
        if snapshot.revision != revision {
            return Err(stale());
        }
        if connected {
            snapshot
                .profile
                .as_ref()
                .map_err(|error| ("PROCESS_PLC_INVALID", error.clone()))?
                .as_ref()
                .ok_or(("PROCESS_PLC_INVALID", "请先保存工艺 PLC 连接参数".into()))?;
        }
        self.set_target(snapshot, connected);
        Ok(self.status())
    }

    fn set_target(&mut self, snapshot: Snapshot, requested: bool) {
        let unchanged = self.target.as_ref().is_some_and(|target| {
            target.revision == snapshot.revision && target.requested == requested
        });
        if !unchanged {
            self.retire();
            self.target = Some(Target {
                revision: snapshot.revision,
                profile: snapshot.profile,
                requested,
            });
            self.detail = None;
        } else if requested && self.worker.is_none() {
            self.detail = None;
        }
        self.maintain();
    }

    fn retire(&self) {
        if let Some(worker) = &self.worker {
            worker.stop.store(true, Ordering::Release);
        }
    }

    pub(crate) fn needs_maintenance(&self) -> bool {
        self.worker.as_ref().is_some_and(|worker| {
            worker.stop.load(Ordering::Acquire) || worker.thread.is_finished()
        })
    }

    pub(crate) fn maintain(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.thread.is_finished())
        {
            let worker = self.worker.take().unwrap();
            if worker.thread.join().is_err() && !worker.stop.load(Ordering::Acquire) {
                self.detail = Some("工艺 PLC 工作线程异常退出".into());
            }
        }
        if self.worker.is_some() || self.detail.is_some() {
            return;
        }
        if let Some(Target {
            revision,
            profile: Ok(Some(profile)),
            requested: true,
        }) = &self.target
        {
            match Worker::spawn(revision.clone(), profile.clone()) {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => self.detail = Some(format!("无法创建工艺 PLC 工作线程：{error}")),
            }
        }
    }

    pub(crate) fn status(&self) -> Value {
        let target = self.target.as_ref();
        let mut phase = "disconnected";
        let mut detail = self.detail.clone();
        if let Some(worker) = &self.worker {
            if worker.stop.load(Ordering::Acquire) {
                phase = "closing";
            } else {
                let view = worker
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                phase = view.phase;
                detail = view.detail.clone();
            }
        } else if let Some(Target {
            profile: Err(error),
            ..
        }) = target
        {
            phase = "unavailable";
            detail = Some(error.clone());
        } else if detail.is_some() {
            phase = "unavailable";
        }
        json!({
            "phase":phase,
            "detail":detail,
            "requested":target.is_some_and(|value| value.requested),
            "revision":target.map(|value| value.revision.as_str())
        })
    }

    pub(crate) fn read_start(&self, revision: &str, id: &str) -> Result<Value, RpcError> {
        let worker = self.current_worker(revision)?;
        let mut view = worker
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if view.read.as_ref().is_some_and(|read| read.id == id) {
            return Ok(read_status(revision, view.read.as_ref().unwrap()));
        }
        if view.phase != "connected" {
            return Err(("PROCESS_PLC_OFFLINE", "工艺 PLC 尚未连接".into()));
        }
        if view.read.as_ref().is_some_and(|read| read.result.is_none()) {
            return Err(("PROCESS_PLC_BUSY", "工艺参数读取正在进行".into()));
        }
        worker.reads.try_send(id.to_owned()).map_err(|_| {
            (
                "PROCESS_PLC_BUSY",
                "工艺 PLC 工作线程暂时无法接收读取请求".into(),
            )
        })?;
        view.read = Some(Read {
            id: id.to_owned(),
            result: None,
        });
        Ok(json!({"revision":revision,"request_id":id,"phase":"reading"}))
    }

    pub(crate) fn read_status(&self, revision: &str, id: &str) -> Result<Value, RpcError> {
        let worker = self.current_worker(revision)?;
        let state = worker
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let read = state
            .read
            .as_ref()
            .filter(|read| read.id == id)
            .ok_or(("PROCESS_READ_NOT_FOUND", "该工艺参数读取请求已失效".into()))?;
        Ok(read_status(revision, read))
    }

    fn current_worker(&self, revision: &str) -> Result<&Worker, RpcError> {
        if self.target.as_ref().map(|target| target.revision.as_str()) != Some(revision) {
            return Err(stale());
        }
        self.worker
            .as_ref()
            .filter(|worker| worker.revision == revision && !worker.stop.load(Ordering::Acquire))
            .ok_or(("PROCESS_PLC_OFFLINE", "工艺 PLC 未连接或正在关闭".into()))
    }

    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> bool {
        self.end_session();
        let deadline = Instant::now() + timeout;
        while let Some(worker) = &self.worker {
            if worker.thread.is_finished() {
                self.maintain();
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }
        true
    }
}

impl Drop for ProcessStation {
    fn drop(&mut self) {
        self.retire();
    }
}

impl Worker {
    fn spawn(revision: String, profile: Profile) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(View {
            phase: "connecting",
            detail: None,
            read: None,
        }));
        let (reads, receive) = mpsc::sync_channel(1);
        let worker_stop = Arc::clone(&stop);
        let worker_state = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("process-plc".into())
            .spawn(move || {
                lower_current_thread_priority();
                serve(profile, &worker_stop, &worker_state, receive);
            })?;
        Ok(Self {
            revision,
            stop,
            reads,
            state,
            thread,
        })
    }
}

fn serve(profile: Profile, stop: &AtomicBool, state: &Mutex<View>, reads: mpsc::Receiver<String>) {
    let mut client = None;
    let mut next_check = Instant::now();
    let endpoint = profile.connection.endpoint;
    let address = endpoint.ip().to_string();
    // The old one-second PLC poll never retried sooner, even with a shorter
    // saved interval. Keep the stored value and bound failed connection work.
    let reconnect = profile.connection.reconnect.max(HEARTBEAT);
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if Instant::now() >= next_check {
            let result = match client.as_mut() {
                Some(client) => probe_peer(client, profile.db),
                None => {
                    let socket = S7Transport::connect(
                        &address,
                        endpoint.port(),
                        profile.connection.rack,
                        profile.connection.slot,
                    );
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    socket.and_then(|mut socket| {
                        probe_peer(&mut socket, profile.db)?;
                        client = Some(socket);
                        Ok(())
                    })
                }
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            let mut view = state.lock().unwrap_or_else(|error| error.into_inner());
            match result {
                Ok(()) => {
                    view.phase = "connected";
                    view.detail = None;
                    next_check = Instant::now() + HEARTBEAT;
                }
                Err(error) => {
                    client = None;
                    view.phase = "reconnecting";
                    view.detail = Some(error);
                    next_check = Instant::now() + reconnect;
                }
            }
        }
        let wait = next_check
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        let id = match reads.recv_timeout(wait) {
            Ok(id) => id,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let result = client
            .as_mut()
            .ok_or("工艺 PLC 尚未连接".to_owned())
            .and_then(|socket| {
                read_process_values(socket, &profile, || stop.load(Ordering::Acquire))
            });
        if result.is_err() {
            next_check = Instant::now();
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        let mut view = state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(read) = view.read.as_mut().filter(|read| read.id == id) {
            read.result = Some(result);
        }
    }
}

fn probe_peer(io: &mut impl PlcTransport, db: u16) -> Result<(), String> {
    io.read_bytes(db, 0, 1).map(|_| ())
}

fn read_process_values(
    io: &mut impl PlcTransport,
    profile: &Profile,
    stop: impl Fn() -> bool,
) -> Result<Value, String> {
    let mut values = Map::new();
    for &(name, address) in &profile.offsets {
        if stop() {
            return Err("读取工艺参数已取消".into());
        }
        let bytes = io.read_bytes(profile.db, address, 4)?;
        let bytes: [u8; 4] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| format!("工艺参数 {name} 的 REAL 数据不完整"))?;
        let value = f32::from_be_bytes(bytes) as f64;
        if !value.is_finite() {
            return Err(format!("工艺参数 {name} 的 REAL 值无效"));
        }
        values.insert(
            name.into(),
            json!((value * 1_000.0).round_ties_even() / 1_000.0),
        );
    }
    Ok(Value::Object(values))
}

fn read_status(revision: &str, read: &Read) -> Value {
    let (phase, values, detail) = match &read.result {
        None => ("reading", None, None),
        Some(Ok(values)) => ("complete", Some(values), None),
        Some(Err(error)) => ("failed", None, Some(error)),
    };
    json!({"revision":revision,"request_id":read.id,"phase":phase,"values":values,"detail":detail})
}

pub(crate) fn stale() -> RpcError {
    (
        "STALE_PROCESS_PLC",
        "工艺 PLC 设置已变化，请重新读取或连接".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plc_profile::ConnectionSettings;

    struct Fixture {
        reads: Vec<(u16, u32, usize)>,
        payloads: std::collections::VecDeque<Vec<u8>>,
    }

    impl PlcTransport for Fixture {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            self.reads.push((db, start, len));
            self.payloads
                .pop_front()
                .ok_or_else(|| "missing fixture reply".into())
        }

        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
            panic!("process parameters are read-only")
        }

        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            panic!("process parameters cannot change handshake bits")
        }
    }

    fn profile() -> Profile {
        Profile {
            connection: ConnectionSettings::parse("127.0.0.1", 0, 1, 9, 200, 3_000).unwrap(),
            db: 9,
            offsets: vec![("load_cw_scan_offset", 24), ("noload_pause_offset", 4)],
        }
    }

    #[test]
    fn uncertain_configuration_revokes_the_previous_read_scope() {
        let mut station = ProcessStation::default();
        station.target = Some(Target {
            revision: "original".into(),
            profile: Ok(Some(profile())),
            requested: true,
        });
        station.configuration_uncertain();
        station.maintain();
        let status = station.status();
        assert_eq!(status["phase"], "unavailable");
        assert_eq!(status["requested"], false);
        assert!(status["revision"].is_null());
        assert_eq!(
            station.read_status("original", "old-read").unwrap_err().0,
            "STALE_PROCESS_PLC"
        );
        assert!(station.worker.is_none());
    }

    #[test]
    fn reads_the_frozen_db_and_signed_big_endian_real_values() {
        let mut profile = profile();
        profile
            .offsets
            .extend([("load_pause_offset", 28), ("load_cw_load_offset", 32)]);
        let mut io = Fixture {
            reads: Vec::new(),
            payloads: Vec::from([0.0_f32, -12.345_67, 0.0625, -0.0625])
                .into_iter()
                .map(|value| value.to_be_bytes().to_vec())
                .collect(),
        };
        let result = read_process_values(&mut io, &profile, || false).unwrap();
        assert_eq!(io.reads, [(9, 24, 4), (9, 4, 4), (9, 28, 4), (9, 32, 4)]);
        assert_eq!(
            result,
            json!({"load_cw_scan_offset":0.0,"noload_pause_offset":-12.346,
                "load_pause_offset":0.062,"load_cw_load_offset":-0.062})
        );
    }

    #[test]
    fn short_or_invalid_reply_does_not_publish_a_partial_reading() {
        for invalid in [vec![0, 0], f32::NAN.to_be_bytes().to_vec()] {
            let mut io = Fixture {
                reads: Vec::new(),
                payloads: [1.25_f32.to_be_bytes().to_vec(), invalid].into(),
            };
            assert!(read_process_values(&mut io, &profile(), || false)
                .unwrap_err()
                .contains("noload_pause_offset"));
            assert_eq!(io.reads.len(), 2);
        }
    }
}
