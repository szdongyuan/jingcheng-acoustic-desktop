//! Wire protocol and endpoint discovery for Vkinging Ethernet acquisition cards.

use serde::{de, Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::net::Shutdown;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DYBLUE_DEFAULT_IP: &str = "192.168.1.199";
pub const DYBLUE_DEFAULT_PORT: u16 = 30431;
pub const DYBLUE_OPEN_TIMEOUT: Duration = Duration::from_millis(1200);
pub const DYBLUE_OPEN_RESOLVE_BUDGET: Duration = Duration::from_millis(600);
pub const DYBLUE_SETUP_TIMEOUT: Duration = Duration::from_secs(5);
pub const DYBLUE_START_TIMEOUT: Duration = Duration::from_millis(1200);
pub const DYBLUE_STREAM_STALL_TIMEOUT: Duration = Duration::from_millis(2000);
pub const DYBLUE_SAMPLE_RATE_MIN: u32 = 4000;
pub const DYBLUE_SAMPLE_RATE_MAX: u32 = 102_400;
pub const DYBLUE_DEFAULT_SAMPLE_RATE: u32 = 51_200;
pub const DYBLUE_MAX_CHANNELS: u16 = 8;
pub const DYBLUE_RANGE_LIMITS_V: [f64; 7] = [10.0, 5.0, 2.5, 1.0, 0.5, 0.1, 0.02];
pub const DYBLUE_DEFAULT_RANGE_V: f64 = 10.0;
pub const DYBLUE_DEFAULT_INPUT_TYPE: DyblueInputType = DyblueInputType::Iepe;
pub const DYBLUE_MAX_ENDPOINTS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum DyblueInputType {
    #[serde(rename = "IEPE")]
    Iepe,
    #[serde(rename = "SingleEnded")]
    SingleEnded,
    #[serde(rename = "Differential")]
    Differential,
}

impl DyblueInputType {
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Iepe => "IEPE",
            Self::SingleEnded => "SingleEnded",
            Self::Differential => "Differential",
        }
    }

    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw.trim() {
            "IEPE" => Some(Self::Iepe),
            "SingleEnded" => Some(Self::SingleEnded),
            "Differential" => Some(Self::Differential),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for DyblueInputType {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InputTypeVisitor;
        impl<'de> de::Visitor<'de> for InputTypeVisitor {
            type Value = DyblueInputType;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("\"IEPE\", \"SingleEnded\", or \"Differential\"")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                // TCP readback allows whitespace; persisted and RPC values must be canonical.
                DyblueInputType::from_wire(value)
                    .filter(|mode| mode.as_wire() == value)
                    .ok_or_else(|| E::invalid_value(de::Unexpected::Str(value), &self))
            }
        }
        deserializer.deserialize_str(InputTypeVisitor)
    }
}

const ENDPOINTS_FILE: &str = "develop_dyblue_endpoints.json";
const MAX_ATTRIBUTE_BYTES: usize = 128;
const MAX_REPLY_LINE_BYTES: usize = 24;
#[cfg(windows)]
const STREAM_SYSCALL_CAP: Duration = Duration::from_millis(1200);

pub fn valid_sample_rate(rate: u32) -> bool {
    (DYBLUE_SAMPLE_RATE_MIN..=DYBLUE_SAMPLE_RATE_MAX).contains(&rate)
}

pub fn canonical_range(range: f64) -> Option<&'static str> {
    const WIRE_RANGES: [&str; 7] = ["10", "5", "2.5", "1", "0.5", "0.1", "0.02"];
    DYBLUE_RANGE_LIMITS_V
        .iter()
        .position(|&v| v == range)
        .map(|i| WIRE_RANGES[i])
}

const fn default_port() -> u16 {
    DYBLUE_DEFAULT_PORT
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DyblueEndpoint {
    pub ip: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

impl std::fmt::Display for DyblueEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(ip) = literal_ip(&self.ip) {
            SocketAddr::new(ip, self.port).fmt(f)
        } else {
            write!(f, "{}:{}", self.ip, self.port)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DyblueEndpoints {
    pub version: u32,
    pub endpoints: Vec<DyblueEndpoint>,
}

fn literal_ip(host: &str) -> Option<IpAddr> {
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        inner.parse::<std::net::Ipv6Addr>().ok().map(IpAddr::V6)
    } else {
        host.parse().ok()
    }
}

fn normalized_host(host: &str) -> io::Result<String> {
    if let Some(ip) = literal_ip(host) {
        return Ok(ip.to_string());
    }
    let labels = host.strip_suffix('.').unwrap_or(host);
    if host.len() > 253
        || labels.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || !labels.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "网口设备地址无效",
        ));
    }
    Ok(host.to_ascii_lowercase())
}

