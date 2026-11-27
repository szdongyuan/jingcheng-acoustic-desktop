//! Frozen read-only current meter plans. Modbus framing follows the
//! [TCP messaging guide](https://www.modbus.org/docs/Modbus_Messaging_Implementation_Guide_V1_0b.pdf)
//! and [FC 03/04](https://www.modbus.org/file/secure/modbusprotocolspecification.pdf).
//! Only the meter worker opens a socket. Plan validation reads SQLite only.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use jingchen_backend::config_read::MAX_CAPTURE_METER_HOST_BYTES;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::plc_profile::CurrentInput;
use crate::plc_transport::{PlcTransport, S7Transport};

const STOP_CHECK: Duration = Duration::from_millis(25);
const MAX_REGISTERS: u8 = 4;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Source {
    ModbusTcp,
    Plc,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RegisterType {
    Holding,
    Input,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DataType {
    Uint16,
    Int16,
    Uint32,
    Int32,
    Float32,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Order {
    Big,
    Little,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MeterSettings {
    enabled: bool,
    source: Source,
    host: String,
    port: u16,
    unit_id: u8,
    register_type: RegisterType,
    register_address: u16,
    register_count: u8,
    data_type: DataType,
    byte_order: Order,
    word_order: Order,
    scale: f64,
    offset: f64,
    poll_interval_ms: u64,
    timeout_ms: u64,
}

impl MeterSettings {
    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        let mut settings =
            Self::deserialize(value).map_err(|error| format!("电流表配置无效：{error}"))?;
        if settings.enabled && settings.source == Source::ModbusTcp
            && (settings.host.len() > MAX_CAPTURE_METER_HOST_BYTES
                || settings.host.chars().any(char::is_control))
        {
            return Err("电流表 IP 地址或主机名超长或含控制字符".into());
        }
        settings.host = settings.host.trim().to_owned();
        if settings.port == 0 || settings.unit_id > 247 {
            return Err("电流表端口必须在 1 至 65535，站号必须在 0 至 247".into());
        }
        if !(1..=MAX_REGISTERS).contains(&settings.register_count) {
            return Err("电流表寄存器数量必须在 1 至 4 之间".into());
        }
        if !settings.scale.is_finite() || !settings.offset.is_finite() {
            return Err("电流表倍率和偏移必须是有限数值".into());
        }
        if !(20..=60_000).contains(&settings.poll_interval_ms)
            || !(50..=60_000).contains(&settings.timeout_ms)
        {
            return Err(
                "电流表轮询间隔必须在 20 至 60000 毫秒，超时必须在 50 至 60000 毫秒".into(),
            );
        }
        if settings.enabled && settings.source == Source::ModbusTcp {
            if !valid_host(&settings.host) {
                return Err("请填写有效的电流表 IP 地址或主机名".into());
            }
            if settings.register_count < settings.data_type.words() {
                return Err("电流表 32 位数据至少需要读取 2 个寄存器".into());
            }
            if u32::from(settings.register_address) + u32::from(settings.register_count) > 65_536 {
                return Err("电流表读取超出寄存器地址范围".into());
            }
        }
        Ok(settings)
    }

    fn legacy_modbus_unit(&self) -> Option<&'static str> {
        let scale_difference = (self.scale - 0.001).abs();
        let scale_tolerance = (self.scale.abs().max(0.001) * 1e-9).max(1e-12);
        (self.data_type.words() == 1
            && self.register_type == RegisterType::Input
            && self.register_count == 1
            && self.byte_order == Order::Big
            && self.word_order == Order::Big
            && scale_difference <= scale_tolerance)
            .then_some("mA")
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    fn decode(&self, bytes: &[u8]) -> Result<f64, String> {
        let words = usize::from(self.data_type.words());
        let payload = bytes.get(..words * 2).ok_or("电流表寄存器数据不足")?;
        let mut canonical = [0; 4];
        canonical[..payload.len()].copy_from_slice(payload);
        if self.byte_order == Order::Little {
            for word in canonical[..payload.len()].chunks_exact_mut(2) {
                word.swap(0, 1);
            }
        }
        if words == 2 && self.word_order == Order::Little {
            canonical.rotate_left(2);
        }
        let [a, b, _, _] = canonical;
        let value = match self.data_type {
            DataType::Uint16 => f64::from(u16::from_be_bytes([a, b])),
            DataType::Int16 => f64::from(i16::from_be_bytes([a, b])),
            DataType::Uint32 => f64::from(u32::from_be_bytes(canonical)),
            DataType::Int32 => f64::from(i32::from_be_bytes(canonical)),
            DataType::Float32 => f64::from(f32::from_be_bytes(canonical)),
        };
        finite(value * self.scale + self.offset)
    }
}

impl DataType {
    fn words(self) -> u8 {
        match self {
            Self::Uint16 | Self::Int16 => 1,
            Self::Uint32 | Self::Int32 | Self::Float32 => 2,
        }
    }
}

#[derive(Clone)]
enum Plan {
    Modbus(MeterSettings),
    Plc(CurrentInput),
}

#[derive(Clone)]
pub(crate) struct MeterPlan {
    source: Plan,
    unit: Option<&'static str>,
    poll: Duration,
    #[cfg(test)]
    pub(super) before_dial: Option<Arc<dyn Fn() + Send + Sync>>,
}

enum ConnectionKind {
    Modbus {
        stream: Option<TcpStream>,
        request_id: u16,
    },
    Plc(S7Transport),
}

pub(crate) struct MeterConnection(ConnectionKind);

impl MeterPlan {
    pub(crate) fn load(
        conn: &Connection,
        normalized_config: &Value,
    ) -> Result<Option<Self>, String> {
        let Some(raw) = normalized_config
            .get("current_meter")
            .filter(|raw| !raw.is_null())
        else {
            return Ok(None);
        };
        if raw["enabled"].as_bool() == Some(false) {
            return Ok(None);
        }
        let settings = MeterSettings::parse(raw)?;
        match settings.source {
            Source::Plc => {
                let plc_id = normalized_config["plc_id"]
                    .as_i64()
                    .filter(|&id| id > 0)
                    .ok_or("PLC 电流已启用，但检测配置没有绑定 PLC")?;
                let input = CurrentInput::load(conn, plc_id)?;
                Ok(Some(Self {
                    source: Plan::Plc(input),
                    unit: Some("A"),
                    poll: input.poll,
                    #[cfg(test)]
                    before_dial: None,
                }))
            }
            Source::ModbusTcp => Ok(Some(Self {
                unit: settings.legacy_modbus_unit(),
                poll: Duration::from_millis(settings.poll_interval_ms),
                source: Plan::Modbus(settings),
                #[cfg(test)]
                before_dial: None,
            })),
        }
    }

    pub(crate) fn unit(&self) -> Option<&'static str> {
        self.unit
    }

    pub(crate) fn poll_interval(&self) -> Duration {
        self.poll
    }

    pub(crate) fn connect(
        &self,
        dialer: &mut ModbusDialer,
        stopping: &AtomicBool,
    ) -> Result<MeterConnection, String> {
        check_active(stopping)?;
        let connection = match &self.source {
            Plan::Modbus(settings) => ConnectionKind::Modbus {
                stream: Some(connect_modbus(
                    settings, dialer, stopping,
                    #[cfg(test)]
                    self.before_dial.clone(),
                )?),
                request_id: 0,
            },
            Plan::Plc(input) => ConnectionKind::Plc(S7Transport::connect(
                &input.endpoint.ip().to_string(),
                input.endpoint.port(),
                input.rack,
                input.slot,
            )?),
        };
        check_active(stopping)?;
        Ok(MeterConnection(connection))
    }

    pub(crate) fn sample(
        &self,
        connection: &mut MeterConnection,
        stopping: &AtomicBool,
    ) -> Result<f64, String> {
        check_active(stopping)?;
        let sample = match (&self.source, &mut connection.0) {
            (Plan::Modbus(settings), ConnectionKind::Modbus { stream, request_id }) => {
                *request_id = request_id.wrapping_add(1);
                let active = stream.as_mut().ok_or("电流表 Modbus 连接已失效")?;
                let result = read_modbus(active, settings, *request_id, stopping);
                if result.is_err() {
                    stream.take();
                }
                result?
            }
            (Plan::Plc(input), ConnectionKind::Plc(stream)) => {
                let bytes = stream.read_bytes(input.db, input.address, 4)?;
                let bytes = <[u8; 4]>::try_from(bytes).map_err(|_| "PLC 电流 REAL 长度无效")?;
                // The Siemens REAL already gives amps in the legacy PLC path.
                finite(f64::from(f32::from_be_bytes(bytes)))?
            }
            _ => return Err("电流表连接与采样配置不一致".into()),
        };
        check_active(stopping)?;
        Ok(sample)
    }
}

fn finite(value: f64) -> Result<f64, String> {
    value
        .is_finite()
        .then_some(value)
        .ok_or_else(|| "电流表读取值无效或溢出".into())
}

fn valid_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.len() > 253
        || name
            .bytes()
            .all(|byte| byte == b'.' || byte.is_ascii_digit())
    {
        return false;
    }
    name.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    })
}

