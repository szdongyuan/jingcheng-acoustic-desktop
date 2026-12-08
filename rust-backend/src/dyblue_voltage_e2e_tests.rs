//! Closed loop through the commissioned Dyblue RPC, resident input, and saved run.
//! The only simulated hardware is the VE3668N and the WASAPI callback sink.

use super::{
    develop_analysis_store::AnalysisStore,
    develop_capture_plan::{
        frozen_golden_references, CapturePlan, GoldenReferenceTiming, GOLDEN_REFERENCES,
    },
    develop_capture_recovery_rpc,
    develop_live_monitor::DevelopLiveMonitor,
    develop_playback_input, develop_run_audio_export, develop_run_data_export,
    rpc_dispatch_tests::{
        bind_card_to, init_capture_fixture, poll, Fixture, RpcHarness, CONFIG, DEADLINE,
    },
};
use jingchen_backend::{
    develop_analysis_inputs::{FrozenDevelopAnalysis, RegisteredPcmFacts},
    develop_capture_audio::{DevelopArtifactIdentity, DevelopAudioSpec},
    dyblue_protocol::{DyblueInputType, DYBLUE_DEFAULT_INPUT_TYPE},
    live_monitor_output::MonitorCallbackSlot,
    playback_output::render_clip_to_vec,
    wav_store::WavSpec,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, BufRead, BufReader, Cursor, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const RATE: u32 = 51_200; // Native VE3668N rate; 256 samples span five 1 kHz cycles.
const PERIOD: usize = 256;
const ADC: f64 = 8_388_608.0;
const RANGES: [f64; 4] = [0.1, 0.5, 1.0, 10.0];
const DEVICE: &str = "dyblue:voltage-e2e";
const ROWS: [(&str, f64, f64, f64); 2] = [
    ("quiet", 0.0001, 40.0, -80.0),
    ("standard", 0.05, 93.9794, -26.0206),
];

fn volts(frame: usize, rms: f64) -> f64 {
    rms * std::f64::consts::SQRT_2
        * (std::f64::consts::TAU * 5.0 * (frame % PERIOD) as f64 / PERIOD as f64).sin()
}

struct Register {
    mode: DyblueInputType,
    range: String,
    sensitivity: f64,
    divisor: f64,
}

struct Firmware {
    channels: [Register; 2],
    verified_setups: usize,
    opens: Vec<[(String, DyblueInputType); 2]>,
    violations: Vec<String>,
}

struct Card {
    endpoint: Value,
    state: Arc<Mutex<Firmware>>,
    rms_bits: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Card {
    fn new() -> Self {
        // The firmware accepts two independent TCP connections on this port:
        // attributes on the control connection, OPEN2/READBUF2 on the data connection.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = json!({"ip":"127.0.0.1","port":listener.local_addr().unwrap().port()});
        let state = Arc::new(Mutex::new(Firmware {
            channels: std::array::from_fn(|_| Register {
                mode: DYBLUE_DEFAULT_INPUT_TYPE,
                range: "10".into(),
                sensitivity: 0.05,
                divisor: ADC / 10.0 * 0.05,
            }),
            verified_setups: 0,
            opens: Vec::new(),
            violations: Vec::new(),
        }));
        let rms_bits = Arc::new(AtomicU64::new(ROWS[0].1.to_bits()));
        let stop = Arc::new(AtomicBool::new(false));
        let (registers, stimulus, quit) = (state.clone(), rms_bits.clone(), stop.clone());
        let worker = thread::spawn(move || {
            let mut peers = Vec::new();
            while !quit.load(Relaxed) {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let (registers, stimulus) = (registers.clone(), stimulus.clone());
                        peers.push(thread::spawn(move || {
                            if let Err(error) = serve_card(socket, &registers, &stimulus) {
                                if !matches!(
                                    error.kind(),
                                    io::ErrorKind::ConnectionReset
                                        | io::ErrorKind::ConnectionAborted
                                        | io::ErrorKind::BrokenPipe
                                ) {
                                    panic!("VE3668N peer: {error}");
                                }
                            }
                        }));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(err) => panic!("VE3668N accept: {err}"),
                }
            }
            for peer in peers {
                peer.join().unwrap();
            }
        });
        Self {
            endpoint,
            state,
            rms_bits,
            stop,
            worker: Some(worker),
        }
    }

    fn tone(&self, rms: f64) {
        self.rms_bits.store(rms.to_bits(), Relaxed);
    }

    fn assert_stream(&self, range: f64, mode_ch2: DyblueInputType, opens_before: usize) {
        let state = self.state.lock().unwrap();
        assert!(
            state.violations.is_empty(),
            "protocol violations: {:?}",
            state.violations
        );
        assert!(
            state.opens.len() > opens_before,
            "no stream opened for {range} V: {:?}",
            state.opens
        );
        let token = jingchen_backend::dyblue_protocol::canonical_range(range).unwrap();
        assert_eq!(
            state.opens.last().unwrap(),
            &[(token.to_owned(), DyblueInputType::Iepe), (token.to_owned(), mode_ch2)]
        );
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

fn serve_card(socket: TcpStream, state: &Mutex<Firmware>, rms_bits: &AtomicU64) -> io::Result<()> {
    const MASK: &str = "00000203"; // two analog lanes + DIN1
    const INPUT_TYPE_READ: u8 = 1 << 4;
    const SENSITIVITY_READ: u8 = 1 << 1;
    const VOLTAGE_READBACKS: u8 = 0b1_1101;
    let expected_readbacks = |reg: &Register| {
        VOLTAGE_READBACKS | if reg.mode == DyblueInputType::Iepe { SENSITIVITY_READ } else { 0 }
    };
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(DEADLINE))?;
    socket.set_write_timeout(Some(DEADLINE))?;
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    let mut stage = [0; 2];
    let mut readbacks = [0_u8; 2];
    let mut configuring = false;
    let mut data = None;
    let mut frame = 0;
    let mut clock = Instant::now();
    let channel = |s: &str| match s {
        "voltage0" => Some(0),
        "voltage1" => Some(1),
        _ => None,
    };
    while socket.read_line(&mut line)? != 0 {
        let tokens: Vec<_> = line.split_ascii_whitespace().collect();
        match tokens.as_slice() {
            ["READ", "iio:device0", rest @ ..] => {
                let mut registers = state.lock().unwrap();
                let value = match *rest {
                    ["MachineId"] => Some("voltage-e2e".into()),
                    ["Model"] => Some("VE3668N".into()),
                    ["DeviceStatus"] => Some("Available".into()),
                    ["SamplingFrequency"] => Some(RATE.to_string()),
                    ["INPUT", name, attr] => channel(name).and_then(|ch| {
                        let expected_stage = if attr == "InputType" { 1 } else { 3 };
                        if configuring && (stage[ch] != expected_stage
                            || (attr == "AccelSensitivity" && registers.channels[ch].mode != DyblueInputType::Iepe)) {
                            registers.violations.push(format!(
                                "read {name} {attr} at stage {}, expected {expected_stage}",
                                stage[ch]
                            ));
                        }
                        let reg = &registers.channels[ch];
                        let (bit, value) = match attr {
                            "InputType" => (INPUT_TYPE_READ, reg.mode.as_wire().into()),
                            "InputRange" => (1, reg.range.clone()),
                            "AccelSensitivity" => (SENSITIVITY_READ, reg.sensitivity.to_string()),
                            "ScaleMultiplier" => (4, "1".into()),
                            "ScaleDivisor" => (8, reg.divisor.to_string()),
                            _ => return None,
                        };
                        if configuring {
                            let expected = registers.channels.each_ref().map(expected_readbacks);
                            let complete_before = readbacks == expected;
                            readbacks[ch] |= bit;
                            if !complete_before && readbacks == expected && stage == [3, 3] {
                                registers.verified_setups += 1;
                            }
                        }
                        Some(value)
                    }),
                    _ => panic!("unexpected READ: {line}"),
                };
                drop(registers);
                match value {
                    Some(value) => write!(socket.get_mut(), "{}\n{value}\n", value.len())?,
                    None => writeln!(socket.get_mut(), "-22")?,
                }
            }
            ["WRITE", "iio:device0", rest @ .., len] => {
                let mut bytes = vec![0; len.parse().unwrap()];
                socket.read_exact(&mut bytes)?;
                let value = std::str::from_utf8(&bytes).unwrap();
                match *rest {
                    ["SamplingFrequency"] => {
                        assert_eq!(value.parse::<u32>().unwrap(), RATE);
                        configuring = true;
                    }
                    ["DeviceMode"] => assert_eq!(value, "Master"),
                    ["TransferMode"] => assert_eq!(value, "Online"),
                    ["TriggerMode"] => assert_eq!(value, "Default"),
                    ["SamplingSize"] => assert_eq!(value, "4294967295"),
                    ["INPUT", name, attr] => {
                        let ch = channel(name).unwrap();
                        let mut registers = state.lock().unwrap();
                        let reg = &mut registers.channels[ch];
                        let (expected, next, valid) = match attr {
                            "InputType" => {
                                reg.mode = DyblueInputType::from_wire(value).unwrap();
                                (0, 1, true)
                            }
                            "AccelSensitivity" => {
                                reg.sensitivity = value.parse().unwrap();
                                (1, 2, reg.mode == DyblueInputType::Iepe && value == "1.0")
                            }
                            "InputRange" => {
                                let range: f64 = value.parse().unwrap();
                                assert_eq!(
                                    jingchen_backend::dyblue_protocol::canonical_range(range),
                                    Some(value)
                                );
                                reg.range = value.into();
                                // Real firmware latches divisor here, not on sensitivity writes.
                                if reg.mode == DyblueInputType::Iepe {
                                    reg.divisor = ADC / range * reg.sensitivity;
                                    (2, 3, reg.sensitivity == 1.0)
                                } else {
                                    reg.divisor = 1_000_000.0;
                                    (1, 3, true)
                                }
                            }
                            _ => panic!("unexpected channel WRITE: {line} {value}"),
                        };
                        if !configuring || !valid || stage[ch] != expected
                            || (expected != 0 && readbacks[ch] & INPUT_TYPE_READ == 0)
                        {
                            registers
                                .violations
                                .push(format!("{name} {attr}={value} at stage {}", stage[ch]));
                        }
                        stage[ch] = next;
                    }
                    _ => panic!("unexpected WRITE: {line}"),
                }
                writeln!(socket.get_mut(), "{len}")?;
            }
            ["OPEN2", "iio:device0", "1", MASK, "CYCLIC"] => {
                let mut registers = state.lock().unwrap();
                if registers.verified_setups != registers.opens.len() + 1 {
                    registers
                        .violations
                        .push("OPEN2 without one complete, verified control setup".into());
                }
                data = Some(registers.channels.each_ref().map(|reg| reg.divisor));
                let setup = registers.channels.each_ref().map(|reg| (reg.range.clone(), reg.mode));
                registers.opens.push(setup);
                clock = Instant::now();
                writeln!(socket.get_mut(), "0")?;
            }
            ["READBUF2", "iio:device0", requested] => {
                let divisors = data.expect("READBUF2 before OPEN2");
                let frames = (requested.parse::<usize>().unwrap() / 12).min(512);
                clock += Duration::from_secs_f64(frames as f64 / f64::from(RATE));
                thread::sleep(clock.saturating_duration_since(Instant::now()));
                let rms = f64::from_bits(rms_bits.load(Relaxed));
                let mut packet = format!("{}\n{MASK}\n", frames * 12).into_bytes();
                for _ in 0..frames {
                    for (ch, divisor) in divisors.into_iter().enumerate() {
                        let v = if ch == 0 {
                            volts(frame, rms)
                        } else {
                            -volts(frame, 0.007)
                        };
                        let count = (v * divisor).round() as i32;
                        assert!((-8_388_608..8_388_608).contains(&count));
                        // The top byte is not part of the signed ADC sample.
                        packet.extend_from_slice(&[
                            (count & 255) as u8,
                            (count >> 8) as u8,
                            (count >> 16) as u8,
                            0xa5,
                        ]);
                    }
                    packet.extend_from_slice(&((frame & 1) as u32).to_le_bytes());
                    frame += 1;
                }
                socket.get_mut().write_all(&packet)?;
            }
            ["CLOSE", "iio:device0"] => break,
            _ => panic!("unexpected VE3668N command: {line}"),
        }
        line.clear();
    }
    if configuring && stage != [3, 3] {
        state
            .lock()
            .unwrap()
            .violations
            .push(format!("incomplete setup: {stage:?}"));
    }
    Ok(())
}

// Render at the source rate, with a realistic startup backlog (160 ms).
// Waiting for the preview's later SPL snapshot would overfill the queue and
// activate the production clock-drift resampler even though both rates match.
fn headless_monitor() -> (Arc<DevelopLiveMonitor>, mpsc::Receiver<Vec<f32>>) {
    let (output, rendered) = mpsc::channel();
    let monitor =
        DevelopLiveMonitor::with_runner(Arc::new(move |_, rate, initial, control, _, session| {
            assert_eq!(rate, RATE);
            let deadline = Instant::now() + DEADLINE;
            while control.published_frames() < (32 * PERIOD) as u64 {
                if session.is_stopped() || control.is_sender_finished() {
                    return Ok(());
                }
                assert!(Instant::now() < deadline, "monitor did not prebuffer");
                thread::sleep(Duration::from_millis(2));
            }
            let mut slot = MonitorCallbackSlot::new(session.clone(), initial, rate, 1);
            let mut samples = vec![0.0; 16 * PERIOD];
            slot.fill(&mut samples);
            assert_eq!(control.snapshot().underruns, 0);
            let _ = output.send(samples.split_off(6 * PERIOD)); // outside 20 ms fade-in
            while !session.is_stopped() {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }));
    (Arc::new(monitor), rendered)
}

fn db(amplitude: f64) -> f64 {
    20.0 * amplitude.log10()
}

fn close(label: &str, actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{label}: {actual:.9} vs {expected:.9} ± {tolerance}"
    );
}

fn spread(label: &str, values: &[f64], max: f64) {
    let low = values.iter().copied().reduce(f64::min).unwrap();
    let high = values.iter().copied().reduce(f64::max).unwrap();
    assert!(
        high - low < max,
        "{label}: {values:?}, spread {} >= {max}",
        high - low
    );
}

fn rms_and_peak(samples: &[f32]) -> (f64, f64) {
    assert!(
        samples.len() >= PERIOD && samples.len() % PERIOD == 0,
        "incomplete tone periods"
    );
    let peak = samples
        .iter()
        .map(|&s| f64::from(s).abs())
        .fold(0.0, f64::max);
    let rendered_rms =
        (samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt();
    (rendered_rms, peak)
}

fn amplitude(label: &str, samples: &[f32], range: f64, rms: f64, rms_db: f64) -> [f64; 2] {
    let (rendered_rms, peak) = rms_and_peak(samples);
    close(label, db(rendered_rms), rms_db, 0.01);
    let expected_peak = (rms * std::f64::consts::SQRT_2 * ADC / range).round() * range / ADC;
    close(label, peak, expected_peak, 1e-6);
    if rms == ROWS[1].1 {
        close(label, peak, 0.0707107, 1e-6);
        close(label, db(peak), -23.0103, 0.01);
    } else {
        close(label, db(peak), -76.9897, 0.05);
    }
    [db(rendered_rms), db(peak)]
}

fn assert_unquantized_renderers(plan: &CapturePlan) {
    let frames = 32 * PERIOD; // the headless callback starts at its 160 ms watermark
    let samples: Vec<f32> = (0..frames)
        .map(|frame| volts(frame, 0.0001) as f32)
        .collect();
    let (monitor, rendered) = headless_monitor();
    let mut sender = monitor
        .start_for_window("unquantized", plan.config_id, plan, RATE, 1, || Ok(None))
        .expect("enable the 0 dB headless live monitor");
    for (packet, block) in samples.chunks(PERIOD).enumerate() {
        sender.publish((packet * PERIOD) as u64, Instant::now(), block);
    }
    let live = rendered.recv_timeout(DEADLINE).unwrap();
    monitor.stop_all();

    let spec = WavSpec {
        sample_rate: RATE,
        channels: 1,
        expected_frames: frames as u64,
    };
    let mut wav = spec.float32_finished_header().unwrap();
    wav.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    let historical = render_clip_to_vec(Cursor::new(wav), vec![0], 0..frames as u64, 0.0).unwrap();
    for (label, samples) in [
        ("unquantized live monitor", live),
        ("unquantized playback", historical),
    ] {
        let (rms, peak) = rms_and_peak(&samples);
        close(label, db(rms), -80.0000, 0.01);
        close(label, db(peak), -76.9897, 0.01);
    }
}

fn edit_range(rpc: &mut RpcHarness, asset: &mut Value, range: f64) {
    for channel in 0..2 {
        let next = rpc.ok("devices.save_managed_calibration", json!({"hardware_id":asset["hardware_id"],
            "expected_hardware_revision":asset["hardware_revision"],"expected_calibration_revision":asset["calibration_revision"],
            "channel_index":channel,"range_only":true,"full_scale_v_peak":range}))["managed_input"].clone();
        for field in ["calibration", "hardware_revision", "calibration_revision"] {
            assert_eq!(
                next[field], asset[field],
                "{field} changed on range-only edit"
            );
        }
        assert_eq!(next["channel_ranges"][channel]["full_scale_v_peak"], range);
        *asset = next;
    }
}

fn edit_ch2_mode(rpc: &mut RpcHarness, asset: &Value, mode: DyblueInputType) -> Value {
    rpc.ok("devices.save_managed_calibration", json!({"hardware_id":asset["hardware_id"],
        "expected_hardware_revision":asset["hardware_revision"],"expected_calibration_revision":asset["calibration_revision"],
        "channel_index":1,"range_only":true,"dyblue_input_type":mode}))["managed_input"].clone()
}

fn measure(rpc: &mut RpcHarness, asset: &Value, job: usize, channel: u16, purpose: &str) -> (String, Value) {
    let binding = rpc.ok(
        "devices.native_binding",
        json!({"hardware_id":asset["hardware_id"]}),
    );
    let job_id = format!("{job:032x}");
    rpc.ok("devices.calibration_start", json!({"hardware_id":asset["hardware_id"], "job_id":job_id,
        "expected_hardware_revision":asset["hardware_revision"],"expected_calibration_revision":asset["calibration_revision"],
        "expected_binding_revision":binding["binding_revision"],"channel_index":channel,"reference_db":94,
        "level_correction_db":0.0,"purpose":purpose,"duration_s":2}));
    let reading = poll(
        || rpc.ok("devices.calibration_status", json!({"job_id":job_id})),
        |s| {
            matches!(
                s["phase"].as_str(),
                Some("measured" | "failed" | "cancelled")
            )
        },
    );
    assert_eq!(reading["phase"], "measured", "{purpose} {job}: {reading}");
    (job_id, reading)
}

fn run_playback(db_path: &Path, run: &Value, start: u64, end: u64) -> Vec<f32> {
    let request = develop_playback_input::RunPlaybackRequest::read(&json!({"run_id":run["run_id"],
        "audio_id":run["audio_id"],"channel_indices":[0],"gain_db":0.0,
        "start_frame":start.to_string(),"end_frame":end.to_string()}))
    .unwrap();
    let clip = develop_playback_input::open(db_path, &request, Arc::default()).unwrap();
    assert_eq!(clip.columns, [0]);
    render_clip_to_vec(clip.reader, clip.columns, clip.range, clip.gain_db).unwrap()
}

fn verify_capture(db_path: &Path, run: &Value, encoding: &str, sample_format: &str) -> Value {
    let run_id = run["run_id"].as_str().unwrap();
    let audio_id = run["audio_id"].as_str().unwrap();
    let audio = AnalysisStore::new(db_path)
        .registered_audio(run_id, audio_id)
        .unwrap();
    assert_eq!(audio.container_format(), encoding);
    let (_, hardware, _) = audio.frozen_inputs();
    let hardware: Value = serde_json::from_str(hardware).unwrap();
    assert_eq!(
        hardware["capture_artifacts"]["sample_format"],
        sample_format
    );
    let mut source =
        develop_capture_recovery_rpc::open_analysis_capture(db_path, &audio, || false).unwrap();
    let analysis = FrozenDevelopAnalysis::decode(
        source.pcm_facts(),
        source.config_json(),
        source.calibration_json(),
    )
    .unwrap();
    let mut goldens = source.golden_references().map(|reference| {
        assert_eq!(reference["state"], "frozen");
        let evidence = serde_json::from_value(reference["evidence"].clone()).unwrap();
        analysis
            .reopen_goldens(
                &db_path.with_file_name("golden_samples"),
                &evidence,
                &|| false,
            )
            .unwrap()
    });
    assert_eq!(analysis.has_required_goldens().unwrap(), goldens.is_some());
    let analyzed = source
        .with_verified_pcm(&|| false, |pcm| match &mut goldens {
            Some(goldens) => analysis.analyze_verified_pcm_with_goldens(pcm, goldens, || false),
            None => analysis.analyze_verified_pcm(pcm, || false),
        })
        .unwrap()
        .unwrap();
    serde_json::to_value(analyzed).unwrap()
}

#[test]
fn closed_loop_matrix() {
    let card = Card::new();
    let fixture = Fixture::new(true);
    let db_path = fixture.data_dir.join("run_v2.db");
    let legacy = seed_v2(&fixture.data_dir);
    assert_eq!(db_version(&db_path), 2);
    let legacy_analysis = verify_capture(&db_path, &legacy, "WAV_PCM", "PCM_S16LE");
    let golden_fft = &legacy_analysis["channels"][0]["fft"];
    assert_eq!(golden_fft["golden_mode"], "delta");
    let (tone_bin, _) = golden_fft["frequencies_hz"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(bin, hz)| (bin, (hz.as_f64().unwrap() - 1000.0).abs()))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    let tone_delta = golden_fft["levels_db"][tone_bin].as_f64().unwrap();
    close(
        "legacy 1 kHz Golden delta",
        tone_delta,
        db(0.05 / 0.04),
        0.05,
    );
    let legacy_playback = run_playback(&db_path, &legacy, 0, u64::from(RATE));
    let legacy_mono = export_mono(&db_path, &legacy, "legacy-before.zip", 16);

    let (monitor, rendered_monitor) = headless_monitor();
    let mut rpc = RpcHarness::with_monitor(&fixture, monitor.clone());
    assert_eq!(db_version(&db_path), 3);
    rpc.ok(
        "devices.dyblue_endpoints_save",
        json!({"endpoints":[card.endpoint]}),
    );
    let asset = rpc.ok(
        "devices.register_managed_input",
        json!({"host":"Dyblue","alias":"VE3668N",
        "device_id":DEVICE,"sample_rate":RATE,"channels":2}),
    )["managed_input"]
        .clone();
    bind_card_to(&mut rpc, &asset, Value::Null, DEVICE);
    let mut asset = rpc.ok("devices.save_managed_calibration", json!({"hardware_id":asset["hardware_id"],
        "expected_hardware_revision":asset["hardware_revision"],"expected_calibration_revision":asset["calibration_revision"],
        "channel_index":0,"trusted":true,"correction_db":120.0,"standard_spl":94.0,"snapshot_copy":true}))["managed_input"].clone();
    assert_eq!(asset["calibration"]["version"], 2);
    assert_eq!(asset["calibration"]["channels"][0]["standard_spl"], 94.0);
    asset = edit_ch2_mode(&mut rpc, &asset, DyblueInputType::SingleEnded);
    init_capture_fixture(&fixture, &asset["hardware_id"], 2.0);
    {
        let db = Connection::open(&fixture.db_path).unwrap();
        // Verify physical ADC amplitudes independently of the optional high-pass filter.
        db.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN output_device_name TEXT;
            ALTER TABLE test_config_table ADD COLUMN output_device_hostapi TEXT;
            ALTER TABLE test_config_table ADD COLUMN output_device_samplerate REAL;
            ALTER TABLE test_config_table ADD COLUMN capture_highpass_20hz_enabled INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE channel_config_table ADD COLUMN loudness_unit TEXT;
            ALTER TABLE channel_config_table ADD COLUMN spl_time_constant REAL;
            UPDATE channel_config_table SET loudness_unit='phon',spl_time_constant=0.125;",
        )
        .unwrap();
        db.execute("UPDATE test_config_table SET input_device_samplerate=?1, analysis_duration=1.0,
            analysis_window_offset_ms=500, output_device_name='headless WASAPI', output_device_hostapi='Windows WASAPI',
            output_device_samplerate=?1", [RATE]).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let plan = CapturePlan::read(&tx, CONFIG.parse().unwrap(), &json!({})).unwrap();
        assert_unquantized_renderers(&plan);
    }
    let mut observations = [Vec::new(), Vec::new()];
    let mut generation = None;
    let mut float_run = None;
    for range in RANGES {
        let opens_before = card.state.lock().unwrap().opens.len();
        edit_range(&mut rpc, &mut asset, range);
        for (index, (name, rms, spl, rms_db)) in ROWS.into_iter().enumerate() {
            let label = format!("{name} at ±{range} V");
            card.tone(rms);
            let accepted = rpc.ok("develop.capture_start", json!({"config_id":CONFIG}));
            let run_id = &accepted["run_id"];
            let preview = poll(
                || rpc.ok("develop.live_preview", json!({"run_id":run_id})),
                |p| {
                    let view = &p["snapshot"];
                    let frame = |key: &str| {
                        view[key]
                            .as_str()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0)
                    };
                    p["phase"] == "ended"
                        || (frame("end_frame").saturating_sub(frame("source_start_frame"))
                            >= u64::from(RATE)
                            && view["channels"][0]["spl"]["status"] == "measured"
                            && p["loudness"][0]["status"] == "measured")
                },
            );
            let view = &preview["snapshot"];
            let live_ch = &view["channels"][0];
            let live_spl = live_ch["spl"]["level_db"]
                .as_f64()
                .unwrap_or_else(|| panic!("{label}: {preview}"));
            close(&format!("{label} live preview"), live_spl, spl, 0.01);
            let live_spec_freqs = live_ch["spectrum"]["frequencies_hz"]
                .as_array()
                .unwrap_or_else(|| panic!("{label} missing live spectrum: {preview}"));
            let live_spec_levels = live_ch["spectrum"]["levels_db"]
                .as_array()
                .unwrap_or_else(|| panic!("{label} missing live spectrum levels: {preview}"));
            assert!(
                !live_spec_freqs.is_empty() && live_spec_freqs.len() <= 160,
                "{label}: invalid spectrum len {}",
                live_spec_freqs.len()
            );
            assert_eq!(live_spec_freqs.len(), live_spec_levels.len());
            let live_oct_freqs = live_ch["octave"]["frequencies_hz"]
                .as_array()
                .unwrap_or_else(|| panic!("{label} missing live octave: {preview}"));
            let live_oct_levels = live_ch["octave"]["levels_db"]
                .as_array()
                .unwrap_or_else(|| panic!("{label} missing live octave levels: {preview}"));
            assert!(
                !live_oct_freqs.is_empty() && live_oct_freqs.len() <= 32,
                "{label}: invalid octave len {}",
                live_oct_freqs.len()
            );
            let oct_1k_idx = live_oct_freqs
                .iter()
                .position(|f| (f.as_f64().unwrap_or(0.0) - 1000.0).abs() < 1e-6)
                .expect("1000 Hz band in live octave");
            let oct_1k_db = live_oct_levels[oct_1k_idx]
                .as_f64()
                .unwrap_or_else(|| panic!("{label} null 1000 Hz octave bar: {preview}"));
            close(&format!("{label} live 1/3-octave 1 kHz"), oct_1k_db, spl, 0.5);
            let live_spl_trace = live_ch["spl_trace"]["levels_db"]
                .as_array()
                .unwrap_or_else(|| panic!("{label} missing live spl_trace: {preview}"));
            assert!(!live_spl_trace.is_empty() && live_spl_trace.len() <= 240);
            let live_loud_trace = live_ch["loudness_trace"]["values"]
                .as_array()
                .unwrap_or_else(|| panic!("{label} missing live loudness_trace: {preview}"));
            assert!(!live_loud_trace.is_empty() && live_loud_trace.len() <= 240);
            assert_eq!(live_ch["loudness_trace"]["unit"], "phon");
            let live_vib_times = live_ch["vibration"]["times_sec"]
                .as_array()
                .unwrap_or_else(|| panic!("{label} missing live vibration: {preview}"));
            assert!(!live_vib_times.is_empty() && live_vib_times.len() <= 240);
            let live_dom_hz = live_ch["vibration"]["dominant_hz"]
                .as_array()
                .and_then(|arr| arr.last())
                .and_then(Value::as_f64)
                .unwrap_or_else(|| panic!("{label} missing live dominant_hz: {preview}"));
            close(&format!("{label} live dominant_hz"), live_dom_hz, 1000.0, 2.0);
            if index == 0 {
                card.assert_stream(range, DyblueInputType::SingleEnded, opens_before);
                assert_ne!(
                    generation.as_deref(),
                    view["source_generation"].as_str(),
                    "resident stream generation did not change"
                );
                generation = Some(view["source_generation"].as_str().unwrap().to_owned());
            }
            let rendered = rendered_monitor.recv_timeout(DEADLINE).unwrap();
            let [monitor_rms, monitor_peak] = amplitude(
                &format!("{label} live monitor"),
                &rendered,
                range,
                rms,
                rms_db,
            );
            let run = poll(
                || rpc.ok("develop.capture_status", json!({})),
                |s| {
                    s["run_id"] == *run_id
                        && matches!(
                            s["phase"].as_str(),
                            Some("saved" | "failed" | "commit_pending")
                        )
                },
            );
            assert_eq!(run["phase"], "saved", "{label}: {run}");
            monitor.stop_all();
            let ids = json!({"run_id":run_id,"audio_id":run["audio_id"]});
            let status = poll(
                || rpc.ok("develop.analysis_status", ids.clone()),
                |s| {
                    matches!(
                        s["phase"].as_str(),
                        Some("succeeded" | "failed" | "no_result" | "commit_pending")
                    )
                },
            );
            assert_eq!(
                status["phase"], "succeeded",
                "{label}: initial analysis {status}"
            );
            let analyzed = verify_capture(&db_path, &ids, "WAV_IEEE_FLOAT", "IEEE_FLOAT32LE");
            let lane = &analyzed["channels"][0];
            let offline_spl = lane["spl_leq_db"]
                .as_f64()
                .unwrap_or_else(|| panic!("{label}: {lane}"));
            close(&format!("{label} offline SPL"), offline_spl, spl, 0.01);
            let loudness = &lane["loudness"];
            assert_eq!(loudness["unit"], "phon", "{label}: {loudness}");
            let sone = loudness["average_sone"].as_f64().unwrap();
            let phon = loudness["average"].as_f64().unwrap();
            assert!(sone > 0.0 && phon.is_finite(), "{label}: {loudness}");
            let published = initial_result(&db_path, &ids);
            let published_channel = &published["channel_results"][0];
            close(
                &label,
                published_channel["spl_average_db"].as_f64().unwrap(),
                offline_spl,
                1e-9,
            );
            close(
                &label,
                published_channel["loudness_average_sone"].as_f64().unwrap(),
                sone,
                1e-9,
            );
            close(
                &label,
                published["chart_payload"]["0"]["loudness"]["average"]
                    .as_f64()
                    .unwrap(),
                phon,
                1e-9,
            );
            let rendered = run_playback(&db_path, &ids, u64::from(RATE), u64::from(RATE) * 2);
            let [playback_rms, playback_peak] =
                amplitude(&format!("{label} playback"), &rendered, range, rms, rms_db);
            observations[index].push([
                live_spl,
                offline_spl,
                monitor_rms,
                monitor_peak,
                playback_rms,
                playback_peak,
                sone,
                phon,
            ]);
            float_run = Some(ids);
        }
    }
    for (index, rows) in observations.iter().enumerate() {
        let name = ROWS[index].0;
        for (col, metric) in [
            (0, "live SPL"),
            (1, "offline SPL"),
            (2, "monitor RMS"),
            (4, "playback RMS"),
        ] {
            spread(
                &format!("{name} {metric}"),
                &rows.iter().map(|row| row[col]).collect::<Vec<_>>(),
                0.01,
            );
        }
        let sones: Vec<_> = rows.iter().map(|row| row[6]).collect();
        spread(
            &format!("{name} sones"),
            &sones,
            0.002 * sones.iter().copied().reduce(f64::min).unwrap(),
        );
        if index == 0 {
            spread(
                "quiet phons",
                &rows.iter().map(|row| row[7]).collect::<Vec<_>>(),
                0.01,
            );
        } else {
            for col in [3, 5] {
                spread(
                    "standard peak dBFS",
                    &rows.iter().map(|row| row[col]).collect::<Vec<_>>(),
                    0.01,
                );
            }
        }
    }
    let mut corrections = Vec::new();
    for (index, range) in RANGES.into_iter().enumerate() {
        let opens_before = card.state.lock().unwrap().opens.len();
        edit_range(&mut rpc, &mut asset, range);
        card.tone(0.05);
        let (_, tested) = measure(&mut rpc, &asset, 3 * index + 1, 1, "test");
        close(
            &format!("{range} V single-ended test AC Vrms"),
            db(tested["rms"].as_f64().unwrap()),
            db(0.007),
            0.01,
        );
        card.assert_stream(range, DyblueInputType::SingleEnded, opens_before);
        let (_, tested) = measure(&mut rpc, &asset, 3 * index + 2, 0, "test");
        close(
            &format!("{range} V calibration test AC Vrms"),
            db(tested["rms"].as_f64().unwrap()),
            -26.0206,
            0.01,
        );
        card.tone(0.050118723);
        let (job, measured) = measure(&mut rpc, &asset, 3 * index + 3, 0, "calibration");
        let correction = measured["correction_db"].as_f64().unwrap();
        close(
            &format!("{range} V calibrator correction"),
            correction,
            120.0,
            0.01,
        );
        corrections.push(correction);
        let applied = rpc.ok("devices.calibration_apply", json!({"job_id":job}));
        assert_eq!(applied["phase"], "saved", "{applied}");
        asset = rpc.ok("devices.managed_inputs", json!({}))["inputs"][0].clone();
        assert_eq!(asset["calibration"]["channels"][0]["standard_spl"], 94.0);
        assert_eq!(
            asset["calibration"]["channels"][0]["correction_db"],
            correction
        );
    }
    spread("94 dB calibrator corrections", &corrections, 0.01);

    // Change only CH2's mode while the last calibration stream is idle.
    let opens_before = card.state.lock().unwrap().opens.len();
    asset = edit_ch2_mode(&mut rpc, &asset, DyblueInputType::Differential);
    let (_, tested) = measure(&mut rpc, &asset, 3 * RANGES.len() + 1, 1, "test");
    card.assert_stream(10.0, DyblueInputType::Differential, opens_before);
    close("differential test AC Vrms", db(tested["rms"].as_f64().unwrap()), db(0.007), 0.01);
    let float = float_run.unwrap();
    assert_eq!(
        verify_capture(&db_path, &legacy, "WAV_PCM", "PCM_S16LE"),
        legacy_analysis
    );
    assert_eq!(
        run_playback(&db_path, &legacy, 0, u64::from(RATE)),
        legacy_playback
    );
    assert_eq!(
        export_mono(&db_path, &legacy, "legacy-after.zip", 16),
        legacy_mono
    );
    let float_mono = export_mono(&db_path, &float, "float-after.zip", 32);
    verify_mixed_archive(&db_path, &[legacy, float], &[legacy_mono, float_mono]);
    assert_interrupted_pcm_recovery(&db_path, &mut rpc);
}

fn initial_result(path: &Path, ids: &Value) -> Value {
    let db = Connection::open(path).unwrap();
    let (attempt, judgment, payload): (String, String, String) = db
        .query_row(
            "SELECT attempt_id,judgment,result_payload_json FROM analysis_attempt
         WHERE run_id=?1 AND audio_id=?2 AND attempt_kind='INITIAL' AND state='SUCCEEDED'",
            (
                ids["run_id"].as_str().unwrap(),
                ids["audio_id"].as_str().unwrap(),
            ),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    crate::develop_run_judgment::read_saved_result::<Value>(
        path,
        &payload,
        &attempt,
        &judgment,
        12 * 1024 * 1024,
        &|| false,
    )
    .unwrap()
    .result
}

fn db_version(path: &Path) -> i64 {
    Connection::open(path)
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

fn seed_v2(root: &Path) -> Value {
    let (_old, path, db) = crate::develop_capture_store::tests::fixture(2);
    drop(db);
    let store_path = root.join("run_v2.db");
    fs::copy(&path, &store_path).unwrap();
    fs::create_dir(root.join("run_audio")).unwrap();
    let (run, _) = seed_legacy_run(&store_path, None);
    run
}

fn seed_legacy_run(
    db_path: &Path,
    interrupted_prefix: Option<&[f32]>,
) -> (Value, DevelopArtifactIdentity) {
    const TIME: &str = "2026-01-01T00:00:00.000000Z";
    let (suffix, leaf, origin, first) = if interrupted_prefix.is_some() {
        ("2", "LEGACY02.WAV", "resident_cursor", 4096)
    } else {
        ("1", "LEGACY01.WAV", "fresh_stream", 0)
    };
    let (run_id, audio_id, save_id) = (
        format!("12345678-1234-4321-8234-12345678900{suffix}"),
        format!("12345678-1234-4321-8234-12345678901{suffix}"),
        format!("12345678-1234-4321-8234-12345678902{suffix}"),
    );
    let db = Connection::open(db_path).unwrap();
    let dir = db_path.with_file_name("run_audio");
    let config_id = CONFIG.parse::<i64>().unwrap();
    let mut config = json!({"schema":"analysis-input/v1", "config":{
        "config_id":config_id,"config_name":"legacy","input_hardware_device_id":42,"input_device_samplerate":RATE,
        "analysis_duration":1.0,"analysis_window_offset_ms":0,
        "selected_channels":[0],"channels":[{"channel_index":0,"fft_nfft":4096,"spl_weighting":"Z","spl_average_upper_enabled":true,
         "spl_average_upper_limit":150.0,"loudness_unit":"phon","steady_segment_config":{"enabled":false}}]},
        "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":[0]},"workorder":{"sn":"legacy"},
        "analysis":{"window_start_seconds":0.0,"window_end_seconds":1.0,"algorithm_revision":"legacy-judgment/v1",
        "execution_timeout_seconds":8.0,"queue_timeout_seconds":null,"toolchain":null}});
    let calibration = json!({"hardware_id":42,"calibration_revision":1,"calibration_version":1,
        "channels":[[0,true,1,140.0]],"channel_standard_spls":[[0,94.0]]});
    let managed = json!({"hardware_id":"42","alias":"legacy"});
    let binding =
        json!({"hardware_id":"42","binding_revision":"7","sample_rate_hz":RATE,"channel_count":1});
    let wav = WavSpec {
        sample_rate: RATE,
        channels: 1,
        expected_frames: u64::from(RATE),
    };
    let golden = if interrupted_prefix.is_none() {
        let root = db_path.with_file_name("golden_samples");
        fs::create_dir(&root).unwrap();
        let path = root.join("REFERENCE.WAV");
        // Historical reference: PCM16 at the same ±10 V full scale, 20% quieter.
        let mut bytes = wav.pcm16_finished_header().unwrap();
        bytes.extend(
            (0..RATE as usize)
                .flat_map(|i| ((volts(i, 0.04) / 10.0 * 32767.0).round() as i16).to_le_bytes()),
        );
        fs::write(&path, bytes).unwrap();
        let row = config["config"]["channels"][0].as_object_mut().unwrap();
        row.extend(json!({"golden_sample_path":path,"golden_sample_source_channel":0,
            "golden_sample_start_sample":0,"golden_sample_num_samples":RATE,
            "golden_sample_start_ms":0,"golden_sample_duration_ms":1000,"golden_sample_sample_rate":RATE,
            "fft_golden_mode":"delta","fft_band_limits":[{"kind":"upper","points":[
                {"freq":950.0,"limit":4.0},{"freq":1050.0,"limit":4.0}]}]})
            .as_object().unwrap().clone());
        let frozen = FrozenDevelopAnalysis::decode(
            RegisteredPcmFacts {
                audio_id: &audio_id,
                config_id,
                hardware_id: 42,
                sample_rate: RATE,
                channel_count: 1,
                frame_count: u64::from(RATE),
            },
            &config.to_string(),
            &calibration.to_string(),
        )
        .unwrap();
        assert!(frozen.has_required_goldens().unwrap());
        let goldens = frozen.freeze_goldens(&root, &|| false).unwrap();
        Some(frozen_golden_references(
            &goldens,
            GoldenReferenceTiming::AfterAdmission,
        ))
    } else {
        None
    };
    let mut context = json!({"config":config,"hardware":managed,"binding":binding,"calibration":calibration,"frame_origin":origin});
    if let Some(golden) = &golden {
        context[GOLDEN_REFERENCES] = golden.clone();
    }
    // The old ±10 V driver wrote normalized FS, with 140 dB re FS.
    let complete_samples;
    let samples = if let Some(prefix) = interrupted_prefix {
        prefix
    } else {
        complete_samples = (0..RATE as usize)
            .map(|i| (volts(i, 0.05) / 10.0) as f32)
            .collect::<Vec<_>>();
        &complete_samples
    };
    let identity = develop_capture_recovery_rpc::tests::legacy_pcm_capture(
        &dir,
        leaf,
        DevelopAudioSpec {
            run_id: run_id.clone(),
            audio_id: audio_id.clone(),
            save_job_id: save_id.clone(),
            source_identity: crate::develop_capture_plan::capture_source_identity(42, 7, &run_id),
            source_generation: 1,
            wav,
            source_channels: vec![0],
            calibration_trailer: Vec::new(),
            context,
        },
        first,
        json!({"mode":origin,"trigger_clock_verified":false}),
        samples,
    );
    let mut hardware =
        json!({"managed_input":managed,"native_binding":binding,"capture_artifacts":identity});
    if let Some(golden) = golden {
        hardware[GOLDEN_REFERENCES] = golden;
    }
    db.execute("INSERT INTO run(run_id,ingress_kind,trigger_source,config_id,hardware_id,causal_revision,
        config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json,state,judgment_source,accepted_at,updated_at)
        VALUES (?1,'CAPTURED','MANUAL',?2,42,0,?3,?4,?5,'ACTIVE','NONE',?6,?6)",
        params![run_id,config_id,config.to_string(),hardware.to_string(),calibration.to_string(),TIME]).unwrap();
    if interrupted_prefix.is_none() {
        db.execute("UPDATE run SET state='SUCCEEDED', causal_revision=2, judgment='PASS', judgment_source='AUTOMATIC',
            judged_at=?2, terminal_at=?2, terminal_code='OK' WHERE run_id=?1", params![run_id,TIME]).unwrap();
        db.execute("INSERT INTO audio VALUES (?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,'WAV_PCM',?6,1,?6,1000,?7,?8,?8)",
            params![audio_id,save_id,run_id,identity.source_identity,identity.logical_wav_path.to_str().unwrap(),RATE,
            fs::metadata(&identity.logical_wav_path).unwrap().len(),TIME]).unwrap();
    }
    (json!({"run_id":run_id,"audio_id":audio_id}), identity)
}

fn assert_interrupted_pcm_recovery(db_path: &Path, rpc: &mut RpcHarness) {
    use sha2::{Digest, Sha256};
    assert_eq!(db_version(db_path), 3);
    let (ids, identity) = seed_legacy_run(db_path, Some(&[0.5, -0.5, 0.25]));
    assert_eq!(identity.sample_format, "PCM_S16LE");
    let expected = [0x00, 0x40, 0x00, 0xc0, 0x00, 0x20];
    let hash = format!("{:x}", Sha256::digest(expected));
    // Simulate extra uncommitted WAV bytes and a torn next journal entry.
    for (path, tail) in [
        (&identity.logical_wav_path, &[0x34, 0x12, 0x56][..]),
        (&identity.journal_guid_path, &[0x9a, 0xbc, 0xde][..]),
    ] {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(tail).unwrap();
        file.sync_all().unwrap();
    }
    let before = [&identity.logical_wav_path, &identity.journal_guid_path]
        .map(|path| fs::read(path).unwrap());
    let request = json!({"run_id":ids["run_id"]});
    let inspected = rpc.ok("runs.capture_recovery", request.clone());
    assert_eq!(inspected["journal_tail"], "truncated");
    assert_eq!(inspected["recording_sealed"], false);
    assert_eq!(inspected["audio_registration"], "absent");
    let copy = rpc.ok("runs.capture_export_recovery", request);
    let prefix =
        json!({"start_frame":"4096","end_frame_exclusive":"4099","frames":"3","pcm16_sha256":hash});
    assert_eq!(inspected["verified_prefix"], prefix);
    for (field, value) in prefix.as_object().unwrap() {
        assert_eq!(&copy[field], value);
    }
    assert_eq!(copy["business_completion_proved"], false);
    let restored = fs::read(copy["path"].as_str().unwrap()).unwrap();
    let mut expected_wav = WavSpec {
        sample_rate: RATE,
        channels: 1,
        expected_frames: 3,
    }
    .pcm16_finished_header()
    .unwrap();
    expected_wav.extend_from_slice(&expected);
    assert_eq!(restored, expected_wav);
    assert_eq!(
        [&identity.logical_wav_path, &identity.journal_guid_path]
            .map(|path| fs::read(path).unwrap()),
        before
    );
}

fn export_mono(db: &Path, run: &Value, leaf: &str, bits: u16) -> Vec<u8> {
    use jingchen_backend::wav_validation::validate_wav_and_hash;
    let target = db.with_file_name(leaf);
    let (report, ()) = develop_run_audio_export::export_authorized(
        db,
        run["run_id"].as_str().unwrap(),
        run["audio_id"].as_str().unwrap(),
        &target,
        || false,
        || Ok(()),
    )
    .unwrap();
    let mut zip = zip::ZipArchive::new(fs::File::open(target).unwrap()).unwrap();
    let root_manifest: Value =
        serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
    assert_eq!(root_manifest["schema"], "jingcheng-run-audio-export/v3");
    let mono = zip
        .file_names()
        .find(|name| name.starts_with("audio/") && name.ends_with("_CH1.wav"))
        .unwrap()
        .to_owned();
    assert_eq!(
        root_manifest["records"][0]["audio"]["channels"][0]["path"].as_str(),
        Some(mono.as_str())
    );
    let mut bytes = Vec::new();
    zip.by_name(&mono).unwrap().read_to_end(&mut bytes).unwrap();
    let (info, hash) = validate_wav_and_hash(&mut Cursor::new(&bytes), RATE).unwrap();
    assert_eq!(
        (info.channels, info.bits_per_sample, info.frames),
        (1, bits, report.frame_count)
    );
    assert_eq!(
        hash.iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
        report.pcm16_sha256
    );
    bytes
}

fn verify_mixed_archive(db: &Path, runs: &[Value; 2], mono: &[Vec<u8>; 2]) {
    let target = db.with_file_name("mixed.zip");
    let ids = runs
        .each_ref()
        .map(|r| r["run_id"].as_str().unwrap().to_owned());
    let options = develop_run_data_export::RunDataExportOptions {
        include_excel: false,
        include_audio: true,
        include_database: true,
        include_current_csv: false,
    };
    let (report, ()) =
        develop_run_data_export::export_authorized(db, &ids, options, &target, || false, || Ok(()))
            .unwrap();
    assert_eq!(report.counts.exported_runs, 2);
    assert_eq!(report.counts.skipped_runs, 0);
    assert_eq!(report.counts.audio_files_emitted, 2);
    assert_eq!(report.counts.audio_runs_skipped, 0);
    let mut zip = zip::ZipArchive::new(fs::File::open(target).unwrap()).unwrap();
    assert!(zip.by_name("copy_data.sqlite3").unwrap().size() > 0);
    let manifest: Value =
        serde_json::from_reader(zip.by_name("export_manifest.json").unwrap()).unwrap();
    let records = manifest["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(manifest["skips"], json!([]));
    // Archive order is chronological, not selection order. Resolve the WAV
    // by its declared run ID so a swapped attachment cannot pass the hash check.
    for (id, expected) in ids.iter().zip(mono) {
        let record = records
            .iter()
            .find(|record| record["run_id"] == id.as_str())
            .unwrap();
        let rec_manifest: Value = serde_json::from_reader(
            zip.by_name(record["manifest"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        let name = rec_manifest["audio"]["channels"][0]["path"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            name.starts_with("audio/") && name.ends_with("_CH1.wav"),
            "unexpected audio member path: {name}"
        );
        let mut bytes = Vec::new();
        zip.by_name(&name).unwrap().read_to_end(&mut bytes).unwrap();
        // Only the dedicated mono export attaches a calibration LIST chunk.
        use jingchen_backend::wav_validation::validate_wav_and_hash;
        let (actual, payload) = validate_wav_and_hash(&mut Cursor::new(&bytes), RATE).unwrap();
        let (expected, expected_payload) =
            validate_wav_and_hash(&mut Cursor::new(expected), RATE).unwrap();
        assert_eq!(
            payload, expected_payload,
            "archive mono payload differs: {name}"
        );
        assert_eq!(
            (actual.channels, actual.bits_per_sample, actual.frames),
            (expected.channels, expected.bits_per_sample, expected.frames)
        );
    }
}