pub fn validate_endpoints(endpoints: &[DyblueEndpoint]) -> io::Result<Vec<DyblueEndpoint>> {
    if endpoints.len() > DYBLUE_MAX_ENDPOINTS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "网口设备地址最多 16 个",
        ));
    }
    let mut seen = BTreeSet::new();
    endpoints
        .iter()
        .map(|endpoint| {
            let ip = normalized_host(&endpoint.ip)?;
            let port = endpoint.port;
            if port == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "网口设备端口必须在 1..=65535 内",
                ));
            }
            // A final DNS root dot does not make a duplicate endpoint distinct;
            // retain it in the actual address to preserve absolute DNS lookup.
            if !seen.insert((ip.trim_end_matches('.').to_owned(), port)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "网口设备地址重复",
                ));
            }
            Ok(DyblueEndpoint { ip, port })
        })
        .collect()
}

pub fn load_endpoints(dir: &Path) -> io::Result<DyblueEndpoints> {
    let file = match File::open(dir.join(ENDPOINTS_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(DyblueEndpoints {
                version: 1,
                endpoints: vec![DyblueEndpoint {
                    ip: DYBLUE_DEFAULT_IP.into(),
                    port: DYBLUE_DEFAULT_PORT,
                }],
            })
        }
        Err(error) => return Err(error),
    };
    let mut doc: DyblueEndpoints = serde_json::from_reader(file)?;
    if doc.version != 1 {
        return Err(invalid_data("不支持的网口设备地址文件版本"));
    }
    doc.endpoints = validate_endpoints(&doc.endpoints)?;
    Ok(doc)
}

pub fn save_endpoints(dir: &Path, endpoints: &[DyblueEndpoint]) -> io::Result<DyblueEndpoints> {
    let doc = DyblueEndpoints {
        version: 1,
        endpoints: validate_endpoints(endpoints)?,
    };
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::Builder::new()
        .prefix("develop_dyblue_endpoints.")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    serde_json::to_writer_pretty(temp.as_file_mut(), &doc)?;
    temp.as_file().sync_all()?;
    temp.persist(dir.join(ENDPOINTS_FILE))
        .map_err(|error| error.error)?;
    Ok(doc)
}

fn timed_out() -> io::Error {
    io::ErrorKind::TimedOut.into()
}

pub fn remaining_budget(deadline: Instant) -> io::Result<Duration> {
    let now = Instant::now();
    if now >= deadline {
        Err(timed_out())
    } else {
        Ok(deadline - now)
    }
}

pub fn resolve_socket_addrs_with_deadline(
    endpoint: &DyblueEndpoint,
    deadline: Instant,
) -> io::Result<Vec<SocketAddr>> {
    remaining_budget(deadline)?;
    if let Some(ip) = literal_ip(&endpoint.ip) {
        return Ok(vec![SocketAddr::new(ip, endpoint.port)]);
    }
    let host = normalized_host(&endpoint.ip)?;
    let port = endpoint.port;
    resolve_hostname_with_deadline(deadline, move || {
        (host.as_str(), port)
            .to_socket_addrs()
            .map(|addrs| addrs.collect())
    })
}

fn resolve_hostname_with_deadline(
    deadline: Instant,
    lookup: impl FnOnce() -> io::Result<Vec<SocketAddr>> + Send + 'static,
) -> io::Result<Vec<SocketAddr>> {
    let (send, receive) = mpsc::sync_channel(1);
    // The platform resolver is blocking and not cancellable. A late result
    // is discarded; the caller never waits beyond its own phase deadline.
    thread::Builder::new()
        .name("dyblue-dns".into())
        .spawn(move || {
            let _ = send.send(lookup());
        })?;
    let result =
        receive
            .recv_timeout(remaining_budget(deadline)?)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => timed_out(),
                mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::other("网口设备地址解析异常终止")
                }
            })?;
    remaining_budget(deadline)?;
    result
}

#[derive(Clone, Copy, Debug)]
pub struct ChannelScale {
    pub multiplier: f64,
    pub divisor: f64,
    pub range_v: f64,
}

/// Decode analog words to physical volts, skipping DIN1 on each frame.
/// Report overload without clamping. Leave the entire output unchanged on error.
pub fn decode_24bit_frames(
    payload: &[u8],
    scales: &[ChannelScale],
    output: &mut [f32],
) -> io::Result<bool> {
    if !(1..=usize::from(DYBLUE_MAX_CHANNELS)).contains(&scales.len())
        || scales.iter().any(|scale| {
            [scale.multiplier, scale.divisor, scale.range_v]
                .into_iter()
                .any(|v| !v.is_finite() || v <= 0.0)
        })
    {
        return Err(invalid_data("网口设备通道比例系数无效"));
    }
    let frame_bytes = (scales.len() + 1) * 4;
    if payload.len() % frame_bytes != 0
        || output.len() != (payload.len() / frame_bytes) * scales.len()
    {
        return Err(invalid_data("网口设备数据帧长度无效"));
    }
    let decoded = payload.chunks_exact(frame_bytes).flat_map(|frame| {
        frame.chunks_exact(4).zip(scales).map(|(bytes, scale)| {
            let word = i32::from_le_bytes(bytes.try_into().expect("four-byte ADC word"));
            // Discard the high 8 status bits and sign-extend bit 23 (PDF p.26).
            let raw24 = (word << 8) >> 8;
            let volts = f64::from(raw24) * scale.multiplier / scale.divisor;
            (volts, scale.range_v)
        })
    });
    let mut clipped = false;
    for (volts, range) in decoded.clone() {
        if !(volts as f32).is_finite() {
            return Err(invalid_data("网口设备返回了非有限采样值"));
        }
        clipped |= volts.abs() >= range;
    }
    // A second pass avoids allocating on the capture path while preserving
    // the previous output if any conversion overflowed.
    for (sample, (volts, _)) in output.iter_mut().zip(decoded) {
        *sample = volts as f32;
    }
    Ok(clipped)
}

