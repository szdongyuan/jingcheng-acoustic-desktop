//! One owner for a develop PLC connection and its trigger tracker. A new
//! socket starts with a baseline. The capture supervisor receives the edge
//! before this worker performs any workorder or storage operation.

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

pub(crate) enum StationError {
    Disconnected(String),
    Fault(String),
}

pub(crate) struct StationWorker {
    stop: Arc<AtomicBool>,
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
        mut on_trigger: impl FnMut(
                &mut S7Transport,
                &mut TriggerReader,
                StartObservation,
                &Arc<AtomicBool>,
            ) -> Result<(), StationError>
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
                                Ok(mut io) => poll_connection(
                                    &mut io,
                                    &mut reader,
                                    &audio,
                                    &clock,
                                    &stop,
                                    &view,
                                    &mut on_trigger,
                                ),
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
) -> Result<(), StationError> {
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
        let level = read.level;
        if matches!(read.observation, Observation::Detected(_)) {
            update(view, reader, Phase::Pending, None);
            // Preserve evidence without dispatching a new capture if the
            // operator disarmed while this read was already underway.
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            on_trigger(io, reader, read, stop)?;
        }
        let phase = if reader.tracker().pending().is_some() {
            Phase::Pending
        } else if level {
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::{collections::VecDeque, num::NonZeroU64};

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
        );
        assert!(matches!(error, Err(StationError::Disconnected(_))));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].audio_generation, NonZeroU64::new(8));
        assert_eq!(reader.tracker().pending().unwrap().event, events[0]);
        assert!(reader.tracker().observation_gap().is_some());
        assert_eq!(view.lock().unwrap().phase, Phase::Pending);
    }
}
