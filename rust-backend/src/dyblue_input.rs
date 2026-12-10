//! VE3668N control and acquisition sockets.

use std::io;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio_process_lease::AudioProcessLease;
use crate::cpal_input::{InputConfig, InputFault, Shared};
use crate::dyblue_protocol::{
    canonical_range, decode_24bit_frames, invalid_data, probe_endpoints_detailed, remaining_budget,
    resolve_dyblue_endpoint, valid_sample_rate, validate_endpoints, BufferedDeadlineSocket,
    ChannelScale, DyblueInputType, IoBudget, DYBLUE_MAX_CHANNELS, DYBLUE_OPEN_RESOLVE_BUDGET,
    DYBLUE_SETUP_TIMEOUT,
    DYBLUE_START_TIMEOUT, DYBLUE_STREAM_STALL_TIMEOUT,
};

pub(crate) struct DyblueStream {
    pending: Option<CaptureSockets>,
    reader: Option<JoinHandle<io::Result<()>>>,
    shared: Arc<Shared>,
}

pub(crate) struct DyblueTeardownReport {
    pub(crate) sockets_closed: bool,
    pub(crate) reader_joined: bool,
    pub(crate) callback_quiescent: bool,
    pub(crate) error: Option<String>,
}

struct CaptureSockets {
    control: BufferedDeadlineSocket,
    data: BufferedDeadlineSocket,
    rate: u32,
    scales: Vec<ChannelScale>,
    requested_frames: usize,
    // In particular, dropping a pending StopWait must not release the token
    // before the sockets have closed and the last callback has returned.
    _lease: Arc<AudioProcessLease>,
}

impl DyblueStream {
    pub(crate) fn open(
        config: &InputConfig,
        shared: Arc<Shared>,
        lease: Arc<AudioProcessLease>,
    ) -> Result<Self, String> {
        let pending = Self::open_with_budgets(
            config,
            lease,
            DYBLUE_OPEN_RESOLVE_BUDGET,
            DYBLUE_SETUP_TIMEOUT,
            |fault| shared.fail(fault),
        )?;
        Ok(Self {
            pending: Some(pending),
            reader: None,
            shared,
        })
    }

    fn open_with_budgets(
        config: &InputConfig,
        lease: Arc<AudioProcessLease>,
        resolve_budget: Duration,
        setup_budget: Duration,
        fail: impl FnOnce(InputFault),
    ) -> Result<CaptureSockets, String> {
        let now = Instant::now();
        let resolve_deadline = now + resolve_budget;
        let options = config.dyblue.as_ref().ok_or("缺少 dyblue 网口设备配置")?;
        if config.channels != options.channels
            || config.sample_rate != options.sample_rate
            || !(1..=DYBLUE_MAX_CHANNELS).contains(&options.channels)
            || !valid_sample_rate(options.sample_rate)
            || options.channel_ranges_v.len() != usize::from(options.channels)
            || options
                .channel_ranges_v
                .iter()
                .any(|&range| canonical_range(range).is_none())
        {
            return Err("dyblue 采样率、通道数或量程配置无效".into());
        }
        if options.channel_input_types.len() != usize::from(options.channels) {
            return Err("dyblue 通道输入模式数量与通道数不一致".into());
        }
        let endpoints =
            validate_endpoints(&options.endpoints).map_err(|error| error.to_string())?;
        let catalog = probe_endpoints_detailed(&endpoints, resolve_deadline);
        let card = resolve_dyblue_endpoint(&catalog, &config.device_id)
            .map_err(|error| error.to_string())?;
        if options.channels > card.channels {
            return Err("dyblue 网口设备通道数不足，请检查设备绑定".into());
        }
        let setup_deadline = Instant::now() + setup_budget;
        let mut step = String::from("连接控制端口");
        let setup = || -> io::Result<CaptureSockets> {
            let mut control = BufferedDeadlineSocket::connect(card.address, setup_deadline)?;
            for (attribute, value) in [
                ("DeviceMode", "Master"),
                ("TransferMode", "Online"),
                ("TriggerMode", "Default"),
                ("SamplingSize", "4294967295"),
                ("SamplingFrequency", &options.sample_rate.to_string()),
            ] {
                step = format!("写入 {attribute}");
                control.write_attribute(attribute, value, setup_deadline)?;
            }
            let mut scales = Vec::with_capacity(usize::from(options.channels));
            for (index, (&range_v, &mode)) in options
                .channel_ranges_v
                .iter()
                .zip(&options.channel_input_types)
                .enumerate()
            {
                let channel = format!("INPUT voltage{index}");
                let input_type = format!("{channel} InputType");
                let expected = mode.as_wire();
                step = format!("写入 {input_type}");
                let written = control.write_attribute_checked(&input_type, expected, setup_deadline)?;
                step = format!("校验 {input_type}（预期 {expected}）");
                let readback = control.read_attribute(&input_type, setup_deadline);
                if !written {
                    let detail = match readback {
                        Ok(Some(raw)) => format!("读回 {}", raw.trim()),
                        Ok(None) => "设备未返回当前模式".into(),
                        Err(error) => format!("回读失败：{error}"),
                    };
                    return Err(invalid_data(format!(
                        "网口设备拒绝设置 {input_type}（预期 {expected}，{detail}）"
                    )));
                }
                match readback {
                    Ok(Some(raw)) if DyblueInputType::from_wire(&raw) == Some(mode) => {}
                    Ok(Some(raw)) => {
                        return Err(invalid_data(format!(
                            "网口设备的 {input_type} 与设置值 {expected} 不一致（读回 {}）",
                            raw.trim()
                        )));
                    }
                    Ok(None) => {
                        return Err(invalid_data(format!(
                            "网口设备的 {input_type} 回读不可用（预期 {expected}，设备未返回当前模式）"
                        )));
                    }
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => return Err(error),
                    Err(error) => {
                        return Err(io::Error::new(
                            error.kind(),
                            format!("网口设备的 {input_type} 回读失败（预期 {expected}）：{error}"),
                        ));
                    }
                }

                // Set unity IEPE sensitivity before programming the range;
                // both values affect the scale factors reported by firmware.
                let accel_sensitivity = (mode == DyblueInputType::Iepe)
                    .then(|| format!("{channel} AccelSensitivity"));
                if let Some(attribute) = &accel_sensitivity {
                    step = format!("写入 {attribute}");
                    control.write_attribute(attribute, "1.0", setup_deadline)?;
                }

                let input_range = format!("{channel} InputRange");
                step = format!("写入 {input_range}");
                control.write_attribute(
                    &input_range,
                    canonical_range(range_v).unwrap(),
                    setup_deadline,
                )?;

                step = format!("校验 {input_range}");
                let actual_range = read_positive_attribute(
                    &mut control,
                    &input_range,
                    "量程",
                    setup_deadline,
                )?;
                if (actual_range - range_v).abs() > (range_v * 1e-3).max(1e-6) {
                    return Err(invalid_data(format!(
                        "网口设备的 {input_range} 与设置值 {range_v} V 不一致（读回 {actual_range} V）"
                    )));
                }

                if let Some(attribute) = &accel_sensitivity {
                    step = format!("校验 {attribute}");
                    let actual_sensitivity = read_positive_attribute(
                        &mut control,
                        attribute,
                        "灵敏度",
                        setup_deadline,
                    )?;
                    if (actual_sensitivity - 1.0).abs() > 1e-4 {
                        return Err(invalid_data(format!(
                            "网口设备的 {attribute} 与设置值 1.0 不一致（读回 {actual_sensitivity}）"
                        )));
                    }
                }

                let scale_multiplier = format!("{channel} ScaleMultiplier");
                step = format!("读取 {scale_multiplier}");
                let multiplier = read_scale(&mut control, &scale_multiplier, setup_deadline)?;

                let scale_divisor = format!("{channel} ScaleDivisor");
                step = format!("读取 {scale_divisor}");
                let divisor = read_scale(&mut control, &scale_divisor, setup_deadline)?;
                scales.push(ChannelScale {
                    multiplier,
                    divisor,
                    range_v,
                });
            }
            step = "连接数据端口".into();
            let data = BufferedDeadlineSocket::connect(card.address, setup_deadline)?;
            Ok(CaptureSockets {
                control,
                data,
                rate: options.sample_rate,
                scales,
                requested_frames: config.max_callback_frames.clamp(1, 2048),
                _lease: lease,
            })
        };
        setup().map_err(|error| {
            fail(fault_from_io(&error));
            step_error("打开", &step, &error)
        })
    }