#[derive(Default, Debug)]
pub struct DyblueProbeCatalog {
    /// Indexed by the exact, case-sensitive MachineId, not by IP or model.
    pub unique: BTreeMap<String, DyblueCard>,
    pub duplicates: BTreeMap<String, Vec<DyblueEndpoint>>,
}

#[derive(Debug)]
pub struct DyblueCard {
    pub endpoint: DyblueEndpoint,
    pub model: String,
    pub channels: u16,
    // Connect both capture sockets to the same address that supplied identity.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) address: SocketAddr,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DyblueResolveError {
    DuplicateMachineId(String),
    NotFound,
}

impl std::fmt::Display for DyblueResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateMachineId(id) => {
                write!(f, "发现重复的 MachineId={id}，请检查网口设备配置")
            }
            Self::NotFound => f.write_str("未找到设备，请检查网口设备地址和连接"),
        }
    }
}

pub fn resolve_dyblue_endpoint<'a>(
    catalog: &'a DyblueProbeCatalog,
    device_id: &str,
) -> Result<&'a DyblueCard, DyblueResolveError> {
    let id = device_id
        .strip_prefix("dyblue:")
        .ok_or(DyblueResolveError::NotFound)?;
    if catalog.duplicates.contains_key(id) {
        return Err(DyblueResolveError::DuplicateMachineId(id.to_owned()));
    }
    catalog.unique.get(id).ok_or(DyblueResolveError::NotFound)
}

#[derive(Default)]
struct ProbeIdentities {
    observed: BTreeMap<String, Vec<DyblueEndpoint>>,
    awaiting_status: BTreeMap<DyblueEndpoint, String>,
}

pub fn probe_endpoints_detailed(
    endpoints: &[DyblueEndpoint],
    deadline: Instant,
) -> DyblueProbeCatalog {
    let mut catalog = DyblueProbeCatalog::default();
    let Ok(endpoints) = validate_endpoints(endpoints) else {
        return catalog;
    };
    let shared_identities = Arc::new(Mutex::new(ProbeIdentities::default()));
    let (send, receive) = mpsc::channel();
    for endpoint in endpoints {
        let send = send.clone();
        let shared_identities = Arc::clone(&shared_identities);
        let _ = thread::Builder::new()
            .name("dyblue-probe".into())
            .spawn(move || {
                if let Ok(card) = probe_single_endpoint(endpoint, deadline, &shared_identities) {
                    let _ = send.send(card);
                }
            });
    }
    drop(send);
    while let Ok(budget) = remaining_budget(deadline) {
        match receive.recv_timeout(budget) {
            Ok((id, card)) => {
                catalog.unique.insert(id, card);
            }
            Err(_) => break,
        }
    }
    // Include completed probes already queued when the deadline expired.
    for (id, card) in receive.try_iter() {
        catalog.unique.insert(id, card);
    }
    let mut identities = {
        let observations = shared_identities.lock().expect("identity lock");
        let mut identities = observations.observed.clone();
        // The collector's deadline can fire before a status read finishes
        // unwinding. Pending identities still rule out an unambiguous open.
        for (endpoint, id) in &observations.awaiting_status {
            identities
                .entry(id.clone())
                .or_default()
                .push(endpoint.clone());
        }
        identities
    };
    identities.retain(|id, endpoints| {
        if endpoints.len() < 2 {
            return false;
        }
        endpoints.sort();
        catalog.unique.remove(id);
        true
    });
    catalog.duplicates = identities;
    catalog
}

