//! One owner for a develop PLC connection and its trigger tracker. A new
//! socket starts with a baseline. The capture supervisor receives the edge
//! before this worker performs any workorder or storage operation.

use crate::develop_plc_output_plan::{FrozenPlcOutput, S7Write, StringHeaderError};
use crate::develop_plc_trigger_input::{
    FrozenPlcInput, PollFailure, StartObservation, TriggerReader,
};
use crate::plc_transport::{PlcTransport, S7Transport};
use jingchen_backend::audio_generation::ActiveAudioGeneration;
use jingchen_backend::plc_trigger::{DetectedTrigger, Observation, ObservationGap, PendingTrigger};
use jingchen_backend::qpc_alignment::QpcClock;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const HANDOFF_POLL: Duration = Duration::from_millis(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Handoff,
    Connecting,
    WaitingForLow,
    Ready,
    Pending,
    Faulted,
    Stopped,
}

#[derive(Clone, Debug)]
pub(crate) struct StationObservation {
    pub(crate) phase: Phase,
    pub(crate) pending: Option<PendingTrigger>,
    pub(crate) gap: Option<ObservationGap>,
    pub(crate) overflow: Option<DetectedTrigger>,
    pub(crate) detail: Option<String>,
}

#[derive(Debug)]
pub(crate) enum StationError {
    Disconnected(String),
    Fault(String),
}

pub(crate) struct ClearFinishWaitOnExit<'a>(pub(crate) &'a AtomicBool);

impl Drop for ClearFinishWaitOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) struct StationWorker {
    stop: Arc<AtomicBool>,
    waiting_finish_clear: Arc<AtomicBool>,
    view: Arc<Mutex<StationObservation>>,
    worker: Option<JoinHandle<()>>,
}