fn read_modbus(
    stream: &mut TcpStream,
    settings: &MeterSettings,
    request_id: u16,
    stopping: &AtomicBool,
) -> Result<f64, String> {
    let deadline = Instant::now() + settings.timeout();
    let function = match settings.register_type {
        RegisterType::Holding => 0x03,
        RegisterType::Input => 0x04,
    };
    let id = request_id.to_be_bytes();
    let address = settings.register_address.to_be_bytes();
    let request = [
        id[0],
        id[1],
        0,
        0,
        0,
        6,
        settings.unit_id,
        function,
        address[0],
        address[1],
        0,
        settings.register_count,
    ];
    send_until(stream, &request, deadline, stopping)?;
    let mut mbap = [0; 7];
    receive_until(stream, &mut mbap, deadline, stopping)?;
    if mbap[..2] != id || mbap[2..4] != [0, 0] || mbap[6] != settings.unit_id {
        return Err("电流表 Modbus 响应的事务、协议或站号不匹配".into());
    }
    let advertised = usize::from(u16::from_be_bytes([mbap[4], mbap[5]]));
    let data_bytes = usize::from(settings.register_count) * 2;
    // Length includes Unit Identifier and PDU. A normal PDU has a function,
    // byte count and data. An exception PDU carries only function and code.
    if advertised != data_bytes + 3 && advertised != 3 {
        return Err("电流表 Modbus 响应长度无效".into());
    }
    let mut pdu = [0; 2 + MAX_REGISTERS as usize * 2];
    let pdu = &mut pdu[..advertised - 1];
    receive_until(stream, pdu, deadline, stopping)?;
    if pdu[0] == function | 0x80 && advertised == 3 && pdu[1] != 0 {
        return Err(format!("电流表返回 Modbus 异常 0x{:02X}", pdu[1]));
    }
    if pdu[0] != function || pdu.len() != data_bytes + 2 || usize::from(pdu[1]) != data_bytes {
        return Err("电流表 Modbus 功能码或寄存器数据长度不符".into());
    }
    settings.decode(&pdu[2..])
}

