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
    AttemptStatus, EffectKind, PlcEffectIntent, PlcEffectJournal, PlcEndpoint, WriteObservation,
};
use crate::develop_plc_feedback::{
    execute_feedback, feedback_fingerprints, FeedbackError, FeedbackOutcome, FeedbackWitness,
    VerificationPoint,
};
use crate::develop_plc_output_plan::{ExpectedBit, S7Write};
use crate::develop_plc_result;
use crate::develop_plc_standby::Standby;
use crate::develop_plc_trigger_input::ObservedWorkorder;
use crate::develop_resident_actor::{ResidentSource, MAX_RECORDINGS};
use crate::develop_station_plan::{
    StationOutput, StationPlan, StationPlanSet, StationRunPlan, StationSelection,
};
use crate::develop_station_worker::{StationError, StationObservation, StationWorker};
use crate::develop_stream_generation;
use crate::plc_transport::PlcTransport;
use crate::runtime_resources::{Lease, RuntimeResources, Work};
use jingchen_backend::develop_goldens::DevelopGoldens;
use jingchen_backend::plc_trigger::{
    DetectedTrigger, Observation, ResetOutcome, Resolution, Submission,
};
use jingchen_backend::wav_validation::WavEncoding;
use serde_json::Value;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    Arc, OnceLock,
};
use std::thread;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, (&'static str, String)>;

pub(crate) struct PreparedArm {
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
}

pub(crate) struct ActiveArm {
    session: u64,
    resources: Arc<RuntimeResources>,
    offers: Receiver<StationOffer>,
    stations: Vec<(i64, StationWorker)>,
    _devices: Arc<Lease>,
}

struct StationOffer {
    recording: PlcRecordingRequest,
    completion: Option<SyncSender<StationCompletion>>,
    workorder: Arc<OnceLock<ObservedWorkorder>>,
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
        CaptureStore::new(&data.join("run_v2.db")).check_encoding(WavEncoding::Pcm)?;
        let connection = database::open_configuration(configuration, true)
            .map_err(|detail| ("CONFIG_SNAPSHOT_ERROR", detail))?;
        let plans = StationPlanSet::load(
            &connection,
            &data.join("develop_cpal_bindings.db"),
            selection,
        )?;
        drop(connection);
        validate(&plans)?;
        let mut prepared = Vec::with_capacity(plans.stations().len());
        for station in plans.into_stations() {
            if canceled.load(Ordering::Acquire) {
                return Err(("FACTORY_CANCELED", "工位准备已取消".into()));
            }
            let input = input_config(station.binding())?;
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
            prepared.push((station, input, feedback, goldens, golden_references));
        }
        let fleet = resources.resident_sources();
        let mut stations = Vec::with_capacity(prepared.len());
        for (station, input, feedback, goldens, golden_references) in prepared {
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
                feedback: mut journal,
                goldens,
                golden_references,
            } = station;
            let observer = source.cursor_observer()?;
            let marker = source.active_generation();
            let offer = offers.clone();
            let devices = Arc::clone(&self._devices);
            let effect_resources = Arc::clone(&self.resources);
            let worker = StationWorker::spawn(
                plc,
                generation,
                marker,
                closing,
                Arc::clone(&start),
                move |io, reader, start, stop| {
                    let _devices = &devices;
                    let _goldens = &goldens;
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
                    let checkpoint = Arc::new(OnceLock::new());
                    let request = PlcRecordingRequest {
                        station: Arc::clone(&plan),
                        source: Arc::clone(&source),
                        trigger,
                        ticket,
                        workorder,
                        checkpoint: Arc::clone(&checkpoint),
                        golden_references: golden_references.clone(),
                    };
                    let admission = reader
                        .tracker_mut()
                        .submit(trigger.id, |_| {
                            match offer.try_send(StationOffer {
                                recording: request,
                                completion: journal.is_some().then_some(completion),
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
                    let observed = reader
                        .read_workorder(io, trigger.id)
                        .map_err(|detail| ("CAPTURE_PLC_WORKORDER", detail));
                    let resolved = observed.and_then(|observed| {
                        plan.with_workorder(reader, &start, &observed, audio_generation)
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
                    if let (Some(journal), Some(output)) = (journal.as_mut(), plan.output()) {
                        let Some(checkpoint) = wait_for_checkpoint(&checkpoint, stop)? else {
                            return Ok(());
                        };
                        if !checkpoint.matches(plan.plc().plc_id, trigger) {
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
                        let mut detail = None;
                        let reset = reader
                            .tracker_mut()
                            .try_reset(trigger.id, || {
                                match send_reset(journal, io, output, checkpoint, trigger, stop) {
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
                        reader.tracker_mut().confirm_reset_low(trigger.id).map_err(|error| {
                            StationError::Fault(format!("无法登记 PLC 启动位复位 ({error:?})"))
                        })?;
                        if let Some(final_plan) = final_plan {
                            await_result(
                                journal,
                                io,
                                output,
                                &final_plan,
                                checkpoint,
                                final_result,
                                stop,
                                &effect_resources,
                            )?;
                        }
                    }
                    Ok(())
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

fn await_result<T: PlcTransport>(
    journal: &mut PlcEffectJournal,
    io: &mut T,
    output: &StationOutput,
    station: &StationRunPlan,
    checkpoint: &PlcCaptureCheckpoint,
    receiver: Receiver<StationCompletion>,
    stop: &Arc<AtomicBool>,
    resources: &RuntimeResources,
) -> std::result::Result<(), StationError> {
    let completion = loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(completion) => break completion,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(StationError::Fault(
                    "等待 PLC 结果时分析调度通道已关闭".into(),
                ))
            }
        }
    };
    let result = confirm_result(
        journal,
        io,
        output,
        station,
        checkpoint,
        &completion,
        stop,
        resources,
    );
    let receipt = result.as_ref().map(|_| ()).map_err(|error| match error {
        StationError::Disconnected(detail) | StationError::Fault(detail) => detail.clone(),
    });
    let _ = completion.receipt.try_send(receipt);
    result?;

    let finish = output.plan().expected_after_completion()[0];
    while !stop.load(Ordering::Acquire) {
        let bytes = io
            .read_bytes(finish.db, finish.byte, 1)
            .map_err(StationError::Disconnected)?;
        match bytes.as_slice() {
            [value] if *value & (1 << finish.bit) == 0 => return Ok(()),
            [_] => thread::park_timeout(Duration::from_millis(50)),
            _ => {
                return Err(StationError::Disconnected(
                    "PLC 完成位读回长度不一致".into(),
                ))
            }
        }
    }
    Ok(())
}

fn confirm_result<T: PlcTransport>(
    journal: &mut PlcEffectJournal,
    io: &mut T,
    output: &StationOutput,
    station: &StationRunPlan,
    checkpoint: &PlcCaptureCheckpoint,
    completion: &StationCompletion,
    stop: &Arc<AtomicBool>,
    resources: &RuntimeResources,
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
    let run_db = database::configured_base_directory()
        .join("data")
        .join("run_v2.db");
    let stop_signal = Arc::clone(stop);
    let canceled = move || stop_signal.load(Ordering::Acquire);
    let verified = develop_plc_result::resolve(
        &run_db,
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
                verify_bits(io, &plan.expected_after_reset())?;
                verified
                    .revalidate(canceled.clone())
                    .map_err(|(_, detail)| detail)
            }
            VerificationPoint::AfterReadback => {
                verify_bits(io, &plan.expected_after_completion())?;
                verify_bits(io, &plan.expected_after_reset()[..1])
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
    checkpoint: &PlcCaptureCheckpoint,
    trigger: DetectedTrigger,
    stop: &AtomicBool,
) -> std::result::Result<(), String> {
    let plan = output.plan();
    let writes = plan.reset_writes();
    let intent = reset_intent(output, checkpoint, trigger, &writes)?;
    let regenerated = plan.reset_writes();
    let witness = FeedbackWitness {
        endpoint: plc_endpoint(output),
        kind: EffectKind::Reset,
        trigger,
        run_id: checkpoint.run_id(),
        protocol_revision: output.revision(),
        source_evidence_sha256: checkpoint.source_evidence(),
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
                plan.check_string_headers(io)?;
                verify_bits(io, &plan.expected_before_reset())
            }
            VerificationPoint::AfterReadback => verify_bits(io, &plan.expected_after_reset()),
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
    let AttemptStatus { observation, .. } = match result {
        Ok(
            FeedbackOutcome::Existing(status)
            | FeedbackOutcome::Attempted {
                status,
                problem: None,
            },
        ) => status,
        Ok(FeedbackOutcome::Attempted {
            problem: Some(problem),
            ..
        }) => return Err(format!("PLC 写入结果待核对 ({problem:?})")),
        Err(FeedbackError::ReceiptPending { completed, error }) => {
            journal.record(&completed).map_err(|retry| {
                format!("PLC 写入已结束，持久回执待核对。原登记 {error}，再次核对 {retry}")
            })?
        }
        Err(FeedbackError::Journal(error)) => return Err(error.to_string()),
        Err(error) => return Err(format!("PLC 写入凭据未确认 ({error:?})")),
    };
    if matches!(observation, WriteObservation::ConfirmedReadback(_)) {
        Ok(())
    } else {
        Err("PLC 写入没有完整读回确认".into())
    }
}

fn reset_intent(
    output: &StationOutput,
    checkpoint: &PlcCaptureCheckpoint,
    trigger: DetectedTrigger,
    writes: &[S7Write],
) -> std::result::Result<PlcEffectIntent, String> {
    effect_intent(
        output,
        EffectKind::Reset,
        checkpoint.run_id(),
        trigger,
        checkpoint.source_evidence(),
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

impl ActiveArm {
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
        let mut recorder = ManualRecorder::new(resources.resident_sources());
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
                    reset_intent(output, checkpoint, *event, &output.plan().reset_writes())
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
}
