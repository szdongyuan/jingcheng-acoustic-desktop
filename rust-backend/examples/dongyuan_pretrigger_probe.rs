//! Opt-in, read-only Dongyuan pretrigger-ring diagnostic. No physical timing
//! is validated and no recording is written. Run only when the device is idle.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use jingchen_backend::cpal_input::{enumerate, HostKind, InputConfig, InputStream, WasapiQpcValidity};
    use jingchen_backend::pretrigger_alignment::retained_candidates;
    use jingchen_backend::pretrigger_ring::{GenerationTrigger, PretriggerRing, RawPacketQpc, TransferAcknowledgement};
    use jingchen_backend::qpc_alignment::QpcClock;
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    let mut devices = enumerate(HostKind::Wasapi)?.into_iter()
        .filter(|device| device.name.to_lowercase().contains("dongyuan"));
    let device = devices.next().ok_or("Dongyuan WASAPI input not found")?;
    if devices.next().is_some() { return Err("multiple Dongyuan inputs require explicit selection".into()); }
    let config = InputConfig { host: HostKind::Wasapi, device_id: device.id, sample_rate: 48_000,
        channels: 6, channel_scales_v: vec![1.0; 6], max_callback_frames: 8192, queue_capacity: 128, dyblue: None };
    let mut input = InputStream::open(&config)?;
    let clock = QpcClock::new()?;
    let mut ring = PretriggerRing::new(1, 48_000, 6, 16_000, 128, 2, 4 * 1024 * 1024)
        .map_err(|error| format!("ring setup: {error:?}"))?;
    let mut reference = VecDeque::with_capacity(16_000 * 6 + 8192 * 6);
    let mut reference_start = 0_u64;
    input.start()?;
    let result = (|| -> Result<Vec<f32>, String> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(8);
        let mut trigger = None;
        let mut marked_at = None;
        loop {
            while let Some(chunk) = input.try_recv() {
                let qpc = chunk.wasapi_qpc_diagnostic().and_then(|value| {
                    (value.validity == WasapiQpcValidity::Valid).then_some(RawPacketQpc {
                        capture_nanos: value.capture_nanos, callback_nanos: value.callback_nanos,
                    })
                });
                let block = chunk.as_audio_block();
                ring.push(1, block.sample_start, block.data, qpc)
                    .map_err(|error| format!("ring rejected source: {error:?}"))?;
                reference.extend(block.data.iter().copied());
                let oldest = ring.retained_range().ok_or("missing ring range")?.start;
                let remove = usize::try_from(oldest - reference_start).map_err(|error| error.to_string())?
                    .checked_mul(6).ok_or("reference size overflow")?;
                if remove > reference.len() { return Err("reference history is incomplete".into()); }
                reference.drain(..remove);
                reference_start = oldest;
            }
            if let Some(fault) = input.fault() { return Err(format!("input fault: {fault:?}")); }
            if input.backend_faults() != 0 { return Err(format!("backend integrity fault: 0x{:x}", input.backend_faults())); }
            if trigger.is_none() && started.elapsed() >= Duration::from_millis(400) {
                trigger = Some(GenerationTrigger { generation: 1, qpc: clock.stamp().map_err(|error| error.to_string())? });
                marked_at = Some(Instant::now());
            }
            if marked_at.is_some_and(|time| time.elapsed() >= Duration::from_millis(150)) { break; }
            if Instant::now() >= deadline { return Err("timed out waiting for pretrigger input".into()); }
            std::thread::sleep(Duration::from_millis(1));
        }
        let trigger = trigger.ok_or("missing test trigger")?;
        // 500 us is an explicit diagnostic consistency threshold, not a bound
        // on device/trigger accuracy or an approval of the captured window.
        let range = retained_candidates(&ring, trigger, None, 500_000)
            .map_err(|error| format!("cannot locate modeled candidates: {error:?}"))?;
        let retained = ring.retained_range().ok_or("missing retained audio")?;
        let pin = ring.pin(1, range.earliest..retained.end)
            .map_err(|error| format!("cannot pin retained audio: {error:?}"))?;
        let frames = usize::try_from(retained.end - range.earliest).map_err(|error| error.to_string())?;
        let mut saved = vec![0.0_f32; frames.checked_mul(6).ok_or("copy size overflow")?];
        ring.copy_pinned(pin, &mut saved).map_err(|error| format!("copy failed: {error:?}"))?;
        let offset = usize::try_from(range.earliest - reference_start).map_err(|error| error.to_string())?
            .checked_mul(6).ok_or("reference offset overflow")?;
        if !saved.iter().zip(reference.iter().skip(offset)).all(|(left, right)| left.to_bits() == right.to_bits())
            || reference.len().saturating_sub(offset) != saved.len() {
            return Err("retained multichannel samples differ from the source sequence".into());
        }
        // This owned buffer is the recovery cache for this diagnostic and is
        // kept alive until the stream has stopped and its prefix is checked.
        ring.acknowledge_transfer(pin, TransferAcknowledgement::RecoveryCacheAccepted)
            .map_err(|error| format!("cannot acknowledge retained copy: {error:?}"))?;
        let until = Instant::now() + Duration::from_secs(2);
        while input.clean_through_frames().is_none_or(|frame| frame < retained.end) {
            if input.fault().is_some() || input.backend_faults() != 0 { return Err("source fault before packet release".into()); }
            if Instant::now() >= until { return Err("packet release cutoff was not confirmed".into()); }
            std::thread::sleep(Duration::from_millis(1));
        }
        println!("PRETRIGGER retained={}..{} candidates={}..={} copied_frames={} source_match=true clean_through={} physical_alignment=unverified",
            retained.start, retained.end, range.earliest, range.latest, frames,
            input.clean_through_frames().unwrap_or(0));
        Ok(saved)
    })();
    let stopped = input.stop(Duration::from_secs(5));
    if !stopped.clean() { return Err(format!("pretrigger probe could not safely stop: {stopped:?}").into()); }
    let saved = result.map_err(std::io::Error::other)?;
    std::hint::black_box(saved);
    Ok(())
}

#[cfg(not(windows))]
fn main() { eprintln!("This probe requires Windows WASAPI."); }
