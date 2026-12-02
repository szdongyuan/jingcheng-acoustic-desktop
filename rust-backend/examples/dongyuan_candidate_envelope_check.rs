//! Explicit, opt-in WASAPI diagnostic for model-conditional v2 envelopes.
//! A deliberately injected +/-10ms model assumption is not a measurement of
//! PLC, ADC, or microphone timing. The two WAVs are compared over their shared
//! source-frame coordinates. Files remain in a new directory on error/panic.

#[cfg(windows)]
fn compare_jcev_chunk(
    page: &jingchen_backend::candidate_evidence_store::PageDescriptor,
    offset: u64,
    bytes: &[u8],
    ring_range: &std::ops::Range<u64>,
    channels: u16,
    scratch: &mut [f32],
    compared: &mut u64,
    mut copy: impl FnMut(std::ops::Range<u64>, &mut [f32]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use jingchen_backend::candidate_evidence_store::PageKind;
    if channels == 0
        || page.kind != PageKind::Ring
        || page.channels.iter().copied().ne(0..channels)
        || bytes.is_empty()
        || bytes.len() > 16 * 1024
        || bytes.len() % 4 != 0
        || page.range.start.0 < ring_range.start
        || page.range.end.0 > ring_range.end
    {
        return Err(std::io::Error::other("unexpected JCEV page layout"));
    }
    let start = page
        .range
        .start
        .0
        .checked_sub(ring_range.start)
        .and_then(|frames| frames.checked_mul(u64::from(channels)))
        .and_then(|samples| samples.checked_add(offset))
        .ok_or_else(|| std::io::Error::other("JCEV comparison offset overflow"))?;
    if start != *compared {
        return Err(std::io::Error::other("JCEV pages are not contiguous"));
    }
    let values = bytes.len() / 4;
    let within_frame = (offset % u64::from(channels)) as usize;
    let scratch_len = within_frame
        .checked_add(values)
        .and_then(|n| n.checked_add(usize::from(channels) - 1))
        .map(|n| (n / usize::from(channels)) * usize::from(channels))
        .filter(|n| *n <= scratch.len())
        .ok_or_else(|| std::io::Error::other("JCEV scratch bounds exceeded"))?;
    let frame_start = page
        .range
        .start
        .0
        .checked_add(offset / u64::from(channels))
        .ok_or_else(|| std::io::Error::other("JCEV frame offset overflow"))?;
    let frame_end = frame_start
        .checked_add((scratch_len / usize::from(channels)) as u64)
        .filter(|end| *end <= page.range.end.0)
        .ok_or_else(|| std::io::Error::other("JCEV page exceeds stopped ring"))?;
    copy(frame_start..frame_end, &mut scratch[..scratch_len])?;
    for (bytes, expected) in bytes
        .chunks_exact(4)
        .zip(&scratch[within_frame..within_frame + values])
    {
        if u32::from_le_bytes(bytes.try_into().unwrap()) != expected.to_bits() {
            return Err(std::io::Error::other(
                "JCEV samples differ from stopped ring",
            ));
        }
    }
    *compared = compared
        .checked_add(values as u64)
        .ok_or_else(|| std::io::Error::other("JCEV comparison count overflow"))?;
    Ok(())
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use jingchen_backend::anchored_wav::AnchoredDirectory;
    use jingchen_backend::audio::{CaptureBounds, CaptureId};
    use jingchen_backend::candidate_evidence_adapter::{
        persist_diagnostic_ring, plan_diagnostic_ring,
    };
    use jingchen_backend::candidate_evidence_store::{
        AdmissionState, EvidencePresence, EvidenceValue,
    };
    use jingchen_backend::capture_manifest::{
        verify_recorded_wav_digest, CaptureManifest, LegacyMetadata, ManifestPhase, ManifestStore,
    };
    use jingchen_backend::capture_worker::{
        CandidateEvidenceOutcome, CaptureEvent, CpalCaptureWorker, PreparedEnvelopeError,
        PreparedEnvelopeStatus, PretriggerError, PretriggerObservation, PretriggerOptions,
        PretriggerRequest, StaticEnvelopeRequest,
    };
    use jingchen_backend::cpal_input::{enumerate, HostKind, InputConfig, WasapiQpcValidity};
    use jingchen_backend::journaled_wav::JournaledReport;
    use jingchen_backend::pretrigger_ring::{GenerationTrigger, RawPacketQpc};
    use jingchen_backend::qpc_alignment::{AssumedErrorBounds, QpcClock};
    use jingchen_backend::wav_store::{WavOutcome, WavReport};
    use std::io::{BufWriter, Write};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const RATE: u32 = 48_000;
    const CHANNELS: u16 = 6;
    const LONG_FRAMES: u64 = 3 * RATE as u64;
    const HISTORY_FRAMES: u64 = RATE as u64;
    const GENERATION: u64 = 1; // Diagnostic process only; not a persistent allocator.

    fn manifest(
        directory: &Path,
        run: &str,
        audio: &str,
        frames: u64,
    ) -> Result<CaptureManifest, String> {
        CaptureManifest::new(
            run.into(),
            audio.into(),
            directory.join(format!("{audio}.wav")),
            RATE,
            (0..CHANNELS).collect(),
            frames,
            LegacyMetadata {
                product_model: "worker-pretrigger-diagnostic".into(),
                record_date: "2026-11-16T00:00:00+08:00".into(),
                barcode: None,
                analyse_config: None,
            },
            serde_json::json!({}),
            serde_json::json!({}),
            serde_json::json!({}),
        )
        .map_err(|error| error.to_string())
    }

    fn track(worker: &mut CpalCaptureWorker, events: &mut Vec<CaptureEvent>) -> Result<(), String> {
        let mut failure = None;
        for event in worker.pump() {
            match &event {
                CaptureEvent::SourceFailed { reason } => {
                    failure = Some(format!("input failed: {reason}"))
                }
                CaptureEvent::StoreFailed { error, .. } => {
                    failure = Some(format!("writer failed: {error}"))
                }
                CaptureEvent::PartialReceived { id, .. }
                | CaptureEvent::EnvelopePartialReceived { id, .. }
                | CaptureEvent::Partial { id, .. }
                | CaptureEvent::JournaledPartial { id, .. }
                | CaptureEvent::EnvelopePartial { id, .. } => {
                    failure = Some(format!("session {id} became partial"));
                }
                _ => {}
            }
            if events.len() >= 10_000 {
                return Err("diagnostic event limit exceeded".into());
            }
            events.push(event);
        }
        failure.map_or(Ok(()), Err)
    }

    fn pump_for(
        worker: &mut CpalCaptureWorker,
        events: &mut Vec<CaptureEvent>,
        duration: Duration,
    ) -> Result<(), String> {
        let start = Instant::now();
        while start.elapsed() < duration {
            track(worker, events)?;
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    #[derive(Default)]
    struct AdmissionTimes {
        calls: u32,
        total: Duration,
        maximum: Duration,
    }

    impl AdmissionTimes {
        fn measure<T>(&mut self, operation: impl FnOnce() -> T) -> T {
            let start = Instant::now();
            let result = operation();
            let elapsed = start.elapsed();
            self.calls += 1;
            self.total += elapsed;
            self.maximum = self.maximum.max(elapsed);
            result
        }
    }

    fn report_for(events: &[CaptureEvent], id: CaptureId) -> Option<(&WavReport, &PathBuf)> {
        events.iter().find_map(|event| match event {
            CaptureEvent::JournaledDurable {
                id: current,
                report,
                manifest_path,
                ..
            } if *current == id => Some((report, manifest_path)),
            _ => None,
        })
    }

    fn envelope_report_for(events: &[CaptureEvent], id: CaptureId) -> Option<&JournaledReport> {
        events.iter().find_map(|event| match event {
            CaptureEvent::EnvelopeDurable {
                id: current,
                report,
                ..
            } if *current == id => Some(report),
            _ => None,
        })
    }

    fn verify_wav(
        report: &WavReport,
        journal_path: &Path,
        expected: u64,
        envelope: bool,
    ) -> Result<(Vec<u8>, String), String> {
        if report.outcome != WavOutcome::Complete
            || report.error.is_some()
            || !report.header_durable
            || report.expected_frames != expected
            || report.received_frames != expected
            || report.written_frames != expected
            || report.durable_frames != expected
        {
            return Err(format!("WAV frame or sync counts differ: {report:?}"));
        }
        let journal = ManifestStore::open(journal_path).map_err(|error| error.to_string())?;
        let saved = journal.snapshot();
        if saved.phase
            != if envelope {
                ManifestPhase::EnvelopeDurable
            } else {
                ManifestPhase::AudioDurable
            }
            || saved.durable_frames != expected
        {
            return Err("journal did not commit the same complete audio prefix".into());
        }
        if envelope
            && (saved.audio_complete
                || saved.timing.is_some()
                || saved.candidate_coverage.is_none())
        {
            return Err("candidate envelope incorrectly claims a selected business window".into());
        }
        verify_recorded_wav_digest(saved).map_err(|error| error.to_string())?;
        let digest = saved.payload_digest.ok_or("journal digest missing")?;
        let digest_hex: String = digest
            .sha256
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let wav = std::fs::read(&report.path).map_err(|error| error.to_string())?;
        let expected_bytes = expected
            .checked_mul(u64::from(CHANNELS))
            .and_then(|n| n.checked_mul(4))
            .and_then(|n| n.checked_add(58))
            .ok_or("WAV size overflow")?;
        if wav.len() as u64 != expected_bytes
            || wav.len() < 58
            || &wav[..4] != b"RIFF"
            || &wav[8..12] != b"WAVE"
            || u16::from_le_bytes(wav[22..24].try_into().unwrap()) != CHANNELS
            || u32::from_le_bytes(wav[24..28].try_into().unwrap()) != RATE
        {
            return Err("WAV format, channel count, rate or byte length differs".into());
        }
        Ok((wav, digest_hex))
    }

    fn compare_overlap(
        left: &[u8],
        left_bounds: CaptureBounds,
        right: &[u8],
        right_start: u64,
        right_end: u64,
    ) -> Result<u64, String> {
        let begin = left_bounds.retained_start.max(right_start);
        let end = left_bounds.retained_end.min(right_end);
        let frames = end.checked_sub(begin).ok_or("windows do not overlap")?;
        if frames < u64::from(RATE / 2) {
            return Err("overlap is shorter than half a second".into());
        }
        let bytes_per_frame = usize::from(CHANNELS) * 4;
        let slice = |bytes: &[u8], start: u64| -> Result<std::ops::Range<usize>, String> {
            let offset =
                usize::try_from(begin.checked_sub(start).ok_or("overlap offset underflow")?)
                    .ok()
                    .and_then(|n| n.checked_mul(bytes_per_frame))
                    .and_then(|n| n.checked_add(58))
                    .ok_or("overlap offset overflow")?;
            let length = usize::try_from(frames)
                .ok()
                .and_then(|n| n.checked_mul(bytes_per_frame))
                .ok_or("overlap length overflow")?;
            let finish = offset
                .checked_add(length)
                .filter(|end| *end <= bytes.len())
                .ok_or("overlap exceeds WAV")?;
            Ok(offset..finish)
        };
        let left_range = slice(left, left_bounds.retained_start)?;
        let right_range = slice(right, right_start)?;
        if left[left_range] != right[right_range] {
            return Err("shared source-frame bytes differ between WAVs".into());
        }
        Ok(frames)
    }

    // Noise on an unconnected input can make a same-stream byte comparison
    // more discriminating than silence, but is not a physical signal test.
    fn report_sample_variation(wav: &[u8]) -> Result<(), String> {
        let data = wav.get(58..).ok_or("missing WAV data")?;
        let stride = usize::from(CHANNELS) * 4;
        if data.len() % stride != 0 {
            return Err("misaligned WAV frames".into());
        }
        let mut nonzero = vec![0_u64; usize::from(CHANNELS)];
        let mut changes = vec![0_u64; usize::from(CHANNELS)];
        let mut previous = vec![None; usize::from(CHANNELS)];
        for frame in data.chunks_exact(stride) {
            for channel in 0..usize::from(CHANNELS) {
                let offset = channel * 4;
                let bits = u32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap());
                if bits & 0x7fff_ffff != 0 {
                    nonzero[channel] += 1;
                }
                if previous[channel].is_some_and(|old| old != bits) {
                    changes[channel] += 1;
                }
                previous[channel] = Some(bits);
            }
        }
        println!("INPUT_VARIATION nonzero_samples_by_channel={nonzero:?} adjacent_changes_by_channel={changes:?} physical_signal=unverified");
        Ok(())
    }

    // Exercise only the diagnostic, stopped-ring snapshot. The file does not
    // capture queued input or owners and never authorizes releasing audio.
    fn verify_jcev_ring(worker: &CpalCaptureWorker, directory: &Path) -> Result<(), String> {
        let run_id = "worker-envelope-run";
        let snapshot = worker
            .prepared_envelope_recovery(run_id)?
            .ok_or("prepared recovery context missing")?
            .ring_snapshot;
        let range = snapshot
            .retained
            .clone()
            .ok_or("stopped ring contains no samples")?;
        let frames = range
            .end
            .checked_sub(range.start)
            .ok_or("invalid stopped ring range")?;
        if snapshot.channels != usize::from(CHANNELS) || frames == 0 {
            return Err("stopped ring channel count or range differs".into());
        }
        let count = frames
            .checked_mul(u64::from(CHANNELS))
            .ok_or("ring sample count overflow")?;

        let anchor = AnchoredDirectory::open(directory).map_err(|error| error.to_string())?;
        let identity = anchor.identity().clone();
        let plan = plan_diagnostic_ring(worker, run_id, "worker-jcev", identity.clone())?;
        let descriptor = plan.descriptor();
        if descriptor.presence.ring != EvidencePresence::Included
            || descriptor.presence.events != EvidencePresence::Unknown
            || descriptor.presence.queued_input != EvidencePresence::NotCaptured
            || descriptor.presence.owners != EvidencePresence::NotCaptured
            || descriptor.source.inflight_unknown != EvidenceValue::Included(false)
            || descriptor.ring_packets_presence != EvidencePresence::Included
            || !matches!(&descriptor.selected_run_id, EvidenceValue::Included(id) if id == run_id)
            || descriptor.selected_run_admission
                != EvidenceValue::Included(AdmissionState::Accepted)
            || descriptor.events.len() != 1
            || descriptor.events[0].packets_presence != EvidencePresence::Included
            || descriptor.events[0].static_manifest_json.is_none()
            || descriptor.events[0].static_manifest_sha256.is_none()
        {
            return Err("diagnostic evidence scope or frozen request differs".into());
        }
        let expected_pages = descriptor.pages.len();
        let file = anchor
            .create_recovery("JCEV0001.JCR", &identity)
            .map_err(|error| error.to_string())?;
        let mut artifact =
            persist_diagnostic_ring(worker, plan, file).map_err(|error| error.to_string())?;
        let expected_digest = artifact.receipt().inspection().digest;
        let mut compared = 0_u64;
        // The held reader emits at most 16 KiB at a time, in samples rather
        // than frames. Six-channel chunks can start or end mid-frame.
        const CHUNK_SAMPLES: usize = 16 * 1024 / 4;
        const SCRATCH_SAMPLES: usize =
            ((CHUNK_SAMPLES + 2 * (CHANNELS as usize - 1)) / CHANNELS as usize) * CHANNELS as usize;
        let mut scratch = [0_f32; SCRATCH_SAMPLES];
        let verified = artifact
            .receipt_mut()
            .visit_pages(|page, offset, bytes| {
                compare_jcev_chunk(
                    page,
                    offset,
                    bytes,
                    &range,
                    CHANNELS,
                    &mut scratch,
                    &mut compared,
                    |range, output| {
                        worker
                            .copy_prepared_ring_recovery_range(run_id, &snapshot, range, output)
                            .map_err(std::io::Error::other)
                    },
                )
            })
            .map_err(|error| error.to_string())?;
        if compared != count
            || verified.sample_count() != count
            || verified.page_count() != expected_pages
            || verified.digest() != expected_digest
        {
            return Err("JCEV did not contain the complete declared ring".into());
        }
        println!("JCEV path={} ring_frames={} samples={} pages={} bytes_equal=true digest_verified=true queue=not_captured owners=not_captured release_authorized=false",
            artifact.receipt().resolved_guid_path().display(), frames, compared, verified.page_count());
        Ok(())
    }

    fn save_bytes(directory: &Path, name: &str, samples: &[f32]) -> Result<(), String> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(name))
            .map_err(|error| error.to_string())?;
        let mut output = BufWriter::new(file);
        for sample in samples {
            output
                .write_all(&sample.to_le_bytes())
                .map_err(|error| error.to_string())?;
        }
        output.flush().map_err(|error| error.to_string())?;
        output
            .get_ref()
            .sync_all()
            .map_err(|error| error.to_string())
    }

    fn save_text(directory: &Path, name: &str, content: &str) -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(name))
            .map_err(|error| error.to_string())?;
        file.write_all(content.as_bytes())
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())
    }

    // Snapshot the earliest held raw block and any pinned prefix after the
    // source has stopped. No acknowledgment is made; subsequent queued data
    // may still exist, so this is not a complete recovery protocol.
    fn preserve_held(worker: &mut CpalCaptureWorker, directory: &Path) -> Result<String, String> {
        if !worker.source_recovery_ready() {
            return Err("source has not quiesced; in-memory recovery unavailable".into());
        }
        let mut notes = String::new();
        if let Some(raw) = worker.unknown_input_recovery()? {
            save_bytes(directory, "unknown-input.f32le", raw.samples)?;
            notes.push_str(&format!("unknown-input.f32le start={} frames={} generation={:?} channels={} state={:?} callback_bits={} delay_bits={:?} qpc={:?}\n",
                raw.sample_start, raw.frames, raw.stream_generation, raw.channels, raw.engine_commit_state,
                raw.callback_monotonic_seconds.to_bits(), raw.capture_delay_seconds.map(f64::to_bits), raw.wasapi_qpc));
            notes.push_str(&format!(
                "unknown owners (diagnostic only): {:#?}\n",
                worker.unknown_input_recovery_metadata()?
            ));
        } else if let Some(raw) = worker.committed_input_recovery()? {
            save_bytes(directory, "committed-input.f32le", raw.samples)?;
            notes.push_str(&format!("committed-input.f32le start={} frames={} generation={:?} channels={} state={:?} callback_bits={} delay_bits={:?} qpc={:?}\n",
                raw.sample_start, raw.frames, raw.stream_generation, raw.channels, raw.engine_commit_state,
                raw.callback_monotonic_seconds.to_bits(), raw.capture_delay_seconds.map(f64::to_bits), raw.wasapi_qpc));
            notes.push_str(&format!(
                "committed owners: {:#?}\n",
                worker.committed_input_recovery_metadata()?
            ));
        } else if let Some(raw) = worker.raw_input_peek()? {
            save_bytes(directory, "uncommitted-input.f32le", raw.samples)?;
            notes.push_str(&format!("uncommitted-input.f32le start={} frames={} generation={:?} channels={} state={:?} callback_bits={} delay_bits={:?} qpc={:?}\n",
                raw.sample_start, raw.frames, raw.stream_generation, raw.channels, raw.engine_commit_state,
                raw.callback_monotonic_seconds.to_bits(), raw.capture_delay_seconds.map(f64::to_bits), raw.wasapi_qpc));
            notes.push_str(&format!(
                "uncommitted owners: {:#?}\n",
                worker.raw_input_peek_metadata()?
            ));
        }
        let pin = worker.pretrigger_pin_recovery()?.map(|pin| {
            let request = pin.request;
            (pin.frames, request.channels.len(), format!("bounds={:?} generation={} qpc_ticks={} qpc_frequency={} request={request:#?} capture_id={:?} envelope_manifest={:#?}",
                pin.bounds, request.trigger.generation, request.trigger.qpc.ticks(), request.trigger.qpc.frequency_hz(), pin.capture_id, pin.envelope_manifest))
        });
        if let Some((frames, channels, description)) = pin {
            let count = usize::try_from(frames)
                .ok()
                .and_then(|frames| frames.checked_mul(channels))
                .ok_or("pinned recovery size overflow")?;
            let mut samples = Vec::new();
            samples
                .try_reserve_exact(count)
                .map_err(|_| "cannot allocate pinned recovery copy")?;
            samples.resize(count, 0.0);
            worker.copy_pretrigger_pin_recovery(&mut samples)?;
            save_bytes(directory, "pinned-history.f32le", &samples)?;
            notes.push_str(&format!("pinned-history.f32le {description}\n"));
        }
        if let Some(orphan) = worker.orphaned_pretrigger_history()? {
            notes.push_str(&format!("orphaned history held only in worker memory: {}..{} reason={} request={:#?} envelope_manifest={:#?}\n",
                orphan.start, orphan.end, orphan.reason, orphan.request, orphan.envelope_manifest));
        }
        if let Some(intent) = worker.pending_pretrigger_intent()? {
            notes.push_str(&format!(
                "unknown admission request={:#?} envelope_manifest={:#?}\n",
                intent.request, intent.envelope_manifest
            ));
        }
        if let Some(prepared) = worker.prepared_envelope_recovery("worker-envelope-run")? {
            notes.push_str(&format!("prepared envelope status={:?} observation={:?} reservation={:?} ring={:?} request={:#?} envelope_manifest={:#?}\n",
                prepared.status, prepared.observation, prepared.reservation_state, prepared.ring_snapshot,
                prepared.request, prepared.envelope_manifest));
            for packet in &prepared.packets {
                notes.push_str(&format!("prepared packet start={} end={} callback_bits={} delay_bits={:?} capture_start_bits={:?} clock_verified={} raw_qpc={:?}\n",
                    packet.start, packet.end, packet.callback_monotonic_seconds.to_bits(),
                    packet.capture_delay_seconds.map(f64::to_bits), packet.capture_start_seconds.map(f64::to_bits),
                    packet.capture_clock_verified, packet.wasapi_qpc));
            }
            if let Some(range) = prepared.ring_snapshot.retained.as_ref() {
                let count = usize::try_from(range.end - range.start)
                    .ok()
                    .and_then(|frames| frames.checked_mul(prepared.ring_snapshot.channels))
                    .ok_or("prepared ring recovery size overflow")?;
                let mut samples = Vec::new();
                samples
                    .try_reserve_exact(count)
                    .map_err(|_| "cannot allocate prepared ring recovery")?;
                samples.resize(count, 0.0);
                worker.copy_prepared_ring_recovery(
                    "worker-envelope-run",
                    &prepared.ring_snapshot,
                    &mut samples,
                )?;
                save_bytes(directory, "prepared-ring-history.f32le", &samples)?;
                let mut packets = Vec::new();
                worker.visit_prepared_ring_recovery_packets(
                    "worker-envelope-run",
                    &prepared.ring_snapshot,
                    |packet| packets.push(packet),
                )?;
                notes.push_str(&format!("prepared-ring-history.f32le start={} end={} channels={} generation={} ring_packets={packets:#?}\n",
                    range.start, range.end, prepared.ring_snapshot.channels, prepared.ring_snapshot.generation));
            }
        }
        if let Some(evidence) = worker.prepared_timing_evidence("worker-envelope-run")? {
            notes.push_str(&format!("frozen timing model={} outcome={:?} observation={:?} scan_cursor={} retained={:?} ring_fault={:?} sample_rate={} target={} warmup={} requested_bits={:?} candidate_error={:?} bounds={:?} plan={:?} packets={:#?}\n",
                evidence.model_version, evidence.outcome, evidence.observation, evidence.scan_cursor, evidence.retained,
                evidence.ring_fault, evidence.sample_rate, evidence.target_frames, evidence.warmup_frames,
                evidence.requested_monotonic_seconds_bits, evidence.candidate_error, evidence.bounds,
                evidence.plan, evidence.packets));
        }
        notes.push_str("No recovery was acknowledged. This diagnostic saves only partial evidence. Any remaining queued blocks, session ledgers and orphaned history held in memory will be lost when this process exits.\n");
        Ok(notes)
    }

    fn diagnose_failure(
        worker: &mut CpalCaptureWorker,
        directory: &Path,
        error: &str,
        events: &[CaptureEvent],
        quiescent: Option<bool>,
        settled: bool,
        waiting: (bool, u32, Option<Duration>),
    ) -> String {
        let (inventory, held) = if quiescent == Some(true) {
            (
                worker
                    .recovery_inventory()
                    .map(|value| format!("{value:#?}")),
                preserve_held(worker, directory),
            )
        } else {
            (
                Err("callbacks did not quiesce; in-memory inventory unavailable".to_owned()),
                Err(
                    "callbacks did not quiesce; in-memory data cannot be safely inspected"
                        .to_owned(),
                ),
            )
        };
        let notes = format!("error={error}\nquiescent={quiescent:?} settled={settled}\nprepared_immediate={} need_more_audio_count={} first_submit_delay_us={:?}\ninventory={inventory:?}\nheld={held:?}\nevents_through_shutdown_only={events:#?}\nLater writer events may not be included.\n",
            waiting.0, waiting.1, waiting.2.map(|value| value.as_micros()));
        let saved = save_text(directory, "failure-diagnostic.txt", &notes);
        format!(
            "{error}; shutdown quiescent={quiescent:?}, settled={settled}, diagnostic={saved:?}; diagnostic files are partial evidence only, and any remaining in-memory data will be lost when this process exits"
        )
    }

    fn run(directory: &Path, use_prepared: bool, immediate: bool) -> Result<(), String> {
        let mut devices = enumerate(HostKind::Wasapi)?
            .into_iter()
            .filter(|device| device.name.to_lowercase().contains("dongyuan"));
        let device = devices.next().ok_or("Dongyuan WASAPI input not found")?;
        if devices.next().is_some() {
            return Err("multiple Dongyuan inputs require explicit selection".into());
        }
        if !device.formats.iter().any(|format| {
            format.channels == CHANNELS
                && format.min_sample_rate <= RATE
                && format.max_sample_rate >= RATE
        }) {
            return Err("Dongyuan does not expose six channels at 48 kHz".into());
        }
        println!(
            "HOST WASAPI | {} | {} Hz | {} channels",
            device.name, RATE, CHANNELS
        );
        let config = InputConfig {
            dyblue: None,
            host: HostKind::Wasapi,
            device_id: device.id,
            sample_rate: RATE,
            channels: CHANNELS,
            channel_scales_v: vec![1.0; usize::from(CHANNELS)],
            max_callback_frames: 8192,
            queue_capacity: 128,
        };
        let mut worker = CpalCaptureWorker::open(&config, 128)?;
        worker.set_stream_generation(GENERATION)?;
        worker.set_keep_stream_open(true)?;
        worker.enable_pretrigger(PretriggerOptions {
            capacity_frames: 96_000,
            max_packets: 512,
            max_pins: 4,
            memory_limit_bytes: 16 * 1024 * 1024,
            max_remembered_requests: 4,
        })?;
        worker.set_checkpoint_interval(Duration::from_millis(500))?;
        // The two-stage mode freezes its static request before the stream and
        // trigger. It still starts a writer and copies history after the event.
        let mut prepared = if use_prepared {
            Some(
                worker
                    .prepare_envelope(StaticEnvelopeRequest {
                        duration_seconds: 1.0,
                        channels: (0..usize::from(CHANNELS)).collect(),
                        directory: directory.into(),
                        manifest: manifest(
                            directory,
                            "worker-envelope-run",
                            "worker-envelope",
                            HISTORY_FRAMES,
                        )?,
                    })
                    .map_err(|error| format!("cannot prepare candidate envelope: {error:?}"))?,
            )
        } else {
            None
        };
        let clock = QpcClock::new().map_err(|error| error.to_string())?;
        let mut events = Vec::new();
        let mut long_id = None;
        let mut envelope_id = None;
        let mut requested = None;
        let mut submitted = None;
        let mut admission_time = None;
        let mut stamp_time = None;
        let mut observed_event = None;
        let mut admission_calls = AdmissionTimes::default();
        let mut need_more_audio_count = 0_u32;
        let mut first_submission_delay = None;

        let capture = (|| -> Result<(), String> {
            worker.start()?;
            pump_for(&mut worker, &mut events, Duration::from_millis(600))?;
            let long_trigger = Instant::now();
            long_id = Some(worker.request_journaled_at(
                3.0,
                (0..usize::from(CHANNELS)).collect(),
                directory.into(),
                long_trigger,
                manifest(directory, "worker-long-run", "worker-long", LONG_FRAMES)?,
            )?);
            pump_for(&mut worker, &mut events, Duration::from_millis(550))?;
            let observed_at = Instant::now();
            let trigger = GenerationTrigger {
                generation: GENERATION,
                qpc: clock.stamp().map_err(|error| error.to_string())?,
            };
            stamp_time = Some(observed_at.elapsed());
            requested = Some(observed_at);
            observed_event = Some(PretriggerObservation {
                trigger,
                observed_at,
                assumed_errors: Some(AssumedErrorBounds {
                    trigger_ns: 10_000_000,
                    capture_ns: 0,
                }),
                max_adjacent_error_ns: 500_000,
            });
            if !immediate {
                pump_for(&mut worker, &mut events, Duration::from_millis(180))?;
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            let admission_start = Instant::now();
            first_submission_delay = Some(admission_start.duration_since(observed_at));
            let accepted = if let Some(prepared) = prepared.take() {
                let observation = observed_event.ok_or("trigger observation missing")?;
                let mut result = admission_calls
                    .measure(|| worker.submit_prepared_envelope(prepared, observation));
                loop {
                    match result {
                        Ok(accepted) => break accepted,
                        Err(PreparedEnvelopeError::NotSubmitted {
                            reason: PretriggerError::NeedMoreAudio,
                            bound,
                        }) => {
                            need_more_audio_count = need_more_audio_count
                                .checked_add(1)
                                .ok_or("NeedMoreAudio counter overflow")?;
                            if bound.observation() != observation {
                                return Err(
                                    "waiting retry changed the original trigger event".into()
                                );
                            }
                            if Instant::now() >= deadline {
                                return Err(format!("timed out waiting for candidate audio after {need_more_audio_count} NeedMoreAudio results"));
                            }
                            track(&mut worker, &mut events)?;
                            std::thread::sleep(Duration::from_millis(2));
                            result =
                                admission_calls.measure(|| worker.retry_prepared_envelope(bound));
                        }
                        Err(error) => {
                            return Err(format!(
                                "prepared envelope was not safely admitted: {error:?}"
                            ))
                        }
                    }
                }
            } else {
                let request = PretriggerRequest {
                    trigger,
                    observed_at,
                    assumed_errors: Some(AssumedErrorBounds {
                        trigger_ns: 10_000_000,
                        capture_ns: 0,
                    }),
                    max_adjacent_error_ns: 500_000,
                    duration_seconds: 1.0,
                    channels: (0..usize::from(CHANNELS)).collect(),
                    directory: directory.into(),
                    manifest: manifest(
                        directory,
                        "worker-envelope-run",
                        "worker-envelope",
                        HISTORY_FRAMES,
                    )?,
                };
                loop {
                    let submission = request.clone();
                    match admission_calls.measure(|| worker.request_pretrigger_envelope(submission))
                    {
                        Ok(accepted) => break accepted,
                        Err(PretriggerError::NeedMoreAudio) if Instant::now() < deadline => {
                            track(&mut worker, &mut events)?;
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => {
                            return Err(format!(
                                "candidate envelope was not safely admitted: {error:?}"
                            ))
                        }
                    }
                }
            };
            submitted = Some(Instant::now());
            admission_time = Some(admission_start.elapsed());
            let snapshot = worker.envelope_snapshot(accepted.id)?;
            if snapshot.coverage.earliest_attach >= snapshot.coverage.latest_attach {
                return Err("injected model did not produce multiple candidate frames".into());
            }
            if accepted.existing {
                return Err("fresh diagnostic unexpectedly reused an existing run".into());
            }
            envelope_id = Some(accepted.id);
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                track(&mut worker, &mut events)?;
                if report_for(&events, long_id.unwrap()).is_some()
                    && envelope_id.is_some_and(|id| envelope_report_for(&events, id).is_some())
                {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err("timed out waiting for synchronized WAVs".into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })();

        // Always request a bounded stop even after an error. A false settled
        // result is explicitly incomplete; this prototype has no public
        // receipt-validated acknowledgement for held in-memory recovery.
        let shutdown = worker.shutdown(Duration::from_secs(10));
        events.extend(shutdown.events);
        println!("PREPARED_WAIT_OBSERVATION immediate={} need_more_audio_count={} first_submit_delay_us={:?}",
            immediate, need_more_audio_count, first_submission_delay.map(|value| value.as_micros()));
        if immediate && need_more_audio_count == 0 {
            println!(
                "WAITING_PATH INCONCLUSIVE need_more_audio_count=0 no_waiting_result_observed=true"
            );
        }
        let problem = capture
            .err()
            .or_else(|| {
                (shutdown.source_quiescent != Some(true) || !shutdown.writers_settled)
                    .then_some("source or writers did not settle".to_owned())
            })
            .or_else(|| {
                events
                    .iter()
                    .any(|event| {
                        matches!(
                            event,
                            CaptureEvent::SourceFailed { .. }
                                | CaptureEvent::StoreFailed { .. }
                                | CaptureEvent::PartialReceived { .. }
                                | CaptureEvent::EnvelopePartialReceived { .. }
                                | CaptureEvent::Partial { .. }
                                | CaptureEvent::JournaledPartial { .. }
                                | CaptureEvent::EnvelopePartial { .. }
                        )
                    })
                    .then_some("fault or partial recording appeared during shutdown".to_owned())
            });
        if let Some(error) = problem {
            return Err(diagnose_failure(
                &mut worker,
                directory,
                &error,
                &events,
                shutdown.source_quiescent,
                shutdown.writers_settled,
                (immediate, need_more_audio_count, first_submission_delay),
            ));
        }
        let verification = (|| -> Result<(), String> {
            let long_id = long_id.ok_or("long session missing")?;
            let (long, long_journal) =
                report_for(&events, long_id).ok_or("long durable event missing")?;
            let (long_bytes, long_digest) = verify_wav(long, long_journal, LONG_FRAMES, false)?;
            let delay = submitted
                .ok_or("submission time missing")?
                .duration_since(requested.ok_or("trigger time missing")?);
            println!(
                "LONG target={} received={} written={} durable={} sha256={}",
                LONG_FRAMES,
                long.received_frames,
                long.written_frames,
                long.durable_frames,
                long_digest
            );
            let envelope_id = envelope_id.ok_or("candidate envelope session missing")?;
            let long_bounds = worker
                .snapshot(long_id)?
                .bounds
                .ok_or("long timing missing")?;
            let snapshot = worker.envelope_snapshot(envelope_id)?;
            let coverage = &snapshot.coverage;
            let observation = observed_event.ok_or("trigger observation missing")?;
            let expected = HISTORY_FRAMES
                .checked_add(
                    coverage
                        .latest_attach
                        .checked_sub(coverage.earliest_attach)
                        .ok_or("candidate order changed")?,
                )
                .ok_or("envelope frame count overflow")?;
            if coverage.earliest_attach >= coverage.latest_attach
                || coverage.business_target_frames != HISTORY_FRAMES
                || coverage.warmup_frames != u64::from(RATE / 20)
                || coverage.saved_start != coverage.earliest_attach + coverage.warmup_frames
                || coverage.saved_end.checked_sub(coverage.saved_start) != Some(expected)
                || coverage
                    .assumed_errors
                    .as_ref()
                    .is_none_or(|errors| errors.trigger_ns != 10_000_000 || errors.capture_ns != 0)
                || coverage.stream_generation != GENERATION
                || coverage.trigger_qpc_ticks != observation.trigger.qpc.ticks() as u64
                || coverage.trigger_qpc_frequency_hz
                    != observation.trigger.qpc.frequency_hz() as u64
                || coverage.max_adjacent_error_ns != observation.max_adjacent_error_ns
                || !snapshot.received_envelope
                || snapshot.received_frames != expected
            {
                return Err("candidate coverage metadata or received range differs".into());
            }
            if use_prepared {
                let frozen = worker
                    .prepared_envelope_recovery("worker-envelope-run")?
                    .ok_or("prepared event recovery context missing")?;
                if frozen.observation != Some(observation)
                    || frozen.status != PreparedEnvelopeStatus::Accepted(envelope_id)
                {
                    return Err("prepared envelope lost or changed its original event".into());
                }
                let timing = worker
                    .prepared_timing_evidence("worker-envelope-run")?
                    .ok_or("frozen timing evidence missing")?;
                let plan = timing.plan.ok_or("frozen timing plan missing")?;
                let recomputed = timing
                    .recompute()
                    .map_err(|error| format!("cannot recompute frozen timing: {error:?}"))?;
                let raw_clock_matches = timing.packets.iter().all(|packet| {
                    let Some(clock) = packet.original_clock else {
                        return false;
                    };
                    if clock.wasapi_qpc.is_none() {
                        return false;
                    }
                    let expected = clock.wasapi_qpc.and_then(|qpc| {
                        (qpc.validity == WasapiQpcValidity::Valid).then_some(RawPacketQpc {
                            capture_nanos: qpc.capture_nanos,
                            callback_nanos: qpc.callback_nanos,
                        })
                    });
                    expected == packet.packet.wasapi_qpc
                });
                if timing.outcome != CandidateEvidenceOutcome::Resolved
                    || timing.model_version
                        != jingchen_backend::pretrigger_alignment::RETAINED_CANDIDATE_MODEL_VERSION
                    || timing.observation != observation
                    || timing.stream_generation != GENERATION
                    || timing.sample_rate != RATE
                    || timing
                        .retained
                        .as_ref()
                        .is_none_or(|range| range.end != timing.scan_cursor)
                    || timing.target_frames != HISTORY_FRAMES
                    || timing.warmup_frames != u64::from(RATE / 20)
                    || timing.requested_monotonic_seconds_bits
                        != timing
                            .bounds
                            .map(|bounds| bounds.requested_monotonic_seconds.to_bits())
                    || timing.packets.is_empty()
                    || !raw_clock_matches
                    || recomputed != plan.candidates()
                    || recomputed.earliest != coverage.earliest_attach
                    || recomputed.latest != coverage.latest_attach
                    || plan.saved_range() != (coverage.saved_start..coverage.saved_end)
                    || timing.bounds.is_none()
                {
                    return Err(
                        "frozen timing evidence does not reproduce the accepted event".into(),
                    );
                }
                let evidence_text = format!("software_model={} physical_timing=unverified observation={:?} scan_cursor={} retained={:?} ring_fault={:?} sample_rate={} target={} warmup={} requested_bits={:?} outcome={:?} bounds={:?} plan={:?} packets={:#?}\n",
                    timing.model_version, timing.observation, timing.scan_cursor, timing.retained, timing.ring_fault,
                    timing.sample_rate, timing.target_frames, timing.warmup_frames,
                    timing.requested_monotonic_seconds_bits, timing.outcome, timing.bounds, timing.plan, timing.packets);
                save_text(directory, "timing-evidence.txt", &evidence_text)?;
                println!("TIMING_EVIDENCE packets={} recomputed_candidates={}..={} event_matches=true physical_timing=unverified",
                    timing.packets.len(), recomputed.earliest, recomputed.latest);
            }
            if worker.snapshot(envelope_id).is_ok()
                || events.iter().any(|event| {
                    matches!(event,
                CaptureEvent::AudioReceived { id, .. } | CaptureEvent::PartialReceived { id, .. }
                | CaptureEvent::JournaledDurable { id, .. } | CaptureEvent::AudioDurable { id, .. }
                | CaptureEvent::AudioDurableEarly { id, .. } if *id == envelope_id)
                })
            {
                return Err("candidate envelope was mislabeled as an ordinary recording".into());
            }
            let envelope_received: Vec<u64> = events
                .iter()
                .filter_map(|event| match event {
                    CaptureEvent::EnvelopeReceived { id, frames } if *id == envelope_id => {
                        Some(*frames)
                    }
                    _ => None,
                })
                .collect();
            let envelope_durable = events
                .iter()
                .filter(|event| {
                    matches!(event,
                CaptureEvent::EnvelopeDurable { id, .. } if *id == envelope_id)
                })
                .count();
            let long_received: Vec<u64> = events
                .iter()
                .filter_map(|event| match event {
                    CaptureEvent::AudioReceived { id, frames } if *id == long_id => Some(*frames),
                    _ => None,
                })
                .collect();
            let long_durable = events
                .iter()
                .filter(|event| {
                    matches!(event,
                CaptureEvent::JournaledDurable { id, .. } if *id == long_id)
                })
                .count();
            if envelope_received != [expected]
                || envelope_durable != 1
                || long_received != [LONG_FRAMES]
                || long_durable != 1
            {
                return Err("unexpected or duplicated received/durable event".into());
            }
            let envelope = envelope_report_for(&events, envelope_id)
                .ok_or("envelope durable event missing")?;
            if !envelope.envelope_durable
                || envelope.audio_complete
                || envelope.failure.is_some()
                || envelope.published_phase != ManifestPhase::EnvelopeDurable
            {
                return Err(
                    "envelope terminal status incorrectly claims business completion".into(),
                );
            }
            let (envelope_bytes, envelope_digest) =
                verify_wav(&envelope.wav, &envelope.manifest_path, expected, true)?;
            let journal =
                ManifestStore::open(&envelope.manifest_path).map_err(|error| error.to_string())?;
            if journal.snapshot().candidate_coverage.as_ref() != Some(coverage) {
                return Err(
                    "persisted candidate declaration differs from the worker snapshot".into(),
                );
            }
            let overlap = compare_overlap(
                &long_bytes,
                long_bounds,
                &envelope_bytes,
                coverage.saved_start,
                coverage.saved_end,
            )?;
            if overlap != expected {
                return Err("ordinary window does not cover the full candidate envelope".into());
            }
            report_sample_variation(&envelope_bytes)?;
            if use_prepared {
                verify_jcev_ring(&worker, directory)?;
            }
            if immediate && need_more_audio_count > 0 {
                println!("WAITING_PATH PASS need_more_audio_count={} original_bound_event_preserved=true", need_more_audio_count);
            }
            println!("ENVELOPE candidates={}..={} business_target={} saved={} received={} written={} durable={} sha256={}",
                coverage.earliest_attach, coverage.latest_attach, HISTORY_FRAMES, expected,
                envelope.wav.received_frames, envelope.wav.written_frames, envelope.wav.durable_frames, envelope_digest);
            println!("OVERLAP frames={} shared_bytes_equal=true observation_to_admitted_wall_ms={} admission_with_retries_wall_us={} admission_calls={} admission_call_total_us={} admission_call_max_us={} clock_stamp_span_us={} prepared={} model_trigger_bound_ms=10 model_capture_bound_ms=0 model_assumptions=unverified business_complete=false physical_timing=unverified realtime_priority_denied_event_observed={} realtime_deadline=unverified",
                overlap, delay.as_millis(), admission_time.ok_or("admission time missing")?.as_micros(),
                admission_calls.calls, admission_calls.total.as_micros(), admission_calls.maximum.as_micros(),
                stamp_time.ok_or("clock stamp time missing")?.as_micros(), use_prepared,
                events.iter().any(|event| matches!(event, CaptureEvent::RealtimePriorityDenied)));
            println!("PASS model-conditional envelope storage and shared sample comparison");
            Ok(())
        })();
        verification.map_err(|error| {
            diagnose_failure(
                &mut worker,
                directory,
                &error,
                &events,
                shutdown.source_quiescent,
                shutdown.writers_settled,
                (immediate, need_more_audio_count, first_submission_delay),
            )
        })
    }

    // Keep the directory immediately: a panic cannot cause TempDir cleanup.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (use_prepared, immediate) = match args.as_slice() {
        [] => (false, false),
        [arg] if arg == "--prepared" => (true, false),
        [arg] if arg == "--prepared-immediate" => (true, true),
        _ => {
            return Err(std::io::Error::other(
                "usage: dongyuan_candidate_envelope_check [--prepared|--prepared-immediate]",
            )
            .into())
        }
    };
    let directory = tempfile::tempdir()?.keep();
    println!("DIAGNOSTIC FILES RETAINED: {}", directory.display());
    run(&directory, use_prepared, immediate).map_err(|error| {
        std::io::Error::other(format!(
            "{error}; files retained in {}",
            directory.display()
        ))
        .into()
    })
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This check requires Windows WASAPI.");
}

#[cfg(all(test, windows))]
mod tests {
    use super::compare_jcev_chunk;
    use jingchen_backend::candidate_evidence_store::{
        CommitState, ExactU64, FrameRange, PageDescriptor, PageKind,
    };

    fn page(start: u64, end: u64, index: u32) -> PageDescriptor {
        PageDescriptor {
            ordinal: index,
            object_id: 1,
            part_index: index,
            part_count: 2,
            kind: PageKind::Ring,
            owner_capture_id: None,
            commit_state: CommitState::NotApplicable,
            original_block: None,
            whole: FrameRange {
                start: ExactU64(100),
                end: ExactU64(1800),
            },
            range: FrameRange {
                start: ExactU64(start),
                end: ExactU64(end),
            },
            channels: (0..6).collect(),
            original_qpc: None,
            callback_seconds_bits: None,
            capture_delay_seconds_bits: None,
            capture_clock_verified: None,
        }
    }

    #[test]
    fn held_read_comparison_handles_channel_split_pages_and_exact_float_bits() {
        let samples: Vec<f32> = (0..10_200)
            .map(|index| {
                f32::from_bits(match index % 5 {
                    0 => 0x8000_0000,
                    1 => 0x7fc0_1234,
                    2 => 0x7fa0_0001,
                    _ => index as u32,
                })
            })
            .collect();
        let pages = [page(100, 900, 0), page(900, 1800, 1)];
        let ring = 100..1800;
        let mut scratch = [0_f32; 4104];
        let mut compared = 0_u64;
        for current in &pages {
            let start = ((current.range.start.0 - ring.start) * 6) as usize;
            let end = ((current.range.end.0 - ring.start) * 6) as usize;
            let encoded: Vec<u8> = samples[start..end]
                .iter()
                .flat_map(|sample| sample.to_bits().to_le_bytes())
                .collect();
            for (index, bytes) in encoded.chunks(16 * 1024).enumerate() {
                let offset = (index * (16 * 1024 / 4)) as u64;
                compare_jcev_chunk(
                    current,
                    offset,
                    bytes,
                    &ring,
                    6,
                    &mut scratch,
                    &mut compared,
                    |range, out| {
                        assert!(out.len() <= 4104 && out.len() % 6 == 0);
                        let start = ((range.start - ring.start) * 6) as usize;
                        let end = ((range.end - ring.start) * 6) as usize;
                        out.copy_from_slice(&samples[start..end]);
                        Ok(())
                    },
                )
                .unwrap();
            }
        }
        assert_eq!(compared, 10_200);

        let mut compared = 0;
        let wrong_bits = 0_u32.to_le_bytes();
        assert!(compare_jcev_chunk(
            &pages[0],
            0,
            &wrong_bits,
            &ring,
            6,
            &mut scratch,
            &mut compared,
            |range, out| {
                let start = ((range.start - ring.start) * 6) as usize;
                out.copy_from_slice(&samples[start..start + out.len()]);
                Ok(())
            }
        )
        .is_err());
        assert_eq!(compared, 0);
        assert!(compare_jcev_chunk(
            &pages[0],
            1,
            &wrong_bits,
            &ring,
            6,
            &mut scratch,
            &mut compared,
            |_, _| panic!("a gap must be rejected before reading the ring")
        )
        .is_err());
    }
}