    pub(crate) fn start(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + DYBLUE_START_TIMEOUT;
        let mut sockets = self.pending.take().ok_or("dyblue 输入已启动或关闭")?;
        if let Err((step, error)) = sockets.start(deadline) {
            self.shared.fail(fault_from_io(&error));
            sockets.data.try_send_close();
            return Err(step_error("启动", step, &error));
        }
        let shared = Arc::clone(&self.shared);
        // Keep the live sockets on the caller until the reader was actually
        // spawned, so even a thread creation failure can attempt CLOSE.
        let held = Arc::new(std::sync::Mutex::new(Some(sockets)));
        let reader_held = Arc::clone(&held);
        match thread::Builder::new()
            .name("dyblue-capture".into())
            .spawn(move || {
                let sockets = reader_held
                    .lock()
                    .expect("start socket handoff")
                    .take()
                    .expect("capture sockets");
                sockets.capture(&shared)
            }) {
            Ok(reader) => {
                self.reader = Some(reader);
                Ok(())
            }
            Err(error) => {
                if let Some(mut sockets) = held.lock().expect("start socket handoff").take() {
                    sockets.data.try_send_close();
                }
                Err(phase_error("启动采集线程", &error))
            }
        }
    }

    pub(crate) fn finish(mut self) -> DyblueTeardownReport {
        drop(self.pending.take());
        let error = match self.reader.take().map(JoinHandle::join) {
            Some(Ok(Err(error))) => Some(phase_error("停止", &error)),
            Some(Err(_)) => {
                self.shared.fail(InputFault::DeviceError);
                Some("dyblue 采集线程异常终止，请检查设备连接".into())
            }
            _ => None,
        };
        // The only callback producer was the joined reader (none if this
        // stream never started). Do not certify a contradictory queue state.
        DyblueTeardownReport {
            sockets_closed: true,
            reader_joined: true,
            callback_quiescent: self.shared.check_callback_quiescence(true),
            error,
        }
    }
}

impl Drop for DyblueStream {
    fn drop(&mut self) {
        // Also signal retirement if an InputStream is abandoned without stop.
        self.shared.request_stop();
    }
}

impl CaptureSockets {
    fn start(&mut self, deadline: Instant) -> Result<(), (&'static str, io::Error)> {
        let mut step = "发送开始采集指令";
        let mut start = || -> io::Result<()> {
            let budget = IoBudget::phase(deadline);
            let mask = channel_mask(self.scales.len());
            self.data.write_all(
                format!("OPEN2 iio:device0 1 {mask:08x} CYCLIC\r\n").as_bytes(),
                budget,
            )?;
            step = "等待开始采集应答";
            if self.data.read_rc(budget)? < 0 {
                return Err(invalid_data("网口设备拒绝开始采集"));
            }
            step = "校验采样率";
            let rate = self.control.read_attribute("SamplingFrequency", deadline)?;
            if !matches_sample_rate(rate.as_deref(), self.rate) {
                return Err(invalid_data(format!(
                    "网口设备采样率与设置值 {} Hz 不一致（{rate:?}）",
                    self.rate
                )));
            }
            remaining_budget(deadline)?;
            Ok(())
        };
        start().map_err(|error| (step, error))
    }

    fn capture(mut self, shared: &Shared) -> io::Result<()> {
        let close = match self.read_packets(shared) {
            Ok(()) => self
                .data
                .close_capture(Instant::now() + DYBLUE_START_TIMEOUT),
            Err(error) => {
                // A normal stop exits read_packets successfully. An in-flight
                // wire error remains a capture fault, even during teardown.
                shared.fail(fault_from_io(&error));
                // The byte stream might now contain an unfinished READBUF2
                // reply. Send CLOSE, but don't mistake that reply for its ack.
                self.data.try_send_close();
                Err(error)
            }
        };
        self.data.shutdown();
        self.control.shutdown();
        // The last callback has returned; both sockets are gone before
        // CaptureSockets' lease reference is released on this thread.
        close
    }