fn send_until(
    stream: &mut TcpStream,
    mut input: &[u8],
    deadline: Instant,
    stopping: &AtomicBool,
) -> Result<(), String> {
    while !input.is_empty() {
        stream
            .set_write_timeout(Some(remaining(deadline, stopping)?.min(STOP_CHECK)))
            .map_err(io_error)?;
        match stream.write(input) {
            Ok(0) => return Err("电流表 Modbus 在发送时断开".into()),
            Ok(sent) => input = &input[sent..],
            Err(error) if retryable(&error) => continue,
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}

fn receive_until(
    stream: &mut TcpStream,
    mut output: &mut [u8],
    deadline: Instant,
    stopping: &AtomicBool,
) -> Result<(), String> {
    while !output.is_empty() {
        stream
            .set_read_timeout(Some(remaining(deadline, stopping)?.min(STOP_CHECK)))
            .map_err(io_error)?;
        match stream.read(output) {
            Ok(0) => return Err("电流表 Modbus 已断开或响应被截断".into()),
            Ok(received) => output = &mut output[received..],
            Err(error) if retryable(&error) => continue,
            Err(error) => return Err(io_error(error)),
        }
    }
    remaining(deadline, stopping)?;
    Ok(())
}

fn check_active(stopping: &AtomicBool) -> Result<(), String> {
    if stopping.load(Ordering::Acquire) {
        return Err("电流表采样已停止".into());
    }
    Ok(())
}

fn remaining(deadline: Instant, stopping: &AtomicBool) -> Result<Duration, String> {
    check_active(stopping)?;
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| "电流表 Modbus 通信超时".into())
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn io_error(error: io::Error) -> String {
    format!("电流表 Modbus TCP 通信失败：{error}")
}

/// One dial lane per sampler. A timed-out resolver may still be inside the
/// OS, so the same sampler cannot start another dial until that thread exits.
#[derive(Default)]
pub(crate) struct ModbusDialer {
    in_flight: Option<Weak<()>>,
}

// Bound abandoned OS calls across capture lifetimes as well. Leave room
// beyond the 16 detached samplers for legacy sampling and retired dials.
const MAX_DIALS: usize = 32;
static ACTIVE_DIALS: AtomicUsize = AtomicUsize::new(0);

struct DialSlot;

impl DialSlot {
    fn acquire() -> Result<Self, String> {
        ACTIVE_DIALS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_DIALS).then_some(active + 1)
            })
            .map(|_| Self)
            .map_err(|_| "电流表连接达到并发上限".into())
    }
}