fn probe_single_endpoint(
    endpoint: DyblueEndpoint,
    deadline: Instant,
    shared_identities: &Mutex<ProbeIdentities>,
) -> io::Result<(String, DyblueCard)> {
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "未解析到网口设备地址");
    let mut connected = None;
    for address in resolve_socket_addrs_with_deadline(&endpoint, deadline)? {
        match BufferedDeadlineSocket::connect(address, deadline) {
            Ok(socket) => {
                connected = Some((address, socket));
                break;
            }
            Err(error) => last_error = error,
        }
    }
    let (address, mut socket) = connected.ok_or(last_error)?;
    let id = socket
        .read_attribute("MachineId", deadline)?
        .filter(|s| printable_ascii(s, 128))
        .ok_or_else(|| invalid_data("网口设备 MachineId 无效"))?;
    let model = socket
        .read_attribute("Model", deadline)?
        .filter(|s| {
            printable_ascii(s, 64)
                && s.get(..2).is_some_and(|prefix| {
                    ["VE", "VP", "VK"]
                        .iter()
                        .any(|expected| prefix.eq_ignore_ascii_case(expected))
                })
        })
        .ok_or_else(|| invalid_data("网口设备 Model 无效"))?;
    shared_identities
        .lock()
        .expect("identity lock")
        .awaiting_status
        .insert(endpoint.clone(), id.clone());
    let status = socket.read_attribute("DeviceStatus", deadline);
    let unavailable =
        matches!(&status, Ok(Some(value)) if value.eq_ignore_ascii_case("Unavailable"));
    {
        let mut identities = shared_identities.lock().expect("identity lock");
        identities.awaiting_status.remove(&endpoint);
        if !unavailable {
            identities
                .observed
                .entry(id.clone())
                .or_default()
                .push(endpoint.clone());
        }
    }
    if unavailable {
        return Err(invalid_data("网口设备不可用"));
    }
    // Retain the identity, but do not advertise a card with a failed probe.
    status?;
    remaining_budget(deadline)?;
    let mut channels = 0;
    for index in 0..DYBLUE_MAX_CHANNELS {
        match socket.read_attribute(&format!("INPUT voltage{index} InputRange"), deadline)? {
            None => break,
            Some(range) if printable_ascii(&range, MAX_ATTRIBUTE_BYTES) => channels += 1,
            Some(_) => return Err(invalid_data("网口设备 InputRange 无效")),
        }
    }
    if channels == 0 {
        return Err(invalid_data("网口设备没有模拟输入通道"));
    }
    remaining_budget(deadline)?;
    Ok((
        id,
        DyblueCard {
            endpoint,
            address,
            model,
            channels,
        },
    ))
}

fn printable_ascii(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| (b' '..=b'~').contains(&b))
}

pub(crate) fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Clone, Copy)]
pub(crate) struct IoBudget {
    deadline: Instant,
    syscall_cap: Option<Duration>,
}

impl IoBudget {
    pub(crate) fn phase(deadline: Instant) -> Self {
        Self {
            deadline,
            syscall_cap: None,
        }
    }

    #[cfg(windows)]
    pub(crate) fn streaming(deadline: Instant) -> Self {
        Self {
            deadline,
            syscall_cap: Some(STREAM_SYSCALL_CAP),
        }
    }

    fn syscall_timeout(self) -> io::Result<Duration> {
        let left = remaining_budget(self.deadline)?;
        Ok(self.syscall_cap.map_or(left, |cap| cap.min(left)))
    }
}

pub(crate) struct BufferedDeadlineSocket {
    socket: TcpStream,
    buffer: Box<[u8; 8192]>,
    start: usize,
    end: usize,
}

impl BufferedDeadlineSocket {
    fn new(socket: TcpStream) -> Self {
        Self {
            socket,
            buffer: Box::new([0; 8192]),
            start: 0,
            end: 0,
        }
    }

    pub(crate) fn connect(address: SocketAddr, deadline: Instant) -> io::Result<Self> {
        let socket = TcpStream::connect_timeout(&address, remaining_budget(deadline)?)?;
        socket.set_nodelay(true)?;
        remaining_budget(deadline)?;
        Ok(Self::new(socket))
    }

