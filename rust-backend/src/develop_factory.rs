//! Develop station admission. Each armed worker owns one S7 connection and
//! offers one observed source cursor before reading workorder fields.

use crate::database;
use crate::develop_analysis_store::check_initial_analysis_input;
use crate::develop_capture_plan::{
    frozen_golden_references, unavailable_golden_references, GoldenReferenceTiming,
};
use crate::develop_capture_rpc::{
    input_config, new_uuid, ManualRecorder, PlcCaptureCheckpoint, PlcRecordingRequest,
};
use crate::develop_capture_store::CaptureStore;
use crate::develop_plc_effects::{
    EffectKind, PlcEffectIntent, PlcEffectJournal, PlcEndpoint, RefusalReason, WriteObservation,
};
use crate::develop_plc_feedback::{
    execute_feedback, feedback_fingerprints, FeedbackError, FeedbackOutcome, FeedbackProblem,
    FeedbackWitness, VerificationPoint,
};
use crate::develop_plc_output_plan::{check_torque_input_string_headers, ExpectedBit, S7Write};
use crate::develop_plc_result;
use crate::develop_plc_standby::Standby;
use crate::develop_plc_trigger_input::{ObservedWorkorder, TriggerReader};
use crate::develop_resident_actor::{ResidentSource, MAX_RECORDINGS};
use crate::develop_station_plan::{
    StationOutput, StationPlan, StationPlanSet, StationRunPlan, StationSelection,
};
use crate::develop_station_worker::{
    ClearFinishWaitOnExit, StationError, StationObservation, StationWorker,
};
use crate::develop_stream_generation;
use crate::plc_transport::PlcTransport;
use crate::runtime_resources::{Lease, RuntimeResources, Work};
use jingchen_backend::develop_goldens::DevelopGoldens;
use jingchen_backend::plc_trigger::{
    DetectedTrigger, Observation, ResetOutcome, Resolution, Submission, TriggerId,
};
use jingchen_backend::wav_validation::WavEncoding;
use serde_json::Value;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    Arc, OnceLock,
};
use std::thread;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, (&'static str, String)>;

// Lets the dispatcher integration fixture hold the real arm lease before hardware preflight.
#[cfg(test)]
pub(crate) static PREPARATION_BARRIER: OnceLock<fn(&AtomicBool) -> Result<()>> = OnceLock::new();

pub(crate) struct PreparedArm {
    run_db: std::path::PathBuf,
    session: u64,
    stations: Vec<PreparedStation>,
    resources: Arc<RuntimeResources>,
    _devices: Arc<Lease>,
}

struct PreparedStation {
    plan: Arc<StationPlan>,
    source: Arc<ResidentSource>,
    generation: u64,
    feedback: Option<PlcEffectJournal>,
    goldens: Option<DevelopGoldens>,
    golden_references: Option<Arc<Value>>,
    initial_limits: Vec<S7Write>,
}

pub(crate) struct ActiveArm {
    session: u64,
    resources: Arc<RuntimeResources>,
    offers: Receiver<StationOffer>,
    stations: Vec<(i64, StationWorker)>,
    _devices: Arc<Lease>,
}

pub(crate) struct StationOffer {
    pub(crate) recording: PlcRecordingRequest,
    pub(crate) completion: Option<SyncSender<StationCompletion>>,
    pub(crate) workorder: Arc<OnceLock<ObservedWorkorder>>,
}

pub(crate) struct StationCompletion {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    pub(crate) attempt_id: String,
    pub(crate) causal_revision: i64,
    pub(crate) receipt: SyncSender<std::result::Result<(), String>>,
}

pub(crate) struct PlcAdmission {
    pub(crate) config_id: i64,
    pub(crate) trigger: DetectedTrigger,
    pub(crate) status: Result<Value>,
    pub(crate) checkpoint: Arc<OnceLock<PlcCaptureCheckpoint>>,
    pub(crate) completion: Option<SyncSender<StationCompletion>>,
    pub(crate) workorder: Arc<OnceLock<ObservedWorkorder>>,
}

impl PreparedArm {
    /// Run on the preparation worker. Callers check the login and exact
    /// selection again before activating the returned plan on the dispatcher.
    pub(crate) fn prepare(
        configuration: &Path,
        data: &Path,
        selection: &[StationSelection],
        session: u64,
        resources: &Arc<RuntimeResources>,
        canceled: &AtomicBool,
    ) -> Result<Self> {
        Self::prepare_checked(
            configuration,
            data,
            selection,
            session,
            resources,
            canceled,
            |_| Ok(()),
        )
    }

    pub(crate) fn prepare_checked(
        configuration: &Path,
        data: &Path,
        selection: &[StationSelection],
        session: u64,
        resources: &Arc<RuntimeResources>,
        canceled: &AtomicBool,
        validate: impl FnOnce(&StationPlanSet) -> Result<()>,
    ) -> Result<Self> {
        let devices = Arc::new(resources.begin(Work::DevelopArm)?);
        #[cfg(test)]
        if let Some(hold) = PREPARATION_BARRIER.get() {
            hold(canceled)?;
        }
        CaptureStore::new(&data.join("run_v2.db")).check_encoding(WavEncoding::Pcm)?;
        let connection = database::open_configuration(configuration, true)
            .map_err(|detail| ("CONFIG_SNAPSHOT_ERROR", detail))?;
        let plans = StationPlanSet::load(
            &connection,
            &data.join("develop_cpal_bindings.db"),
            selection,
        )?;
        validate(&plans)?;
        let mut prepared = Vec::with_capacity(plans.stations().len());
        let mut station_limits = Vec::with_capacity(plans.stations().len());
        for station in plans.stations() {
            let writes = if let Some(output) = station.output() {
                match crate::plc_limit_values::load(&connection, station.plc().config_id)
                    .map_err(|detail| ("PLC_LIMIT_CONFIG", detail))?
                {
                    Some(values) => output
                        .plan()
                        .limit_writes(&values.model, &values.reals)
                        .map_err(|detail| ("PLC_LIMIT_CONFIG", detail))?,
                    None => Vec::new(),
                }
            } else {
                Vec::new()
            };
            station_limits.push(writes);
        }
        drop(connection);
        for (station, initial_limits) in plans.into_stations().into_iter().zip(station_limits) {
            if canceled.load(Ordering::Acquire) {
                return Err(("FACTORY_CANCELED", "工位准备已取消".into()));
            }
            let input = input_config(data, station.binding(), station.channel_ranges_v())?;
            let feedback = if let Some(output) = station.output() {
                let snapshot = &station.capture().config_snapshot;
                if check_initial_analysis_input(snapshot)? {
                    crate::develop_ai_analysis::preflight(configuration, snapshot, &|| {
                        canceled.load(Ordering::Acquire)
                    })?;
                }
                let journal = PlcEffectJournal::open(data)
                    .map_err(|error| ("PLC_EFFECT_STORAGE", error.to_string()))?;
                if journal
                    .inspect_unresolved(plc_endpoint(output))
                    .map_err(|error| ("PLC_EFFECT_STORAGE", error.to_string()))?
                    .is_some()
                {
                    return Err((
                        "PLC_RECEIPT_PENDING",
                        format!("PLC {} 有一次写入结果待核对", station.plc().plc_id),
                    ));
                }
                Some(journal)
            } else {
                None
            };
            let capture = station.capture();
            let required = feedback.is_some() && capture.requires_goldens()?;
            let (goldens, golden_references) = match capture.requests_goldens() {
                Ok(false) => (None, None),
                requested => match requested.and_then(|_| {
                    capture.freeze_goldens(data, "plc-arm", &|| canceled.load(Ordering::Acquire))
                }) {
                    Ok(goldens) => {
                        let evidence = Arc::new(frozen_golden_references(
                            &goldens,
                            GoldenReferenceTiming::BeforeArming,
                        ));
                        (Some(goldens), Some(evidence))
                    }
                    Err(error) if required => return Err(error),
                    Err((_, detail)) => {
                        (None, Some(Arc::new(unavailable_golden_references(&detail))))
                    }
                },
            };
            prepared.push((station, input, feedback, goldens, golden_references, initial_limits));
        }
        let fleet = resources.resident_sources();
        let mut stations = Vec::with_capacity(prepared.len());
        for (station, input, feedback, goldens, golden_references, initial_limits) in prepared {
            if canceled.load(Ordering::Acquire) {
                return Err(("FACTORY_CANCELED", "工位准备已取消".into()));
            }
            let generation = develop_stream_generation::reserve_station(data, &new_uuid()?)?;
            let source = fleet.source(
                data,
                &input,
                &station.binding().sample_formats,
                &new_uuid()?,
                canceled,
            )?;
            stations.push(PreparedStation {
                plan: Arc::new(station),
                source: Arc::new(source),
                generation,
                feedback,
                goldens,
                golden_references,
                initial_limits,
            });
        }
        for station in &stations {
            station.source.wait_ready(canceled)?;
            if station.feedback.is_some() && !station.source.supports_live_certificate() {
                return Err((
                    "PLC_LIVE_PREFIX_REQUIRED",
                    "PLC 复位需要在录音期间核验原始采样前缀".into(),
                ));
            }
        }
        Ok(Self {
            run_db: data.join("run_v2.db"),
            session,
            stations,
            resources: Arc::clone(resources),
            _devices: devices,
        })
    }

    pub(crate) fn activate(self, standby: &mut Standby, session: u64) -> Result<ActiveArm> {
        if self.session != session {
            return Err(("FACTORY_CANCELED", "工位准备的登录会话已变化".into()));
        }
        let start = Arc::new(AtomicBool::new(false));
        let (offers, received) = mpsc::sync_channel(MAX_RECORDINGS);
        let handoff = standby.handoff(
            self.stations
                .iter()
                .map(|station| &station.plan.plc().settings),
        );
        let mut stations: Vec<(i64, StationWorker)> = Vec::with_capacity(self.stations.len());
        let spawned = self.stations.into_iter().try_for_each(|station| {
            let plc = station.plan.plc().clone();
            let config_id = plc.config_id;
            let closing = handoff.closing_endpoint(&plc.settings);
            let PreparedStation {
                plan,
                source,
                generation,
                feedback: journal,
                goldens,
                golden_references,
                initial_limits,
            } = station;
            let observer = source.cursor_observer()?;
            let marker = source.active_generation();
            let offer = offers.clone();
            let devices = Arc::clone(&self._devices);
            let trigger_resources = Arc::clone(&self.resources);
            let poll_resources = Arc::clone(&self.resources);
            let run_db = self.run_db.clone();
            let feedback_state = Arc::new(std::sync::Mutex::new(StationFeedbackState {
                journal,
                pending: VecDeque::new(),
                awaiting_finish_clear: None,
            }));
            let trigger_feedback = Arc::clone(&feedback_state);
            let poll_feedback = Arc::clone(&feedback_state);
            let trigger_plan = Arc::clone(&plan);
            let trigger_source = Arc::clone(&source);
            let trigger_goldens = golden_references.clone();
            let waiting_finish_clear = Arc::new(AtomicBool::new(false));
            let trigger_waiting = Arc::clone(&waiting_finish_clear);
            let poll_waiting = Arc::clone(&waiting_finish_clear);
            let worker = StationWorker::spawn(
                plc,
                generation,
                marker,
                closing,
                Arc::clone(&start),
                initial_limits,
                plan.output().map(|output| Arc::new(output.plan().clone())),
                waiting_finish_clear,
                move |io, reader, start, stop| {
                    let _devices = &devices;
                    let _goldens = &goldens;
                    let _resources = &trigger_resources;
                    let Observation::Detected(trigger) = start.observation else {
                        return Err(StationError::Fault("PLC 启动事件缺少上升沿".into()));
                    };
                    let ticket = observer.observe().map_err(|error| {
                        StationError::Fault(format!("无法保留 PLC 启动游标 ({error:?})"))
                    })?;
                    let Some(audio_generation) = trigger.audio_generation else {
                        return Err(StationError::Fault("PLC 触发时没有可用音频源".into()));
                    };
                    if ticket.observation().generation != audio_generation.get() {
                        return Err(StationError::Fault("PLC 触发后音频源已经变化".into()));
                    }
                    let (order, workorder) = mpsc::sync_channel(1);
                    let observed_workorder = Arc::new(OnceLock::new());
                    let (completion, final_result) = mpsc::sync_channel(1);
                    let checkpoint_cell = Arc::new(OnceLock::new());
                    let has_output = trigger_plan.output().is_some();
                    let request = PlcRecordingRequest {
                        station: Arc::clone(&trigger_plan),
                        source: Arc::clone(&trigger_source),
                        trigger,
                        ticket,
                        workorder,
                        checkpoint: Arc::clone(&checkpoint_cell),
                        golden_references: trigger_goldens.clone(),
                    };
                    let admission = reader
                        .tracker_mut()
                        .submit(trigger.id, |_| {
                            match offer.try_send(StationOffer {
                                recording: request,
                                completion: has_output.then_some(completion),
                                workorder: Arc::clone(&observed_workorder),
                            }) {
                                Ok(()) => Submission::Submitted,
                                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                                    Submission::NotSubmitted
                                }
                            }
                        })
                        .map_err(|error| {
                            StationError::Fault(format!("PLC 触发提交状态需核对 ({error:?})"))
                        })?;
                    if admission != Submission::Submitted {
                        return Err(StationError::Fault(
                            "录音请求未获明确接纳，保留原 PLC 触发".into(),
                        ));
                    }
                    let observed = read_trigger_workorder(reader, io, &trigger_plan, trigger.id)
                        .map_err(|detail| ("CAPTURE_PLC_WORKORDER", detail));
                    let resolved = observed.and_then(|observed| {
                        trigger_plan
                            .with_workorder(reader, &start, &observed, audio_generation)
                            .map(Arc::new)
                    });
                    let final_plan = resolved.as_ref().ok().cloned();
                    let failure = resolved.as_ref().err().map(|(_, detail)| detail.clone());
                    if order.send(resolved).is_err() {
                        return Err(StationError::Fault("录音工作线程未确认 PLC 工单".into()));
                    }
                    if let Some(detail) = failure {
                        return Err(StationError::Fault(detail));
                    }
                    if let Some(plan) = &final_plan {
                        // Publish the same verified values after offering the capture
                        // worker its metadata. Renderer polling needs no PLC reads.
                        let _ = observed_workorder.set(plan.workorder.clone());
                    }
                    let Some(checkpoint) = wait_for_checkpoint(&checkpoint_cell, stop)? else {
                        return Ok(());
                    };
                    if !checkpoint.matches(trigger_plan.plc().plc_id, trigger) {
                        return Err(StationError::Fault(
                            "录音持久回执与原 PLC 触发不一致".into(),
                        ));
                    }
                    reader
                        .tracker_mut()
                        .resolve(trigger.id, Resolution::Accepted)
                        .map_err(|error| {
                            StationError::Fault(format!("PLC 准入状态需核对 ({error:?})"))
                        })?;
                    let mut state = trigger_feedback
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !wait_for_finish_clear_before_reset(
                        &mut state.awaiting_finish_clear,
                        io,
                        stop,
                        Duration::from_secs(5),
                        &trigger_waiting,
                    )? {
                        return Ok(());
                    }
                    let overlapped = !state.pending.is_empty();
                    if let (Some(journal), Some(output)) =
                        (state.journal.as_mut(), trigger_plan.output())
                    {
                        let mut detail = None;
                        let reset = reader
                            .tracker_mut()
                            .try_reset(trigger.id, || {
                                match send_reset(
                                    journal, io, output,
                                    (checkpoint.run_id(), checkpoint.source_evidence()),
                                    trigger, stop,
                                ) {
                                    Ok(()) => ResetOutcome::Confirmed,
                                    Err(error) => {
                                        detail = Some(error);
                                        ResetOutcome::OutcomeUnknown
                                    }
                                }
                            })
                            .map_err(|error| {
                                StationError::Fault(format!("PLC 复位状态需核对 ({error:?})"))
                            })?;
                        if reset != ResetOutcome::Confirmed {
                            return Err(StationError::Fault(
                                detail.unwrap_or_else(|| "PLC 复位结果待核对".into()),
                            ));
                        }
                        // send_reset verified Start low before confirming its
                        // journal receipt. A PLC can raise the next Start as
                        // it clears Finish, before the first normal poll.
                        reader
                            .tracker_mut()
                            .confirm_reset_low(trigger.id)
                            .map_err(|error| {
                                StationError::Fault(format!("无法登记 PLC 启动位复位 ({error:?})"))
                            })?;
                        if let Some(final_plan) = final_plan {
                            state.pending.push_back(PendingResult::new(
                                PendingMeta {
                                    plan: Arc::clone(&trigger_plan),
                                    station: final_plan,
                                    checkpoint: Arc::clone(&checkpoint_cell),
                                },
                                final_result,
                                overlapped,
                            ));
                        }
                    } else {
                        reader
                            .tracker_mut()
                            .accept_without_reset(trigger.id)
                            .map_err(|error| {
                                StationError::Fault(format!("无法登记只读 PLC 启动 ({error:?})"))
                            })?;
                    }
                    Ok(())
                },
                move |io, _reader, stop| {
                    let mut state = poll_feedback
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    drain_pending_results(&mut state, io, stop, &poll_resources, &poll_waiting, &run_db)
                },
            )
            .map_err(|detail| ("FACTORY_WORKER", detail))?;
            stations.push((config_id, worker));
            Ok::<(), (&'static str, String)>(())
        });
        if let Err(error) = spawned {
            // A partial set never activates. Waiting workers have not made
            // S7 requests and can be canceled while their old links retire.
            for (_, worker) in &stations {
                worker.stop();
            }
            for (_, worker) in stations {
                let _ = worker.join();
            }
            standby.resume_standby();
            return Err(error);
        }
        start.store(true, Ordering::Release);
        Ok(ActiveArm {
            session,
            resources: self.resources,
            stations,
            offers: received,
            _devices: self._devices,
        })
    }
}

fn read_trigger_workorder(
    reader: &mut TriggerReader,
    io: &mut impl PlcTransport,
    plan: &StationPlan,
    trigger: TriggerId,
) -> std::result::Result<ObservedWorkorder, String> {
    // Workorder resolution can write a matching torque rule before reset.
    if let Some(output) = plan.output() {
        output.plan().check_input_string_headers(io)?;
    } else {
        check_torque_input_string_headers(plan.plc(), io)?;
    }
    reader.read_workorder(io, trigger)
}

fn wait_for_checkpoint<'a>(
    receipt: &'a OnceLock<PlcCaptureCheckpoint>,
    stop: &AtomicBool,
) -> std::result::Result<Option<&'a PlcCaptureCheckpoint>, StationError> {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !stop.load(Ordering::Acquire) {
        if let Some(receipt) = receipt.get() {
            return Ok(Some(receipt));
        }
        if Instant::now() >= deadline {
            return Err(StationError::Fault(
                "PLC 启动尚无已核验且同步的录音前缀".into(),
            ));
        }
        thread::park_timeout(Duration::from_millis(5));
    }
    Ok(None)
}