impl Drop for DialSlot {
    fn drop(&mut self) {
        ACTIVE_DIALS.fetch_sub(1, Ordering::Release);
    }
}

struct DialRequest {
    host: String,
    port: u16,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    #[cfg(test)]
    before_dial: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn connect_modbus(
    settings: &MeterSettings,
    dialer: &mut ModbusDialer,
    stopping: &AtomicBool,
    #[cfg(test)] before_dial: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<TcpStream, String> {
    let deadline = Instant::now() + settings.timeout();
    remaining(deadline, stopping)?;
    if dialer.in_flight.as_ref().is_some_and(|dial| dial.strong_count() != 0) {
        return Err("上次电流表连接尚未退出，等待下一次采样".into());
    }
    let slot = DialSlot::acquire()?;
    let active = Arc::new(());
    let cancelled = Arc::new(AtomicBool::new(false));
    let (answer, reply) = mpsc::sync_channel(1);
    let request = DialRequest {
        host: settings.host.clone(),
        port: settings.port,
        deadline,
        cancelled: Arc::clone(&cancelled),
        #[cfg(test)]
        before_dial,
    };
    dialer.in_flight = Some(Arc::downgrade(&active));
    thread::Builder::new()
        .name("current-meter-dial".into())
        .spawn(move || {
            let result = dial_modbus(&request);
            drop(slot);
            drop(active);
            let _ = answer.try_send(result);
        })
        .map_err(io_error)?;
    let result = (|| loop {
        let wait = remaining(deadline, stopping)?.min(STOP_CHECK);
        match reply.recv_timeout(wait) {
            Ok(result) => {
                remaining(deadline, stopping)?;
                break result;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err("电流表连接线程已结束".into()),
        }
    })();
    cancelled.store(true, Ordering::Release);
    result
}

fn dial_modbus(request: &DialRequest) -> Result<TcpStream, String> {
    #[cfg(test)]
    if let Some(before_dial) = &request.before_dial {
        before_dial();
    }
    remaining(request.deadline, &request.cancelled)?;
    if let Ok(ip) = request.host.parse::<IpAddr>() {
        return dial_address(SocketAddr::new(ip, request.port), request);
    }
    let addresses = (request.host.as_str(), request.port)
        .to_socket_addrs()
        .map_err(io_error)?;
    let mut last_error = "找不到电流表主机地址".to_owned();
    for address in addresses {
        remaining(request.deadline, &request.cancelled)?;
        match dial_address(address, request) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn dial_address(address: SocketAddr, request: &DialRequest) -> Result<TcpStream, String> {
    let stream =
        TcpStream::connect_timeout(&address, remaining(request.deadline, &request.cancelled)?)
            .map_err(io_error)?;
    remaining(request.deadline, &request.cancelled)?;
    stream.set_nodelay(true).map_err(io_error)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::{Ipv4Addr, TcpListener};

    fn config() -> Value {
        json!({
            "enabled":true, "source":"modbus_tcp", "host":"127.0.0.1", "port":502,
            "unit_id":11, "register_type":"input", "register_address":0x1234,
            "register_count":1, "data_type":"uint16", "byte_order":"big", "word_order":"big",
            "scale":0.001, "offset":0.0, "poll_interval_ms":250, "timeout_ms":800,
        })
    }

    fn peer(handler: impl FnOnce(TcpStream) + Send + 'static) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (stream, address) = listener.accept().unwrap();
            assert!(address.ip().is_loopback());
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream.set_nodelay(true).unwrap();
            handler(stream);
        });
        (port, handle)
    }

    fn read_request(stream: &mut TcpStream, expected: &[u8]) {
        let mut request = vec![0; expected.len()];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(request, expected);
    }

    fn modbus_plan(port: u16, mutate: impl FnOnce(&mut Value)) -> MeterPlan {
        let conn = Connection::open_in_memory().unwrap();
        let mut config = config();
        config["port"] = json!(port);
        mutate(&mut config);
        MeterPlan::load(&conn, &json!({"current_meter":config}))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn settings_preserve_dormant_fields_and_enforce_active_read_bounds() {
        let raw = config();
        let settings = MeterSettings::parse(&raw).unwrap();
        assert_eq!(serde_json::to_value(&settings).unwrap(), raw);
        assert_eq!(settings.legacy_modbus_unit(), Some("mA"));
        let mut invalid = raw;
        invalid["host"] = json!(" meter.stations.local. ");
        invalid["data_type"] = json!("float32");
        let error = MeterSettings::parse(&invalid).err().unwrap();
        assert!(error.contains("2 个寄存器"));
        invalid["register_count"] = json!(2);
        invalid["register_address"] = json!(65_535);
        assert!(MeterSettings::parse(&invalid)
            .err()
            .unwrap()
            .contains("超出寄存器"));
        invalid["host"] = json!("");
        invalid["enabled"] = json!(false);
        assert!(MeterSettings::parse(&invalid).is_ok());
        invalid["enabled"] = json!(true);
        invalid["source"] = json!("plc");
        assert!(MeterSettings::parse(&invalid).is_ok());
        invalid["source"] = json!("modbus_tcp");
        invalid["host"] = json!("127.0.0.999");
        assert!(MeterSettings::parse(&invalid)
            .err()
            .unwrap()
            .contains("主机名"));
        invalid["host"] = json!("::1");
        invalid["register_address"] = json!(65_534);
        assert!(MeterSettings::parse(&invalid).is_ok());
        for host in ["::1\n".into(), format!("{}::1", " ".repeat(MAX_CAPTURE_METER_HOST_BYTES))] {
            invalid["host"] = json!(host);
            assert!(MeterSettings::parse(&invalid).err().unwrap().contains("超长或含控制字符"));
        }
        invalid["host"] = json!("::1");
        invalid["unit_id"] = json!(248);
        assert!(MeterSettings::parse(&invalid).is_err());
    }

    #[test]
    fn decoding_preserves_the_legacy_32_bit_fixture_and_swaps_16_bit_bytes() {
        let raw = config();
        let mut settings = MeterSettings::parse(&raw).unwrap();
        settings.register_count = 2;
        settings.data_type = DataType::Uint32;
        settings.scale = 1.0;
        for (byte_order, word_order, encoded) in [
            (Order::Big, Order::Big, [0x12, 0x34, 0x56, 0x78]),
            (Order::Little, Order::Big, [0x34, 0x12, 0x78, 0x56]),
            (Order::Big, Order::Little, [0x56, 0x78, 0x12, 0x34]),
            (Order::Little, Order::Little, [0x78, 0x56, 0x34, 0x12]),
        ] {
            settings.byte_order = byte_order;
            settings.word_order = word_order;
            assert_eq!(settings.decode(&encoded).unwrap(), f64::from(0x1234_5678));
        }
        settings.data_type = DataType::Int32;
        assert_eq!(settings.decode(&[0xfc, 0xff, 0xff, 0xff]).unwrap(), -4.0);
        settings.data_type = DataType::Float32;
        settings.scale = 0.1;
        settings.offset = 1.0;
        assert_eq!(settings.decode(&[0, 0, 0x48, 0x41]).unwrap(), 2.25);
        assert!(settings.decode(&[0, 0, 0xc0, 0x7f]).is_err());
        assert!(settings.decode(&[0, 0]).is_err());

        settings.data_type = DataType::Int16;
        settings.scale = 2.0;
        settings.offset = 8.0;
        assert_eq!(settings.decode(&[0xfc, 0xff]).unwrap(), 0.0);
        assert_eq!(settings.decode(&[0xff, 0xff, 0, 1]).unwrap(), 6.0);
        settings.scale = f64::MAX;
        assert!(settings.decode(&[0xff, 0x7f]).is_err());
        assert!(settings.legacy_modbus_unit().is_none());
    }

    #[test]
    fn reads_input_and_holding_registers_with_exact_framing() {
        let mut dialer = ModbusDialer::default();
        let stopping = AtomicBool::new(false);
        for function in [0x03, 0x04] {
            let (port, handle) = peer(move |mut stream| {
                for (reference, mantissa) in [(1, 17), (2, 0)] {
                    read_request(
                        &mut stream,
                        &[0, reference, 0, 0, 0, 6, 11, function, 0x12, 0x34, 0, 1],
                    );
                    let reply = [0, reference, 0, 0, 0, 5, 11, function, 2, mantissa, 0];
                    stream.write_all(&reply[..3]).unwrap();
                    thread::sleep(Duration::from_millis(5));
                    stream.write_all(&reply[3..]).unwrap();
                }
            });
            let plan = modbus_plan(port, |raw| {
                raw["register_type"] = json!(if function == 3 { "holding" } else { "input" });
                raw["byte_order"] = json!("little");
                raw["scale"] = json!(2);
            });
            assert_eq!(plan.poll_interval(), Duration::from_millis(250));
            assert_eq!(plan.unit(), None);
            let mut connection = plan.connect(&mut dialer, &stopping).unwrap();
            assert_eq!(plan.sample(&mut connection, &stopping).unwrap(), 34.0);
            assert_eq!(plan.sample(&mut connection, &stopping).unwrap(), 0.0);
            handle.join().unwrap();
        }
    }

    #[test]
    fn rejects_refused_mismatched_and_incomplete_modbus_responses() {
        let mut dialer = ModbusDialer::default();
        let reply = [0, 1, 0, 0, 0, 5, 11, 4, 2, 0, 4];
        let changed = |index, value| {
            let mut bytes = reply.to_vec();
            bytes[index] = value;
            bytes
        };
        let cases = [
            (changed(1, 2), "不匹配"),
            (changed(3, 1), "不匹配"),
            (changed(6, 1), "不匹配"),
            (changed(4, 255), "响应长度"),
            (changed(7, 3), "功能码"),
            (changed(8, 4), "寄存器数据长度"),
            (reply[..5].to_vec(), "截断"),
            (reply[..10].to_vec(), "截断"),
            (vec![0, 1, 0, 0, 0, 3, 11, 0x84, 2], "异常 0x02"),
        ];
        for (reply, contains) in cases {
            let (port, handle) = peer(move |mut stream| {
                read_request(&mut stream, &[0, 1, 0, 0, 0, 6, 11, 4, 0x12, 0x34, 0, 1]);
                stream.write_all(&reply).unwrap();
            });
            let stopping = AtomicBool::new(false);
            let plan = modbus_plan(port, |_| {});
            let mut connection = plan.connect(&mut dialer, &stopping).unwrap();
            let error = plan.sample(&mut connection, &stopping).unwrap_err();
            assert!(
                error.contains(contains),
                "{error} did not contain {contains}"
            );
            assert!(plan
                .sample(&mut connection, &stopping)
                .unwrap_err()
                .contains("已失效"));
            handle.join().unwrap();
        }
    }

    #[test]
    fn modbus_deadline_applies_to_the_whole_reply_and_samples_cancel_promptly() {
        let mut dialer = ModbusDialer::default();
        let (port, handle) = peer(|mut stream| {
            read_request(&mut stream, &[0, 1, 0, 0, 0, 6, 11, 4, 0x12, 0x34, 0, 1]);
            for byte in [0, 1, 0, 0, 0, 5, 11, 4, 2, 0, 4] {
                if stream.write_all(&[byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(35));
            }
        });
        let plan = modbus_plan(port, |raw| raw["timeout_ms"] = json!(125));
        let stopping = AtomicBool::new(false);
        let mut connection = plan.connect(&mut dialer, &stopping).unwrap();
        let start = Instant::now();
        assert!(plan
            .sample(&mut connection, &stopping)
            .unwrap_err()
            .contains("超时"));
        assert!(start.elapsed() < Duration::from_millis(500));
        handle.join().unwrap();

        let (seen, observed) = mpsc::sync_channel(1);
        let (port, handle) = peer(move |mut stream| {
            read_request(&mut stream, &[0, 1, 0, 0, 0, 6, 11, 4, 0x12, 0x34, 0, 1]);
            seen.send(()).unwrap();
            assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
        });
        let plan = modbus_plan(port, |raw| raw["timeout_ms"] = json!(60_000));
        let stopping = Arc::new(AtomicBool::new(false));
        let mut connection = plan.connect(&mut dialer, &stopping).unwrap();
        let (send, result) = mpsc::sync_channel(1);
        let stop = Arc::clone(&stopping);
        let sampling =
            thread::spawn(move || send.send(plan.sample(&mut connection, &stop)).unwrap());
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        stopping.store(true, Ordering::Release);
        assert!(result
            .recv_timeout(Duration::from_millis(500))
            .unwrap()
            .unwrap_err()
            .contains("已停止"));
        sampling.join().unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn timed_out_dial_does_not_allow_a_second_outstanding_call_on_its_lane() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut plan = modbus_plan(listener.local_addr().unwrap().port(), |raw| raw["timeout_ms"] = json!(100));
        let (entered, dialing) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::channel();
        let resume = std::sync::Mutex::new(resume);
        plan.before_dial = Some(Arc::new(move || {
            entered.send(()).unwrap();
            resume.lock().unwrap().recv_timeout(Duration::from_secs(3)).unwrap();
        }));
        let stopping = AtomicBool::new(false);
        let mut dialer = ModbusDialer::default();
        assert!(matches!(plan.connect(&mut dialer, &stopping), Err(detail) if detail.contains("超时")));
        dialing.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(plan.connect(&mut dialer, &stopping), Err(detail) if detail.contains("尚未退出")));
        release.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        while dialer.in_flight.as_ref().unwrap().strong_count() != 0 {
            assert!(Instant::now() < until, "timed-out dial did not exit");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        plan.before_dial = None;
        assert!(plan.connect(&mut dialer, &stopping).is_ok());
        assert!(listener.accept().is_ok());
    }

    #[test]
    fn plc_current_plan_uses_only_real_offset_and_reads_raw_amperes() {
        let (port, handle) = peer(|mut stream| {
            read_request(
                &mut stream,
                &[
                    3, 0, 0, 22, 17, 0xe0, 0, 0, 0, 1, 0, 0xc0, 1, 10, 0xc1, 2, 1, 0, 0xc2, 2, 1,
                    0x45,
                ],
            );
            stream
                .write_all(&[3, 0, 0, 14, 9, 0xd0, 0, 1, 0, 7, 0, 0xc0, 1, 10])
                .unwrap();
            read_request(
                &mut stream,
                &[
                    3, 0, 0, 25, 2, 0xf0, 0x80, 0x32, 1, 0, 0, 0, 1, 0, 8, 0, 0, 0xf0, 0, 0, 1, 0,
                    1, 1, 0xe0,
                ],
            );
            stream
                .write_all(&[
                    3, 0, 0, 27, 2, 0xf0, 0x80, 0x32, 3, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0, 0xf0, 0, 0,
                    1, 0, 1, 0, 240,
                ])
                .unwrap();
            for (reference, ampere) in [(2, 0.0_f32), (3, -2.5_f32), (4, f32::INFINITY)] {
                read_request(
                    &mut stream,
                    &[
                        3, 0, 0, 31, 2, 0xf0, 0x80, 0x32, 1, 0, 0, 0, reference, 0, 14, 0, 0, 4, 1,
                        0x12, 0x0a, 0x10, 2, 0, 4, 0, 22, 0x84, 0, 0, 144,
                    ],
                );
                let mut reply = vec![
                    3, 0, 0, 29, 2, 0xf0, 0x80, 0x32, 3, 0, 0, 0, reference, 0, 2, 0, 8, 0, 0, 4,
                    1, 0xff, 4, 0, 32,
                ];
                reply.extend_from_slice(&ampere.to_be_bytes());
                stream.write_all(&reply).unwrap();
            }
        });
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_ip TEXT, plc_rack INTEGER,
                 plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, current_value_offset TEXT);
             INSERT INTO plc_field_offset_table VALUES (1, '18.0');").unwrap();
        conn.execute(
            "INSERT INTO plc_table VALUES (1, ?1, 2, 5, 22, 84)",
            [format!("127.0.0.1:{port}")],
        )
        .unwrap();
        let mut raw = config();
        raw["source"] = json!("plc");
        raw["scale"] = json!(7.0);
        raw["offset"] = json!(8.0);
        let raw = json!({"plc_id":1, "current_meter":raw});
        let plan = MeterPlan::load(&conn, &raw).unwrap().unwrap();
        assert_eq!(plan.poll_interval(), Duration::from_millis(84));
        assert_eq!(plan.unit(), Some("A"));
        let stopping = AtomicBool::new(false);
        let mut io = plan.connect(&mut ModbusDialer::default(), &stopping).unwrap();
        assert_eq!(plan.sample(&mut io, &stopping).unwrap(), 0.0);
        assert_eq!(plan.sample(&mut io, &stopping).unwrap(), -2.5);
        assert!(plan.sample(&mut io, &stopping).is_err());
        conn.execute(
            "UPDATE plc_field_offset_table SET current_value_offset='2097151.0'",
            [],
        )
        .unwrap();
        assert!(MeterPlan::load(&conn, &raw).err().unwrap().contains("超出"));
        handle.join().unwrap();
    }
}