    fn fill(&mut self, budget: IoBudget) -> io::Result<()> {
        remaining_budget(budget.deadline)?;
        if self.start != self.end {
            return Ok(());
        }
        loop {
            self.socket
                .set_read_timeout(Some(budget.syscall_timeout()?))?;
            match self.socket.read(self.buffer.as_mut()) {
                Ok(count) => {
                    remaining_budget(budget.deadline)?;
                    self.start = 0;
                    self.end = count;
                    return Ok(());
                }
                Err(error) if retry_io(&error, budget)? => continue,
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn read_exact(&mut self, mut output: &mut [u8], budget: IoBudget) -> io::Result<()> {
        while !output.is_empty() {
            self.fill(budget)?;
            let count = output.len().min(self.end - self.start);
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            output[..count].copy_from_slice(&self.buffer[self.start..self.start + count]);
            self.start += count;
            output = &mut output[count..];
        }
        Ok(())
    }

    pub(crate) fn write_all(&mut self, mut bytes: &[u8], budget: IoBudget) -> io::Result<()> {
        while !bytes.is_empty() {
            self.socket
                .set_write_timeout(Some(budget.syscall_timeout()?))?;
            match self.socket.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    remaining_budget(budget.deadline)?;
                    bytes = &bytes[written..];
                }
                Err(error) if retry_io(&error, budget)? => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn read_line_inner<'a>(
        &mut self,
        output: &'a mut [u8],
        budget: IoBudget,
        allow_disconnect: bool,
    ) -> io::Result<Option<&'a str>> {
        for index in 0..output.len() {
            match self.fill(budget) {
                Ok(()) if self.start != self.end => {}
                Ok(()) if index == 0 && allow_disconnect => return Ok(None),
                Ok(()) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(error)
                    if index == 0
                        && allow_disconnect
                        && error.kind() == io::ErrorKind::ConnectionReset =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error),
            }
            let byte = self.buffer[self.start];
            self.start += 1;
            if byte == b'\n' {
                return std::str::from_utf8(&output[..index])
                    .map(Some)
                    .map_err(|_| invalid_data("网口设备回复不是有效文本"));
            }
            output[index] = byte;
        }
        Err(invalid_data("网口设备回复行过长"))
    }

    pub(crate) fn read_line<'a>(
        &mut self,
        output: &'a mut [u8],
        budget: IoBudget,
    ) -> io::Result<&'a str> {
        Ok(self
            .read_line_inner(output, budget, false)?
            .expect("disconnects are errors"))
    }

    pub(crate) fn read_rc(&mut self, budget: IoBudget) -> io::Result<i64> {
        parse_rc(self.read_line(&mut [0; MAX_REPLY_LINE_BYTES], budget)?)
    }

    pub(crate) fn read_attribute(
        &mut self,
        attribute: &str,
        deadline: Instant,
    ) -> io::Result<Option<String>> {
        let budget = IoBudget::phase(deadline);
        self.write_all(
            format!("READ iio:device0 {attribute}\r\n").as_bytes(),
            budget,
        )?;
        let length = self.read_rc(budget)?;
        if length < 0 {
            return Ok(None);
        }
        if length > MAX_ATTRIBUTE_BYTES as i64 {
            return Err(invalid_data("网口设备属性回复过长"));
        }
        let mut data = vec![0; length as usize + 1];
        self.read_exact(&mut data, budget)?;
        if data.pop() != Some(b'\n') {
            return Err(invalid_data("网口设备属性缺少换行终止符"));
        }
        String::from_utf8(data)
            .map(Some)
            .map_err(|_| invalid_data("网口设备属性不是有效文本"))
    }

    #[cfg(windows)]
    pub(crate) fn write_attribute(
        &mut self,
        attribute: &str,
        value: &str,
        deadline: Instant,
    ) -> io::Result<()> {
        if self.write_attribute_checked(attribute, value, deadline)? {
            Ok(())
        } else {
            Err(invalid_data(format!("网口设备拒绝设置 {attribute}")))
        }
    }

    /// A complete, parsed but nonmatching rc is a synchronized rejection.
    #[cfg(any(windows, test))]
    pub(crate) fn write_attribute_checked(
        &mut self,
        attribute: &str,
        value: &str,
        deadline: Instant,
    ) -> io::Result<bool> {
        let budget = IoBudget::phase(deadline);
        let length = value.len();
        self.write_all(
            format!("WRITE iio:device0 {attribute} {length}\r\n{value}").as_bytes(),
            budget,
        )?;
        Ok(self.read_rc(budget)? == length as i64)
    }

    #[cfg(windows)]
    pub(crate) fn close_capture(&mut self, deadline: Instant) -> io::Result<()> {
        let budget = IoBudget::phase(deadline);
        self.write_all(b"CLOSE iio:device0\r\n", budget)?;
        match self.read_line_inner(&mut [0; MAX_REPLY_LINE_BYTES], budget, true)? {
            Some(reply) if parse_rc(reply)? < 0 => {
                Err(invalid_data(format!("网口设备拒绝停止采集：{reply}")))
            }
            _ => Ok(()),
        }
    }

    // Used when we cannot read a trustworthy CLOSE reply (e.g. the previous
    // phase timed out mid-packet). Do not start another blocking phase.
    #[cfg(windows)]
    pub(crate) fn try_send_close(&mut self) {
        if self.socket.set_nonblocking(true).is_ok() {
            let _ = self.socket.write(b"CLOSE iio:device0\r\n");
        }
    }

    #[cfg(windows)]
    pub(crate) fn shutdown(self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

fn parse_rc(reply: &str) -> io::Result<i64> {
    let digits = reply.strip_prefix('-').unwrap_or(reply);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_data("网口设备返回了无效的状态或长度"));
    }
    reply
        .parse()
        .map_err(|_| invalid_data("网口设备返回的状态或长度溢出"))
}

