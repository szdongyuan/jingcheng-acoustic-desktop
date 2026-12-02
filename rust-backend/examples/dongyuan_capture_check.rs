//! Explicit opt-in hardware acceptance check; files are created in tempdir.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use jingchen_backend::capture_manifest::{
        CaptureManifest, LegacyMetadata, ManifestPhase, ManifestStore,
    };
    use jingchen_backend::capture_worker::{CaptureEvent, CpalCaptureWorker};
    use jingchen_backend::cpal_input::{enumerate, HostKind, InputConfig};
    use jingchen_backend::wav_store::WavReport;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn verify(report: &WavReport, expected: Option<u64>) -> Result<(), String> {
        let bytes = std::fs::read(&report.path).map_err(|e| e.to_string())?;
        let u16_at = |at| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
        let u32_at = |at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        if bytes.len() < 58
            || &bytes[0..4] != b"RIFF"
            || &bytes[8..12] != b"WAVE"
            || u16_at(22) != 6
            || u32_at(24) != 48_000
            || u32_at(46) as u64 != report.durable_frames
            || bytes.len() as u64 != 58 + report.durable_frames * 6 * 4
        {
            return Err("WAV header, channels, rate or payload length mismatch".into());
        }
        if expected.is_some_and(|n| {
            n != report.received_frames || n != report.written_frames || n != report.durable_frames
        }) || !report.header_durable
            || report.error.is_some()
        {
            return Err("received, written or durable frame counts are inconsistent".into());
        }
        Ok(())
    }

    fn config() -> Result<InputConfig, String> {
        let mut devices = enumerate(HostKind::Wasapi)?
            .into_iter()
            .filter(|device| device.name.to_lowercase().contains("dongyuan"));
        let device = devices.next().ok_or("Dongyuan WASAPI input not found")?;
        if devices.next().is_some() {
            return Err("multiple Dongyuan inputs require explicit selection".into());
        }
        if !device.formats.iter().any(|format| {
            format.channels == 6
                && format.min_sample_rate <= 48_000
                && format.max_sample_rate >= 48_000
        }) {
            return Err("Dongyuan does not expose six channels at 48 kHz".into());
        }
        println!("HOST WASAPI | {} | 48000 Hz | 6 channels", device.name);
        Ok(InputConfig {
            dyblue: None,
            host: HostKind::Wasapi,
            device_id: device.id,
            sample_rate: 48_000,
            channels: 6,
            channel_scales_v: vec![1.0; 6],
            max_callback_frames: 8192,
            queue_capacity: 128,
        })
    }

    fn overlap(directory: &Path, config: &InputConfig) -> Result<(), String> {
        let mut worker = CpalCaptureWorker::open(config, 128)?;
        worker.start()?;
        let start = Instant::now();
        let early = worker.request(1.0, (0..6).collect(), directory.into())?;
        let mut late = None;
        let mut early_received = None;
        let mut late_received = None;
        let mut early_final = None;
        let mut late_final = None;
        let deadline = start + Duration::from_secs(15);
        let mut priority_warning = false;
        loop {
            for event in worker.pump() {
                match event {
                    CaptureEvent::AudioReceived { id, frames } if id == early => {
                        early_received = Some((start.elapsed(), frames))
                    }
                    CaptureEvent::AudioReceived { id, frames } if Some(id) == late => {
                        late_received = Some((start.elapsed(), frames))
                    }
                    CaptureEvent::AudioDurable { id, report } if id == early => {
                        early_final = Some((start.elapsed(), report))
                    }
                    CaptureEvent::AudioDurable { id, report } if Some(id) == late => {
                        late_final = Some((start.elapsed(), report))
                    }
                    CaptureEvent::AudioDurableEarly { id, report } if id == early => {
                        early_final = Some((start.elapsed(), report))
                    }
                    CaptureEvent::AudioDurableEarly { id, report } if Some(id) == late => {
                        late_final = Some((start.elapsed(), report))
                    }
                    CaptureEvent::RealtimePriorityDenied => priority_warning = true,
                    CaptureEvent::SourceFailed { reason } => {
                        return Err(format!("source failed: {reason}"))
                    }
                    CaptureEvent::StoreFailed { error, .. } => {
                        return Err(format!("storage failed: {error}"))
                    }
                    CaptureEvent::Partial { report, .. } => {
                        return Err(format!("unexpected partial: {report:?}"))
                    }
                    _ => {}
                }
            }
            if late.is_none() && start.elapsed() >= Duration::from_millis(450) {
                let trigger = Instant::now();
                late = Some(worker.request_at(3.0, (0..6).collect(), directory.into(), trigger)?);
                println!("ATTACH late={}ms", start.elapsed().as_millis());
            }
            if worker.settled() {
                break;
            }
            if Instant::now() >= deadline {
                return Err("timed out waiting for overlap test".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        // settled() can observe a writer event after pump(); collect final events.
        for event in worker.pump() {
            match event {
                CaptureEvent::AudioDurable { id, report } if id == early => {
                    early_final = Some((start.elapsed(), report))
                }
                CaptureEvent::AudioDurable { id, report } if Some(id) == late => {
                    late_final = Some((start.elapsed(), report))
                }
                CaptureEvent::AudioDurableEarly { id, report } if id == early => {
                    early_final = Some((start.elapsed(), report))
                }
                CaptureEvent::AudioDurableEarly { id, report } if Some(id) == late => {
                    late_final = Some((start.elapsed(), report))
                }
                _ => {}
            }
        }
        let early_received = early_received.ok_or("missing early received event")?;
        let late_received = late_received.ok_or("missing late received event")?;
        let early_final = early_final.ok_or("missing early durable event")?;
        let late_final = late_final.ok_or("missing late durable event")?;
        verify(&early_final.1, Some(48_000))?;
        verify(&late_final.1, Some(144_000))?;
        if early_received.1 != 48_000
            || late_received.1 != 144_000
            || early_received.0 >= late_received.0
            || early_final.0 >= late_received.0
        {
            return Err("overlap progress did not arrive in expected order".into());
        }
        println!(
            "EARLY received={}ms durable={}ms frames={}",
            early_received.0.as_millis(),
            early_final.0.as_millis(),
            early_final.1.durable_frames
        );
        println!(
            "LATE received={}ms durable={}ms frames={}",
            late_received.0.as_millis(),
            late_final.0.as_millis(),
            late_final.1.durable_frames
        );
        let early_bounds = worker
            .snapshot(early)?
            .bounds
            .ok_or("missing early timing")?;
        let late_bounds = worker
            .snapshot(late.ok_or("missing late session")?)?
            .bounds
            .ok_or("missing late timing")?;
        println!(
            "EARLY timing={:?} attach_delay_ms={:.3}",
            early_bounds.timing_quality,
            (early_bounds.attach_monotonic_seconds - early_bounds.requested_monotonic_seconds)
                * 1000.0
        );
        println!(
            "LATE timing={:?} attach_delay_ms={:.3}",
            late_bounds.timing_quality,
            (late_bounds.attach_monotonic_seconds - late_bounds.requested_monotonic_seconds)
                * 1000.0
        );
        println!("PRIORITY warning={priority_warning}");
        Ok(())
    }

    fn journaled(directory: &Path, config: &InputConfig, seconds: u64) -> Result<(), String> {
        let directory = std::fs::canonicalize(directory).map_err(|error| error.to_string())?;
        let target_frames = seconds
            .checked_mul(48_000)
            .ok_or("target frame count overflow")?;
        let manifest = CaptureManifest::new(
            "hardware-check-run".into(),
            "hardware-check".into(),
            directory.join("hardware-check.wav"),
            48_000,
            (0..6).collect(),
            target_frames,
            LegacyMetadata {
                product_model: "hardware-check".into(),
                record_date: "2026-11-16T19:00:00+08:00".into(),
                barcode: None,
                analyse_config: None,
            },
            serde_json::json!({}),
            serde_json::json!({}),
            serde_json::json!({}),
        )
        .map_err(|error| error.to_string())?;
        let mut worker = CpalCaptureWorker::open(config, 128)?;
        worker.start()?;
        let trigger = Instant::now();
        let id = worker.request_journaled_at(
            seconds as f64,
            (0..6).collect(),
            directory.clone(),
            trigger,
            manifest,
        )?;
        let deadline = trigger + Duration::from_secs(seconds + 15);
        let mut completed = None;
        let mut partial = None;
        let mut failures = Vec::new();
        let mut checkpoints = 0;
        loop {
            for event in worker.pump() {
                match event {
                    CaptureEvent::JournaledDurable {
                        id: actual,
                        report,
                        manifest_path,
                        ..
                    } if actual == id => completed = Some((report, manifest_path)),
                    CaptureEvent::JournaledProgress { id: actual, .. } if actual == id => {
                        checkpoints += 1
                    }
                    CaptureEvent::JournaledPartial { report, .. } => partial = Some(report),
                    CaptureEvent::StoreFailed { error, .. } => {
                        failures.push(format!("storage: {error}"))
                    }
                    CaptureEvent::SourceFailed { reason } => {
                        failures.push(format!("source: {reason}"))
                    }
                    _ => {}
                }
            }
            if worker.settled() {
                break;
            }
            if Instant::now() >= deadline {
                let shutdown = worker.shutdown(Duration::from_secs(10));
                return Err(format!(
                    "timed out waiting for journaled capture; shutdown={shutdown:?}"
                ));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        for event in worker.pump() {
            match event {
                CaptureEvent::JournaledDurable {
                    id: actual,
                    report,
                    manifest_path,
                    ..
                } if actual == id => completed = Some((report, manifest_path)),
                CaptureEvent::JournaledPartial { report, .. } => partial = Some(report),
                CaptureEvent::StoreFailed { error, .. } => {
                    failures.push(format!("storage: {error}"))
                }
                CaptureEvent::SourceFailed { reason } => failures.push(format!("source: {reason}")),
                _ => {}
            }
        }
        if !failures.is_empty() || partial.is_some() {
            return Err(format!(
                "journaled capture incomplete: {}; partial={partial:?}",
                failures.join("; ")
            ));
        }
        let (report, manifest_path) = completed.ok_or("missing journaled durability event")?;
        verify(&report, Some(target_frames))?;
        let bounds = worker
            .snapshot(id)?
            .bounds
            .ok_or("missing capture timing")?;
        let journal = ManifestStore::open(&manifest_path).map_err(|error| error.to_string())?;
        if journal.snapshot().phase != ManifestPhase::AudioDurable
            || journal.snapshot().durable_frames != target_frames
        {
            return Err("journal did not persist complete target frames".into());
        }
        let timing = journal
            .snapshot()
            .timing
            .as_ref()
            .ok_or("journal did not persist capture timing")?;
        if timing.bounds != bounds || timing.approved {
            return Err("journal timing differs or was approved unexpectedly".into());
        }
        let digest = journal
            .snapshot()
            .payload_digest
            .ok_or("journal did not persist the WAV payload digest")?;
        let mut audio = std::fs::File::open(&report.path).map_err(|error| error.to_string())?;
        let (info, actual) =
            jingchen_backend::wav_validation::validate_wav_and_hash(&mut audio, 48_000)
                .map_err(|error| error.to_string())?;
        if digest.frames != target_frames || info.frames != target_frames || digest.sha256 != actual
        {
            return Err("persisted payload digest does not match the WAV data".into());
        }
        println!("JOURNALED elapsed={}ms target={} received={} written={} durable={} checkpoints={} payload_hash_match=true timing={:?} attach_delay_ms={:.3}",
            trigger.elapsed().as_millis(), target_frames, report.received_frames, report.written_frames, report.durable_frames, checkpoints, bounds.timing_quality,
            (bounds.attach_monotonic_seconds - bounds.requested_monotonic_seconds) * 1000.0);
        Ok(())
    }

    fn prewarmed(directory: &Path, config: &InputConfig) -> Result<(), String> {
        let directory = std::fs::canonicalize(directory).map_err(|error| error.to_string())?;
        let mut worker = CpalCaptureWorker::open(config, 128)?;
        worker.set_keep_stream_open(true)?;
        worker.start()?;
        let result = (|| -> Result<(), String> {
            let warm = Instant::now() + Duration::from_millis(250);
            while Instant::now() < warm {
                for event in worker.pump() {
                    if let CaptureEvent::SourceFailed { reason } = event {
                        return Err(format!("prewarm source failed: {reason}"));
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            for cycle in 1..=2 {
                let audio_id = format!("prewarm-{cycle}");
                let manifest = CaptureManifest::new(
                    format!("prewarm-run-{cycle}"),
                    audio_id.clone(),
                    directory.join(format!("{audio_id}.wav")),
                    48_000,
                    (0..6).collect(),
                    48_000,
                    LegacyMetadata {
                        product_model: "hardware-check".into(),
                        record_date: "2026-11-16T19:00:00+08:00".into(),
                        barcode: None,
                        analyse_config: None,
                    },
                    serde_json::json!({}),
                    serde_json::json!({}),
                    serde_json::json!({}),
                )
                .map_err(|error| error.to_string())?;
                let trigger = Instant::now();
                let id = worker.request_journaled_at(
                    1.0,
                    (0..6).collect(),
                    directory.clone(),
                    trigger,
                    manifest,
                )?;
                let deadline = trigger + Duration::from_secs(15);
                let mut completed = None;
                loop {
                    for event in worker.pump() {
                        match event {
                            CaptureEvent::JournaledDurable {
                                id: actual,
                                report,
                                manifest_path,
                                early,
                            } if actual == id => completed = Some((report, manifest_path, early)),
                            CaptureEvent::JournaledPartial { report, .. } => {
                                return Err(format!("prewarmed capture partial: {report:?}"))
                            }
                            CaptureEvent::StoreFailed { error, .. } => {
                                return Err(format!("prewarmed storage failed: {error}"))
                            }
                            CaptureEvent::SourceFailed { reason } => {
                                return Err(format!("prewarmed source failed: {reason}"))
                            }
                            _ => {}
                        }
                    }
                    if completed.is_some() {
                        if let Ok(snapshot) = worker.retire(id) {
                            let (report, path, early) = completed.take().expect("checked above");
                            if !early {
                                return Err(
                                    "prewarmed session did not use independent WASAPI cutoff"
                                        .into(),
                                );
                            }
                            verify(&report, Some(48_000))?;
                            let bounds = snapshot.bounds.ok_or("prewarmed timing is missing")?;
                            let journal =
                                ManifestStore::open(&path).map_err(|error| error.to_string())?;
                            let timing = journal
                                .snapshot()
                                .timing
                                .as_ref()
                                .ok_or("prewarmed journal timing is missing")?;
                            if timing.bounds != bounds || timing.approved {
                                return Err("prewarmed timing was not persisted correctly".into());
                            }
                            println!("PREWARM cycle={cycle} elapsed={}ms frames={} timing={:?} attach_delay_ms={:.3}",
                                trigger.elapsed().as_millis(),report.durable_frames,bounds.timing_quality,
                                (bounds.attach_monotonic_seconds-bounds.requested_monotonic_seconds)*1000.0);
                            break;
                        }
                    }
                    if Instant::now() >= deadline {
                        return Err("timed out waiting for prewarmed session".into());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(())
        })();
        let shutdown = worker.shutdown(Duration::from_secs(10));
        if shutdown.source_quiescent != Some(true) || !shutdown.writers_settled {
            return Err(format!(
                "prewarmed stream did not shut down safely: {shutdown:?}"
            ));
        }
        result
    }

    /// Eight overlapping six-channel windows exercise the live recovery
    /// ledger and independent writers. This is a software consistency check;
    /// an unconnected input cannot establish physical waveform fidelity.
    fn overlap_stress(directory: &Path, config: &InputConfig) -> Result<(), String> {
        use std::collections::BTreeMap;
        use std::io::{Read, Seek, SeekFrom};

        const SESSIONS: usize = 8;
        const SECONDS: u64 = 5;
        const FRAMES: u64 = 48_000 * SECONDS;
        const FRAME_BYTES: u64 = 6 * 4;
        const HEADER: u64 = 58;
        let directory = std::fs::canonicalize(directory).map_err(|e| e.to_string())?;
        let mut worker = CpalCaptureWorker::open(config, 128)?;
        worker.set_keep_stream_open(true)?;
        worker.start()?;
        let test = (|| -> Result<(), String> {
            let warm_deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < warm_deadline {
                for event in worker.pump() {
                    if let CaptureEvent::SourceFailed { reason } = event {
                        return Err(format!("source failed during warmup: {reason}"));
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let started = Instant::now();
            let mut ids = Vec::new();
            let mut complete: BTreeMap<u64, (WavReport, std::path::PathBuf)> = BTreeMap::new();
            let mut checkpoints: BTreeMap<u64, usize> = BTreeMap::new();
            let mut priority_warning = false;
            let deadline = started + Duration::from_secs(SECONDS + 25);
            while complete.len() < SESSIONS {
                if ids.len() < SESSIONS
                    && started.elapsed() >= Duration::from_millis(ids.len() as u64 * 80)
                {
                    let index = ids.len();
                    let audio_id = format!("overlap-{index}");
                    let manifest = CaptureManifest::new(
                        format!("overlap-run-{index}"),
                        audio_id.clone(),
                        directory.join(format!("{audio_id}.wav")),
                        48_000,
                        (0..6).collect(),
                        FRAMES,
                        LegacyMetadata {
                            product_model: "hardware-check".into(),
                            record_date: "2026-11-16T19:00:00+08:00".into(),
                            barcode: None,
                            analyse_config: None,
                        },
                        serde_json::json!({}),
                        serde_json::json!({}),
                        serde_json::json!({}),
                    )
                    .map_err(|error| error.to_string())?;
                    let id = worker.request_journaled_at(
                        SECONDS as f64,
                        (0..6).collect(),
                        directory.clone(),
                        Instant::now(),
                        manifest,
                    )?;
                    ids.push(id);
                }
                for event in worker.pump() {
                    match event {
                        CaptureEvent::JournaledProgress { id, .. } => {
                            if !ids.contains(&id) {
                                return Err("checkpoint for an unknown window".into());
                            }
                            *checkpoints.entry(id).or_default() += 1;
                        }
                        CaptureEvent::JournaledDurable {
                            id,
                            report,
                            manifest_path,
                            ..
                        } => {
                            if !ids.contains(&id)
                                || complete.insert(id, (report, manifest_path)).is_some()
                            {
                                return Err("unexpected or duplicate completion event".into());
                            }
                        }
                        CaptureEvent::JournaledPartial { report, .. } => {
                            return Err(format!("overlap capture partial: {report:?}"))
                        }
                        CaptureEvent::StoreFailed { error, .. } => {
                            return Err(format!("overlap writer failed: {error}"))
                        }
                        CaptureEvent::SourceFailed { reason } => {
                            return Err(format!("overlap source failed: {reason}"))
                        }
                        CaptureEvent::RealtimePriorityDenied => priority_warning = true,
                        _ => {}
                    }
                }
                if Instant::now() >= deadline {
                    return Err("overlap stress timed out".into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }

            let shutdown = worker.shutdown(Duration::from_secs(10));
            if shutdown.source_quiescent != Some(true) || !shutdown.writers_settled {
                return Err(format!(
                    "source did not stop before offline verification: {shutdown:?}"
                ));
            }
            for event in &shutdown.events {
                match event {
                    CaptureEvent::SourceFailed { reason } => {
                        return Err(format!("source failed during shutdown: {reason}"))
                    }
                    CaptureEvent::StoreFailed { error, .. } => {
                        return Err(format!("writer failed during shutdown: {error}"))
                    }
                    CaptureEvent::JournaledPartial { report, .. }
                    | CaptureEvent::Partial { report, .. } => {
                        return Err(format!("partial during shutdown: {report:?}"))
                    }
                    CaptureEvent::RealtimePriorityDenied => priority_warning = true,
                    _ => {}
                }
            }

            let mut bounds = Vec::new();
            for id in &ids {
                if checkpoints.get(id).copied().unwrap_or(0) == 0 {
                    return Err("a stress window had no durable checkpoint".into());
                }
                let (report, path) = complete.get(id).ok_or("missing complete writer")?;
                verify(report, Some(FRAMES))?;
                let snapshot = worker.snapshot(*id)?;
                let timing = snapshot.bounds.ok_or("missing overlap bounds")?;
                let journal = ManifestStore::open(path).map_err(|e| e.to_string())?;
                if journal.snapshot().phase != ManifestPhase::AudioDurable
                    || journal.snapshot().durable_frames != FRAMES
                    || journal
                        .snapshot()
                        .timing
                        .as_ref()
                        .is_none_or(|value| value.bounds != timing || value.approved)
                {
                    return Err("overlap journal differs from the captured window".into());
                }
                jingchen_backend::capture_manifest::verify_recorded_wav_digest(journal.snapshot())
                    .map_err(|e| e.to_string())?;
                bounds.push(timing);
            }

            // Compare every common source interval against the first writer.
            // This checks projection consistency but cannot detect errors
            // shared by all windows or prove a real acoustic signal.
            let base = &bounds[0];
            let mut compared = 0u64;
            let mut initial_bits = [None; 6];
            let mut per_channel_variation = false;
            for index in 1..ids.len() {
                let current = &bounds[index];
                let start = base.retained_start.max(current.retained_start);
                let end = base.retained_end.min(current.retained_end);
                if end <= start {
                    return Err("overlap windows did not share frames".into());
                }
                let mut left =
                    std::fs::File::open(&complete[&ids[0]].0.path).map_err(|e| e.to_string())?;
                let mut right = std::fs::File::open(&complete[&ids[index]].0.path)
                    .map_err(|e| e.to_string())?;
                left.seek(SeekFrom::Start(
                    HEADER + (start - base.retained_start) * FRAME_BYTES,
                ))
                .map_err(|e| e.to_string())?;
                right
                    .seek(SeekFrom::Start(
                        HEADER + (start - current.retained_start) * FRAME_BYTES,
                    ))
                    .map_err(|e| e.to_string())?;
                let mut a = [0u8; 24 * 1024];
                let mut b = [0u8; 24 * 1024];
                let mut remaining = (end - start) * FRAME_BYTES;
                while remaining != 0 {
                    let count = remaining.min(a.len() as u64) as usize;
                    left.read_exact(&mut a[..count])
                        .map_err(|e| e.to_string())?;
                    right
                        .read_exact(&mut b[..count])
                        .map_err(|e| e.to_string())?;
                    if a[..count] != b[..count] {
                        return Err(format!(
                            "window {index} does not match overlapping source frames"
                        ));
                    }
                    for frame in a[..count].chunks_exact(FRAME_BYTES as usize) {
                        for channel in 0..6 {
                            let offset = channel * 4;
                            let bits =
                                u32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap());
                            match initial_bits[channel] {
                                Some(previous) if previous != bits => per_channel_variation = true,
                                None => initial_bits[channel] = Some(bits),
                                _ => {}
                            }
                        }
                    }
                    remaining -= count as u64;
                }
                compared += end - start;
            }
            println!("OVERLAP_STRESS sessions={} channels=6 target_each={} checkpoints_total={} checkpoints_min={} compared_overlap_frames={} hashes_match=true sample_bytes_equal=true per_channel_variation={} physical_alignment=unverified priority_warning={}",
                SESSIONS, FRAMES, checkpoints.values().sum::<usize>(), checkpoints.values().copied().min().unwrap_or(0), compared, per_channel_variation, priority_warning);
            Ok(())
        })();
        let shutdown = worker.shutdown(Duration::from_secs(10));
        if shutdown.source_quiescent != Some(true) || !shutdown.writers_settled {
            return Err(format!(
                "overlap stress shutdown incomplete: {shutdown:?}; original result={test:?}"
            ));
        }
        for event in &shutdown.events {
            match event {
                CaptureEvent::SourceFailed { reason } => {
                    return Err(format!(
                        "late source failure: {reason}; original result={test:?}"
                    ))
                }
                CaptureEvent::StoreFailed { error, .. } => {
                    return Err(format!(
                        "late writer failure: {error}; original result={test:?}"
                    ))
                }
                CaptureEvent::JournaledPartial { report, .. }
                | CaptureEvent::Partial { report, .. } => {
                    return Err(format!(
                        "late partial: {report:?}; original result={test:?}"
                    ))
                }
                _ => {}
            }
        }
        test
    }

    fn partial(directory: &Path, config: &InputConfig) -> Result<(), String> {
        let mut worker = CpalCaptureWorker::open(config, 128)?;
        worker.start()?;
        worker.request(3.0, (0..6).collect(), directory.into())?;
        let start = Instant::now();
        let mut stopped = false;
        let mut partial = None;
        loop {
            for event in worker.pump() {
                match event {
                    CaptureEvent::Partial { report, .. } => partial = Some(report),
                    CaptureEvent::AudioDurable { .. } => {
                        return Err("manual stop reported a complete recording".into())
                    }
                    CaptureEvent::AudioDurableEarly { .. } => {
                        return Err("manual stop reported a complete recording".into())
                    }
                    CaptureEvent::SourceFailed { reason } => {
                        return Err(format!("source failed: {reason}"))
                    }
                    CaptureEvent::StoreFailed { error, .. } => {
                        return Err(format!("storage failed: {error}"))
                    }
                    _ => {}
                }
            }
            if !stopped && start.elapsed() >= Duration::from_millis(1200) {
                worker.stop_partial();
                stopped = true;
            }
            if worker.settled() {
                break;
            }
            if start.elapsed() >= Duration::from_secs(10) {
                return Err("timed out waiting for partial test".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        for event in worker.pump() {
            if let CaptureEvent::Partial { report, .. } = event {
                partial = Some(report);
            }
        }
        let report = partial.ok_or("missing partial WAV report")?;
        verify(&report, None)?;
        if report.durable_frames == 0 || report.durable_frames >= 144_000 {
            return Err("partial frame count is invalid".into());
        }
        println!(
            "PARTIAL stop={}ms frames={} channels=6",
            start.elapsed().as_millis(),
            report.durable_frames
        );
        Ok(())
    }

    fn long_capture(directory: &Path, config: &InputConfig, seconds: u64) -> Result<(), String> {
        let mut worker = CpalCaptureWorker::open(config, 128)?;
        worker.start()?;
        let start = Instant::now();
        worker.request(seconds as f64, (0..6).collect(), directory.into())?;
        let target_frames = seconds
            .checked_mul(48_000)
            .ok_or("target frame count overflow")?;
        let mut received = None;
        let mut final_report = None;
        let mut priority_warning = false;
        let mut checkpoints = 0;
        let mut last_checkpoint_frames = 0;
        let mut failure = None;
        let mut partial_report = None;
        loop {
            for event in worker.pump() {
                match event {
                    CaptureEvent::AudioReceived { frames, .. } => received = Some(frames),
                    CaptureEvent::AudioDurable { report, .. } => final_report = Some(report),
                    CaptureEvent::AudioDurableEarly { report, .. } => final_report = Some(report),
                    CaptureEvent::RealtimePriorityDenied => priority_warning = true,
                    CaptureEvent::DurableProgress { frames, .. } => {
                        checkpoints += 1;
                        last_checkpoint_frames = frames;
                    }
                    CaptureEvent::SourceFailed { reason } => {
                        failure = Some(format!(
                            "source failed at {}ms: {reason}",
                            start.elapsed().as_millis()
                        ));
                    }
                    CaptureEvent::StoreFailed { error, .. } => {
                        failure = Some(format!(
                            "storage failed at {}ms: {error}",
                            start.elapsed().as_millis()
                        ));
                    }
                    CaptureEvent::Partial { report, .. } => {
                        partial_report = Some(report);
                    }
                    _ => {}
                }
            }
            if worker.settled() {
                break;
            }
            if start.elapsed() >= Duration::from_secs(seconds + 15) {
                return Err("timed out waiting for long capture".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        for event in worker.pump() {
            match event {
                CaptureEvent::AudioDurable { report, .. }
                | CaptureEvent::AudioDurableEarly { report, .. } => final_report = Some(report),
                CaptureEvent::Partial { report, .. } => partial_report = Some(report),
                _ => {}
            }
        }
        if let Some(failure) = failure {
            let counts = partial_report.as_ref().map(|report| {
                (
                    report.received_frames,
                    report.written_frames,
                    report.durable_frames,
                )
            });
            println!("LONG_FAIL target_event={received:?} durable_event={} partial_counts={counts:?} checkpoints={checkpoints} last_checkpoint={last_checkpoint_frames} elapsed={}ms fault={failure}",
                final_report.is_some(), start.elapsed().as_millis());
            return Err(failure);
        }
        let report = final_report.ok_or("missing long capture durability report")?;
        verify(&report, Some(target_frames))?;
        if received != Some(target_frames)
            || report.written_frames != target_frames
            || report.received_frames != target_frames
            || checkpoints == 0
            || last_checkpoint_frames == 0
        {
            return Err("long capture target, received, written and durable counts differ".into());
        }
        println!("LONG target={} received={} written={} durable={} checkpoints={} last_checkpoint={} elapsed={}ms fault=none priority_warning={}",
            target_frames, received.unwrap(), report.written_frames, report.durable_frames, checkpoints, last_checkpoint_frames,
            start.elapsed().as_millis(), priority_warning);
        Ok(())
    }

    let directory = tempfile::tempdir()?;
    let input = config().map_err(std::io::Error::other)?;
    let cpu_load = if std::env::args().any(|arg| arg == "--cpu-load") {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = std::sync::Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("capture-check-load".into())
            .spawn(move || {
                let mut value = 1_u64;
                while !worker_stop.load(std::sync::atomic::Ordering::Acquire) {
                    value = std::hint::black_box(
                        value.wrapping_mul(6364136223846793005).wrapping_add(1),
                    );
                }
                std::hint::black_box(value);
            })?;
        println!("CPU_LOAD threads=1");
        Some((stop, thread))
    } else {
        None
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if std::env::args().any(|arg| arg == "--overlap-stress") {
            overlap_stress(directory.path(), &input)
        } else if std::env::args().any(|arg| arg == "--prewarm") {
            prewarmed(directory.path(), &input)
        } else if std::env::args().any(|arg| arg == "--journaled120") {
            journaled(directory.path(), &input, 120)
        } else if std::env::args().any(|arg| arg == "--journaled30") {
            journaled(directory.path(), &input, 30)
        } else if std::env::args().any(|arg| arg == "--journaled") {
            journaled(directory.path(), &input, 1)
        } else if std::env::args().any(|arg| arg == "--long120") {
            long_capture(directory.path(), &input, 120)
        } else if std::env::args().any(|arg| arg == "--long") {
            long_capture(directory.path(), &input, 30)
        } else {
            overlap(directory.path(), &input).and_then(|_| partial(directory.path(), &input))
        }
    }));
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error),
        Err(_) => Some("hardware check panicked".to_owned()),
    };
    if let Some((stop, thread)) = cpu_load {
        stop.store(true, std::sync::atomic::Ordering::Release);
        if thread.join().is_err() {
            let retained = directory.keep();
            return Err(std::io::Error::other(format!(
                "CPU load thread failed; original result={error:?}; partial files retained in {}",
                retained.display()
            ))
            .into());
        }
    }
    if let Some(error) = error {
        let retained = directory.keep();
        return Err(std::io::Error::other(format!(
            "{error}; partial files retained in {}",
            retained.display()
        ))
        .into());
    }
    println!("PASS real WASAPI capture");
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This check requires Windows WASAPI.");
}