fn drain_pending_results<T: PlcTransport>(
    state: &mut StationFeedbackState,
    io: &mut T,
    stop: &Arc<AtomicBool>,
    resources: &RuntimeResources,
    waiting_finish_clear: &AtomicBool,
    run_db: &Path,
) -> std::result::Result<(), StationError> {
    let StationFeedbackState {
        journal,
        pending,
        awaiting_finish_clear,
    } = state;
    drain_pending_results_with(pending, awaiting_finish_clear, io, stop, waiting_finish_clear, |item, completion, io| {
        let Some(journal) = journal.as_mut() else {
            return Err(StationError::Fault("PLC 写入回执通道缺失".into()));
        };
        let Some(output) = item.meta.plan.output() else {
            return Err(StationError::Fault("PLC 输出契约缺失".into()));
        };
        let Some(checkpoint) = item.meta.checkpoint.get() else {
            return Err(StationError::Fault("PLC 持久回执缺失".into()));
        };
        let result = confirm_result(
            journal,
            io,
            output,
            &item.meta.station,
            checkpoint,
            completion,
            item.overlapped,
            stop,
            resources,
            run_db,
        );
        Ok((result, output.plan().expected_after_completion()[0]))
    })
}

fn drain_pending_results_with<T: PlcTransport, M>(
    pending: &mut VecDeque<PendingResult<M>>,
    awaiting_finish_clear: &mut Option<ExpectedBit>,
    io: &mut T,
    stop: &Arc<AtomicBool>,
    waiting_finish_clear: &AtomicBool,
    mut commit: impl FnMut(
        &PendingResult<M>,
        &StationCompletion,
        &mut T,
    ) -> std::result::Result<(std::result::Result<(), StationError>, ExpectedBit), StationError>,
) -> std::result::Result<(), StationError> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let blocked = finish_still_high(awaiting_finish_clear, io)?;
        let readiness = pending
            .front_mut()
            .map(PendingResult::stage_completion)
            .transpose();
        waiting_finish_clear.store(
            blocked && matches!(readiness, Ok(Some(()))),
            Ordering::Release,
        );
        if blocked {
            return Ok(());
        }
        match readiness {
            Ok(Some(())) => {}
            Ok(None) | Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Disconnected) => {
                return Err(StationError::Fault(
                    "等待 PLC 结果时分析调度通道已关闭".into(),
                ));
            }
        }
        let mut item = pending.pop_front().expect("front pending item");
        let completion = item.ready.take().expect("staged front completion");
        let (result, finish_bit) = commit(&item, &completion, io)?;
        let receipt = result.as_ref().map(|_| ()).map_err(|error| match error {
            StationError::Disconnected(detail) | StationError::Fault(detail) => detail.clone(),
        });
        let _ = completion.receipt.try_send(receipt);
        result?;
        *awaiting_finish_clear = Some(finish_bit);
    }
}