fn retry_io(error: &io::Error, budget: IoBudget) -> io::Result<bool> {
    if matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        // The streaming syscall cap is not a separate phase deadline. Retry
        // the same partial I/O until the absolute last-valid-frame deadline.
        remaining_budget(budget.deadline)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    pub(crate) fn local_listener() -> (TcpListener, DyblueEndpoint) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        (
            listener,
            DyblueEndpoint {
                ip: address.ip().to_string(),
                port: address.port(),
            },
        )
    }

    pub(crate) fn reply_attribute(stream: &mut TcpStream, value: &str) {
        write!(stream, "{}\n{value}\n", value.len()).unwrap();
    }

    pub(crate) fn read_command(reader: &mut BufReader<TcpStream>) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if !line.is_empty() {
            assert!(line.ends_with("\r\n"), "{line:?}");
        }
        line.trim_end_matches(['\r', '\n']).to_owned()
    }

    fn serve_identity(listener: &TcpListener, model: &str) -> BufReader<TcpStream> {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(socket);
        for (attribute, value) in [("MachineId", "TEST-42"), ("Model", model)] {
            assert_eq!(
                read_command(&mut reader),
                format!("READ iio:device0 {attribute}")
            );
            reply_attribute(reader.get_mut(), value);
        }
        assert_eq!(read_command(&mut reader), "READ iio:device0 DeviceStatus");
        reader
    }

    pub(crate) fn serve_probe_with_silent_status(listener: &TcpListener) {
        let mut reader = serve_identity(listener, "VE3668N");
        // Hold the optional reply until the probe gives up. No geometry query
        // may follow an incomplete status reply.
        assert_eq!(read_command(&mut reader), "");
    }

    pub(crate) fn serve_probe(
        listener: &TcpListener,
        status: Option<&str>,
        geometry_delay: Duration,
    ) {
        serve_probe_with_model(listener, "VE3668N", status, geometry_delay);
    }

    fn serve_probe_with_model(
        listener: &TcpListener,
        model: &str,
        status: Option<&str>,
        geometry_delay: Duration,
    ) {
        serve_probe_geometry(listener, model, status, geometry_delay, 1);
    }

    pub(crate) fn serve_probe_geometry(
        listener: &TcpListener,
        model: &str,
        status: Option<&str>,
        geometry_delay: Duration,
        channels: u16,
    ) {
        let mut reader = serve_identity(listener, model);
        match status {
            Some(value) => reply_attribute(reader.get_mut(), value),
            None => reader.get_mut().write_all(b"-2\n").unwrap(),
        }
        if status.is_some_and(|value| value.eq_ignore_ascii_case("Unavailable")) {
            return;
        }
        for index in 0..=channels {
            assert_eq!(
                read_command(&mut reader),
                format!("READ iio:device0 INPUT voltage{index} InputRange")
            );
            if !geometry_delay.is_zero() {
                thread::sleep(geometry_delay);
                return;
            }
            if index == channels {
                reader.get_mut().write_all(b"-2\n").unwrap();
            } else {
                reply_attribute(reader.get_mut(), "10");
            }
        }
    }

    #[test]
    fn dyblue_input_type_roundtrips_canonical_wire_and_serde() {
        assert_eq!(DYBLUE_DEFAULT_INPUT_TYPE, DyblueInputType::Iepe);
        for (mode, wire) in [
            (DyblueInputType::Iepe, "IEPE"),
            (DyblueInputType::SingleEnded, "SingleEnded"),
            (DyblueInputType::Differential, "Differential"),
        ] {
            let json = format!("\"{wire}\"");
            assert_eq!(serde_json::to_string(&mode).unwrap(), json);
            assert_eq!(serde_json::from_str::<DyblueInputType>(&json).unwrap(), mode);
            assert_eq!(mode.as_wire(), wire);
            assert_eq!(DyblueInputType::from_wire(wire), Some(mode));
            assert_eq!(
                DyblueInputType::from_wire(&format!(" \t{wire}\r\n")),
                Some(mode)
            );
        }
    }

    #[test]
    fn dyblue_input_type_rejects_noncanonical_modes() {
        for wire in ["Current", "iepe", "", "singleended"] {
            assert_eq!(DyblueInputType::from_wire(wire), None);
            assert!(serde_json::from_value::<DyblueInputType>(serde_json::json!(wire)).is_err());
        }
    }

    #[test]
    fn dyblue_input_type_serde_requires_a_canonical_string() {
        for raw in [
            r#"{"SingleEnded":null}"#,
            r#"["SingleEnded"]"#,
            "42",
            "true",
            "null",
            r#"" IEPE ""#,
        ] {
            assert!(serde_json::from_str::<DyblueInputType>(raw).is_err(), "{raw}");
            let value: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert!(DyblueInputType::deserialize(&value).is_err(), "{raw}");
        }
    }

    #[test]
    fn dyblue_checked_write_distinguishes_rejection_from_invalid_reply() {
        let (listener, _) = local_listener();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut stream = BufReader::new(stream);
            for rc in ["12\n", "-22\n", "1\n", "malformed\n"] {
                assert_eq!(
                    read_command(&mut stream),
                    "WRITE iio:device0 INPUT voltage0 InputType 12"
                );
                let mut payload = [0; 12];
                stream.read_exact(&mut payload).unwrap();
                assert_eq!(&payload, b"Differential");
                stream.get_mut().write_all(rc.as_bytes()).unwrap();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut socket = BufferedDeadlineSocket::connect(address, deadline).unwrap();
        let mut write = || {
            socket.write_attribute_checked("INPUT voltage0 InputType", "Differential", deadline)
        };
        assert!(
            write().unwrap(),
            "a matching rc must acknowledge the complete write"
        );
        assert!(!write().unwrap(), "negative rc is a synchronized rejection");
        assert!(!write().unwrap(), "a short count is also a synchronized rejection");
        assert_eq!(write().unwrap_err().kind(), io::ErrorKind::InvalidData);
        server.join().unwrap();
    }

    #[test]
    fn dyblue_probe_accepts_lowercase_model_prefix() {
        let (listener, endpoint) = local_listener();
        let server = thread::spawn(move || {
            serve_probe_with_model(&listener, "vp3668", Some("Available"), Duration::ZERO)
        });
        let catalog = probe_endpoints_detailed(
            std::slice::from_ref(&endpoint),
            Instant::now() + DYBLUE_OPEN_TIMEOUT,
        );
        let card = resolve_dyblue_endpoint(&catalog, "dyblue:TEST-42").unwrap();
        assert_eq!(card.model, "vp3668");
        server.join().unwrap();
    }

    #[test]
    fn dyblue_pdf_p26_signed_adc_scaling_and_clipping() {
        let scale = ChannelScale {
            multiplier: 1.42045455,
            divisor: 1_000_000.0,
            range_v: 1.0,
        };
        let words = [0xec006357u32, u32::MAX, 0x007fffff, 0, 0xff800000, 0];
        let payload: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let mut output = [0.0; 3];
        assert!(decode_24bit_frames(&payload, &[scale], &mut output).unwrap());
        assert!((f64::from(output[0]) - 0.03612357966105).abs() < 2e-9);
        assert_eq!(output[1], (8_388_607.0 * 1.42045455 / 1_000_000.0) as f32);
        assert_eq!(output[2], (-8_388_608.0 * 1.42045455 / 1_000_000.0) as f32);
        let unit = ChannelScale {
            multiplier: 1.0,
            divisor: 8_388_608.0,
            range_v: 1.0,
        };
        assert!(!decode_24bit_frames(&payload[8..16], &[unit], &mut output[..1]).unwrap());
        assert!(decode_24bit_frames(&payload[16..], &[unit], &mut output[..1]).unwrap());
        assert_eq!(output[0], -1.0);
        assert!(decode_24bit_frames(
            &payload,
            &[ChannelScale {
                multiplier: f64::MAX,
                ..scale
            }],
            &mut output
        )
        .is_err());
    }

    #[test]
    fn dyblue_multi_channel_frames_keep_interleaving_and_independent_scales() {
        let scales = [
            ChannelScale {
                multiplier: 1.0,
                divisor: 4.0,
                range_v: 2.0,
            },
            ChannelScale {
                multiplier: 2.0,
                divisor: 4.0,
                range_v: 0.5,
            },
        ];
        let words = [4_u32, 0x00ff_ffff, u32::MAX, 2, 0, u32::MAX];
        let payload: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let mut output = [0.0; 4];
        assert!(decode_24bit_frames(&payload, &scales, &mut output).unwrap());
        assert_eq!(output, [1.0, -0.5, 0.5, 0.0]);
        assert!(decode_24bit_frames(&payload[..payload.len() - 1], &scales, &mut output).is_err());
    }

    #[test]
    fn dyblue_voltage_is_range_independent_and_overflow_keeps_output_intact() {
        let payload: Vec<_> = [50_u32, 0, 100, 0].into_iter().flat_map(u32::to_le_bytes).collect();
        for range_v in [0.1, 0.5, 1.0, 10.0] {
            let scale = ChannelScale { multiplier: 1.0, divisor: 1000.0, range_v };
            let mut output = [9.0; 2];
            assert_eq!(decode_24bit_frames(&payload, &[scale], &mut output).unwrap(), range_v == 0.1);
            assert_eq!(output, [0.05, 0.1]);
        }
        let payload: Vec<_> = [1_u32, 0, 2, 0].into_iter().flat_map(u32::to_le_bytes).collect();
        let scale = ChannelScale { multiplier: f64::from(f32::MAX), divisor: 1.0, range_v: 10.0 };
        let mut output = [9.0; 2];
        assert!(decode_24bit_frames(&payload, &[scale], &mut output).is_err());
        assert_eq!(output, [9.0; 2]);
    }

    #[test]
    fn dyblue_trickled_attribute_expires_across_partial_reads() {
        let (listener, _) = local_listener();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket);
            assert_eq!(read_command(&mut reader), "READ iio:device0 MachineId");
            for byte in b"4\nABCD\n" {
                if reader.get_mut().write_all(&[*byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
        let mut socket = BufferedDeadlineSocket::new(TcpStream::connect(address).unwrap());
        let start = Instant::now();
        let result = socket.read_attribute("MachineId", start + Duration::from_millis(1200));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(
            (Duration::from_millis(1100)..Duration::from_millis(1450)).contains(&start.elapsed())
        );
        drop(socket);
        server.join().unwrap();
    }

    #[test]
    fn dyblue_endpoint_store_defaults_normalizes_and_rejects_invalid_replacements() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load_endpoints(dir.path()).unwrap(),
            DyblueEndpoints {
                version: 1,
                endpoints: vec![DyblueEndpoint {
                    ip: "192.168.1.199".into(),
                    port: 30431
                }],
            }
        );
        let endpoint = |ip: &str, port| DyblueEndpoint {
            ip: ip.into(),
            port,
        };
        let saved = save_endpoints(
            dir.path(),
            &[
                endpoint("[0:0:0:0:0:0:0:1]", 30431),
                endpoint("DAQ.Example", 42),
            ],
        )
        .unwrap();
        assert_eq!(
            saved.endpoints,
            [endpoint("::1", 30431), endpoint("daq.example", 42)]
        );
        for invalid in [
            "",
            "a b",
            "a/b",
            "a:1",
            "[hostname]",
            "a..b",
            "-a",
            "a_1",
            "999.0.0.1",
            &"a".repeat(254),
        ] {
            assert!(
                save_endpoints(dir.path(), &[endpoint(invalid, 1)]).is_err(),
                "{invalid}"
            );
        }
        assert!(save_endpoints(dir.path(), &[endpoint("localhost", 0)]).is_err());
        assert!(save_endpoints(dir.path(), &[endpoint("[::1]", 1), endpoint("::1", 1)]).is_err());
        assert!(save_endpoints(
            dir.path(),
            &[endpoint("DAQ.example", 1), endpoint("daq.EXAMPLE", 1)]
        )
        .is_err());
        assert!(save_endpoints(
            dir.path(),
            &(1..=17)
                .map(|port| endpoint("daq", port))
                .collect::<Vec<_>>()
        )
        .is_err());
        assert_eq!(load_endpoints(dir.path()).unwrap(), saved);
        assert_eq!(
            save_endpoints(dir.path(), &[]).unwrap(),
            load_endpoints(dir.path()).unwrap()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(
            serde_json::from_str::<DyblueEndpoint>(r#"{"ip":"localhost"}"#)
                .unwrap()
                .port,
            30431
        );
    }

    #[test]
    fn dyblue_dns_handles_literals_and_hostnames_and_rejects_expired_budget() {
        for host in ["[::1]", "::1", "127.0.0.1", "localhost"] {
            let endpoint = DyblueEndpoint {
                ip: host.into(),
                port: 42,
            };
            let addrs = resolve_socket_addrs_with_deadline(
                &endpoint,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
            assert!(!addrs.is_empty());
            assert!(addrs
                .iter()
                .all(|address| address.ip().is_loopback() && address.port() == 42));
            assert_eq!(
                resolve_socket_addrs_with_deadline(&endpoint, Instant::now())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
        }
    }

    #[test]
    fn dyblue_dns_deadline_does_not_wait_for_a_blocked_lookup() {
        let (started, observed) = mpsc::sync_channel(1);
        let (release, gate) = mpsc::sync_channel::<()>(1);
        let start = Instant::now();
        let result =
            resolve_hostname_with_deadline(start + Duration::from_millis(100), move || {
                started.send(()).unwrap();
                // Bound the test even if a regression runs the lookup synchronously.
                let _ = gate.recv_timeout(Duration::from_secs(2));
                Ok(vec!["127.0.0.1:30431".parse().unwrap()])
            });
        let elapsed = start.elapsed();
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        let released = release.send(());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(elapsed < Duration::from_millis(750), "{elapsed:?}");
        assert!(
            released.is_ok(),
            "lookup was no longer blocked when the caller returned"
        );
    }

    #[test]
    fn dyblue_discovery_excludes_duplicate_even_if_geometry_does_not_finish() {
        let (fast, fast_endpoint) = local_listener();
        let (slow, slow_endpoint) = local_listener();
        let server = thread::spawn(move || serve_probe(&fast, None, Duration::ZERO));
        let delayed = thread::spawn(move || {
            serve_probe(&slow, Some("Available"), Duration::from_millis(750))
        });
        let catalog = probe_endpoints_detailed(
            &[fast_endpoint.clone(), slow_endpoint.clone()],
            Instant::now() + Duration::from_millis(600),
        );
        assert!(catalog.unique.is_empty());
        let mut expected = vec![fast_endpoint, slow_endpoint];
        expected.sort();
        assert_eq!(catalog.duplicates["TEST-42"], expected);
        server.join().unwrap();
        delayed.join().unwrap();
    }

    #[test]
    fn dyblue_discovery_retains_duplicate_when_optional_status_times_out() {
        let (fast, fast_endpoint) = local_listener();
        let (slow, slow_endpoint) = local_listener();
        let fast = thread::spawn(move || serve_probe(&fast, None, Duration::ZERO));
        let slow = thread::spawn(move || serve_probe_with_silent_status(&slow));
        let mut endpoints = [fast_endpoint, slow_endpoint];
        let catalog =
            probe_endpoints_detailed(&endpoints, Instant::now() + DYBLUE_OPEN_RESOLVE_BUDGET);
        fast.join().unwrap();
        slow.join().unwrap();
        endpoints.sort();
        assert!(catalog.unique.is_empty(), "{catalog:?}");
        assert_eq!(catalog.duplicates["TEST-42"], endpoints);
    }

    #[test]
    fn dyblue_unavailable_peer_does_not_poison_an_online_identity() {
        let (fast, fast_endpoint) = local_listener();
        let (offline, offline_endpoint) = local_listener();
        let server = thread::spawn(move || serve_probe(&fast, None, Duration::ZERO));
        let unavailable =
            thread::spawn(move || serve_probe(&offline, Some("unAVAILABLE"), Duration::ZERO));
        let catalog = probe_endpoints_detailed(
            &[fast_endpoint, offline_endpoint],
            Instant::now() + Duration::from_millis(1200),
        );
        assert_eq!(catalog.unique["TEST-42"].channels, 1);
        assert!(catalog.duplicates.is_empty());
        server.join().unwrap();
        unavailable.join().unwrap();
    }
}
