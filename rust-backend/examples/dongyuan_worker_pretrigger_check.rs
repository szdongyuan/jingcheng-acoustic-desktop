//! Explicit, opt-in WASAPI diagnostic for the library-only pretrigger worker.
//! The two files are compared by their shared source-frame coordinates. This
//! does not validate the physical PLC event, ADC clock, or microphone signal.
//! Files are kept in a new temporary directory even on errors or panic.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use jingchen_backend::audio::{CaptureBounds, CaptureId, TimingQuality};
    use jingchen_backend::capture_manifest::{verify_recorded_wav_digest, CaptureManifest, LegacyMetadata, ManifestPhase, ManifestStore};
    use jingchen_backend::capture_worker::{CaptureEvent, CpalCaptureWorker, PretriggerError, PretriggerOptions, PretriggerRequest};
    use jingchen_backend::cpal_input::{enumerate, HostKind, InputConfig};
    use jingchen_backend::pretrigger_ring::GenerationTrigger;
    use jingchen_backend::qpc_alignment::QpcClock;
    use jingchen_backend::wav_store::{WavOutcome, WavReport};
    use std::io::{BufWriter, Write};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const RATE: u32 = 48_000;
    const CHANNELS: u16 = 6;
    const LONG_FRAMES: u64 = 3 * RATE as u64;
    const HISTORY_FRAMES: u64 = RATE as u64;
    const GENERATION: u64 = 1; // Diagnostic process only; not a persistent allocator.

    fn manifest(directory: &Path, run: &str, audio: &str, frames: u64) -> Result<CaptureManifest, String> {
        CaptureManifest::new(run.into(), audio.into(), directory.join(format!("{audio}.wav")),
            RATE, (0..CHANNELS).collect(), frames,
            LegacyMetadata { product_model:"worker-pretrigger-diagnostic".into(),
                record_date:"2026-11-16T00:00:00+08:00".into(), barcode:None, analyse_config:None },
            serde_json::json!({}), serde_json::json!({}), serde_json::json!({}))
            .map_err(|error| error.to_string())
    }

    fn track(worker: &mut CpalCaptureWorker, events: &mut Vec<CaptureEvent>) -> Result<(), String> {
        let mut failure = None;
        for event in worker.pump() {
            match &event {
                CaptureEvent::SourceFailed { reason } => failure = Some(format!("input failed: {reason}")),
                CaptureEvent::StoreFailed { error, .. } => failure = Some(format!("writer failed: {error}")),
                CaptureEvent::Partial { id, .. } | CaptureEvent::JournaledPartial { id, .. } => {
                    failure = Some(format!("session {id} became partial"));
                }
                _ => {}
            }
            if events.len() >= 10_000 { return Err("diagnostic event limit exceeded".into()); }
            events.push(event);
        }
        failure.map_or(Ok(()), Err)
    }

    fn pump_for(worker: &mut CpalCaptureWorker, events: &mut Vec<CaptureEvent>, duration: Duration) -> Result<(), String> {
        let start = Instant::now();
        while start.elapsed() < duration {
            track(worker, events)?;
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    fn report_for(events: &[CaptureEvent], id: CaptureId) -> Option<(&WavReport, &PathBuf)> {
        events.iter().find_map(|event| match event {
            CaptureEvent::JournaledDurable { id:current, report, manifest_path, .. } if *current == id => Some((report, manifest_path)),
            _ => None,
        })
    }

    fn verify_wav(report: &WavReport, journal_path: &Path, expected: u64, history: bool) -> Result<(Vec<u8>, String), String> {
        if report.outcome != WavOutcome::Complete || report.error.is_some() || !report.header_durable
            || report.expected_frames != expected || report.received_frames != expected
            || report.written_frames != expected || report.durable_frames != expected {
            return Err(format!("WAV frame or sync counts differ: {report:?}"));
        }
        let journal = ManifestStore::open(journal_path).map_err(|error| error.to_string())?;
        let saved = journal.snapshot();
        if saved.phase != ManifestPhase::AudioDurable || saved.durable_frames != expected {
            return Err("journal did not commit the same complete audio prefix".into());
        }
        if history && saved.timing.as_ref().is_none_or(|timing| timing.approved
            || timing.bounds.timing_quality != TimingQuality::UnverifiedCaptureClock) {
            return Err("historical trigger timing was incorrectly approved".into());
        }
        verify_recorded_wav_digest(saved).map_err(|error| error.to_string())?;
        let digest = saved.payload_digest.ok_or("journal digest missing")?;
        let digest_hex: String = digest.sha256.iter().map(|byte| format!("{byte:02x}")).collect();
        let wav = std::fs::read(&report.path).map_err(|error| error.to_string())?;
        let expected_bytes = expected.checked_mul(u64::from(CHANNELS)).and_then(|n| n.checked_mul(4))
            .and_then(|n| n.checked_add(58)).ok_or("WAV size overflow")?;
        if wav.len() as u64 != expected_bytes || wav.len() < 58 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE"
            || u16::from_le_bytes(wav[22..24].try_into().unwrap()) != CHANNELS
            || u32::from_le_bytes(wav[24..28].try_into().unwrap()) != RATE {
            return Err("WAV format, channel count, rate or byte length differs".into());
        }
        Ok((wav, digest_hex))
    }

    fn compare_overlap(left: &[u8], left_bounds: CaptureBounds, right: &[u8], right_bounds: CaptureBounds) -> Result<u64, String> {
        let begin = left_bounds.retained_start.max(right_bounds.retained_start);
        let end = left_bounds.retained_end.min(right_bounds.retained_end);
        let frames = end.checked_sub(begin).ok_or("windows do not overlap")?;
        if frames < u64::from(RATE / 2) { return Err("overlap is shorter than half a second".into()); }
        let bytes_per_frame = usize::from(CHANNELS) * 4;
        let slice = |bytes: &[u8], start: u64| -> Result<std::ops::Range<usize>, String> {
            let offset = usize::try_from(begin.checked_sub(start).ok_or("overlap offset underflow")?)
                .ok().and_then(|n| n.checked_mul(bytes_per_frame)).and_then(|n| n.checked_add(58))
                .ok_or("overlap offset overflow")?;
            let length = usize::try_from(frames).ok().and_then(|n| n.checked_mul(bytes_per_frame))
                .ok_or("overlap length overflow")?;
            let finish = offset.checked_add(length).filter(|end| *end <= bytes.len()).ok_or("overlap exceeds WAV")?;
            Ok(offset..finish)
        };
        let left_range = slice(left, left_bounds.retained_start)?;
        let right_range = slice(right, right_bounds.retained_start)?;
        if left[left_range] != right[right_range] { return Err("shared source-frame bytes differ between WAVs".into()); }
        Ok(frames)
    }

    fn save_bytes(directory: &Path, name: &str, samples: &[f32]) -> Result<(), String> {
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(directory.join(name))
            .map_err(|error| error.to_string())?;
        let mut output = BufWriter::new(file);
        for sample in samples { output.write_all(&sample.to_le_bytes()).map_err(|error| error.to_string())?; }
        output.flush().map_err(|error| error.to_string())?;
        output.get_ref().sync_all().map_err(|error| error.to_string())
    }

    fn save_text(directory: &Path, name: &str, content: &str) -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(directory.join(name))
            .map_err(|error| error.to_string())?;
        file.write_all(content.as_bytes()).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())
    }

    // Snapshot the earliest held raw block and any pinned prefix after the
    // source has stopped. No acknowledgment is made; subsequent queued data
    // may still exist, so this is not a complete recovery protocol.
    fn preserve_held(worker: &mut CpalCaptureWorker, directory: &Path) -> Result<String, String> {
        if !worker.source_recovery_ready() { return Err("source has not quiesced; in-memory recovery unavailable".into()); }
        let mut notes = String::new();
        if let Some(raw) = worker.unknown_input_recovery()? {
            save_bytes(directory, "unknown-input.f32le", raw.samples)?;
            notes.push_str(&format!("unknown-input.f32le start={} frames={} generation={:?} channels={} state={:?} callback_bits={} delay_bits={:?} qpc={:?}\n",
                raw.sample_start, raw.frames, raw.stream_generation, raw.channels, raw.engine_commit_state,
                raw.callback_monotonic_seconds.to_bits(), raw.capture_delay_seconds.map(f64::to_bits), raw.wasapi_qpc));
            notes.push_str(&format!("unknown owners (diagnostic only): {:#?}\n", worker.unknown_input_recovery_metadata()?));
        } else if let Some(raw) = worker.committed_input_recovery()? {
            save_bytes(directory, "committed-input.f32le", raw.samples)?;
            notes.push_str(&format!("committed-input.f32le start={} frames={} generation={:?} channels={} state={:?} callback_bits={} delay_bits={:?} qpc={:?}\n",
                raw.sample_start, raw.frames, raw.stream_generation, raw.channels, raw.engine_commit_state,
                raw.callback_monotonic_seconds.to_bits(), raw.capture_delay_seconds.map(f64::to_bits), raw.wasapi_qpc));
            notes.push_str(&format!("committed owners: {:#?}\n", worker.committed_input_recovery_metadata()?));
        } else if let Some(raw) = worker.raw_input_peek()? {
            save_bytes(directory, "uncommitted-input.f32le", raw.samples)?;
            notes.push_str(&format!("uncommitted-input.f32le start={} frames={} generation={:?} channels={} state={:?} callback_bits={} delay_bits={:?} qpc={:?}\n",
                raw.sample_start, raw.frames, raw.stream_generation, raw.channels, raw.engine_commit_state,
                raw.callback_monotonic_seconds.to_bits(), raw.capture_delay_seconds.map(f64::to_bits), raw.wasapi_qpc));
            notes.push_str(&format!("uncommitted owners: {:#?}\n", worker.raw_input_peek_metadata()?));
        }
        let pin = worker.pretrigger_pin_recovery()?.map(|pin| {
            let request = pin.request;
            (pin.frames, request.channels.len(), format!("bounds={:?} generation={} qpc_ticks={} qpc_frequency={} request={request:#?} capture_id={:?}",
                pin.bounds, request.trigger.generation, request.trigger.qpc.ticks(), request.trigger.qpc.frequency_hz(), pin.capture_id))
        });
        if let Some((frames, channels, description)) = pin {
            let count = usize::try_from(frames).ok().and_then(|frames| frames.checked_mul(channels))
                .ok_or("pinned recovery size overflow")?;
            let mut samples = Vec::new();
            samples.try_reserve_exact(count).map_err(|_| "cannot allocate pinned recovery copy")?;
            samples.resize(count, 0.0);
            worker.copy_pretrigger_pin_recovery(&mut samples)?;
            save_bytes(directory, "pinned-history.f32le", &samples)?;
            notes.push_str(&format!("pinned-history.f32le {description}\n"));
        }
        if let Some(orphan) = worker.orphaned_pretrigger_history()? {
            notes.push_str(&format!("orphaned history held only in worker memory: {}..{} reason={} request={:#?}\n",
                orphan.start, orphan.end, orphan.reason, orphan.request));
        }
        notes.push_str("No recovery was acknowledged. More queued blocks or session ledgers may remain in memory.\n");
        Ok(notes)
    }

    fn diagnose_failure(worker: &mut CpalCaptureWorker, directory: &Path, error: &str,
        events: &[CaptureEvent], quiescent: Option<bool>, settled: bool) -> String {
        if quiescent != Some(true) {
            return format!("{error}; callbacks did not quiesce; in-memory data could not be safely inspected");
        }
        let inventory = worker.recovery_inventory().map(|value| format!("{value:#?}"));
        let held = preserve_held(worker, directory);
        let notes = format!("error={error}\nquiescent={quiescent:?} settled={settled}\ninventory={inventory:?}\nheld={held:?}\nevents={events:#?}\n");
        let saved = save_text(directory, "failure-diagnostic.txt", &notes);
        format!("{error}; shutdown quiescent={quiescent:?}, settled={settled}, diagnostic={saved:?}")
    }

    fn run(directory: &Path, reject_ambiguity: bool) -> Result<(), String> {
        let mut devices = enumerate(HostKind::Wasapi)?.into_iter()
            .filter(|device| device.name.to_lowercase().contains("dongyuan"));
        let device = devices.next().ok_or("Dongyuan WASAPI input not found")?;
        if devices.next().is_some() { return Err("multiple Dongyuan inputs require explicit selection".into()); }
        if !device.formats.iter().any(|format| format.channels == CHANNELS
            && format.min_sample_rate <= RATE && format.max_sample_rate >= RATE) {
            return Err("Dongyuan does not expose six channels at 48 kHz".into());
        }
        println!("HOST WASAPI | {} | {} Hz | {} channels", device.name, RATE, CHANNELS);
        let config = InputConfig { host:HostKind::Wasapi, device_id:device.id, sample_rate:RATE,
            channels:CHANNELS, channel_scales_v: vec![1.0; usize::from(CHANNELS)], max_callback_frames:8192, queue_capacity:128, dyblue:None };
        let mut worker = CpalCaptureWorker::open(&config, 128)?;
        worker.set_stream_generation(GENERATION)?;
        worker.set_keep_stream_open(true)?;
        worker.enable_pretrigger(PretriggerOptions { capacity_frames:96_000, max_packets:512, max_pins:4,
            memory_limit_bytes:16 * 1024 * 1024, max_remembered_requests:4 })?;
        worker.set_checkpoint_interval(Duration::from_millis(500))?;
        let clock = QpcClock::new().map_err(|error| error.to_string())?;
        let mut events = Vec::new();
        let mut long_id = None;
        let mut history_id = None;
        let mut requested = None;
        let mut submitted = None;
        let mut rejected_candidates = None;

        let capture = (|| -> Result<(), String> {
            worker.start()?;
            pump_for(&mut worker, &mut events, Duration::from_millis(600))?;
            let long_trigger = Instant::now();
            long_id = Some(worker.request_journaled_at(3.0, (0..usize::from(CHANNELS)).collect(),
                directory.into(), long_trigger, manifest(directory, "worker-long-run", "worker-long", LONG_FRAMES)?)?);
            pump_for(&mut worker, &mut events, Duration::from_millis(550))?;
            let observed_at = Instant::now();
            let trigger = GenerationTrigger { generation:GENERATION, qpc:clock.stamp().map_err(|error| error.to_string())? };
            requested = Some(observed_at);
            pump_for(&mut worker, &mut events, Duration::from_millis(180))?;
            let assumed_errors = reject_ambiguity.then_some(jingchen_backend::qpc_alignment::AssumedErrorBounds {
                trigger_ns:10_000_000, capture_ns:0,
            });
            let request = PretriggerRequest { trigger, observed_at, assumed_errors, max_adjacent_error_ns:500_000,
                duration_seconds:1.0, channels:(0..usize::from(CHANNELS)).collect(), directory:directory.into(),
                manifest:manifest(directory, "worker-history-run", "worker-history", HISTORY_FRAMES)? };
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match worker.request_pretrigger_journaled(request.clone()) {
                    Ok(accepted) if !reject_ambiguity => { history_id = Some(accepted.id); submitted = Some(Instant::now()); break; }
                    Ok(accepted) => return Err(format!("deliberately ambiguous request was unexpectedly accepted as {}", accepted.id)),
                    Err(PretriggerError::Ambiguous { earliest, latest }) if reject_ambiguity && earliest < latest => {
                        rejected_candidates = Some((earliest, latest));
                        submitted = Some(Instant::now());
                        break;
                    }
                    Err(PretriggerError::NeedMoreAudio) if Instant::now() < deadline => {
                        track(&mut worker, &mut events)?;
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => return Err(format!("historical request was not safely admitted: {error:?}")),
                }
            }
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                track(&mut worker, &mut events)?;
                if report_for(&events, long_id.unwrap()).is_some()
                    && (reject_ambiguity || history_id.is_some_and(|id| report_for(&events, id).is_some())) {
                    return Ok(());
                }
                if Instant::now() >= deadline { return Err("timed out waiting for synchronized WAVs".into()); }
                std::thread::sleep(Duration::from_millis(2));
            }
        })();

        // Always request a bounded stop even after an error. A false settled
        // result is explicitly incomplete; this prototype has no public
        // receipt-validated acknowledgement for held in-memory recovery.
        let shutdown = worker.shutdown(Duration::from_secs(10));
        events.extend(shutdown.events);
        let problem = capture.err().or_else(|| {
            (shutdown.source_quiescent != Some(true) || !shutdown.writers_settled)
                .then_some("source or writers did not settle".to_owned())
        }).or_else(|| {
            events.iter().any(|event| matches!(event, CaptureEvent::SourceFailed { .. } | CaptureEvent::StoreFailed { .. }
                | CaptureEvent::Partial { .. } | CaptureEvent::JournaledPartial { .. }))
                .then_some("fault or partial recording appeared during shutdown".to_owned())
        });
        if let Some(error) = problem {
            return Err(diagnose_failure(&mut worker, directory, &error, &events, shutdown.source_quiescent, shutdown.writers_settled));
        }
        let verification = (|| -> Result<(), String> {
            let long_id = long_id.ok_or("long session missing")?;
            let (long, long_journal) = report_for(&events, long_id).ok_or("long durable event missing")?;
            let (long_bytes, long_digest) = verify_wav(long, long_journal, LONG_FRAMES, false)?;
            let delay = submitted.ok_or("submission time missing")?.duration_since(requested.ok_or("trigger time missing")?);
            println!("LONG target={} received={} written={} durable={} sha256={}", LONG_FRAMES,
                long.received_frames, long.written_frames, long.durable_frames, long_digest);
            if reject_ambiguity {
                let (earliest, latest) = rejected_candidates.ok_or("ambiguous request was not rejected")?;
                if history_id.is_some() || directory.join("worker-history.wav").exists()
                    || directory.join("worker-history.capture.json").exists() {
                    return Err("rejected ambiguous request created a history session or file".into());
                }
                println!("REJECTED_AMBIGUOUS candidates={}..={} command_delay_ms={} model_trigger_bound_ms=10 physical_error=unverified existing_window_complete=true",
                    earliest, latest, delay.as_millis());
                return Ok(());
            }
            let history_id = history_id.ok_or("historical session missing")?;
            let long_bounds = worker.snapshot(long_id)?.bounds.ok_or("long timing missing")?;
            let history_bounds = worker.snapshot(history_id)?.bounds.ok_or("history timing missing")?;
            let (history, history_journal) = report_for(&events, history_id).ok_or("history durable event missing")?;
            let (history_bytes, history_digest) = verify_wav(history, history_journal, HISTORY_FRAMES, true)?;
            let overlap = compare_overlap(&long_bytes, long_bounds, &history_bytes, history_bounds)?;
            println!("HISTORY target={} received={} written={} durable={} sha256={}", HISTORY_FRAMES,
                history.received_frames, history.written_frames, history.durable_frames, history_digest);
            println!("OVERLAP frames={} shared_bytes_equal=true command_delay_ms={} history_timing={:?} physical_timing=unverified",
                overlap, delay.as_millis(), history_bounds.timing_quality);
            Ok(())
        })();
        verification.map_err(|error| diagnose_failure(&mut worker, directory, &error, &events,
            shutdown.source_quiescent, shutdown.writers_settled))
    }

    // Keep the directory immediately: a panic cannot cause TempDir cleanup.
    let mut arguments = std::env::args_os().skip(1);
    let reject_ambiguity = match arguments.next() {
        None => false,
        Some(value) if value == "--reject-ambiguity" => true,
        Some(_) => return Err(std::io::Error::other("usage: dongyuan_worker_pretrigger_check [--reject-ambiguity]").into()),
    };
    if arguments.next().is_some() {
        return Err(std::io::Error::other("usage: dongyuan_worker_pretrigger_check [--reject-ambiguity]").into());
    }
    let directory = tempfile::tempdir()?.keep();
    println!("DIAGNOSTIC FILES RETAINED: {}", directory.display());
    run(&directory, reject_ambiguity).map_err(|error| std::io::Error::other(format!("{error}; files retained in {}", directory.display())).into())
}

#[cfg(not(windows))]
fn main() { eprintln!("This check requires Windows WASAPI."); }