fn wait_for_finish_clear_before_reset<T: PlcTransport>(
    awaiting_finish_clear: &mut Option<ExpectedBit>,
    io: &mut T,
    stop: &AtomicBool,
    timeout: Duration,
    waiting_finish_clear: &AtomicBool,
) -> std::result::Result<bool, StationError> {
    let _clear_wait = ClearFinishWaitOnExit(waiting_finish_clear);
    let Some(finish) = *awaiting_finish_clear else {
        return Ok(true);
    };
    let deadline = Instant::now() + timeout;
    let timed_out = || StationError::Fault("等待 PLC 复位完成位超时，保留本次启动信号".into());
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        let still_high = read_finish_high(finish, io)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out());
        }
        if !still_high {
            *awaiting_finish_clear = None;
            return Ok(true);
        }
        waiting_finish_clear.store(true, Ordering::Release);
        thread::park_timeout(remaining.min(Duration::from_millis(5)));
    }
}

fn finish_still_high(
    awaiting_finish_clear: &mut Option<ExpectedBit>,
    io: &mut impl PlcTransport,
) -> std::result::Result<bool, StationError> {
    let Some(finish) = *awaiting_finish_clear else {
        return Ok(false);
    };
    let high = read_finish_high(finish, io)?;
    if !high {
        *awaiting_finish_clear = None;
    }
    Ok(high)
}

fn read_finish_high(finish: ExpectedBit, io: &mut impl PlcTransport) -> std::result::Result<bool, StationError> {
    let bytes = io
        .read_bytes(finish.db, finish.byte, 1)
        .map_err(StationError::Disconnected)?;
    let [value] = bytes.as_slice() else {
        return Err(StationError::Disconnected("PLC 完成位读回长度不一致".into()));
    };
    Ok(*value & (1 << finish.bit) != 0)
}

fn before_writes_bits(
    plan: &crate::develop_plc_output_plan::FrozenPlcOutput,
    overlapped: bool,
) -> Vec<ExpectedBit> {
    let expected = plan.expected_after_reset();
    if overlapped {
        vec![expected[2].clone()]
    } else {
        vec![expected[1].clone(), expected[2].clone()]
    }
}

fn confirm_result<T: PlcTransport>(
    journal: &mut PlcEffectJournal,
    io: &mut T,
    output: &StationOutput,
    station: &StationRunPlan,
    checkpoint: &PlcCaptureCheckpoint,
    completion: &StationCompletion,
    overlapped: bool,
    stop: &Arc<AtomicBool>,
    resources: &RuntimeResources,
    run_db: &Path,
) -> std::result::Result<(), StationError> {
    if completion.run_id != checkpoint.run_id() {
        return Err(StationError::Fault(
            "分析结果与 PLC 原录音运行不一致".into(),
        ));
    }
    let _result = resources
        .protect_run_result(&completion.run_id)
        .map_err(|(_, detail)| StationError::Fault(detail))?;
    let _background = crate::runtime_resources::BackgroundIo::enter();
    let stop_signal = Arc::clone(stop);
    let canceled = move || stop_signal.load(Ordering::Acquire);
    let verified = develop_plc_result::resolve(
        run_db,
        station,
        checkpoint,
        &completion.audio_id,
        &completion.attempt_id,
        completion.causal_revision,
        canceled.clone(),
    )
    .map_err(|(_, detail)| StationError::Fault(detail))?;
    let plan = output.plan();
    let trigger = station.workorder.trigger;
    let kind = EffectKind::ResultCommit;
    let digest = verified.intent_digest();
    let stored = verified.writes();
    let regenerated = plan
        .completion(verified.verdict(), verified.values())
        .map_err(StationError::Fault)?;
    let intent = effect_intent(output, kind, checkpoint.run_id(), trigger, digest, stored)
        .map_err(StationError::Fault)?;
    let witness = FeedbackWitness {
        endpoint: plc_endpoint(output),
        kind,
        trigger,
        run_id: checkpoint.run_id(),
        protocol_revision: output.revision(),
        source_evidence_sha256: digest,
        layout_sha256: output.layout_fingerprint(),
        regenerated_writes: &regenerated,
    };
    send_effect(
        journal,
        io,
        intent,
        stored,
        &witness,
        |point, io| match point {
            VerificationPoint::BeforeWrites => {
                if canceled() {
                    return Err("工位已停止".into());
                }
                plan.check_string_headers(io)?;
                let bits = before_writes_bits(plan, overlapped);
                verify_bits(io, &bits)?;
                verified
                    .revalidate(canceled.clone())
                    .map_err(|(_, detail)| detail)
            }
            // The Finish write was acknowledged; a fast PLC may already have
            // cleared it. Verify that Testing remains low.
            VerificationPoint::AfterReadback => {
                verify_bits(io, &plan.expected_after_completion()[1..])
            }
        },
    )
    .map_err(StationError::Fault)
}

