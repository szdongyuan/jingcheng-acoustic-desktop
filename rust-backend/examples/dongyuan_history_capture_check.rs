//! Opt-in WASAPI history-seed diagnostic. It compares both WAVs with the
//! received sample sequence; it does not validate a physical trigger or ADC.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use jingchen_backend::audio::{CaptureBounds, TimingQuality};
    use jingchen_backend::capture_manifest::{verify_recorded_wav_digest, CaptureManifest, LegacyMetadata, ManifestPhase, ManifestStore};
    use jingchen_backend::capture_worker::{CaptureEngine, CaptureEvent};
    use jingchen_backend::cpal_input::{enumerate, HostKind, InputConfig, InputStream, WasapiQpcValidity};
    use jingchen_backend::pretrigger_alignment::retained_candidates;
    use jingchen_backend::pretrigger_ring::{GenerationTrigger, PretriggerRing, RawPacketQpc};
    use jingchen_backend::qpc_alignment::QpcClock;
    use jingchen_backend::wav_store::{WavOutcome, WavReport};
    use std::collections::VecDeque;
    use std::fs::OpenOptions;
    use std::io::{BufWriter, Write};
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn preserve_reference(directory: &Path, samples: &[f32], reason: &str, sessions: serde_json::Value) -> Result<(), String> {
        let path = directory.join("input-reference.f32le");
        let file = OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| e.to_string())?;
        let mut writer = BufWriter::new(file);
        for sample in samples { writer.write_all(&sample.to_le_bytes()).map_err(|e| e.to_string())?; }
        writer.flush().map_err(|e| e.to_string())?;
        writer.get_ref().sync_all().map_err(|e| e.to_string())?;
        let info = serde_json::json!({"sample_rate":48_000,"channels":6,"frames":samples.len()/6,
            "encoding":"interleaved float32 little-endian","failure":reason,"sessions":sessions});
        let info_path = directory.join("input-reference.json");
        let mut info_file = OpenOptions::new().write(true).create_new(true).open(info_path).map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut info_file, &info).map_err(|e| e.to_string())?;
        info_file.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn verify_samples(report: &WavReport, bounds: CaptureBounds, source: &[f32]) -> Result<(), String> {
        if report.outcome != WavOutcome::Complete || report.error.is_some() || !report.header_durable
            || report.expected_frames != bounds.target_frames || report.received_frames != bounds.target_frames
            || report.written_frames != bounds.target_frames || report.durable_frames != bounds.target_frames {
            return Err("WAV frame/durability counts differ".into());
        }
        let begin = usize::try_from(bounds.retained_start).map_err(|e| e.to_string())?
            .checked_mul(6).ok_or("source start overflow")?;
        let end = usize::try_from(bounds.retained_end).map_err(|e| e.to_string())?
            .checked_mul(6).ok_or("source end overflow")?;
        let expected = source.get(begin..end).ok_or("reference sample range unavailable")?;
        let bytes = std::fs::read(&report.path).map_err(|e| e.to_string())?;
        if bytes.len() != 58 + expected.len() * 4 || &bytes[..4] != b"RIFF"
            || bytes[58..].chunks_exact(4).zip(expected).any(|(actual, value)| actual != value.to_le_bytes()) {
            return Err("WAV data differs from received multichannel frames".into());
        }
        Ok(())
    }

    let mut devices = enumerate(HostKind::Wasapi)?.into_iter()
        .filter(|device| device.name.to_lowercase().contains("dongyuan"));
    let device = devices.next().ok_or("Dongyuan WASAPI input not found")?;
    if devices.next().is_some() { return Err("multiple Dongyuan inputs require explicit selection".into()); }
    let config = InputConfig { host: HostKind::Wasapi, device_id: device.id, sample_rate: 48_000,
        channels: 6, channel_scales_v: vec![1.0; 6], max_callback_frames: 8192, queue_capacity: 128, dyblue: None };
    let temp = tempfile::tempdir()?;
    let directory = std::fs::canonicalize(temp.path())?;
    let mut input = InputStream::open(&config)?;
    let clock = QpcClock::new()?;
    let mut ring = PretriggerRing::new(1, 48_000, 6, 16_000, 128, 2, 4 * 1024 * 1024)
        .map_err(|error| format!("ring setup: {error:?}"))?;
    let mut engine = CaptureEngine::new(48_000, 6, 128)?;
    engine.set_stream_generation(1)?;
    engine.set_checkpoint_interval(Duration::from_millis(500))?;
    let mut reference = Vec::with_capacity(150_000 * 6);
    // Diagnostic stream-relative packet clocks. QPC is kept separately for
    // candidate calculation; separately sampled clocks are not calibrated.
    let mut packet_stream_times: VecDeque<(u64, u64, Option<f64>)> = VecDeque::with_capacity(128);
    let mut events = Vec::new();
    let mut history_id = None;
    input.start()?;
    let old = engine.request(1.5, input.monotonic_seconds(), (0..6).collect(), directory.clone())?;
    let result = (|| -> Result<(), String> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(12);
        let mut trigger = None;
        let mut marked = None;
        let mut requested_stream_seconds = None;
        loop {
            while let Some(chunk) = input.try_recv() {
                let qpc = chunk.wasapi_qpc_diagnostic().and_then(|value| {
                    (value.validity == WasapiQpcValidity::Valid).then_some(RawPacketQpc {
                        capture_nanos:value.capture_nanos, callback_nanos:value.callback_nanos,
                    })
                });
                let block = chunk.as_audio_block();
                if block.sample_start != (reference.len() / 6) as u64 { return Err("reference source gap".into()); }
                ring.push(1, block.sample_start, block.data, qpc).map_err(|e| format!("history ring: {e:?}"))?;
                let frame_count = u64::try_from(block.data.len() / 6).map_err(|e| e.to_string())?;
                let packet_end = block.sample_start.checked_add(frame_count).ok_or("packet position overflow")?;
                let capture_start = block.capture_delay_seconds
                    .filter(|delay| delay.is_finite() && *delay >= 0.0 && block.callback_monotonic_seconds.is_finite())
                    .and_then(|delay| {
                        let time = block.callback_monotonic_seconds - delay;
                        (time.is_finite() && time >= 0.0).then_some(time)
                    });
                if packet_stream_times.len() == 128 { packet_stream_times.pop_front(); }
                packet_stream_times.push_back((block.sample_start, packet_end, capture_start));
                reference.extend_from_slice(block.data);
                engine.accept(block)?;
            }
            events.extend(engine.take_events());
            if let Some(reason) = engine.failure() { return Err(reason.into()); }
            if let Some(fault) = input.fault() { return Err(format!("input fault: {fault:?}")); }
            if input.backend_faults() != 0 { return Err(format!("backend fault: 0x{:x}", input.backend_faults())); }
            if trigger.is_none() && started.elapsed() >= Duration::from_millis(400) {
                let observed = Instant::now();
                trigger = Some(GenerationTrigger { generation: 1, qpc: clock.stamp().map_err(|e| e.to_string())? });
                requested_stream_seconds = Some(input.trigger_seconds(observed)?);
                marked = Some(observed);
            }
            if history_id.is_none() && marked.is_some_and(|at| at.elapsed() >= Duration::from_millis(150)) {
                let trigger = trigger.ok_or("missing trigger")?;
                let candidate = retained_candidates(&ring, trigger, None, 500_000)
                    .map_err(|e| format!("trigger candidates: {e:?}"))?;
                let attach = candidate.unique_under_model().ok_or_else(|| format!(
                    "trigger boundary is ambiguous under the QPC model: {}..={}", candidate.earliest, candidate.latest
                ))?;
                let mut retained_packet = None;
                ring.visit_retained_packets(1, |packet| {
                    if packet.packet_start <= attach && attach < packet.packet_end {
                        retained_packet = Some((packet.packet_start, packet.packet_end));
                    }
                }).map_err(|e| format!("packet enumeration: {e:?}"))?;
                let (packet_start, packet_end) = retained_packet.ok_or("candidate packet not retained")?;
                let capture_start = packet_stream_times.iter().find_map(|&(start, end, time)| {
                    (start == packet_start && end == packet_end).then_some(time).flatten()
                }).ok_or("candidate packet lacks a usable stream-relative capture time")?;
                let attach_seconds = capture_start + (attach - packet_start) as f64 / 48_000.0;
                if !attach_seconds.is_finite() { return Err("invalid stream-relative attachment time".into()); }
                let start = attach.checked_add(2_400).ok_or("warmup overflow")?;
                let end = start.checked_add(48_000).ok_or("window overflow")?;
                let cursor = ring.retained_range().ok_or("missing history")?.end;
                let history_end = end.min(cursor).max(start);
                let pin = if history_end > start {
                    Some(ring.pin(1, start..history_end).map_err(|e| format!("history pin: {e:?}"))?)
                } else { None };
                let bounds = CaptureBounds { requested_monotonic_seconds: requested_stream_seconds.ok_or("missing stream-relative trigger time")?,
                    attach_sample:attach, attach_monotonic_seconds:attach_seconds,
                    timing_quality:TimingQuality::UnverifiedCaptureClock, warmup_frames:2_400,
                    target_frames:48_000, retained_start:start, retained_end:end };
                let manifest = CaptureManifest::new("probe-history-run".into(), "probe-history".into(),
                    directory.join("HISTORY.WAV"), 48_000, (0..6).collect(), 48_000,
                    LegacyMetadata { product_model:"probe".into(), record_date:"2026-11-16T20:00:00+08:00".into(), barcode:None, analyse_config:None },
                    serde_json::json!({}), serde_json::json!({}), serde_json::json!({})).map_err(|e| e.to_string())?;
                history_id = Some(engine.request_journaled_history(bounds, (0..6).collect(), directory.clone(), manifest, &mut ring, 1, pin)?);
            }
            if history_id.is_some() && engine.all_received() { break; }
            if Instant::now() >= deadline { return Err("timed out waiting for both windows".into()); }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    })();

    let stopped = input.stop(Duration::from_secs(5));
    let mut drain_error = None;
    while let Some(chunk) = input.try_recv() {
        let block = chunk.as_audio_block();
        if block.sample_start != (reference.len() / 6) as u64 { drain_error = Some("gap while draining input".to_string()); break; }
        reference.extend_from_slice(block.data);
        if let Err(error) = engine.accept(block) { drain_error = Some(error); break; }
    }
    let clean = result.is_ok() && drain_error.is_none() && stopped.clean();
    engine.finish(clean);
    let shutdown = engine.shutdown(Duration::from_secs(10));
    events.extend(shutdown.events);
    let verification = (|| -> Result<(), String> {
        result?;
        if let Some(error) = drain_error { return Err(error); }
        if !stopped.clean() || !shutdown.writers_settled { return Err("source or writers did not settle cleanly".into()); }
        let history = history_id.ok_or("historical window was not started")?;
        let old_bounds = engine.snapshot(old)?.bounds.ok_or("old window has no bounds")?;
        let history_bounds = engine.snapshot(history)?.bounds.ok_or("historical window has no bounds")?;
        let mut old_report = None;
        let mut history_report = None;
        let mut manifest_path = None;
        for event in events {
            match event {
                CaptureEvent::AudioDurable { id, report } | CaptureEvent::AudioDurableEarly { id, report } if id == old => old_report = Some(report),
                CaptureEvent::JournaledDurable { id, report, manifest_path:path, .. } if id == history => { history_report = Some(report); manifest_path = Some(path); }
                CaptureEvent::SourceFailed { reason } => return Err(reason),
                CaptureEvent::StoreFailed { error, .. } => return Err(error.to_string()),
                CaptureEvent::Partial { .. } | CaptureEvent::JournaledPartial { .. } => return Err("window was partial".into()),
                _ => {}
            }
        }
        verify_samples(&old_report.ok_or("old WAV did not finish")?, old_bounds, &reference)?;
        verify_samples(&history_report.ok_or("historical WAV did not finish")?, history_bounds, &reference)?;
        let journal = ManifestStore::open(&manifest_path.ok_or("historical manifest missing")?).map_err(|e| e.to_string())?;
        let timing = journal.snapshot().timing.ok_or("history timing missing")?;
        if journal.snapshot().phase != ManifestPhase::AudioDurable || timing.approved
            || timing.bounds.timing_quality != TimingQuality::UnverifiedCaptureClock {
            return Err("history journal incorrectly claims a verified trigger".into());
        }
        verify_recorded_wav_digest(journal.snapshot()).map_err(|e| e.to_string())?;
        println!("HISTORY_CAPTURE old_frames={} history_frames={} source_match=true digest_match=true physical_alignment=unverified",
            old_bounds.target_frames, history_bounds.target_frames);
        Ok(())
    })();
    if let Err(error) = verification {
        let sessions = serde_json::json!({"existing":engine.snapshot(old).ok(),
            "historical":history_id.and_then(|id| engine.snapshot(id).ok())});
        let recovery = preserve_reference(&directory, &reference, &error, sessions);
        let retained = temp.keep();
        return Err(std::io::Error::other(format!("{error}; files retained in {}; reference recovery={recovery:?}", retained.display())).into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() { eprintln!("This check requires Windows WASAPI."); }