    fn read_packets(&mut self, shared: &Shared) -> io::Result<()> {
        let channels = self.scales.len();
        let mask = channel_mask(channels);
        let frame_bytes = (channels + 1) * 4;
        let requested_bytes = self.requested_frames * frame_bytes;
        let request = format!("READBUF2 iio:device0 {requested_bytes}\r\n");
        let mut payload = vec![0; requested_bytes];
        let mut samples = vec![0.0; self.requested_frames * channels];
        let mut last_valid_frame_at = Instant::now();
        while !shared.stop_requested() {
            let deadline = last_valid_frame_at + DYBLUE_STREAM_STALL_TIMEOUT;
            let budget = IoBudget::streaming(deadline);
            self.data.write_all(request.as_bytes(), budget)?;
            let length = self.data.read_rc(budget)?;
            if length == 0 {
                if !shared.stop_requested() {
                    // A zero reply is not progress and cannot renew the budget.
                    thread::sleep(Duration::from_millis(2).min(remaining_budget(deadline)?));
                }
                continue;
            }
            let length = usize::try_from(length)
                .map_err(|_| invalid_data(format!("网口设备采集失败：{length}")))?;
            if length > requested_bytes || length % frame_bytes != 0 {
                return Err(invalid_data("网口设备数据包长度与请求或帧宽不符"));
            }
            let mut line = [0; 9];
            let reply_mask = self.data.read_line(&mut line, budget)?;
            if reply_mask.len() != 8
                || !reply_mask.bytes().all(|b| b.is_ascii_hexdigit())
                || u32::from_str_radix(reply_mask, 16).ok() != Some(mask)
            {
                return Err(invalid_data("网口设备数据包通道掩码不匹配"));
            }
            self.data.read_exact(&mut payload[..length], budget)?;
            let sample_count = length / frame_bytes * channels;
            // Preserve unclamped volts for consumers, including calibration
            // which checks the selected channel against its physical range.
            decode_24bit_frames(
                &payload[..length],
                &self.scales,
                &mut samples[..sample_count],
            )?;
            remaining_budget(deadline)?;
            if !shared.accept_dyblue_callback(&samples[..sample_count]) {
                break;
            }
            last_valid_frame_at = Instant::now();
        }
        Ok(())
    }
}

fn matches_sample_rate(reported: Option<&str>, expected: u32) -> bool {
    let Some(raw) = reported.map(str::trim) else {
        return false;
    };
    let (int_str, frac_str) = match raw.split_once('.') {
        Some((int_str, frac_str)) if !frac_str.is_empty() => (int_str, frac_str),
        Some(_) => return false,
        None => (raw, ""),
    };
    if int_str.is_empty()
        || !int_str.bytes().chain(frac_str.bytes()).all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(int_val) = int_str.parse::<u64>() else {
        return false;
    };
    let frac_millis = frac_str
        .bytes()
        .chain([b'0'; 3])
        .take(3)
        .fold(0, |millis, digit| millis * 10 + u16::from(digit - b'0'));
    let has_sub_milli = frac_str.bytes().skip(3).any(|digit| digit != b'0');
    let expected = u64::from(expected);
    (int_val == expected && frac_millis == 0)
        || (int_val.checked_add(1) == Some(expected) && frac_millis == 999 && has_sub_milli)
}

fn channel_mask(channels: usize) -> u32 {
    ((1 << channels) - 1) | 0x0200
}

fn read_scale(
    socket: &mut BufferedDeadlineSocket,
    attribute: &str,
    deadline: Instant,
) -> io::Result<f64> {
    read_positive_attribute(socket, attribute, "比例系数", deadline)
}

fn read_positive_attribute(
    socket: &mut BufferedDeadlineSocket,
    attribute: &str,
    label: &str,
    deadline: Instant,
) -> io::Result<f64> {
    socket
        .read_attribute(attribute, deadline)?
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| invalid_data(format!("网口设备的 {attribute} {label}无效")))
}

fn fault_from_io(error: &io::Error) -> InputFault {
    if error.kind() == io::ErrorKind::TimedOut {
        InputFault::InputTimeout
    } else {
        InputFault::DeviceError
    }
}

fn step_error(phase: &str, step: &str, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::TimedOut {
        format!("dyblue {phase}超时（{step}），请检查网口设备和网络连接")
    } else {
        format!("dyblue {phase}失败（{step}），请检查网口设备和网络连接：{error}")
    }
}

fn phase_error(phase: &str, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::TimedOut {
        format!("dyblue {phase}超时，请检查网口设备和网络连接")
    } else {
        format!("dyblue {phase}失败，请检查网口设备和网络连接：{error}")
    }
}

#[cfg(test)]
mod tests {
    use super::{matches_sample_rate, DyblueStream};
    use crate::audio_process_lease::AudioProcessLease;
    use crate::cpal_input::{DyblueOpenConfig, HostKind, InputConfig, InputFault, InputStream};
    use crate::dyblue_protocol::{
        decode_24bit_frames,
        tests::{local_listener, read_command, reply_attribute, serve_probe, serve_probe_geometry},
        DyblueEndpoint, DyblueInputType, DYBLUE_DEFAULT_INPUT_TYPE, DYBLUE_OPEN_RESOLVE_BUDGET,
    };
    use std::io::{BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    fn config(endpoints: Vec<DyblueEndpoint>) -> InputConfig {
        InputConfig {
            host: HostKind::Dyblue,
            device_id: "dyblue:TEST-42".into(),
            channels: 1,
            channel_scales_v: vec![1.0; 1],
            sample_rate: 51_200,
            dyblue: Some(DyblueOpenConfig {
                channels: 1,
                sample_rate: 51_200,
                channel_ranges_v: vec![2.5],
                channel_input_types: vec![DYBLUE_DEFAULT_INPUT_TYPE],
                endpoints,
            }),
            max_callback_frames: 8,
            queue_capacity: 2,
        }
    }

    fn socket(listener: &TcpListener) -> BufReader<TcpStream> {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        BufReader::new(socket)
    }

    fn read_setup_write(control: &mut BufReader<TcpStream>, attribute: &str, value: &str) {
        assert_eq!(
            read_command(control),
            format!("WRITE iio:device0 {attribute} {}", value.len())
        );
        assert_write_payload(control, value);
    }

    fn assert_write_payload(control: &mut BufReader<TcpStream>, value: &str) {
        let mut payload = vec![0; value.len()];
        control.read_exact(&mut payload).unwrap();
        assert_eq!(payload, value.as_bytes());
    }

    fn serve_device_settings(control: &mut BufReader<TcpStream>, ack_delay: Duration) {
        for (attribute, value) in [
            ("DeviceMode", "Master"),
            ("TransferMode", "Online"),
            ("TriggerMode", "Default"),
            ("SamplingSize", "4294967295"),
            ("SamplingFrequency", "51200"),
        ] {
            read_setup_write(control, attribute, value);
            thread::sleep(ack_delay);
            writeln!(control.get_mut(), "{}", value.len()).unwrap();
        }
    }

    fn read_setup_read(control: &mut BufReader<TcpStream>, attribute: &str) {
        assert_eq!(read_command(control), format!("READ iio:device0 {attribute}"));
    }

    fn serve_setup(listener: TcpListener) -> (BufReader<TcpStream>, BufReader<TcpStream>) {
        serve_setup_with_write_delay(listener, Duration::ZERO)
    }

    fn serve_setup_with_write_delay(
        listener: TcpListener,
        ack_delay: Duration,
    ) -> (BufReader<TcpStream>, BufReader<TcpStream>) {
        let control = serve_setup_control(&listener, ack_delay, "2.5", None);
        (control, socket(&listener))
    }

    #[derive(Clone, Copy)]
    struct ReadbackOverride {
        attribute: &'static str,
        reported: &'static str,
        reject: bool,
    }

    fn serve_setup_control(
        listener: &TcpListener,
        ack_delay: Duration,
        requested_range: &str,
        readback_override: Option<ReadbackOverride>,
    ) -> BufReader<TcpStream> {
        serve_probe(listener, Some("Available"), Duration::ZERO);
        let mut control = socket(listener);
        serve_device_settings(&mut control, ack_delay);
        let input_type = "INPUT voltage0 InputType";
        read_setup_write(&mut control, input_type, "IEPE");
        control.get_mut().write_all(b"4\n").unwrap();
        read_setup_read(&mut control, input_type);
        reply_attribute(control.get_mut(), "IEPE");
        for (attribute, value) in [
            ("INPUT voltage0 AccelSensitivity", "1.0"),
            ("INPUT voltage0 InputRange", requested_range),
        ] {
            read_setup_write(&mut control, attribute, value);
            writeln!(control.get_mut(), "{}", value.len()).unwrap();
        }
        for (attribute, value) in [
            ("InputRange", requested_range),
            ("AccelSensitivity", "1.0000000000"),
            ("ScaleMultiplier", "1.42045455"),
            ("ScaleDivisor", "1000000"),
        ] {
            read_setup_read(&mut control, &format!("INPUT voltage0 {attribute}"));
            let readback = readback_override.filter(|readback| readback.attribute == attribute);
            let padded = format!(" \t{value} ");
            reply_attribute(control.get_mut(), readback.map_or(padded.as_str(), |r| r.reported));
            if readback.is_some_and(|r| r.reject) {
                assert_eq!(read_command(&mut control), "");
                return control;
            }
        }
        control
    }

    fn serve_start(
        control: &mut BufReader<TcpStream>,
        data: &mut BufReader<TcpStream>,
        rate: &str,
    ) {
        assert_eq!(read_command(data), "OPEN2 iio:device0 1 00000201 CYCLIC");
        data.get_mut().write_all(b"0\n").unwrap();
        assert_eq!(read_command(control), "READ iio:device0 SamplingFrequency");
        reply_attribute(control.get_mut(), rate);
    }

    fn readbuf(data: &mut BufReader<TcpStream>) {
        assert_eq!(read_command(data), "READBUF2 iio:device0 64");
    }

    fn valid_packet(data: &mut TcpStream) {
        data.write_all(b"8\n00000201\n").unwrap();
        data.write_all(&0xec006357u32.to_le_bytes()).unwrap();
        data.write_all(&0xffff_ffffu32.to_le_bytes()).unwrap();
    }

    fn wait_for_fault(input: &InputStream, fault: InputFault) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while input.fault().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(input.fault(), Some(fault));
    }