fn verify_bits(
    io: &mut impl PlcTransport,
    expected: &[ExpectedBit],
) -> std::result::Result<(), String> {
    for bit in expected {
        let data = io.read_bytes(bit.db, bit.byte, 1)?;
        if !matches!(data.as_slice(), [byte] if (*byte & (1 << bit.bit) != 0) == bit.value) {
            return Err(format!("PLC {:?} 握手状态不一致", bit.field));
        }
    }
    Ok(())
}

fn send_reset<T: PlcTransport>(
    journal: &mut PlcEffectJournal,
    io: &mut T,
    output: &StationOutput,
    source: (&str, [u8; 32]),
    trigger: DetectedTrigger,
    stop: &AtomicBool,
) -> std::result::Result<(), String> {
    let plan = output.plan();
    let writes = plan.reset_writes();
    let intent = reset_intent(output, source, trigger, &writes)?;
    let (run_id, source_evidence_sha256) = source;
    let regenerated = plan.reset_writes();
    let witness = FeedbackWitness {
        endpoint: plc_endpoint(output),
        kind: EffectKind::Reset,
        trigger,
        run_id,
        protocol_revision: output.revision(),
        source_evidence_sha256,
        layout_sha256: output.layout_fingerprint(),
        regenerated_writes: &regenerated,
    };
    send_effect(
        journal,
        io,
        intent,
        &writes,
        &witness,
        |point, io| match point {
            VerificationPoint::BeforeWrites => {
                if stop.load(Ordering::Acquire) {
                    return Err("工位已停止".into());
                }
                plan.check_string_headers(io)
            }
            VerificationPoint::AfterReadback => verify_bits(io, &plan.expected_after_reset()[..2]),
        },
    )
}

fn send_effect<T: PlcTransport>(
    journal: &mut PlcEffectJournal,
    io: &mut T,
    intent: PlcEffectIntent,
    writes: &[S7Write],
    witness: &FeedbackWitness<'_>,
    verify: impl FnMut(VerificationPoint, &mut T) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let result = execute_feedback(journal, io, intent, writes, witness, verify);
    let (status, problem) = match result {
        Ok(FeedbackOutcome::Existing(status)) => (status, None),
        Ok(FeedbackOutcome::Attempted { status, problem }) => (status, problem),
        Err(FeedbackError::ReceiptPending { completed, error }) => (
            journal.record(&completed).map_err(|retry| {
                format!("PLC 写入结果待核对：无法保存持久回执。原登记 {error}，再次核对 {retry}")
            })?,
            None,
        ),
        Err(FeedbackError::Journal(error)) => return Err(error.to_string()),
        Err(error) => return Err(format!("PLC 写入凭据未确认 ({error:?})")),
    };
    let problem = problem.map(|problem| match problem {
        FeedbackProblem::HeldCycle { point, detail } => match point {
            VerificationPoint::BeforeWrites => format!("写入前工位状态核验失败：{detail}"),
            VerificationPoint::AfterReadback => format!("读回后工位状态核验失败：{detail}"),
        },
        FeedbackProblem::StringHeader { field, detail } => {
            format!("字段 {field:?} 的字符串头核验失败：{detail}")
        }
        FeedbackProblem::Write { field, detail } => format!("字段 {field:?} 写入失败：{detail}"),
        FeedbackProblem::Readback { field, detail } => {
            format!("字段 {field:?} 读回核验失败：{detail}")
        }
    });
    match status.observation {
        WriteObservation::ConfirmedReadback(_) => Ok(()),
        WriteObservation::ProvenUnsent(RefusalReason::PreconditionsChanged) => Err(format!(
            "PLC 写入前校验未通过（未发送写入）：{}",
            problem.as_deref().unwrap_or("日志已记录本次写入未发送")
        )),
        WriteObservation::ProvenUnsent(RefusalReason::TransportProvenUnsent) => Err(format!(
            "PLC 拒绝写入（未生效）：{}",
            problem.as_deref().unwrap_or("日志已记录本次写入未生效")
        )),
        WriteObservation::OutcomeUnknown => Err(format!(
            "PLC 写入结果待核对：{}",
            problem.as_deref().unwrap_or("PLC 写入没有完整确认")
        )),
    }
}

fn reset_intent(
    output: &StationOutput,
    (run_id, source_evidence_sha256): (&str, [u8; 32]),
    trigger: DetectedTrigger,
    writes: &[S7Write],
) -> std::result::Result<PlcEffectIntent, String> {
    effect_intent(
        output,
        EffectKind::Reset,
        run_id,
        trigger,
        source_evidence_sha256,
        writes,
    )
}

fn effect_intent(
    output: &StationOutput,
    kind: EffectKind,
    run_id: &str,
    trigger: DetectedTrigger,
    source_evidence_sha256: [u8; 32],
    writes: &[S7Write],
) -> std::result::Result<PlcEffectIntent, String> {
    let endpoint = plc_endpoint(output);
    let fingerprints = feedback_fingerprints(endpoint, kind, output.layout_fingerprint(), writes)
        .map_err(|error| format!("{error:?}"))?;
    Ok(PlcEffectIntent {
        endpoint,
        kind,
        trigger,
        run_id: run_id.to_owned(),
        protocol_revision: output.revision(),
        source_evidence_sha256,
        request_payload: fingerprints.request_payload,
        request_sha256: fingerprints.request_sha256,
        expected_readback_sha256: fingerprints.expected_readback_sha256,
    })
}

fn plc_endpoint(output: &StationOutput) -> PlcEndpoint {
    let station = output.plan().station();
    PlcEndpoint {
        plc_id: station.plc_id,
        endpoint: station.settings.endpoint,
        rack: station.settings.rack,
        slot: station.settings.slot,
        db: station.db,
    }
}

struct PendingMeta {
    plan: Arc<StationPlan>,
    station: Arc<StationRunPlan>,
    checkpoint: Arc<OnceLock<PlcCaptureCheckpoint>>,
}

struct PendingResult<M = PendingMeta> {
    meta: M,
    receiver: Receiver<StationCompletion>,
    ready: Option<StationCompletion>,
    overlapped: bool,
}

impl<M> PendingResult<M> {
    fn new(meta: M, receiver: Receiver<StationCompletion>, overlapped: bool) -> Self {
        Self {
            meta,
            receiver,
            ready: None,
            overlapped,
        }
    }

    // try_recv consumes a completion, so retain it at the FIFO head until
    // the PLC acknowledges the previous result.
    fn stage_completion(&mut self) -> std::result::Result<(), TryRecvError> {
        if self.ready.is_none() {
            self.ready = Some(self.receiver.try_recv()?);
        }
        Ok(())
    }
}

struct StationFeedbackState<M = PendingMeta> {
    journal: Option<PlcEffectJournal>,
    pending: VecDeque<PendingResult<M>>,
    awaiting_finish_clear: Option<ExpectedBit>,
}

impl ActiveArm {
    pub(crate) fn take_offers(&self) -> Vec<StationOffer> {
        self.offers.try_iter().take(MAX_RECORDINGS).collect()
    }

    pub(crate) fn admit(&self, recorder: &mut ManualRecorder) -> Vec<PlcAdmission> {
        self.offers
            .try_iter()
            .take(MAX_RECORDINGS)
            .map(|offer| PlcAdmission {
                config_id: offer.recording.station.capture().config_id,
                trigger: offer.recording.trigger,
                checkpoint: Arc::clone(&offer.recording.checkpoint),
                status: recorder.start_plc(offer.recording, self.session, &self.resources),
                completion: offer.completion,
                workorder: offer.workorder,
            })
            .collect()
    }

    pub(crate) fn observations(&self) -> Vec<(i64, StationObservation)> {
        self.stations
            .iter()
            .map(|(id, worker)| (*id, worker.snapshot()))
            .collect()
    }

    pub(crate) fn waiting_finish_clear(&self, config_id: i64) -> bool {
        self.stations
            .iter()
            .any(|(id, worker)| *id == config_id && worker.waiting_finish_clear())
    }

