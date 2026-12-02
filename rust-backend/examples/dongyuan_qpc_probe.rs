//! Explicitly opted-in WASAPI timestamp probe. This does not validate a
//! physical trigger or prove the sound card's analog timing accuracy.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use jingchen_backend::cpal_input::{enumerate, HostKind, InputConfig, InputStream};
    use jingchen_backend::qpc_alignment::{align_wasapi_packet, QpcClock};
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    let mut candidates = enumerate(HostKind::Wasapi)?.into_iter()
        .filter(|device| device.name.to_lowercase().contains("dongyuan"));
    let device = candidates.next().ok_or("Dongyuan WASAPI input not found")?;
    if candidates.next().is_some() { return Err("multiple Dongyuan inputs require explicit selection".into()); }
    let config = InputConfig { host:HostKind::Wasapi, device_id:device.id, sample_rate:48_000,
        channels:6, channel_scales_v: vec![1.0; 6], max_callback_frames:8192, queue_capacity:128, dyblue:None };
    let mut input = InputStream::open(&config)?;
    let clock = QpcClock::new()?;
    input.start()?;
    let result = (|| -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let trigger = clock.stamp().map_err(|error| error.to_string())?;
        let mut previous_packet: Option<(u64, u64)> = None;
        let mut min_delta_error_ns: Option<i128> = None;
        let mut max_delta_error_ns: Option<i128> = None;
        let mut next_sample = 0_u64;
        let mut packets = 0usize;
        let mut missing = 0usize;
        let mut reasons: BTreeMap<String, (usize, String)> = BTreeMap::new();
        while packets < 50 {
            if let Some(chunk) = input.try_recv() {
                let timestamp = chunk.wasapi_capture_qpc_100ns();
                let block = chunk.as_audio_block();
                if block.sample_start != next_sample || block.capture_clock_verified {
                    return Err("packet order or unverified clock state is inconsistent".into());
                }
                let frames = u64::try_from(block.data.len() / 6).map_err(|error| error.to_string())?;
                if let Some(timestamp) = timestamp {
                    if let Some((previous, previous_frames)) = previous_packet {
                        if timestamp <= previous {
                            return Err("WASAPI packet QPC timestamps did not advance".into());
                        }
                        // This compares reported packet starts with the nominal
                        // preceding frame duration. It is diagnostic only and
                        // does not bound ADC or external trigger error.
                        let observed_scaled = i128::from(timestamp - previous) * 100 * 48_000;
                        let expected_scaled = i128::from(previous_frames) * 1_000_000_000;
                        let error_ns = (observed_scaled - expected_scaled) / 48_000;
                        min_delta_error_ns = Some(min_delta_error_ns.map_or(error_ns, |old| old.min(error_ns)));
                        max_delta_error_ns = Some(max_delta_error_ns.map_or(error_ns, |old| old.max(error_ns)));
                    }
                    let alignment = align_wasapi_packet(trigger, timestamp, frames, 48_000, None)
                        .map_err(|error| error.to_string())?;
                    if alignment.with_assumed_errors.is_some() { return Err("unknown physical error became verified".into()); }
                    let now = clock.stamp().map_err(|error| error.to_string())?;
                    let packet_scaled = u128::from(timestamp) * now.frequency_hz() as u128;
                    let current_scaled = now.ticks() as u128 * 10_000_000;
                    if packet_scaled > current_scaled + now.frequency_hz() as u128 + 10_000_000 {
                        return Err("packet QPC is unexpectedly in the future".into());
                    }
                    previous_packet = Some((timestamp, frames));
                } else {
                    missing += 1;
                    previous_packet = None;
                    let (reason, delta) = if let Some(diagnostic) = chunk.wasapi_qpc_diagnostic() {
                        let delta = if diagnostic.capture_nanos >= diagnostic.callback_nanos {
                            format!("+{}", diagnostic.capture_nanos - diagnostic.callback_nanos)
                        } else {
                            format!("-{}", diagnostic.callback_nanos - diagnostic.capture_nanos)
                        };
                        (format!("{:?}(callback_zero={})", diagnostic.validity, diagnostic.callback_nanos == 0), delta)
                    } else { ("diagnostic unavailable".into(), "unknown".into()) };
                    let entry = reasons.entry(reason).or_insert((0,delta));
                    entry.0 += 1;
                }
                next_sample = next_sample.checked_add(frames).ok_or("sample count overflow")?;
                packets += 1;
            } else {
                if let Some(fault) = input.fault() { return Err(format!("input fault: {fault:?}")); }
                if input.backend_faults() != 0 { return Err(format!("backend integrity fault: 0x{:x}",input.backend_faults())); }
                if Instant::now() >= deadline { return Err("timed out waiting for QPC packets".into()); }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        println!("QPC packets={packets} frames={next_sample} frequency={}Hz usable={} unavailable={missing} physical_alignment=unverified",clock.frequency_hz(),packets-missing);
        if let (Some(min), Some(max)) = (min_delta_error_ns, max_delta_error_ns) {
            println!("QPC adjacent_nominal_error_ns_min={min} max={max}; diagnostic_only=true");
        }
        for (reason,(count,delta)) in reasons {
            println!("QPC unavailable_reason={reason} count={count} first_capture_minus_callback_ns={delta}");
        }
        if missing != 0 { return Err(format!("{missing} WASAPI packets lacked a usable QPC timestamp")); }
        Ok(())
    })();
    let stopped = input.stop(Duration::from_secs(5));
    if !stopped.clean() { return Err(format!("QPC probe could not safely stop: {stopped:?}").into()); }
    result.map_err(std::io::Error::other)?;
    Ok(())
}

#[cfg(not(windows))]
fn main() { eprintln!("This probe requires Windows WASAPI."); }