impl StationWorker {
    pub(crate) fn spawn(
        plan: FrozenPlcInput,
        station_generation: u64,
        audio: Arc<ActiveAudioGeneration>,
        previous_socket: Option<Arc<AtomicBool>>,
        activate: Arc<AtomicBool>,
        initial_limits: Vec<S7Write>,
        output_plan: Option<Arc<FrozenPlcOutput>>,
        waiting_finish_clear: Arc<AtomicBool>,
        mut on_trigger: impl FnMut(
                &mut S7Transport,
                &mut TriggerReader,
                StartObservation,
                &Arc<AtomicBool>,
            ) -> Result<(), StationError>
            + Send
            + 'static,
        mut on_poll: impl FnMut(&mut S7Transport, &mut TriggerReader, &Arc<AtomicBool>) -> Result<(), StationError>
            + Send
            + 'static,
    ) -> Result<Self, String> {
        let view = Arc::new(Mutex::new(StationObservation {
            phase: Phase::Handoff,
            pending: None,
            gap: None,
            overflow: None,
            detail: None,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let mut reader =
            TriggerReader::new(plan, station_generation).map_err(|error| format!("{error:?}"))?;
        let clock = QpcClock::new().map_err(|error| error.to_string())?;
        let worker = {
            let view = Arc::clone(&view);
            let stop = Arc::clone(&stop);
            let waiting_finish_clear = Arc::clone(&waiting_finish_clear);
            thread::Builder::new()
                .name("develop-plc-station".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        while !activate.load(Ordering::Acquire)
                            || previous_socket
                                .as_ref()
                                .is_some_and(|live| live.load(Ordering::Acquire))
                        {
                            if stop.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            thread::park_timeout(HANDOFF_POLL);
                        }
                        let endpoint = reader.plan().settings.clone();
                        while !stop.load(Ordering::Acquire) {
                            update(&view, &reader, Phase::Connecting, None);
                            let result = match S7Transport::connect(
                                &endpoint.endpoint.ip().to_string(),
                                endpoint.endpoint.port(),
                                endpoint.rack,
                                endpoint.slot,
                            ) {
                                Ok(mut io) => apply_initial_limits(
                                    &mut io,
                                    &initial_limits,
                                    output_plan.as_deref(),
                                    &stop,
                                ).and_then(|()| {
                                    poll_connection(
                                        &mut io,
                                        &mut reader,
                                        &audio,
                                        &clock,
                                        &stop,
                                        &view,
                                        &mut on_trigger,
                                        &mut on_poll,
                                        &waiting_finish_clear,
                                    )
                                }),
                                Err(detail) => Err(StationError::Disconnected(detail)),
                            };
                            match result {
                                Ok(()) => return Ok(()),
                                Err(StationError::Fault(detail)) => return Err(detail),
                                Err(StationError::Disconnected(detail)) => {
                                    // The S7 connection was dropped above. Keep any
                                    // pending identity and mark the gap before retry.
                                    reader.disconnected();
                                    update(&view, &reader, Phase::Connecting, Some(detail));
                                    if !stop.load(Ordering::Acquire) {
                                        thread::park_timeout(endpoint.reconnect);
                                    }
                                }
                            }
                        }
                        Ok(())
                    }))
                    .unwrap_or_else(|_| Err("PLC 工位监听异常结束".into()));
                    match result {
                        Ok(()) => update(&view, &reader, Phase::Stopped, None),
                        Err(detail) => update(&view, &reader, Phase::Faulted, Some(detail)),
                    }
                })
                .map_err(|error| error.to_string())?
        };
        Ok(Self {
            stop,
            waiting_finish_clear,
            view,
            worker: Some(worker),
        })
    }

    pub(crate) fn snapshot(&self) -> StationObservation {
        self.view
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn waiting_finish_clear(&self) -> bool {
        self.waiting_finish_clear.load(Ordering::Acquire)
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.as_ref() {
            worker.thread().unpark();
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(crate) fn join(mut self) -> StationObservation {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.snapshot()
    }
}

impl Drop for StationWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn update(
    view: &Mutex<StationObservation>,
    reader: &TriggerReader,
    phase: Phase,
    detail: Option<String>,
) {
    let tracker = reader.tracker();
    *view
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = StationObservation {
        phase,
        pending: tracker.pending(),
        gap: tracker.observation_gap(),
        overflow: tracker.overflow(),
        detail,
    };
}

fn poll_connection<T: PlcTransport>(
    io: &mut T,
    reader: &mut TriggerReader,
    audio: &ActiveAudioGeneration,
    clock: &QpcClock,
    stop: &Arc<AtomicBool>,
    view: &Mutex<StationObservation>,
    on_trigger: &mut impl FnMut(
        &mut T,
        &mut TriggerReader,
        StartObservation,
        &Arc<AtomicBool>,
    ) -> Result<(), StationError>,
    on_poll: &mut impl FnMut(&mut T, &mut TriggerReader, &Arc<AtomicBool>) -> Result<(), StationError>,
    waiting_finish_clear: &AtomicBool,
) -> Result<(), StationError> {
    // Reconnects, faults and stops must not retain the previous socket's wait.
    let _clear_wait = ClearFinishWaitOnExit(waiting_finish_clear);
    let poll = reader.plan().settings.poll_interval();
    while !stop.load(Ordering::Acquire) {
        let read = reader
            .poll_start(io, audio, clock)
            .map_err(|error| match error {
                PollFailure::Read(detail) => StationError::Disconnected(detail),
                PollFailure::Clock {
                    level,
                    observed_at,
                    detail,
                } => StationError::Fault(format!(
                    "无法记录 PLC 观察时钟，电平 {level}，观察时间 {observed_at:?}，{detail}"
                )),
                PollFailure::Tracker {
                    level,
                    observed_at,
                    error,
                } => StationError::Fault(format!(
                    "PLC 触发状态需要核对，电平 {level}，观察时间 {observed_at:?}，{error:?}"
                )),
            })?;
        // An idle reconnect establishes a fresh polling baseline with no
        // unresolved trigger in flight, so clear the closed gap before the next
        // rising edge arrives. Keep gaps intact when a pending trigger exists.
        if matches!(read.observation, Observation::Reconnected { .. })
            && reader.tracker().pending().is_none()
        {
            if let Some(gap) = reader.tracker().observation_gap() {
                let _ = reader.tracker_mut().acknowledge_observation_gap(gap);
            }
        }
        if matches!(read.observation, Observation::Detected(_)) {
            update(view, reader, Phase::Pending, None);
            // Preserve evidence without dispatching a new capture if the
            // operator disarmed while this read was already underway.
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            on_trigger(io, reader, read, stop)?;
        }
        on_poll(io, reader, stop)?;
        let phase = if reader.tracker().pending().is_some() {
            Phase::Pending
        } else if reader.tracker().last_level() == Some(true) {
            Phase::WaitingForLow
        } else {
            Phase::Ready
        };
        update(view, reader, phase, None);
        if !stop.load(Ordering::Acquire) {
            thread::park_timeout(poll);
        }
    }
    Ok(())
}

fn apply_initial_limits(
    io: &mut impl PlcTransport,
    writes: &[S7Write],
    output_plan: Option<&FrozenPlcOutput>,
    stop: &AtomicBool,
) -> Result<(), StationError> {
    if writes.is_empty() {
        return Ok(());
    }
    if let Some(plan) = output_plan {
        plan.check_input_string_headers_typed(io).map_err(|error| match error {
            StringHeaderError::Transport(detail) => StationError::Disconnected(detail),
            StringHeaderError::Layout(detail) => StationError::Fault(detail),
        })?;
    }
    for op in writes {
        if let S7Write::String {
            field,
            db,
            header_byte,
            capacity,
            ..
        } = op
        {
            let header = io
                .read_bytes(*db, *header_byte, 1)
                .map_err(StationError::Disconnected)?;
            if header.as_slice() != [*capacity] {
                return Err(StationError::Disconnected(format!(
                    "PLC {:?} STRING 容量头与协议声明不符",
                    field
                )));
            }
        }
    }
    for op in writes {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let result = match op {
            S7Write::Real32 {
                db,
                byte,
                big_endian,
                ..
            } => io.write_bytes(*db, *byte, big_endian),
            S7Write::String {
                db,
                header_byte,
                length_and_body,
                ..
            } => io.write_bytes(*db, header_byte + 1, length_and_body),
            _ => continue,
        };
        result.map_err(StationError::Disconnected)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_plc_output_plan::Field;
    use rusqlite::Connection;
    use std::{collections::{BTreeMap, VecDeque}, num::NonZeroU64};

    struct ScriptedInput {
        levels: VecDeque<u8>,
        reads: Vec<(u16, u32, usize)>,
    }

    impl PlcTransport for ScriptedInput {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            self.reads.push((db, start, len));
            self.levels
                .pop_front()
                .map(|value| vec![value])
                .ok_or_else(|| "disconnected".into())
        }

        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
            panic!("station input worker sent an unsolicited write")
        }

        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            panic!("station input worker sent an unsolicited reset")
        }
    }

    #[test]
    fn connection_dispatches_only_a_bound_rising_edge_and_retains_it_across_disconnect() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, plc_id INTEGER);
            CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER, plc_reconnect_interval_ms INTEGER);
            CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, start_signal_offset TEXT,
                sn_code_offset TEXT, product_model_offset TEXT, rotation_speed_offset TEXT);
            INSERT INTO test_config_table VALUES(9,21);
            INSERT INTO plc_table VALUES(21,'工位 A','127.0.0.1:1102',0,1,7,1,1);
            INSERT INTO plc_field_offset_table VALUES(21,'4.2',NULL,NULL,NULL);").unwrap();
        let plan = FrozenPlcInput::load(&db, 9, None).unwrap();
        let mut reader = TriggerReader::new(plan, 3).unwrap();
        let audio = ActiveAudioGeneration::new(0);
        audio.publish(NonZeroU64::new(8).unwrap()).unwrap();
        let clock = QpcClock::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let view = Mutex::new(StationObservation {
            phase: Phase::Connecting,
            pending: None,
            gap: None,
            overflow: None,
            detail: None,
        });
        let mut io = ScriptedInput {
            levels: [4, 4, 0, 4].into(),
            reads: Vec::new(),
        };
        let mut events = Vec::new();
        let error = poll_connection(
            &mut io,
            &mut reader,
            &audio,
            &clock,
            &stop,
            &view,
            &mut |transport, owner, observed, _| {
                let Observation::Detected(trigger) = observed.observation else {
                    panic!("expected edge")
                };
                assert_eq!(transport.reads, vec![(7, 4, 1); 4]);
                assert_eq!(owner.tracker().pending().unwrap().event, trigger);
                events.push(trigger);
                Ok(())
            },
            &mut |_, _, _| Ok(()),
            &AtomicBool::new(false),
        );
        assert!(matches!(error, Err(StationError::Disconnected(_))));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].audio_generation, NonZeroU64::new(8));
        assert_eq!(reader.tracker().pending().unwrap().event, events[0]);
        assert!(reader.tracker().observation_gap().is_some());
        assert_eq!(view.lock().unwrap().phase, Phase::Pending);
    }

    #[test]
    fn finish_wait_is_cleared_on_every_poll_exit() {
        for (poll_result, expected) in [
            (Ok(()), None),
            (Err(StationError::Fault("fault".into())), Some("fault")),
            (Err(StationError::Disconnected("disconnect".into())), Some("disconnect")),
        ] {
            let mut reader = TriggerReader::new(fixture_plan("0.0", None, None, None), 3).unwrap();
            let audio = ActiveAudioGeneration::new(0);
            let clock = QpcClock::new().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let waiting = AtomicBool::new(false);
            let view = Mutex::new(StationObservation {
                phase: Phase::Connecting, pending: None, gap: None, overflow: None, detail: None,
            });
            let mut io = ScriptedInput { levels: [0].into(), reads: Vec::new() };
            let mut poll_result = Some(poll_result);
            let result = poll_connection(
                &mut io, &mut reader, &audio, &clock, &stop, &view,
                &mut |_, _, _, _| panic!("baseline is not a trigger"),
                &mut |_, _, stop| {
                    waiting.store(true, Ordering::Release);
                    let result = poll_result.take().unwrap();
                    if result.is_ok() {
                        stop.store(true, Ordering::Release);
                    }
                    result
                },
                &waiting,
            );
            let detail = result.err().map(|err| match err {
                StationError::Fault(detail) | StationError::Disconnected(detail) => detail,
            });
            assert_eq!(detail.as_deref(), expected);
            assert!(!waiting.load(Ordering::Acquire), "stale Finish wait after {expected:?}");
        }
    }

    #[derive(Default)]
    struct ScriptedLimitIo {
        headers: BTreeMap<(u32, usize), Vec<u8>>,
        reads: Vec<(u16, u32, usize)>,
        writes: Vec<(u16, u32, Vec<u8>)>,
    }

    impl PlcTransport for ScriptedLimitIo {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            assert_eq!(db, 7);
            self.reads.push((db, start, len));
            self.headers.get(&(start, len)).cloned()
                .ok_or_else(|| format!("transport read failed at {start}/{len}"))
        }

        fn write_bytes(&mut self, db: u16, start: u32, data: &[u8]) -> Result<(), String> {
            self.writes.push((db, start, data.to_vec()));
            Ok(())
        }

        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            panic!("initial limits must not write handshake bits")
        }
    }

    #[test]
    fn initial_limits_verify_string_capacity_before_writing_reals_and_model() {
        let writes = vec![
            S7Write::Real32 {
                field: Field::SplLimitUp,
                db: 7,
                byte: 128,
                big_endian: 85.0_f32.to_be_bytes(),
            },
            S7Write::String {
                field: Field::OutputModel,
                db: 7,
                header_byte: 160,
                capacity: 36,
                length_and_body: b"\x03M-1".to_vec(),
            },
        ];
        let stop = AtomicBool::new(false);
        let mut wrong = ScriptedLimitIo {
            headers: [((160, 1), vec![12])].into(),
            ..ScriptedLimitIo::default()
        };
        assert!(matches!(
            apply_initial_limits(&mut wrong, &writes, None, &stop),
            Err(StationError::Disconnected(_))
        ));
        assert!(wrong.writes.is_empty());

        let mut ok = ScriptedLimitIo {
            headers: [((160, 1), vec![36])].into(),
            ..ScriptedLimitIo::default()
        };
        apply_initial_limits(&mut ok, &writes, None, &stop).unwrap();
        assert_eq!(
            ok.writes,
            vec![
                (7, 128, 85.0_f32.to_be_bytes().to_vec()),
                (7, 161, b"\x03M-1".to_vec()),
            ]
        );
    }

    fn initial_limit_plan() -> (FrozenPlcOutput, [S7Write; 1]) {
        use crate::develop_plc_contracts::tests::protocol_fixture;
        use crate::develop_plc_output_plan::{DeclaredOutputContract, ErrorEncoding};

        let dir = tempfile::tempdir().unwrap();
        let conn = protocol_fixture(dir.path(), &[(1, 11, 7)]);
        conn.execute("UPDATE plc_field_offset_table SET product_model_offset='160.0', res_spl_limit_up_offset='220.0'", []).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let input = FrozenPlcInput::load_in_transaction(&tx, 1, None).unwrap();
        let output = FrozenPlcOutput::load_in_transaction(&tx, &input, DeclaredOutputContract {
            error_encoding: ErrorEncoding::Int16,
            input_sn_capacity: Some(15), input_model_capacity: Some(36),
            output_sn_capacity: Some(15), output_model_capacity: None,
        }).unwrap();
        let writes = [S7Write::Real32 {
            field: Field::SplLimitUp, db: 7, byte: 220, big_endian: 85.0_f32.to_be_bytes(),
        }];
        (output, writes)
    }

    #[test]
    fn initial_limits_skip_all_io_when_there_are_no_writes() {
        let (output, _) = initial_limit_plan();
        let mut io = ScriptedLimitIo::default();
        let result = apply_initial_limits(&mut io, &[], Some(&output), &AtomicBool::new(false));
        assert!(io.reads.is_empty());
        assert!(io.writes.is_empty());
        result.unwrap();
    }

    #[test]
    fn initial_limits_treat_input_header_transport_error_as_a_disconnect() {
        let (output, writes) = initial_limit_plan();
        let mut io = ScriptedLimitIo {
            // SN succeeds; the subsequent model header read fails on the transport.
            headers: [((8, 2), vec![15, 0])].into(),
            ..ScriptedLimitIo::default()
        };
        let result = apply_initial_limits(&mut io, &writes, Some(&output), &AtomicBool::new(false));
        assert_eq!(io.reads, [(7, 8, 2), (7, 160, 2)]);
        assert!(io.writes.is_empty());
        assert!(matches!(result, Err(StationError::Disconnected(detail))
            if detail.contains("InputModel") && detail.contains("transport read failed at 160/2")));
    }

    #[test]
    fn initial_limits_refuse_a_live_input_string_overlapping_a_limit_before_any_write() {
        let (output, writes) = initial_limit_plan();
        let mut io = ScriptedLimitIo {
            headers: [((8, 2), vec![15, 0])].into(),
            ..ScriptedLimitIo::default()
        };
        let stop = AtomicBool::new(false);
        for (header, reason) in [(vec![36], "头长度不符"), (vec![254, 3], "SplLimitUp")] {
            io.headers.insert((160, 2), header);
            let result = apply_initial_limits(&mut io, &writes, Some(&output), &stop);
            assert!(io.writes.is_empty(), "a rejected preflight must send no limits");
            assert!(matches!(result, Err(StationError::Fault(detail))
                if detail.contains("InputModel") && detail.contains(reason)));
        }

        // A larger but non-overlapping input is fine. The preflight must not
        // require an output SN header when writing only a REAL limit.
        io.headers.insert((160, 2), vec![48, 3]);
        apply_initial_limits(&mut io, &writes, Some(&output), &stop).unwrap();
        assert_eq!(io.writes, [(7, 220, 85.0_f32.to_be_bytes().to_vec())]);
    }

    fn fixture_plan(
        start_offset: &str,
        sn_offset: Option<&str>,
        model_offset: Option<&str>,
        speed_offset: Option<&str>,
    ) -> FrozenPlcInput {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, plc_id INTEGER);
            CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER, plc_reconnect_interval_ms INTEGER);
            CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, start_signal_offset TEXT,
                sn_code_offset TEXT, product_model_offset TEXT, rotation_speed_offset TEXT);
            INSERT INTO test_config_table VALUES(9,21);
            INSERT INTO plc_table VALUES(21,'工位 A','127.0.0.1:1102',0,1,7,1,1);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO plc_field_offset_table VALUES(21, ?1, ?2, ?3, ?4)",
            rusqlite::params![start_offset, sn_offset, model_offset, speed_offset],
        )
        .unwrap();
        FrozenPlcInput::load(&db, 9, None).unwrap()
    }

    struct WorkorderScriptedInput {
        levels: VecDeque<u8>,
        db: Vec<u8>,
    }

    impl WorkorderScriptedInput {
        fn new(levels: Vec<u8>) -> Self {
            Self {
                levels: levels.into(),
                db: vec![0; 128],
            }
        }

        fn set_s7_string(&mut self, offset: usize, capacity: u8, text: &str) {
            let bytes = text.as_bytes();
            self.db[offset] = capacity;
            self.db[offset + 1] = u8::try_from(bytes.len()).unwrap();
            self.db[offset + 2..offset + 2 + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl PlcTransport for WorkorderScriptedInput {
        fn read_bytes(&mut self, _: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            if start == 0 && len == 1 {
                return self
                    .levels
                    .pop_front()
                    .map(|value| vec![value])
                    .ok_or_else(|| "disconnected".into());
            }
            let begin = usize::try_from(start).unwrap();
            Ok(self.db[begin..begin + len].to_vec())
        }

        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
            panic!("station input worker sent an unsolicited write")
        }

        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            panic!("station input worker sent an unsolicited reset")
        }
    }

    #[test]
    fn idle_reconnect_clears_observation_gap_so_next_trigger_can_read_workorder() {
        let plan = fixture_plan("0.0", Some("62.0"), Some("80.0"), Some("6.0"));
        let mut reader = TriggerReader::new(plan, 4).unwrap();
        // Simulate failed S7 connect attempts before the PLC comes online.
        reader.disconnected();
        assert!(reader.tracker().observation_gap().is_some());

        let audio = ActiveAudioGeneration::new(0);
        audio.publish(NonZeroU64::new(8).unwrap()).unwrap();
        let clock = QpcClock::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let view = Mutex::new(StationObservation {
            phase: Phase::Connecting,
            pending: None,
            gap: None,
            overflow: None,
            detail: None,
        });
        let mut io = WorkorderScriptedInput::new(vec![0, 0, 1]);
        io.set_s7_string(62, 16, "SIM-SN-0001");
        io.set_s7_string(80, 36, "JC-M400");
        io.db[6..10].copy_from_slice(&1500.5_f32.to_be_bytes());

        let mut read_orders = Vec::new();
        let outcome = poll_connection(
            &mut io,
            &mut reader,
            &audio,
            &clock,
            &stop,
            &view,
            &mut |transport, owner, observed, stop_flag| {
                let Observation::Detected(trigger) = observed.observation else {
                    panic!("expected rising edge");
                };
                assert_eq!(owner.tracker().observation_gap(), None);
                let order = owner.read_workorder(transport, trigger.id).unwrap();
                read_orders.push(order);
                stop_flag.store(true, Ordering::Release);
                Ok(())
            },
            &mut |_, _, _| Ok(()),
            &AtomicBool::new(false),
        );
        assert!(outcome.is_ok());
        assert_eq!(read_orders.len(), 1);
        assert_eq!(read_orders[0].sn.as_deref(), Some("SIM-SN-0001"));
        assert_eq!(read_orders[0].model.as_deref(), Some("JC-M400"));
        assert_eq!(read_orders[0].rotation_speed, Some(1500.5));
        assert_eq!(view.lock().unwrap().gap, None);
    }

    #[test]
    fn disconnect_with_pending_trigger_keeps_observation_gap_after_reconnect() {
        let plan = fixture_plan("0.0", None, None, None);
        let mut reader = TriggerReader::new(plan, 5).unwrap();
        let audio = ActiveAudioGeneration::new(0);
        audio.publish(NonZeroU64::new(8).unwrap()).unwrap();
        let clock = QpcClock::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let view = Mutex::new(StationObservation {
            phase: Phase::Connecting,
            pending: None,
            gap: None,
            overflow: None,
            detail: None,
        });

        let mut io_first = WorkorderScriptedInput::new(vec![0, 1]);
        poll_connection(
            &mut io_first,
            &mut reader,
            &audio,
            &clock,
            &stop,
            &view,
            &mut |_, owner, observed, stop_flag| {
                let Observation::Detected(trigger) = observed.observation else {
                    panic!("expected rising edge");
                };
                owner
                    .tracker_mut()
                    .submit(trigger.id, |_| {
                        jingchen_backend::plc_trigger::Submission::Submitted
                    })
                    .unwrap();
                stop_flag.store(true, Ordering::Release);
                Ok(())
            },
            &mut |_, _, _| Ok(()),
            &AtomicBool::new(false),
        )
        .unwrap();

        reader.disconnected();
        stop.store(false, Ordering::Release);
        let mut io_reconnect = WorkorderScriptedInput::new(vec![1]);
        poll_connection(
            &mut io_reconnect,
            &mut reader,
            &audio,
            &clock,
            &stop,
            &view,
            &mut |_, _, _, _| panic!("unexpected second trigger"),
            &mut |_, _, stop_flag| {
                stop_flag.store(true, Ordering::Release);
                Ok(())
            },
            &AtomicBool::new(false),
        )
        .unwrap();

        assert!(reader.tracker().pending().is_some());
        assert!(reader.tracker().observation_gap().is_some());
        assert!(view.lock().unwrap().gap.is_some());
    }
}