    pub(crate) fn request_stop(&self) {
        for (_, worker) in &self.stations {
            worker.stop();
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.stations.iter().all(|(_, worker)| worker.finished())
    }

    pub(crate) fn shutdown(self, standby: &mut Standby) -> Vec<(i64, StationObservation)> {
        self.request_stop();
        let observations = self
            .stations
            .into_iter()
            .map(|(id, worker)| (id, worker.join()))
            .collect();
        standby.resume_standby();
        observations
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_analysis_rpc::{AnalysisInputPaths, AnalysisJobs, AnalysisMode};
    use crate::develop_analysis_store::AnalysisStore;
    use crate::develop_capture_recovery_rpc::inspect_confirmed_prefix;
    use crate::develop_plc_output_plan::{DeclaredOutputContract, ErrorEncoding};
    use crate::develop_station_plan::VersionedOutputContract;
    use crate::develop_station_worker::Phase;
    use crate::DeviceWriteGate;
    use rusqlite::{Connection, OpenFlags};
    use std::collections::BTreeMap;
    use std::num::NonZeroU64;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    fn fixture_paths() -> (PathBuf, PathBuf, Vec<i64>) {
        let root = database::configured_base_directory()
            .canonicalize()
            .unwrap();
        assert!(root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("jingchen-develop-dongyuan-"));
        let configuration = database::configured_path().canonicalize().unwrap();
        assert!(configuration.starts_with(&root));
        let configs: Vec<i64> = std::env::var("JINGCHEN_DEVELOP_TRIGGER_TEST_CONFIGS")
            .unwrap()
            .split(',')
            .map(|id| id.parse().unwrap())
            .collect();
        assert_eq!(configs.len(), 2);
        (root.join("data"), configuration, configs)
    }

    fn loopback_output_contract() -> VersionedOutputContract {
        VersionedOutputContract {
            revision: NonZeroU64::new(1).unwrap(),
            declared: DeclaredOutputContract {
                error_encoding: ErrorEncoding::Int16,
                input_sn_capacity: Some(15),
                input_model_capacity: Some(36),
                output_sn_capacity: Some(15),
                output_model_capacity: None,
            },
        }
    }

    #[test]
    #[ignore = "creates a protocol declaration in an isolated loopback fixture"]
    fn prepare_develop_factory_loopback_fixture() {
        let (data, configuration, configs) = fixture_paths();
        let mut contract = loopback_output_contract();
        if std::env::var("JINGCHEN_DEVELOP_TRIGGER_TEST_OUTPUT_MODEL").as_deref() == Ok("1") {
            contract.declared.output_model_capacity = Some(36);
        }
        let selection = configs
            .iter()
            .map(|&config_id| StationSelection {
                config_id,
                expected_generation: None,
                output_contract: Some(contract),
            })
            .collect::<Vec<_>>();
        let connection = database::open_configuration(&configuration, true).unwrap();
        let plan = StationPlanSet::load(
            &connection,
            &data.join("develop_cpal_bindings.db"),
            &selection,
        )
        .unwrap();
        let stations: Vec<_> = plan.stations().iter().map(|station| {
            let plc = station.plc();
            assert!(plc.settings.endpoint.ip().is_loopback());
            let output = station.output().unwrap();
            serde_json::json!({"config_id":plc.config_id.to_string(),"config_generation":plc.config_generation,
                "plc_id":plc.plc_id.to_string(),"revision":output.revision().to_string(),
                "protocol_reference":"Test bench held-request S7 fixture", "handshake":"held_request_until_reset_and_finish",
                "timing_authority":"host_observed_cursor", "error_encoding":{"kind":"int16"},
                "capacities":{"input_sn":15,"input_model":36,"output_sn":15,"output_model":contract.declared.output_model_capacity}})
        }).collect();
        let draft = crate::develop_plc_contracts::draft(
            &connection,
            &data,
            serde_json::json!({"schema":"develop-plc-protocols/v1","stations":stations}),
        )
        .unwrap();
        assert_eq!(
            crate::develop_plc_contracts::installed_status(&data).unwrap(),
            serde_json::json!({"installed":false})
        );
        let installed =
            crate::develop_plc_contracts::install_first(&connection, &data, &draft).unwrap();
        let readback = crate::develop_plc_contracts::installed_status(&data).unwrap();
        assert_eq!(readback["document"], draft);
        assert_eq!(readback["sha256"], installed["sha256"]);
        assert_eq!(
            crate::develop_plc_contracts::install_first(&connection, &data, &draft)
                .unwrap_err()
                .0,
            "PLC_PROTOCOL_EXISTS"
        );
    }

    #[test]
    #[ignore = "requires two local S7 simulators and a free Dongyuan input"]
    fn develop_loopback_stations_capture_dongyuan_on_observed_edges() {
        let (data, configuration, configs) = fixture_paths();
        let reset_mode = std::env::var("JINGCHEN_DEVELOP_TRIGGER_TEST_RESET").ok();
        assert!(matches!(
            reset_mode.as_deref(),
            None | Some("confirmed" | "lost" | "result")
        ));
        let journal = reset_mode.as_ref().map(|_| {
            if data.join("develop_plc_effects.db").try_exists().unwrap() {
                PlcEffectJournal::open(&data).unwrap()
            } else {
                PlcEffectJournal::initialize(&data).unwrap()
            }
        });
        let output_contract = reset_mode.as_ref().map(|_| loopback_output_contract());
        let selection: Vec<_> = configs
            .into_iter()
            .map(|config_id| StationSelection {
                config_id,
                expected_generation: None,
                output_contract,
            })
            .collect();
        assert_eq!(selection.len(), 2);
        let resources = Arc::new(RuntimeResources::default());
        let mut standby = Standby::new(Arc::clone(&resources));
        standby.start_session();
        let mut recorder = ManualRecorder::new(resources.resident_sources(), data.clone());
        let prepared = PreparedArm::prepare(
            &configuration,
            &data,
            &selection,
            1,
            &resources,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(prepared.stations.iter().all(|station| station
            .plan
            .plc()
            .settings
            .endpoint
            .ip()
            .is_loopback()));
        let outputs: BTreeMap<_, _> = prepared
            .stations
            .iter()
            .filter_map(|station| {
                station
                    .plan
                    .output()
                    .map(|output| (station.plan.plc().config_id, output.clone()))
            })
            .collect();

        let arm = prepared.activate(&mut standby, 1).unwrap();
        let ready_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let observations = arm.observations();
            if observations
                .iter()
                .all(|(_, row)| row.phase == Phase::Ready)
            {
                break;
            }
            assert!(Instant::now() < ready_deadline, "{observations:?}");
            thread::sleep(Duration::from_millis(15));
        }
        println!("DEVELOP_PLC_READY");
        let mut accepted = BTreeMap::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        let complete = loop {
            for PlcAdmission {
                trigger: event,
                status,
                checkpoint,
                completion,
                ..
            } in arm.admit(&mut recorder)
            {
                let status = status.unwrap();
                let run_id = status["run_id"].as_str().unwrap().to_owned();
                assert!(accepted
                    .insert(run_id, (event, checkpoint, completion))
                    .is_none());
            }
            let status = recorder.status(1).unwrap();
            let runs = status["runs"].as_array().unwrap();
            assert!(
                !runs
                    .iter()
                    .any(|run| matches!(run["phase"].as_str(), Some("failed" | "commit_pending"))),
                "{status}"
            );
            if runs.len() == 2 && runs.iter().all(|run| run["phase"] == "saved") {
                break runs.clone();
            }
            assert!(
                Instant::now() < deadline,
                "{status}, {:?}",
                arm.observations()
            );
            thread::sleep(Duration::from_millis(8));
        };
        assert_eq!(accepted.len(), 2);
        assert_eq!(
            complete[0]["source_generation"],
            complete[1]["source_generation"]
        );
        let run_db = data.join("run_v2.db");
        let store = AnalysisStore::new(&run_db);
        let mut evidence = Vec::new();
        for (index, selection) in selection.iter().enumerate() {
            let run = complete
                .iter()
                .find(|run| run["config_id"] == selection.config_id.to_string())
                .unwrap();
            let run_id = run["run_id"].as_str().unwrap();
            let (event, checkpoint, _) = &accepted[run_id];
            let audio = store
                .registered_audio(run_id, run["audio_id"].as_str().unwrap())
                .unwrap();
            let target = run["target_frames"].as_u64().unwrap();
            let checkpoint = checkpoint
                .get()
                .expect("confirmed native PCM prefix and synced journal");
            assert_eq!(checkpoint.run_id(), run_id);
            assert!((1..=target).contains(&checkpoint.frames()));
            assert_ne!(checkpoint.source_evidence(), [0; 32]);
            if let Some(journal) = &journal {
                assert!(checkpoint.frames() < target);
                let output = &outputs[&selection.config_id];
                let intent =
                    reset_intent(output, (checkpoint.run_id(), checkpoint.source_evidence()), *event, &output.plan().reset_writes())
                        .unwrap();
                let reset = journal
                    .inspect(&intent)
                    .unwrap()
                    .expect("durable PLC reset attempt");
                if index == 0 && reset_mode.as_deref() == Some("lost") {
                    assert_eq!(reset.observation, WriteObservation::OutcomeUnknown);
                    assert!(journal
                        .inspect_unresolved(intent.endpoint)
                        .unwrap()
                        .is_some());
                } else {
                    assert_eq!(
                        reset.observation,
                        WriteObservation::ConfirmedReadback(intent.expected_readback_sha256)
                    );
                    assert!(journal
                        .inspect_unresolved(intent.endpoint)
                        .unwrap()
                        .is_none());
                }
            }
            assert_eq!(run["frame_origin"], "plc_observed_cursor");
            assert_eq!(run["durable_frames"], target);
            assert_eq!((audio.frame_count, audio.sample_rate_hz), (target, 48_000));
            let config: Value = serde_json::from_str(audio.frozen_inputs().0).unwrap();
            let expected = if index == 0 {
                ("PLC-A", "MOTOR-A", 1234)
            } else {
                ("PLC-B", "MOTOR-B", -2345)
            };
            assert_eq!(config["workorder"]["sn"], expected.0);
            assert_eq!(config["workorder"]["model"], expected.1);
            assert_eq!(config["workorder"]["rotation_speed"], expected.2);
            let verified = inspect_confirmed_prefix(&run_db, run_id, || false).unwrap();
            assert_eq!(verified["trigger_source"], "PLC");
            assert_eq!(
                verified["plc_observation"]["qpc_ticks"],
                event.observed.ticks().to_string()
            );
            assert_eq!(
                verified["plc_observation"]["source_start_frame"],
                run["source_start_frame"].as_u64().unwrap().to_string()
            );
            assert_eq!(verified["plc_observation"]["trigger_clock_verified"], false);
            assert_eq!(verified["recording_sealed"], true);
            evidence.push(verified);
        }
        if reset_mode.as_deref() == Some("result") {
            let mut gate = DeviceWriteGate::new().unwrap();
            gate.revoke_session().unwrap();
            let gate = Arc::new(Mutex::new(gate));
            let mut analysis = AnalysisJobs::default();
            for run in &complete {
                let run_id = run["run_id"].as_str().unwrap();
                let audio_id = run["audio_id"].as_str().unwrap();
                let params = serde_json::json!({"run_id":run_id,"audio_id":audio_id});
                let starting = Instant::now() + Duration::from_secs(3);
                loop {
                    let paths = AnalysisInputPaths {
                        configuration: &configuration,
                        runs: &run_db,
                    };
                    match analysis.start(
                        paths,
                        &params,
                        1,
                        Arc::clone(&gate),
                        &resources,
                        AnalysisMode::Factory,
                    ) {
                        Ok(_) => break,
                        Err(("CAPTURE_BUSY" | "ANALYSIS_BUSY", _)) if Instant::now() < starting => {
                            thread::sleep(Duration::from_millis(12))
                        }
                        Err(error) => panic!("工位分析未接纳 ({error:?})"),
                    }
                }
                let ending = Instant::now() + Duration::from_secs(18);
                let plan = loop {
                    let status = analysis.status(1).unwrap();
                    if status["phase"] == "succeeded" {
                        break status;
                    }
                    assert!(
                        Instant::now() < ending
                            && !matches!(
                                status["phase"].as_str(),
                                Some("failed" | "no_result" | "commit_pending")
                            ),
                        "{status}"
                    );
                    thread::sleep(Duration::from_millis(15));
                };
                assert_eq!(plan["judgment"], "PASS");
                let (receipt, _received) = mpsc::sync_channel(1);
                accepted[run_id]
                    .2
                    .as_ref()
                    .unwrap()
                    .send(StationCompletion {
                        run_id: run_id.into(),
                        audio_id: audio_id.into(),
                        attempt_id: plan["attempt_id"].as_str().unwrap().into(),
                        causal_revision: plan["causal_revision"].as_str().unwrap().parse().unwrap(),
                        receipt,
                    })
                    .unwrap();
            }
            let effects_db = Connection::open_with_flags(
                data.join("develop_plc_effects.db"),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let n = complete.iter().filter(|run| effects_db.query_row(
                    "SELECT COUNT(*) FROM main.plc_attempt a JOIN main.plc_receipt r ON r.token=a.token WHERE a.run_id=?1 AND a.kind=2 AND r.kind=1",
                    [run["run_id"].as_str().unwrap()], |row| row.get::<_, i64>(0),
                ).unwrap() == 1).count();
                if n == 2 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "PLC 结果回执不足: {:?}",
                    arm.observations()
                );
                thread::sleep(Duration::from_millis(15));
            }
            analysis.shutdown();
        }
        arm.shutdown(&mut standby);
        recorder.try_shutdown(Duration::from_secs(2)).unwrap();
        recorder.shutdown();
        standby.shutdown();
        println!("DEVELOP_PLC_RUNS {}", serde_json::json!(evidence));
    }

    struct MockOverlapIo {
        db_bytes: BTreeMap<u32, u8>,
    }

    impl MockOverlapIo {
        fn write_byte_finish_testing(&mut self, _db: u16, byte: u32, finish_b: u8) {
            let cur = self.db_bytes.entry(byte).or_insert(0);
            *cur |= 1 << finish_b;
            *cur &= !(1 << 1);
        }
    }

    impl PlcTransport for MockOverlapIo {
        fn read_bytes(&mut self, _db: u16, start: u32, len: usize) -> std::result::Result<Vec<u8>, String> {
            Ok((start..start + len as u32)
                .map(|b| *self.db_bytes.get(&b).unwrap_or(&0))
                .collect())
        }
        fn write_bytes(&mut self, _db: u16, start: u32, data: &[u8]) -> std::result::Result<(), String> {
            for (offset, byte) in data.iter().enumerate() {
                self.db_bytes.insert(start + offset as u32, *byte);
            }
            Ok(())
        }
        fn write_bit(&mut self, _db: u16, start: u32, bit: u8, value: bool) -> std::result::Result<(), String> {
            let entry = self.db_bytes.entry(start).or_insert(0);
            if value {
                *entry |= 1 << bit;
            } else {
                *entry &= !(1 << bit);
            }
            Ok(())
        }
    }

    #[test]
    fn trigger_workorder_blocks_torque_writeback_when_live_model_overlaps_torque() {
        use crate::develop_plc_contracts::tests::protocol_fixture;
        use jingchen_backend::{audio_generation::ActiveAudioGeneration, qpc_alignment::QpcClock};

        struct WorkorderIo {
            memory: MockOverlapIo,
            writes: Vec<(u32, Vec<u8>)>,
        }

        impl PlcTransport for WorkorderIo {
            fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> std::result::Result<Vec<u8>, String> {
                assert_eq!(db, 7);
                self.memory.read_bytes(db, start, len)
            }
            fn write_bytes(&mut self, db: u16, start: u32, data: &[u8]) -> std::result::Result<(), String> {
                self.writes.push((start, data.to_vec()));
                self.memory.write_bytes(db, start, data)
            }
            fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> std::result::Result<(), String> {
                panic!("workorder must not write handshake bits");
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let conn = protocol_fixture(dir.path(), &[(1, 11, 7)]);
        conn.execute_batch(
            "UPDATE plc_field_offset_table SET product_model_offset='160.0' WHERE plc_id=11;
             CREATE TABLE plc_torque_config_table(plc_id INTEGER, torque_offset TEXT, enabled INTEGER);
             INSERT INTO plc_torque_config_table VALUES(11,'200',1);
             CREATE TABLE torque_rule_table(id INTEGER PRIMARY KEY, rule_type TEXT, match_value TEXT, torque_value REAL);
             INSERT INTO torque_rule_table VALUES(1,'model','M-100',18.5);",
        ).unwrap();
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        audio.publish(NonZeroU64::new(1).unwrap()).unwrap();

        for output_contract in [Some(loopback_output_contract()), None] {
            let plans = StationPlanSet::load(&conn, &dir.path().join("develop_cpal_bindings.db"), &[StationSelection {
                config_id: 1, expected_generation: Some(None), output_contract,
            }]).unwrap();
            let station = &plans.stations()[0];
            assert_eq!(station.plc().torque_offset(), Some(200));
            for (model_capacity, overlaps) in [(254, true), (37, false)] {
                let mut reader = TriggerReader::new(station.plc().clone(), 1).unwrap();
                let mut io = WorkorderIo {
                    memory: MockOverlapIo { db_bytes: [(8, 15), (160, model_capacity), (161, 5)].into() },
                    writes: Vec::new(),
                };
                for (index, byte) in b"M-100".iter().enumerate() {
                    io.memory.db_bytes.insert(162 + index as u32, *byte);
                }
                reader.poll_start(&mut io, &audio, &clock).unwrap();
                io.memory.db_bytes.insert(0, 1 << 2);
                let Observation::Detected(trigger) = reader.poll_start(&mut io, &audio, &clock).unwrap().observation else {
                    panic!("expected a rising PLC Start edge");
                };
                let order = read_trigger_workorder(&mut reader, &mut io, station, trigger.id);
                if overlaps {
                    assert!(io.writes.is_empty(), "must not write torque into any live input string");
                    let detail = order.unwrap_err();
                    assert!(detail.contains("InputModel") && detail.contains("扭矩"), "{detail}");
                } else {
                    assert_eq!(order.unwrap().torque, Some(18.5));
                    assert_eq!(io.writes, [(200, 18.5_f32.to_be_bytes().to_vec())]);
                }
            }
        }
    }

    fn fixture_output_plan() -> crate::develop_plc_output_plan::FrozenPlcOutput {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, plc_id INTEGER);
             CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                 plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER, plc_reconnect_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, start_signal_offset TEXT,
                 current_value_offset TEXT, sn_code_offset TEXT, product_model_offset TEXT, rotation_speed_offset TEXT,
                 res_error_code_offset TEXT, res_finish_signal_offset TEXT, res_testing_signal_offset TEXT, res_result_offset TEXT,
                 res_sn_code_offset TEXT, res_score_offset TEXT, res_spl_offset TEXT, res_loudness_offset TEXT,
                 res_vibrate_data_offset TEXT, res_ai_score_offset TEXT, res_product_model_offset TEXT,
                 res_spl_limit_up_offset TEXT, res_spl_limit_down_offset TEXT,
                 res_loudness_limit_up_offset TEXT, res_loudness_limit_down_offset TEXT,
                 res_vibrate_limit_up_offset TEXT, res_vibrate_limit_down_offset TEXT, res_ai_score_limit_down_offset TEXT);
             INSERT INTO test_config_table VALUES(1, 21);
             INSERT INTO plc_table VALUES(21, 'Station A', '127.0.0.1:1102', 0, 1, 7, 1, 1);
             INSERT INTO plc_field_offset_table VALUES(21,'0.0',NULL,NULL,NULL,NULL,'2','0.2','0.1','4.0',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);",
        ).unwrap();
        let tx = db.transaction().unwrap();
        let station = crate::develop_plc_trigger_input::FrozenPlcInput::load_in_transaction(&tx, 1, None).unwrap();
        let output_plan = crate::develop_plc_output_plan::FrozenPlcOutput::load_in_transaction(
            &tx,
            &station,
            DeclaredOutputContract {
                error_encoding: ErrorEncoding::Int16,
                input_sn_capacity: None,
                input_model_capacity: None,
                output_sn_capacity: None,
                output_model_capacity: None,
            },
        ).unwrap();
        tx.commit().unwrap();
        output_plan
    }