    // The global driver token prevents multiple tests from opening streams concurrently.
    static STREAM_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn serialize() -> std::sync::MutexGuard<'static, ()> {
        STREAM_TEST
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[test]
    fn dyblue_enumeration_exposes_unique_format_without_a_driver_lease() {
        use crate::cpal_input::enumerate_dyblue;
        use crate::dyblue_protocol::tests::serve_probe;
        let _serial = serialize();
        let _driver = AudioProcessLease::try_acquire().unwrap();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || serve_probe(&listener, None, Duration::ZERO));
        let devices = enumerate_dyblue(std::slice::from_ref(&endpoint));
        assert_eq!(devices.len(), 1);
        let device = &devices[0];
        assert_eq!(device.host, HostKind::Dyblue);
        assert_eq!(device.name, format!("VE3668N ({endpoint})"));
        assert_eq!(device.id, "dyblue:TEST-42");
        assert_eq!(device.formats.len(), 1);
        let format = &device.formats[0];
        assert_eq!(
            (
                format.channels,
                format.min_sample_rate,
                format.max_sample_rate,
                format.sample_format.as_str()
            ),
            (1, 4000, 102400, "F32")
        );
        server.join().unwrap();
        assert!(enumerate_dyblue(std::slice::from_ref(&endpoint)).is_empty());