    #[test]
    fn reset_accepts_stale_finish_already_low_start_and_tia_input_headers() {
        use crate::develop_plc_contracts::tests::protocol_fixture;
        use crate::plc_transport::PlcWriteError;

        struct ResetIo {
            inner: MockOverlapIo,
            refused: bool,
        }
        impl PlcTransport for ResetIo {
            fn read_bytes(&mut self, db: u16, byte: u32, len: usize) -> std::result::Result<Vec<u8>, String> {
                self.inner.read_bytes(db, byte, len)
            }
            fn write_bytes(&mut self, db: u16, byte: u32, bytes: &[u8]) -> std::result::Result<(), String> {
                self.inner.write_bytes(db, byte, bytes)
            }
            fn write_bit(&mut self, db: u16, byte: u32, bit: u8, value: bool) -> std::result::Result<(), String> {
                self.inner.write_bit(db, byte, bit, value)
            }
            fn write_bit_confirmed(&mut self, db: u16, byte: u32, bit: u8, value: bool) -> std::result::Result<(), PlcWriteError> {
                if self.refused {
                    return Err(PlcWriteError::Refused("S7 0x05".into()));
                }
                self.write_bit(db, byte, bit, value).map_err(PlcWriteError::Uncertain)
            }
        }
        use jingchen_backend::{plc_trigger::TriggerId, qpc_alignment::TriggerQpc};

        let data = tempfile::tempdir().unwrap();
        let conn = protocol_fixture(data.path(), &[(1, 11, 7)]);
        // The TIA Portal model string has room for its entire live capacity.
        conn.execute("UPDATE plc_field_offset_table SET product_model_offset='160.0'", []).unwrap();
        let mut contract = loopback_output_contract();
        contract.declared.input_sn_capacity = Some(16);
        let stations = StationPlanSet::load(&conn, &data.path().join("develop_cpal_bindings.db"), &[StationSelection {
            config_id: 1, expected_generation: Some(None), output_contract: Some(contract),
        }]).unwrap();
        let output = stations.stations()[0].output().unwrap();
        let start = 1 << 2;
        let testing = 1 << 3;
        let finish = 1 << 4;
        let mut journal = PlcEffectJournal::initialize(data.path()).unwrap();
        for (sequence, before, should_stop, refused) in [
            (1, start | finish, false, false), (2, 0, false, false),
            (3, start, true, false), (4, start, false, true),
        ] {
            let mut io = ResetIo {
                inner: MockOverlapIo { db_bytes: [(0, before), (8, 15), (160, 254), (112, 15)].into() },
                refused,
            };
            let trigger = DetectedTrigger {
                id: TriggerId { generation: 1, sequence },
                observed: TriggerQpc::new(10, 1000).unwrap(),
                audio_generation: NonZeroU64::new(1),
            };
            let run_id = format!("b319cbd8-29a0-485b-a184-{sequence:012}");
            let result = send_reset(&mut journal, &mut io, output, (&run_id, [13; 32]), trigger, &AtomicBool::new(should_stop));
            if should_stop {
                assert!(result.unwrap_err().starts_with("PLC 写入前校验未通过（未发送写入）："));
                assert_eq!(io.inner.db_bytes[&0], before);
            } else if refused {
                let detail = result.unwrap_err();
                assert!(detail.starts_with("PLC 拒绝写入（未生效）："), "{detail}");
                assert!(detail.contains("S7 0x05"));
                assert_eq!(io.inner.db_bytes[&0], before);
            } else {
                result.unwrap();
                assert_eq!(io.inner.db_bytes[&0], (before & finish) | testing);
            }
            assert!(!journal.has_any_unresolved().unwrap());
        }
    }

    #[test]
    fn overlapped_fifo_poll_waits_for_finish_clear_and_relaxes_testing_bit() {
        let output_plan = fixture_output_plan();

        let finish_bit = output_plan.expected_after_completion()[0];
        let mut state: StationFeedbackState<&'static str> = StationFeedbackState {
            journal: None,
            pending: VecDeque::new(),
            awaiting_finish_clear: None,
        };
        let (tx1, rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);
        state.pending.push_back(PendingResult::new("run-1", rx1, false));
        state.pending.push_back(PendingResult::new("run-2", rx2, true));

        let (r2_tx, r2_rx) = mpsc::sync_channel(1);
        // Send run-2 BEFORE run-1 to verify strict FIFO queue ordering!
        tx2.send(StationCompletion {
            run_id: "run-2".into(),
            audio_id: "a2".into(),
            attempt_id: "t2".into(),
            causal_revision: 1,
            receipt: r2_tx,
        }).unwrap();

        // After Reset 1 & Reset 2: Start=0, Testing=1 (bit 1), Finish=0
        let mut io = MockOverlapIo { db_bytes: [(0, 0b0000_0010)].into() };
        let stop = Arc::new(AtomicBool::new(false));
        let mut committed = Vec::new();
        let waiting = AtomicBool::new(false);
        let run_poll = |state: &mut StationFeedbackState<&'static str>, io: &mut MockOverlapIo, committed: &mut Vec<String>| {
            let StationFeedbackState { pending, awaiting_finish_clear, .. } = state;
            drain_pending_results_with(pending, awaiting_finish_clear, io, &stop, &waiting, |item, completion, io| {
                assert!(!waiting.load(Ordering::Acquire), "Finish wait must clear before writing");
                let bits = before_writes_bits(&output_plan, item.overlapped);
                verify_bits(io, &bits).map_err(StationError::Fault)?;
                committed.push(format!("{}:{}", item.meta, completion.run_id));
                // Write Finish=1 (bit 2), Testing=0 (clear bit 1)
                io.write_byte_finish_testing(finish_bit.db, finish_bit.byte, finish_bit.bit);
                Ok((Ok(()), finish_bit))
            })
        };

        // Neither run-2 nor anything commits while run-1 is still pending.
        run_poll(&mut state, &mut io, &mut committed).unwrap();
        assert!(committed.is_empty());

        let (r1_tx, r1_rx) = mpsc::sync_channel(1);
        tx1.send(StationCompletion {
            run_id: "run-1".into(),
            audio_id: "a1".into(),
            attempt_id: "t1".into(),
            causal_revision: 1,
            receipt: r1_tx,
        }).unwrap();

        // Poll commits run-1, sets Finish=1 and Testing=0, then pauses non-blockingly for Finish==0.
        run_poll(&mut state, &mut io, &mut committed).unwrap();
        assert!(waiting.load(Ordering::Acquire));
        assert_eq!(committed, vec!["run-1:run-1"]);
        assert!(r1_rx.try_recv().unwrap().is_ok());
        assert!(state.awaiting_finish_clear.is_some());
        assert!(r2_rx.try_recv().is_err());

        // While Finish is still 1 on PLC, polling remains non-blocking and does NOT start run-2.
        run_poll(&mut state, &mut io, &mut committed).unwrap();
        assert!(waiting.load(Ordering::Acquire));
        assert_eq!(committed, vec!["run-1:run-1"]);

        // PLC clears Finish=0 while Testing stays 0; run-2 (overlapped=true) relaxes Testing=1 and commits!
        io.write_bit(finish_bit.db, finish_bit.byte, finish_bit.bit, false).unwrap();
        assert_eq!(before_writes_bits(&output_plan, false).len(), 2);
        assert_eq!(before_writes_bits(&output_plan, true).len(), 1);
        // Simulate asynchronous Start=true for a subsequent cycle raised before ResultCommit.
        io.write_bit(0, 0, 0, true).unwrap();
        assert!(verify_bits(&mut io, &before_writes_bits(&output_plan, true)).is_ok());
        run_poll(&mut state, &mut io, &mut committed).unwrap();
        assert!(!waiting.load(Ordering::Acquire));
        assert_eq!(committed, vec!["run-1:run-1", "run-2:run-2"]);
        assert!(r2_rx.try_recv().unwrap().is_ok());
        assert!(state.pending.is_empty());
        assert!(verify_bits(&mut io, &output_plan.expected_after_completion()).is_ok());
        // Fast PLC acknowledging Finish=0 right after completion (while Start=true & Testing=false) still passes AfterReadback.
        io.write_bit(finish_bit.db, finish_bit.byte, finish_bit.bit, false).unwrap();
        assert!(verify_bits(&mut io, &output_plan.expected_after_completion()[1..]).is_ok());
        // Non-overlapped BeforeWrites also allows async Start=true while enforcing Testing=1 & Finish=0.
        io.write_bit(0, 0, 1, true).unwrap();
        assert!(verify_bits(&mut io, &before_writes_bits(&output_plan, false)).is_ok());
    }

    #[test]
    fn finish_high_does_not_report_waiting_until_analysis_head_is_ready() {
        let finish = fixture_output_plan().expected_after_completion()[0];
        let mut awaiting_finish_clear = Some(finish);
        let mut io = MockOverlapIo { db_bytes: [(0, 0b0000_0100)].into() };
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = AtomicBool::new(false);
        let (analysis, receiver) = mpsc::sync_channel(1);
        let mut pending = VecDeque::from([PendingResult::new((), receiver, false)]);
        let mut poll = |pending: &mut VecDeque<_>| {
            drain_pending_results_with(pending, &mut awaiting_finish_clear, &mut io, &stop,
                &waiting, |_, _, _| panic!("cannot commit with Finish high")).unwrap();
        };
        poll(&mut pending);
        assert!(!waiting.load(Ordering::Acquire));

        let (receipt, received) = mpsc::sync_channel(1);
        analysis.send(StationCompletion {
            run_id: "run".into(), audio_id: "a".into(), attempt_id: "t".into(),
            causal_revision: 1, receipt,
        }).unwrap();
        poll(&mut pending);
        assert!(waiting.load(Ordering::Acquire));
        assert_eq!(pending.len(), 1);
        assert!(matches!(received.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    struct SequenceReadIo<'a> {
        finish_reads: usize,
        inner: MockOverlapIo,
        waiting_finish_clear: &'a AtomicBool,
    }

    impl PlcTransport for SequenceReadIo<'_> {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> std::result::Result<Vec<u8>, String> {
            let mut bytes = self.inner.read_bytes(db, start, len)?;
            if db == 7 && start == 0 && len == 1 {
                assert_eq!(
                    self.waiting_finish_clear.load(Ordering::Acquire),
                    matches!(self.finish_reads, 1 | 2),
                );
                self.finish_reads += 1;
                if self.finish_reads >= 3 {
                    let _ = self.inner.write_bit(db, 0, 2, false);
                    bytes = self.inner.read_bytes(db, start, len)?;
                }
            }
            Ok(bytes)
        }
        fn write_bytes(&mut self, db: u16, start: u32, data: &[u8]) -> std::result::Result<(), String> {
            self.inner.write_bytes(db, start, data)
        }
        fn write_bit(&mut self, db: u16, start: u32, bit: u8, value: bool) -> std::result::Result<(), String> {
            self.inner.write_bit(db, start, bit, value)
        }
    }

    #[test]
    fn finish_high_at_deadline_prevents_reset_and_preserves_start() {
        let plan = fixture_output_plan();
        let original = [(0, 0b0000_0101)].into(); // Start=1, Testing=0, Finish=1
        let mut io = MockOverlapIo { db_bytes: original };
        let finish = plan.expected_after_completion()[0];
        let mut awaiting = Some(finish);
        let waiting = AtomicBool::new(false);
        let result = wait_for_finish_clear_before_reset(
            &mut awaiting, &mut io, &AtomicBool::new(false), Duration::from_millis(10), &waiting,
        );
        // Exercise the same readiness gate as the station reset path.
        if matches!(result, Ok(true)) {
            io.write_bit(7, 0, 1, true).unwrap();
            io.write_bit(7, 0, 0, false).unwrap();
        }
        assert_eq!(io.db_bytes[&0], 0b0000_0101, "Start must remain high");
        assert!(matches!(result, Err(StationError::Fault(detail)) if detail == "等待 PLC 复位完成位超时，保留本次启动信号"));
        assert_eq!(awaiting, Some(finish));
        assert!(!waiting.load(Ordering::Acquire));
    }

    #[test]
    fn finish_low_arriving_after_deadline_prevents_reset_and_preserves_start() {
        struct DelayedFinishIo {
            inner: MockOverlapIo,
            delay: Duration,
            reads: usize,
            writes: usize,
        }

        impl PlcTransport for DelayedFinishIo {
            fn read_bytes(&mut self, db: u16, byte: u32, len: usize) -> std::result::Result<Vec<u8>, String> {
                assert_eq!((db, byte, len), (7, 0, 1));
                self.reads += 1;
                thread::sleep(self.delay);
                // The PLC clears Finish while the host is waiting for the read.
                *self.inner.db_bytes.get_mut(&byte).unwrap() &= !(1 << 2);
                self.inner.read_bytes(db, byte, len)
            }
            fn write_bytes(&mut self, db: u16, byte: u32, data: &[u8]) -> std::result::Result<(), String> {
                self.writes += 1;
                self.inner.write_bytes(db, byte, data)
            }
            fn write_bit(&mut self, db: u16, byte: u32, bit: u8, value: bool) -> std::result::Result<(), String> {
                self.writes += 1;
                self.inner.write_bit(db, byte, bit, value)
            }
        }

        let finish = fixture_output_plan().expected_after_completion()[0];
        let mut awaiting = Some(finish);
        let waiting = AtomicBool::new(false);
        let timeout = Duration::from_millis(150);
        let mut io = DelayedFinishIo {
            inner: MockOverlapIo { db_bytes: [(0, 0b0000_0101)].into() },
            delay: timeout + Duration::from_millis(10),
            reads: 0,
            writes: 0,
        };
        let result = wait_for_finish_clear_before_reset(
            &mut awaiting, &mut io, &AtomicBool::new(false), timeout, &waiting,
        );
        if matches!(result, Ok(true)) {
            io.write_bit(7, 0, 1, true).unwrap();
            io.write_bit(7, 0, 0, false).unwrap();
        }
        assert_eq!(io.reads, 1, "must exercise the delayed PLC read");
        assert_eq!(io.writes, 0);
        assert_eq!(io.inner.db_bytes[&0], 1, "Finish cleared but Start must stay high");
        assert!(matches!(result, Err(StationError::Fault(detail)) if detail == "等待 PLC 复位完成位超时，保留本次启动信号"));
        assert_eq!(awaiting, Some(finish));
        assert!(!waiting.load(Ordering::Acquire));
    }

    #[test]
    fn wait_for_finish_clear_before_reset_waits_until_plc_clears_finish() {
        let output_plan = fixture_output_plan();
        let mut awaiting_finish_clear = Some(output_plan.expected_after_completion()[0].clone());
        // Start=1 (bit 0) and Finish=1 (bit 2) at first; Finish clears on 3rd read while Start stays 1.
        let waiting_finish_clear = AtomicBool::new(false);
        let mut io = SequenceReadIo {
            finish_reads: 0,
            waiting_finish_clear: &waiting_finish_clear,
            inner: MockOverlapIo { db_bytes: [(0, 0b0000_0101)].into() },
        };
        let stop = AtomicBool::new(false);
        let ready = wait_for_finish_clear_before_reset(
            &mut awaiting_finish_clear,
            &mut io,
            &stop,
            Duration::from_secs(1),
            &waiting_finish_clear,
        )
        .unwrap();
        assert!(ready);
        assert!(!waiting_finish_clear.load(Ordering::Acquire));
        assert!(awaiting_finish_clear.is_none());
        assert_eq!(io.finish_reads, 3);
        assert!(verify_bits(&mut io, &output_plan.expected_before_reset()).is_ok());
    }
}