        let (fast, fast_endpoint) = local_listener();
        let (slow, slow_endpoint) = local_listener();
        let fast = thread::spawn(move || serve_probe(&fast, None, Duration::ZERO));
        let slow = thread::spawn(move || serve_probe(&slow, None, Duration::from_millis(750)));
        assert!(enumerate_dyblue(&[fast_endpoint, slow_endpoint]).is_empty());
        fast.join().unwrap();
        slow.join().unwrap();
    }

    #[test]
    fn dyblue_open_rejects_early_duplicate_with_750ms_geometry() {
        let _serial = serialize();
        let (fast, fast_endpoint) = local_listener();
        let (slow, slow_endpoint) = local_listener();
        let fast = thread::spawn(move || {
            crate::dyblue_protocol::tests::serve_probe(&fast, None, Duration::ZERO)
        });
        let slow = thread::spawn(move || {
            crate::dyblue_protocol::tests::serve_probe(&slow, None, Duration::from_millis(750))
        });
        let start = Instant::now();
        let error = InputStream::open(&config(vec![fast_endpoint, slow_endpoint]))
            .err()
            .unwrap();
        assert!(error.contains("发现重复的 MachineId=TEST-42"), "{error}");
        assert!(start.elapsed() < Duration::from_millis(1200));
        fast.join().unwrap();
        slow.join().unwrap();
    }

    #[test]
    fn dyblue_open_rejects_duplicate_with_silent_optional_status() {
        use crate::dyblue_protocol::tests::{serve_probe, serve_probe_with_silent_status};
        let _serial = serialize();
        let (fast, fast_endpoint) = local_listener();
        let (slow, slow_endpoint) = local_listener();
        // Keep the fast listener bound so an ambiguous open cannot pass
        // unnoticed as a connection refusal. Its control socket would time out.
        let fast = thread::spawn(move || {
            serve_probe(&fast, None, Duration::ZERO);
            fast
        });
        let slow = thread::spawn(move || serve_probe_with_silent_status(&slow));
        let error = InputStream::open(&config(vec![fast_endpoint, slow_endpoint]))
            .err()
            .expect("opening an ambiguous card must fail");
        fast.join().unwrap();
        slow.join().unwrap();
        assert!(error.contains("发现重复的 MachineId=TEST-42"), "{error}");
    }

    #[test]
    fn dyblue_open_reserves_setup_time_alongside_a_silent_peer() {
        let _serial = serialize();
        let (fast, fast_endpoint) = local_listener();
        let (silent, silent_endpoint) = local_listener();
        let server = thread::spawn(move || {
            let (mut control, mut data) = serve_setup(fast);
            assert_eq!(read_command(&mut control), "");
            assert_eq!(read_command(&mut data), "");
        });
        let silent = thread::spawn(move || {
            let mut connection = socket(&silent);
            assert_eq!(read_command(&mut connection), "READ iio:device0 MachineId");
            assert_eq!(read_command(&mut connection), "");
        });
        let start = Instant::now();
        let mut input = InputStream::open(&config(vec![fast_endpoint, silent_endpoint])).unwrap();
        assert!(
            (Duration::from_millis(540)..Duration::from_millis(1200)).contains(&start.elapsed())
        );
        assert!(input.stop(Duration::from_secs(1)).clean());
        server.join().unwrap();
        silent.join().unwrap();
    }

    #[test]
    fn dyblue_open_succeeds_when_setup_takes_more_than_1200ms() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            let (mut control, mut data) =
                serve_setup_with_write_delay(listener, Duration::from_millis(280));
            assert_eq!(read_command(&mut control), "");
            assert_eq!(read_command(&mut data), "");
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        assert!(input.stop(Duration::from_secs(1)).clean());
        server.join().unwrap();
    }

    #[test]
    fn dyblue_setup_sets_unity_iepe_sensitivity_to_decode_true_volts() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            let mut control = serve_setup_control(&listener, Duration::ZERO, "0.1", None);
            assert_eq!(read_command(&mut control), "");
        });
        let mut config = config(vec![endpoint]);
        config.dyblue.as_mut().unwrap().channel_ranges_v[0] = 0.1;
        let sockets = DyblueStream::open_with_budgets(
            &config,
            Arc::new(AudioProcessLease::try_acquire().unwrap()),
            DYBLUE_OPEN_RESOLVE_BUDGET,
            Duration::from_secs(2),
            |fault| panic!("unexpected setup fault: {fault:?}"),
        )
        .unwrap();
        let mut output = [0.0];
        // One raw analog word and one DIN1 word: about 36 mV, above the old ~5 mV clipping point.
        let payload = [0x57, 0x63, 0, 0xec, 0xff, 0xff, 0xff, 0xff];
        let clipped = decode_24bit_frames(&payload, &sockets.scales, &mut output).unwrap();
        let divisor = sockets.scales[0].divisor;
        drop(sockets);
        server.join().unwrap();
        assert!(!clipped, "36 mV clipped on the ±0.1 V range: {output:?}");
        assert!((f64::from(output[0]) - 0.0361235797).abs() < 2e-9);
        assert_eq!(divisor, 1_000_000.0);
    }

    #[test]
    fn dyblue_setup_verifies_mixed_input_types_and_decodes_volts() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            serve_probe_geometry(&listener, "VE3668N", Some("Available"), Duration::ZERO, 3);
            let mut control = socket(&listener);
            serve_device_settings(&mut control, Duration::ZERO);
            for (index, (mode, range, multiplier, divisor)) in [
                ("IEPE", "0.5", "1.5", "1024"),
                ("SingleEnded", "2.5", "4", "2048"),
                ("Differential", "1", "0.25", "512"),
            ]
            .into_iter()
            .enumerate()
            {
                let attribute = |name| format!("INPUT voltage{index} {name}");
                let write = |control: &mut BufReader<TcpStream>, name, value: &str| {
                    read_setup_write(control, &attribute(name), value);
                    writeln!(control.get_mut(), "{}", value.len()).unwrap();
                };
                let read = |control: &mut BufReader<TcpStream>, name, value: &str| {
                    read_setup_read(control, &attribute(name));
                    reply_attribute(control.get_mut(), value);
                };
                write(&mut control, "InputType", mode);
                read(&mut control, "InputType", &format!(" \t{mode} "));
                if index == 0 {
                    write(&mut control, "AccelSensitivity", "1.0");
                }
                write(&mut control, "InputRange", range);
                read(&mut control, "InputRange", range);
                if index == 0 {
                    read(&mut control, "AccelSensitivity", "1.0000000000");
                }
                read(&mut control, "ScaleMultiplier", multiplier);
                read(&mut control, "ScaleDivisor", divisor);
            }
            let mut data = socket(&listener);
            assert_eq!(read_command(&mut control), "");
            assert_eq!(read_command(&mut data), "");
        });
        let mut config = config(vec![endpoint]);
        config.channels = 3;
        config.channel_scales_v = vec![1.0; 3];
        let options = config.dyblue.as_mut().unwrap();
        options.channels = 3;
        options.channel_ranges_v = vec![0.5, 2.5, 1.0];
        options.channel_input_types = vec![
            DyblueInputType::Iepe,
            DyblueInputType::SingleEnded,
            DyblueInputType::Differential,
        ];
        let sockets = DyblueStream::open_with_budgets(
            &config,
            Arc::new(AudioProcessLease::try_acquire().unwrap()),
            DYBLUE_OPEN_RESOLVE_BUDGET,
            Duration::from_secs(2),
            |_| {},
        )
        .expect("the mixed-mode handshake must complete");
        let payload: Vec<_> = [256_i32, -128, 512, -1]
            .into_iter()
            .flat_map(i32::to_le_bytes)
            .collect();
        let mut output = [0.0; 3];
        assert!(!decode_24bit_frames(&payload, &sockets.scales, &mut output).unwrap());
        assert_eq!(output, [0.375, -0.25, 0.25]);
        drop(sockets);
        server.join().unwrap();
    }

    fn input_type_error(
        write_rc: &'static [u8],
        readback: Option<&'static [u8]>,
    ) -> (String, Option<InputFault>) {
        const ATTRIBUTE: &str = "INPUT voltage0 InputType";
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            serve_probe(&listener, Some("Available"), Duration::ZERO);
            let mut control = socket(&listener);
            serve_device_settings(&mut control, Duration::ZERO);
            read_setup_write(&mut control, ATTRIBUTE, "Differential");
            control.get_mut().write_all(write_rc).unwrap();
            if let Some(response) = readback {
                // An empty response withholds the reply until the client times out.
                read_setup_read(&mut control, ATTRIBUTE);
                control.get_mut().write_all(response).unwrap();
            }
            assert_eq!(read_command(&mut control), "", "the failed setup must stop here");
        });
        let mut config = config(vec![endpoint]);
        config.dyblue.as_mut().unwrap().channel_input_types[0] = DyblueInputType::Differential;
        let mut fault = None;
        let error = DyblueStream::open_with_budgets(
            &config,
            Arc::new(AudioProcessLease::try_acquire().unwrap()),
            DYBLUE_OPEN_RESOLVE_BUDGET,
            Duration::from_millis(500),
            |reported| fault = Some(reported),
        )
        .err()
        .expect("the input mode handshake must fail");
        assert!(error.contains(ATTRIBUTE), "{error}");
        if readback.is_some() {
            assert!(
                error.contains("校验 INPUT voltage0 InputType（预期 Differential）"),
                "{error}"
            );
        }
        server.join().unwrap();
        (error, fault)
    }

    #[test]
    fn dyblue_setup_diagnoses_clean_input_type_write_rejections() {
        for (readback, reason) in [
            (b"11\nSingleEnded\n".as_slice(), "读回 SingleEnded"),
            (b"12\nDifferential\n".as_slice(), "读回 Differential"),
            (b"-2\n".as_slice(), "设备未返回当前模式"),
            (b"1\n\xff\n".as_slice(), "回读失败：网口设备属性不是有效文本"),
        ] {
            let (error, fault) = input_type_error(b"-22\n", Some(readback));
            assert_eq!(fault, Some(InputFault::DeviceError));
            assert!(error.contains("拒绝") && error.contains(reason), "{error}");
        }
    }

    #[test]
    fn dyblue_setup_rejects_input_type_mismatch_or_unusable_readback() {
        for (readback, reason) in [
            (b"11\nSingleEnded\n".as_slice(), "读回 SingleEnded"),
            (b"-2\n".as_slice(), "设备未返回当前模式"),
            (b"1\n\xff\n".as_slice(), "网口设备属性不是有效文本"),
        ] {
            let (error, fault) = input_type_error(b"12\n", Some(readback));
            assert_eq!(fault, Some(InputFault::DeviceError));
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn dyblue_setup_preserves_input_type_readback_timeout() {
        let (error, fault) = input_type_error(b"12\n", Some(b""));
        assert_eq!(fault, Some(InputFault::InputTimeout));
        assert!(error.starts_with("dyblue 打开超时"), "{error}");
    }

    #[test]
    fn dyblue_setup_does_not_read_input_type_after_malformed_write_rc() {
        let (error, fault) = input_type_error(b"invalid\n", None);
        assert_eq!(fault, Some(InputFault::DeviceError));
        assert!(error.contains("写入 INPUT voltage0 InputType"), "{error}");
        assert!(error.contains("返回了无效的状态或长度"), "{error}");
    }

    #[test]
    fn dyblue_setup_rejects_incorrect_input_type_count_before_connecting() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        listener.set_nonblocking(true).unwrap();
        for count in [0, 2] {
            let mut config = config(vec![endpoint.clone()]);
            config.dyblue.as_mut().unwrap().channel_input_types =
                vec![DYBLUE_DEFAULT_INPUT_TYPE; count];
            let error = InputStream::open(&config)
                .err()
                .expect("invalid channel mode count");
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert!(error.contains("输入模式数量") && error.contains("通道数"), "{error}");
        }
    }

    fn open_with_readback(
        range_v: f64,
        attribute: &'static str,
        reported: &'static str,
        reject: bool,
    ) -> (Result<(), String>, Option<InputFault>) {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let requested_range = super::canonical_range(range_v).unwrap();
        let server = thread::spawn(move || {
            serve_setup_control(
                &listener,
                Duration::ZERO,
                requested_range,
                Some(ReadbackOverride {
                    attribute,
                    reported,
                    reject,
                }),
            );
            // Keep the port bound until open returns, even if it accepts the readback.
            listener
        });
        let mut config = config(vec![endpoint]);
        config.dyblue.as_mut().unwrap().channel_ranges_v[0] = range_v;
        let mut fault = None;
        let result = DyblueStream::open_with_budgets(
            &config,
            Arc::new(AudioProcessLease::try_acquire().unwrap()),
            DYBLUE_OPEN_RESOLVE_BUDGET,
            Duration::from_secs(2),
            |value| fault = Some(value),
        );
        server.join().unwrap();
        (result.map(drop), fault)
    }

    fn setup_readback_error(attribute: &'static str, reported: &'static str) -> String {
        let (result, fault) = open_with_readback(0.1, attribute, reported, true);
        let error = result.expect_err("invalid channel readback must fail open");
        assert_eq!(fault, Some(InputFault::DeviceError));
        assert!(error.contains(&format!("校验 INPUT voltage0 {attribute}")), "{error}");
        error
    }

    #[test]
    fn dyblue_setup_rejects_an_input_range_readback_mismatch() {
        let error = setup_readback_error("InputRange", "10.00000000");
        assert!(error.contains("设置值 0.1 V") && error.contains("读回 10 V"), "{error}");
    }

    #[test]
    fn dyblue_setup_rejects_an_accel_sensitivity_readback_mismatch() {
        let error = setup_readback_error("AccelSensitivity", "0.0500000000");
        assert!(error.contains("设置值 1.0") && error.contains("读回 0.05"), "{error}");
    }

    fn assert_readback_tolerance(
        range_v: f64,
        attribute: &'static str,
        inside: [&'static str; 2],
        outside: [&'static str; 2],
    ) {
        for reported in inside {
            let (result, fault) = open_with_readback(range_v, attribute, reported, false);
            assert!(
                result.is_ok(),
                "{attribute} {reported} should be within tolerance: {result:?}"
            );
            assert_eq!(fault, None);
        }
        for reported in outside {
            let (result, fault) = open_with_readback(range_v, attribute, reported, true);
            let error = result.expect_err(&format!("{attribute} {reported} should exceed tolerance"));
            assert_eq!(fault, Some(InputFault::DeviceError));
            assert!(error.contains(&format!("校验 INPUT voltage0 {attribute}")), "{error}");
        }
    }

    #[test]
    fn dyblue_setup_enforces_the_relative_input_range_tolerance() {
        // The tolerance scales with the requested range: 0.0001 V and 0.0025 V.
        assert_readback_tolerance(
            0.1,
            "InputRange",
            ["0.0999001", "0.1000999"],
            ["0.0998999", "0.1001001"],
        );
        assert_readback_tolerance(
            2.5,
            "InputRange",
            ["2.4975001", "2.5024999"],
            ["2.4974999", "2.5025001"],
        );
    }

    #[test]
    fn dyblue_setup_enforces_the_absolute_accel_sensitivity_tolerance() {
        assert_readback_tolerance(
            0.1,
            "AccelSensitivity",
            ["0.9999001", "1.0000999"],
            ["0.9998999", "1.0001001"],
        );
    }

    #[test]
    fn dyblue_setup_rejects_invalid_positive_attribute_readbacks() {
        for attribute in ["InputRange", "AccelSensitivity"] {
            for reported in ["bad", "NaN", "inf", "0", "-1"] {
                let error = setup_readback_error(attribute, reported);
                assert!(error.ends_with("无效") && !error.contains("比例系数"), "{error}");
            }
        }
    }

    #[test]
    fn dyblue_setup_timeout_reports_the_stalled_step_and_fault() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            serve_probe(&listener, Some("Available"), Duration::ZERO);
            let mut control = socket(&listener);
            serve_device_settings(&mut control, Duration::ZERO);
            read_setup_write(&mut control, "INPUT voltage0 InputType", "IEPE");
            // Withhold the acknowledgement until the setup deadline closes the socket.
            assert_eq!(read_command(&mut control), "");
        });
        let mut fault = None;
        let error = DyblueStream::open_with_budgets(
            &config(vec![endpoint]),
            Arc::new(AudioProcessLease::try_acquire().unwrap()),
            DYBLUE_OPEN_RESOLVE_BUDGET,
            Duration::from_millis(180),
            |value| fault = Some(value),
        )
        .err()
        .expect("the stalled InputType write must time out");
        assert_eq!(fault, Some(InputFault::InputTimeout));
        assert_eq!(
            error,
            "dyblue 打开超时（写入 INPUT voltage0 InputType），请检查网口设备和网络连接"
        );
        server.join().unwrap();
    }

    #[test]
    fn dyblue_start_shares_one_deadline_across_both_sockets() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            let (mut control, mut data) = serve_setup(listener);
            assert_eq!(
                read_command(&mut data),
                "OPEN2 iio:device0 1 00000201 CYCLIC"
            );
            thread::sleep(Duration::from_millis(700));
            data.get_mut().write_all(b"0\n").unwrap();
            assert_eq!(
                read_command(&mut control),
                "READ iio:device0 SamplingFrequency"
            );
            thread::sleep(Duration::from_millis(700));
            let _ = control.get_mut().write_all(b"5\n51200\n");
            assert_eq!(read_command(&mut data), "CLOSE iio:device0");
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        let start = Instant::now();
        let error = input.start().unwrap_err();
        assert!(
            (Duration::from_millis(1100)..Duration::from_millis(1375)).contains(&start.elapsed())
        );
        assert_eq!(
            error,
            "dyblue 启动超时（校验采样率），请检查网口设备和网络连接"
        );
        assert_eq!(input.fault(), Some(InputFault::InputTimeout));
        assert_eq!(input.accepted_through(), 0);
        assert!(input.stop(Duration::from_secs(1)).native_closed);
        server.join().unwrap();
    }

    #[test]
    fn dyblue_sample_rate_validation_is_exact_at_milli_hertz_boundaries() {
        for reported in ["51200", "51200.000", "51200.0004", "51199.9991"] {
            assert!(matches_sample_rate(Some(reported), 51_200), "{reported}");
        }
        for reported in [
            "51200.001",
            "51199.999",
            "51199.9990000",
            "51200.",
            ".000",
            "+51200",
            "18446744073709551615.9991",
            "18446744073709551616",
        ] {
            assert!(!matches_sample_rate(Some(reported), 51_200), "{reported}");
        }
    }

    #[test]
    fn dyblue_start_accepts_decimal_sample_rate() {
        let _serial = serialize();
        for rate in ["51200.000", " \t51200.0009 "] {
            let (listener, endpoint) = local_listener();
            let (requested, read_requested) = mpsc::sync_channel(1);
            let (send_packet, gate) = mpsc::sync_channel(1);
            let server = thread::spawn(move || {
                let (mut control, mut data) = serve_setup(listener);
                serve_start(&mut control, &mut data, rate);
                readbuf(&mut data);
                requested.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(2)).unwrap();
                valid_packet(data.get_mut());
                assert_eq!(read_command(&mut data), "CLOSE iio:device0");
                data.get_mut().write_all(b"0\n").unwrap();
            });
            let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
            input.start().unwrap();
            read_requested.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(!input.stop(Duration::ZERO).native_closed);
            send_packet.send(()).unwrap();
            assert!(input.stop(Duration::from_secs(1)).clean());
            server.join().unwrap();
        }
    }

    #[test]
    fn dyblue_start_rejects_rate_mismatch_and_sends_close() {
        let _serial = serialize();
        for rate in [
            "48000", "48000.000", "51200.500", "", "NaN", "-51200", ".", "51200..0", "5.12e4",
            "51200.001", "51199.999",
        ] {
            let (listener, endpoint) = local_listener();
            let server = thread::spawn(move || {
                let (mut control, mut data) = serve_setup(listener);
                serve_start(&mut control, &mut data, rate);
                assert_eq!(read_command(&mut data), "CLOSE iio:device0");
            });
            let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
            let error = input.start().unwrap_err();
            assert!(
                error.starts_with("dyblue 启动失败（校验采样率），请检查网口设备和网络连接："),
                "{rate:?}: {error}"
            );
            assert_eq!(input.fault(), Some(InputFault::DeviceError));
            assert!(input.stop(Duration::from_secs(1)).native_closed);
            server.join().unwrap();
        }
    }

    #[test]
    fn dyblue_start_reports_open2_rejection_and_sends_close() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            let (_control, mut data) = serve_setup(listener);
            assert_eq!(
                read_command(&mut data),
                "OPEN2 iio:device0 1 00000201 CYCLIC"
            );
            data.get_mut().write_all(b"-1\n").unwrap();
            assert_eq!(read_command(&mut data), "CLOSE iio:device0");
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        assert_eq!(
            input.start().unwrap_err(),
            "dyblue 启动失败（等待开始采集应答），请检查网口设备和网络连接：网口设备拒绝开始采集"
        );
        assert_eq!(input.fault(), Some(InputFault::DeviceError));
        assert!(input.stop(Duration::from_secs(1)).native_closed);
        server.join().unwrap();
    }

    #[test]
    fn dyblue_start_timeout_waiting_for_open2_reply_sends_close() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            let (_control, mut data) = serve_setup(listener);
            assert_eq!(
                read_command(&mut data),
                "OPEN2 iio:device0 1 00000201 CYCLIC"
            );
            // Keep the socket open without replying to OPEN2.
            assert_eq!(read_command(&mut data), "CLOSE iio:device0");
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        let error = input.start().unwrap_err();
        server.join().unwrap();
        assert_eq!(input.fault(), Some(InputFault::InputTimeout));
        assert!(input.stop(Duration::from_secs(1)).native_closed);
        assert_eq!(
            error,
            "dyblue 启动超时（等待开始采集应答），请检查网口设备和网络连接"
        );
    }

    #[test]
    fn dyblue_zero_blocks_then_silence_expires_at_stall_deadline() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            let (mut control, mut data) = serve_setup(listener);
            serve_start(&mut control, &mut data, "51200");
            for _ in 0..2 {
                readbuf(&mut data);
                thread::sleep(Duration::from_millis(200));
                data.get_mut().write_all(b"0\n").unwrap();
            }
            readbuf(&mut data);
            assert_eq!(read_command(&mut data), "CLOSE iio:device0");
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        input.start().unwrap();
        let start = Instant::now();
        wait_for_fault(&input, InputFault::InputTimeout);
        assert!(
            (Duration::from_millis(1900)..Duration::from_millis(2250)).contains(&start.elapsed())
        );
        assert_eq!(input.accepted_through(), 0);
        assert!(input.stop(Duration::from_secs(2)).native_closed);
        server.join().unwrap();
    }

    #[test]
    fn dyblue_stop_does_not_suppress_an_in_flight_stall() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let (requested, read_requested) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut control, mut data) = serve_setup(listener);
            serve_start(&mut control, &mut data, "51200");
            readbuf(&mut data);
            valid_packet(data.get_mut());
            readbuf(&mut data);
            requested.send(()).unwrap();
            // The second block never arrives; the reader must close both sockets.
            assert_eq!(read_command(&mut data), "CLOSE iio:device0");
            assert_eq!(read_command(&mut data), "");
            assert_eq!(read_command(&mut control), "");
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        input.start().unwrap();
        read_requested.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(input.clean_through_frames(), Some(1));
        let pending = input.stop(Duration::ZERO);
        assert!(!pending.native_closed);
        assert_eq!(pending.fault, None);
        let report = input.stop(Duration::from_secs(3));
        server.join().unwrap();
        assert!(report.native_closed && report.quiescent, "{report:?}");
        assert_eq!(report.fault, Some(InputFault::InputTimeout));
        assert_eq!(input.fault(), report.fault);
        assert_eq!(input.clean_through_frames(), None); // Faulted prefixes aren't certified.
        assert_eq!(input.accepted_through(), 1);
        assert_eq!(input.try_recv().unwrap().as_audio_block().sample_start, 0);
        assert!(input.try_recv().is_none());
        assert!(AudioProcessLease::try_acquire().is_ok());
    }

    #[test]
    fn dyblue_bad_packets_are_never_published() {
        let _serial = serialize();
        for packet in [
            b"-5\n".as_slice(),
            b"bogus\n",
            b"9\n00000201\n",
            b"72\n00000201\n",
            b"8\n00000203\n",
            b"8\n00000201\nshort",
        ] {
            let (listener, endpoint) = local_listener();
            let server = thread::spawn(move || {
                let (mut control, mut data) = serve_setup(listener);
                serve_start(&mut control, &mut data, "51200");
                readbuf(&mut data);
                data.get_mut().write_all(packet).unwrap();
                data.get_mut().shutdown(std::net::Shutdown::Write).unwrap();
            });
            let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
            input.start().unwrap();
            wait_for_fault(&input, InputFault::DeviceError);
            assert_eq!(input.accepted_through(), 0);
            assert!(input.try_recv().is_none());
            assert!(!input.stop(Duration::from_secs(2)).clean());
            server.join().unwrap();
        }
    }

    #[test]
    fn dyblue_queue_full_halts_before_publishing_third_block() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            let (mut control, mut data) = serve_setup(listener);
            serve_start(&mut control, &mut data, "51200");
            for _ in 0..3 {
                readbuf(&mut data);
                valid_packet(data.get_mut());
            }
            assert_eq!(read_command(&mut data), "CLOSE iio:device0");
            data.get_mut().write_all(b"0\n").unwrap();
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        input.start().unwrap();
        wait_for_fault(&input, InputFault::QueueFull);
        assert_eq!(input.accepted_through(), 2);
        for index in 0..2 {
            let chunk = input.try_recv().unwrap();
            assert_eq!(chunk.as_audio_block().sample_start, index);
            assert!((chunk.as_audio_block().data[0] - 0.0361235797).abs() < 2e-9);
        }
        assert!(input.try_recv().is_none());
        let report = input.stop(Duration::from_secs(1));
        assert_eq!(report.fault, Some(InputFault::QueueFull));
        assert!(
            report.native_closed && report.pause_error.is_none(),
            "{report:?}"
        );
        server.join().unwrap();
    }

    #[test]
    fn dyblue_close_distinguishes_reset_from_rejection_truncation_and_timeout() {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, LINGER, SOL_SOCKET, SO_LINGER};

        let _serial = serialize();
        for (reply, clean) in [
            ("reset", true),
            ("-9\n", false),
            ("abc\n", false),
            ("0", false),
            ("timeout", false),
        ] {
            let (listener, endpoint) = local_listener();
            let (requested, read_requested) = mpsc::sync_channel(1);
            let (send_packet, gate) = mpsc::sync_channel(1);
            let server = thread::spawn(move || {
                let (mut control, mut data) = serve_setup(listener);
                serve_start(&mut control, &mut data, "51200");
                readbuf(&mut data);
                requested.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(2)).unwrap();
                valid_packet(data.get_mut());
                assert_eq!(read_command(&mut data), "CLOSE iio:device0");
                match reply {
                    "reset" => {
                        let linger = LINGER {
                            l_onoff: 1,
                            l_linger: 0,
                        };
                        // The server exclusively owns this live loopback socket.
                        let rc = unsafe {
                            setsockopt(
                                data.get_ref().as_raw_socket() as _,
                                SOL_SOCKET,
                                SO_LINGER,
                                std::ptr::from_ref(&linger).cast(),
                                std::mem::size_of_val(&linger) as i32,
                            )
                        };
                        assert_eq!(rc, 0);
                    }
                    "timeout" => thread::sleep(Duration::from_millis(1400)),
                    text => data.get_mut().write_all(text.as_bytes()).unwrap(),
                }
            });
            let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
            input.start().unwrap();
            read_requested.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(!input.stop(Duration::ZERO).native_closed);
            send_packet.send(()).unwrap();
            let report = input.stop(Duration::from_secs(2));
            assert!(report.native_closed, "{reply:?}: {report:?}");
            assert_eq!(report.clean(), clean, "{reply:?}: {report:?}");
            server.join().unwrap();
        }
    }

    #[test]
    fn dyblue_stop_racing_with_valid_packet_is_clean_and_retryable() {
        let _serial = serialize();
        let (listener, endpoint) = local_listener();
        let (requested, read_requested) = mpsc::sync_channel(1);
        let (send_packet, gate) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut control, mut data) = serve_setup(listener);
            serve_start(&mut control, &mut data, "51200");
            readbuf(&mut data);
            requested.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(2)).unwrap();
            valid_packet(data.get_mut());
            assert_eq!(read_command(&mut data), "CLOSE iio:device0");
            // The card may immediately hang up instead of returning rc.
        });
        let mut input = InputStream::open(&config(vec![endpoint])).unwrap();
        input.start().unwrap();
        read_requested.recv_timeout(Duration::from_secs(1)).unwrap();
        let pending = input.stop(Duration::from_millis(5));
        assert!(!pending.native_closed);
        assert!(input.stop_waiting());
        assert!(AudioProcessLease::try_acquire().is_err());
        send_packet.send(()).unwrap();
        let report = input.stop(Duration::from_secs(1));
        assert!(report.clean(), "{report:?}");
        assert!(AudioProcessLease::try_acquire().is_ok());
        assert_eq!(report.fault, None);
        assert_eq!(input.clean_through_frames(), Some(0));
        assert_eq!(input.accepted_through(), 0);
        server.join().unwrap();
    }
}
