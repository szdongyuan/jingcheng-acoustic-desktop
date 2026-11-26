//! Blocking classic S7 DB access for the PLC worker. ISO-on-TCP framing
//! follows [RFC 1006](https://www.rfc-editor.org/rfc/rfc1006). The PG
//! [TSAP](https://snap7.sourceforge.net/plc_connection.html) and
//! [DB items](https://github.com/SCADACS/snap7/blob/master/src/core/s7_micro_client.cpp)
//! follow Snap7.
//!
//! Reads and writes larger than one negotiated PDU span multiple exchanges.
//! Each S7 PDU is capped at 480 bytes and fits in a single negotiated TPDU.
//! A DB byte address is limited to 0x1f_ffff by the wire's 24-bit bit offset.
//! A caller that needs a stable workorder must use the PLC's held-request
//! protocol. A failed write can leave an acknowledged prefix or an unknown
//! final write outcome. The transport never retries a write.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::windows::io::AsRawSocket;
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Networking::WinSock::{
    tcp_keepalive, WSAGetLastError, WSAIoctl, SIO_KEEPALIVE_VALS, SOCKET_ERROR,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PDU_BYTES: usize = 480;
const COTP_TPDU_EXPONENT: u8 = 10;
const COTP_DATA: [u8; 3] = [2, 0xf0, 0x80];
const COTP_SOURCE_REFERENCE: [u8; 2] = [0, 1];
const S7_JOB_HEADER: usize = 10;
const S7_ACK_HEADER: usize = 12;
const VAR_PARAMETERS: usize = 14;
const ITEM_HEADER: usize = 4;
const READ_OVERHEAD: usize = S7_ACK_HEADER + 2 + ITEM_HEADER;
const WRITE_OVERHEAD: usize = S7_JOB_HEADER + VAR_PARAMETERS + ITEM_HEADER;
const SETUP: u8 = 0xf0;
const READ_VAR: u8 = 0x04;
const WRITE_VAR: u8 = 0x05;
const MAX_DB_BYTE: u32 = 0x1f_ffff;

pub(crate) trait PlcTransport {
    fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String>;
    fn write_bytes(&mut self, db: u16, start: u32, data: &[u8]) -> Result<(), String>;
    fn write_bytes_confirmed(
        &mut self,
        db: u16,
        start: u32,
        data: &[u8],
    ) -> Result<(), PlcWriteError> {
        self.write_bytes(db, start, data)
            .map_err(PlcWriteError::Uncertain)
    }
    fn write_bit(&mut self, db: u16, byte: u32, bit: u8, value: bool) -> Result<(), String>;
    fn write_bit_confirmed(
        &mut self,
        db: u16,
        byte: u32,
        bit: u8,
        value: bool,
    ) -> Result<(), PlcWriteError> {
        self.write_bit(db, byte, bit, value)
            .map_err(PlcWriteError::Uncertain)
    }
}

#[derive(Debug)]
pub(crate) enum PlcWriteError {
    Refused(String),
    Uncertain(String),
}

impl PlcWriteError {
    fn detail(self) -> String {
        match self {
            Self::Refused(detail) | Self::Uncertain(detail) => detail,
        }
    }
}

pub(crate) struct S7Transport {
    stream: Option<TcpStream>,
    pdu_bytes: usize,
    reference: u16,
    operation_timeout: Duration,
}

pub(crate) struct IdleS7Peer(S7Transport);

impl IdleS7Peer {
    pub(crate) fn check(&self) -> Result<(), String> {
        let stream = self.0.stream.as_ref().ok_or("PLC 已断开连接")?;
        // The idle owner serializes peeking and requested DB transactions.
        // With no active transaction, probe liveness without an S7 read.
        stream
            .set_nonblocking(true)
            .map_err(|error| format!("无法监控 PLC TCP 连接：{error}"))?;
        let probe = stream.peek(&mut [0u8; 1]);
        stream
            .set_nonblocking(false)
            .map_err(|error| format!("无法恢复 PLC TCP 请求模式：{error}"))?;
        match probe {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(error) => Err(format!("无法核对 PLC TCP 连接：{error}")),
            Ok(0) => Err("PLC 已关闭 TCP 连接".into()),
            Ok(_) => Err("PLC 空闲连接收到意外数据".into()),
        }
    }

    pub(crate) fn transport(&mut self) -> &mut S7Transport {
        &mut self.0
    }
}

impl S7Transport {
    pub(crate) fn connect(host: &str, port: u16, rack: u8, slot: u8) -> Result<Self, String> {
        Self::connect_until(host, port, rack, slot, Instant::now() + CONNECT_TIMEOUT)
    }

    fn connect_until(
        host: &str,
        port: u16,
        rack: u8,
        slot: u8,
        deadline: Instant,
    ) -> Result<Self, String> {
        if port == 0 || rack > 7 || slot > 31 {
            return Err("PLC 端口、机架或槽号超出范围".into());
        }
        let mut stream = connect_tcp(host, port, deadline)?;
        let cotp_bytes = negotiate_cotp(&mut stream, rack, slot, deadline)?;
        let offer = MAX_PDU_BYTES.min(cotp_bytes - COTP_DATA.len());
        let mut transport = Self {
            stream: Some(stream),
            pdu_bytes: offer,
            reference: 0,
            operation_timeout: OPERATION_TIMEOUT,
        };
        let [size_hi, size_lo] = (offer as u16).to_be_bytes();
        let setup = [SETUP, 0, 0, 1, 0, 1, size_hi, size_lo];
        transport.pdu_bytes = transport.exchange(&setup, &[], deadline, |parameters, data| {
            let [SETUP, 0, calling_hi, calling_lo, called_hi, called_lo, size_hi, size_lo] =
                parameters
            else {
                return Err("PLC 返回的 S7 PDU 协商参数无效".into());
            };
            let size = usize::from(u16::from_be_bytes([*size_hi, *size_lo]));
            if !data.is_empty()
                || [*calling_hi, *calling_lo] == [0, 0]
                || [*called_hi, *called_lo] == [0, 0]
                || !(WRITE_OVERHEAD + 1..=offer).contains(&size)
            {
                return Err("PLC 返回的 S7 PDU 协商长度或并发参数无效".into());
            }
            Ok(size)
        })?;
        Ok(transport)
    }

    /// Keep a negotiated S7 session available to the idle station worker.
    pub(crate) fn into_idle_peer(self) -> Result<IdleS7Peer, String> {
        let stream = self.stream.as_ref().ok_or("PLC 已断开连接")?;
        let keepalive = tcp_keepalive {
            onoff: 1,
            keepalivetime: 1_000,
            keepaliveinterval: 1_000,
        };
        let mut returned = 0;
        // Per-socket Winsock settings. No asynchronous operation retains
        // the options buffer: https://learn.microsoft.com/windows/win32/winsock/sio-keepalive-vals
        let result = unsafe {
            WSAIoctl(
                stream.as_raw_socket() as usize,
                SIO_KEEPALIVE_VALS,
                std::ptr::from_ref(&keepalive).cast(),
                std::mem::size_of_val(&keepalive) as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
                None,
            )
        };
        if result == SOCKET_ERROR {
            let error = io::Error::from_raw_os_error(unsafe { WSAGetLastError() });
            return Err(format!("无法启用 PLC TCP 保活：{error}"));
        }
        Ok(IdleS7Peer(self))
    }

    fn exchange<T>(
        &mut self,
        parameters: &[u8],
        data: &[u8],
        deadline: Instant,
        parse: impl FnOnce(&[u8], &[u8]) -> Result<T, String>,
    ) -> Result<T, String> {
        let stream = self.stream.as_mut().ok_or("PLC 已断开连接")?;
        // Only one request is in flight. A mismatched reply closes this socket.
        self.reference = self.reference.wrapping_add(1).max(1);
        let result = exchange_job(
            stream,
            self.pdu_bytes,
            self.reference,
            parameters,
            data,
            deadline,
        )
        .and_then(|reply| {
            let (parameters, data) = parse_reply(&reply, self.reference)?;
            parse(parameters, data)
        });
        if result.is_err() {
            self.stream.take();
        }
        result
    }

    fn write_item(
        &mut self,
        parameters: &[u8; VAR_PARAMETERS],
        transport_size: u8,
        bit_count: u16,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<(), PlcWriteError> {
        if self.stream.is_none() {
            return Err(PlcWriteError::Refused("PLC 已断开连接".into()));
        }
        let mut payload = [0; MAX_PDU_BYTES];
        let [bits_hi, bits_lo] = bit_count.to_be_bytes();
        payload[..ITEM_HEADER].copy_from_slice(&[0, transport_size, bits_hi, bits_lo]);
        payload[ITEM_HEADER..ITEM_HEADER + bytes.len()].copy_from_slice(bytes);
        let result = self.exchange(
            parameters,
            &payload[..ITEM_HEADER + bytes.len()],
            deadline,
            |p, d| {
                if p != [WRITE_VAR, 1] || d.len() != 1 {
                    return Err("PLC 返回的写入确认格式无效".into());
                }
                Ok(check_item_status(d[0]))
            },
        );
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => {
                self.stream.take();
                Err(PlcWriteError::Refused(reason))
            }
            Err(error) => Err(PlcWriteError::Uncertain(error)),
        }
    }
}

impl PlcTransport for S7Transport {
    fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
        validate_span(start, len)?;
        let deadline = Instant::now() + self.operation_timeout;
        // Leave space for a legal alignment byte when the reply ends in one.
        let max_chunk = (self.pdu_bytes - READ_OVERHEAD) & !1;
        let mut output = Vec::new();
        output
            .try_reserve_exact(len)
            .map_err(|_| "无法分配 PLC 读取缓冲")?;
        while output.len() < len {
            let count = (len - output.len()).min(max_chunk);
            let byte = start + output.len() as u32;
            let parameters = db_item(READ_VAR, 0x02, db, byte * 8, count);
            self.exchange(&parameters, &[], deadline, |p, d| {
                if p != [READ_VAR, 1] || d.len() < ITEM_HEADER {
                    return Err("PLC 返回的读取项目格式无效".into());
                }
                check_item_status(d[0])?;
                let declared = usize::from(u16::from_be_bytes([d[2], d[3]]));
                let expected = match d[1] {
                    0x04 => count * 8,
                    0x09 => count,
                    _ => return Err("PLC 返回的读取数据类型无效".into()),
                };
                let body = &d[ITEM_HEADER..];
                let padded = count % 2 != 0 && body.len() == count + 1 && body[count] == 0;
                if declared != expected || (body.len() != count && !padded) {
                    return Err("PLC 返回的读取数据长度不符".into());
                }
                output.extend_from_slice(&body[..count]);
                Ok(())
            })?;
        }
        Ok(output)
    }

    fn write_bytes(&mut self, db: u16, start: u32, data: &[u8]) -> Result<(), String> {
        self.write_bytes_confirmed(db, start, data)
            .map_err(PlcWriteError::detail)
    }

    fn write_bytes_confirmed(
        &mut self,
        db: u16,
        start: u32,
        data: &[u8],
    ) -> Result<(), PlcWriteError> {
        validate_span(start, data.len()).map_err(PlcWriteError::Refused)?;
        let deadline = Instant::now() + self.operation_timeout;
        let max_chunk = self.pdu_bytes - WRITE_OVERHEAD;
        let mut written = 0;
        for bytes in data.chunks(max_chunk) {
            let byte = start + written as u32;
            let parameters = db_item(WRITE_VAR, 0x02, db, byte * 8, bytes.len());
            if let Err(error) =
                self.write_item(&parameters, 0x04, (bytes.len() * 8) as u16, bytes, deadline)
            {
                let refused = written == 0 && matches!(&error, PlcWriteError::Refused(_));
                let detail = format!("PLC 字节写入已确认 {written} 字节：{}", error.detail());
                return Err(if refused {
                    PlcWriteError::Refused(detail)
                } else {
                    PlcWriteError::Uncertain(detail)
                });
            }
            written += bytes.len();
        }
        Ok(())
    }

    fn write_bit(&mut self, db: u16, byte: u32, bit: u8, value: bool) -> Result<(), String> {
        self.write_bit_confirmed(db, byte, bit, value)
            .map_err(PlcWriteError::detail)
    }

    fn write_bit_confirmed(
        &mut self,
        db: u16,
        byte: u32,
        bit: u8,
        value: bool,
    ) -> Result<(), PlcWriteError> {
        if bit > 7 {
            return Err(PlcWriteError::Refused("PLC 位偏移必须在 0 至 7 之间".into()));
        }
        validate_span(byte, 1).map_err(PlcWriteError::Refused)?;
        let deadline = Instant::now() + self.operation_timeout;
        let parameters = db_item(WRITE_VAR, 0x01, db, byte * 8 + u32::from(bit), 1);
        self.write_item(&parameters, 0x03, 1, &[u8::from(value)], deadline)
    }
}

fn validate_span(start: u32, len: usize) -> Result<(), String> {
    if start > MAX_DB_BYTE || len > (MAX_DB_BYTE - start + 1) as usize {
        return Err("PLC 数据块偏移或长度超出 24 位位地址范围".into());
    }
    Ok(())
}

fn db_item(
    function: u8,
    word_length: u8,
    db: u16,
    bit_address: u32,
    count: usize,
) -> [u8; VAR_PARAMETERS] {
    let [len_hi, len_lo] = (count as u16).to_be_bytes();
    let [db_hi, db_lo] = db.to_be_bytes();
    let [_, a2, a1, a0] = bit_address.to_be_bytes();
    [
        function,
        1,
        0x12,
        0x0a,
        0x10,
        word_length,
        len_hi,
        len_lo,
        db_hi,
        db_lo,
        0x84,
        a2,
        a1,
        a0,
    ]
}

fn check_item_status(status: u8) -> Result<(), String> {
    if status != 0xff {
        return Err(format!("PLC 拒绝数据块访问（S7 0x{status:02X}）"));
    }
    Ok(())
}

fn negotiate_cotp(
    stream: &mut TcpStream,
    rack: u8,
    slot: u8,
    deadline: Instant,
) -> Result<usize, String> {
    // Use PG connection resource 1, as the legacy Snap7 client does.
    let request = [
        17,
        0xe0,
        0,
        0,
        COTP_SOURCE_REFERENCE[0],
        COTP_SOURCE_REFERENCE[1],
        0,
        0xc0,
        1,
        COTP_TPDU_EXPONENT,
        0xc1,
        2,
        1,
        0,
        0xc2,
        2,
        1,
        (rack << 5) | slot,
    ];
    send_tpkt(stream, &request, deadline)?;
    let reply = recv_tpkt(stream, 255, deadline)?;
    if reply.len() < 7
        || usize::from(reply[0]) + 1 != reply.len()
        || reply[1] != 0xd0
        || reply[2..4] != COTP_SOURCE_REFERENCE
        || reply[6] != 0
    {
        return Err("PLC 拒绝 COTP 连接或返回无效确认".into());
    }
    let mut exponent = None;
    let mut options = &reply[7..];
    while !options.is_empty() {
        let [key, len, body @ ..] = options else {
            return Err("PLC 返回的 COTP 连接参数被截断".into());
        };
        let (value, next) = body
            .split_at_checked(usize::from(*len))
            .ok_or("PLC 返回的 COTP 连接参数被截断")?;
        if *key == 0xc0 {
            match value {
                [size] if (7..=13).contains(size) && exponent.is_none() => exponent = Some(*size),
                _ => return Err("PLC 返回的 COTP TPDU 长度参数无效".into()),
            }
        }
        options = next;
    }
    // RFC 1006 defaults to a larger TPDU when the option is absent. The
    // offer is always capped at the smaller size we asked for.
    Ok(1 << exponent
        .unwrap_or(COTP_TPDU_EXPONENT)
        .min(COTP_TPDU_EXPONENT))
}

fn exchange_job(
    stream: &mut TcpStream,
    max_pdu: usize,
    reference: u16,
    parameters: &[u8],
    data: &[u8],
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let pdu_len = S7_JOB_HEADER + parameters.len() + data.len();
    if pdu_len > max_pdu {
        return Err("PLC 请求超出协商的 S7 PDU 长度".into());
    }
    let mut payload = [0; MAX_PDU_BYTES + COTP_DATA.len()];
    let head = COTP_DATA.len();
    payload[..head].copy_from_slice(&COTP_DATA);
    let [ref_hi, ref_lo] = reference.to_be_bytes();
    let [p_hi, p_lo] = (parameters.len() as u16).to_be_bytes();
    let [d_hi, d_lo] = (data.len() as u16).to_be_bytes();
    payload[head..head + S7_JOB_HEADER]
        .copy_from_slice(&[0x32, 1, 0, 0, ref_hi, ref_lo, p_hi, p_lo, d_hi, d_lo]);
    let start = head + S7_JOB_HEADER;
    payload[start..start + parameters.len()].copy_from_slice(parameters);
    payload[start + parameters.len()..head + pdu_len].copy_from_slice(data);
    send_tpkt(stream, &payload[..head + pdu_len], deadline)?;
    recv_tpkt(stream, max_pdu + COTP_DATA.len(), deadline)
}

fn parse_reply(reply: &[u8], reference: u16) -> Result<(&[u8], &[u8]), String> {
    let cotp = reply
        .get(..COTP_DATA.len())
        .ok_or("PLC 返回的 COTP 数据被截断")?;
    // Class 0 completes a DT at EOT; the remaining bits are the TPDU number.
    if cotp[..2] != COTP_DATA[..2] || cotp[2] & 0x80 == 0 {
        return Err("PLC 返回无效或分段的 COTP 数据".into());
    }
    let pdu = &reply[COTP_DATA.len()..];
    if pdu.len() < S7_ACK_HEADER || pdu[0] != 0x32 || !matches!(pdu[1], 2 | 3) {
        return Err("PLC 返回的 S7 确认头无效".into());
    }
    if pdu[4..6] != reference.to_be_bytes() {
        return Err("PLC 返回的 S7 确认与请求序号不符".into());
    }
    let parameter_bytes = usize::from(u16::from_be_bytes([pdu[6], pdu[7]]));
    let data_bytes = usize::from(u16::from_be_bytes([pdu[8], pdu[9]]));
    if S7_ACK_HEADER + parameter_bytes + data_bytes != pdu.len() {
        return Err("PLC 返回的 S7 确认长度不符".into());
    }
    if pdu[10..12] != [0, 0] {
        return Err(format!(
            "PLC 拒绝 S7 请求（0x{:02X}{:02X}）",
            pdu[10], pdu[11]
        ));
    }
    if pdu[1] != 3 {
        return Err("PLC 未返回带结果的 S7 确认".into());
    }
    Ok(pdu[S7_ACK_HEADER..].split_at(parameter_bytes))
}

fn send_tpkt(stream: &mut TcpStream, payload: &[u8], deadline: Instant) -> Result<(), String> {
    let mut packet = [0; 4 + COTP_DATA.len() + MAX_PDU_BYTES];
    let len = 4 + payload.len();
    let [hi, lo] = (len as u16).to_be_bytes();
    packet[..4].copy_from_slice(&[3, 0, hi, lo]);
    packet[4..len].copy_from_slice(payload);
    let mut body = &packet[..len];
    while !body.is_empty() {
        stream
            .set_write_timeout(Some(remaining(deadline)?))
            .map_err(io_error)?;
        match stream.write(body) {
            Ok(0) => return Err("PLC TCP 连接在发送时关闭".into()),
            Ok(written) => body = &body[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}

fn recv_tpkt(
    stream: &mut TcpStream,
    max_body: usize,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let mut header = [0; 4];
    read_exact_until(stream, &mut header, deadline)?;
    let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
    if header[..2] != [3, 0] || !(7..=max_body + header.len()).contains(&len) {
        return Err("PLC 返回的 TPKT 帧头或长度无效".into());
    }
    let mut payload = vec![0; len - header.len()];
    read_exact_until(stream, &mut payload, deadline)?;
    Ok(payload)
}

fn read_exact_until(
    stream: &mut TcpStream,
    mut output: &mut [u8],
    deadline: Instant,
) -> Result<(), String> {
    while !output.is_empty() {
        stream
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(io_error)?;
        match stream.read(output) {
            Ok(0) => return Err("PLC TCP 连接关闭或响应被截断".into()),
            Ok(received) => output = &mut output[received..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}

fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| "PLC 通信超时".into())
}

fn io_error(error: io::Error) -> String {
    if matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        "PLC 通信超时".into()
    } else {
        format!("PLC TCP 通信失败：{error}")
    }
}

fn connect_tcp(host: &str, port: u16, deadline: Instant) -> Result<TcpStream, String> {
    let host = host.trim();
    if host.is_empty() || host.len() > 253 || host.contains(['\0', ':']) {
        return Err("PLC 主机名或 IPv4 地址无效".into());
    }
    let addresses = match host.parse::<Ipv4Addr>() {
        Ok(address) => vec![SocketAddr::from((address, port))],
        Err(_) => resolve_host(host, port, deadline)?,
    };
    let mut error = "PLC 主机名没有可用的 IPv4 地址".to_string();
    for address in addresses {
        match TcpStream::connect_timeout(&address, remaining(deadline)?) {
            Ok(stream) => {
                stream.set_nodelay(true).map_err(io_error)?;
                return Ok(stream);
            }
            Err(cause) => error = io_error(cause),
        }
    }
    Err(error)
}

struct DnsRequest {
    host: String,
    port: u16,
    deadline: Instant,
    result: mpsc::SyncSender<io::Result<Vec<SocketAddr>>>,
}

fn resolve_host(host: &str, port: u16, deadline: Instant) -> Result<Vec<SocketAddr>, String> {
    // The OS resolver is blocking. One bounded helper keeps its latency
    // outside the PLC owner and bounds pending work even if the DNS stalls.
    static RESOLVER: OnceLock<Result<mpsc::SyncSender<DnsRequest>, String>> = OnceLock::new();
    let sender = RESOLVER
        .get_or_init(|| {
            let (sender, requests) = mpsc::sync_channel::<DnsRequest>(2);
            thread::Builder::new()
                .name("plc-dns".into())
                .spawn(move || {
                    for request in requests {
                        if Instant::now() < request.deadline {
                            let addresses = (request.host.as_str(), request.port)
                                .to_socket_addrs()
                                .map(|values| values.filter(SocketAddr::is_ipv4).collect());
                            let _ = request.result.try_send(addresses);
                        }
                    }
                })
                .map_err(io_error)?;
            Ok(sender)
        })
        .as_ref()
        .map_err(Clone::clone)?;
    let (result, reply) = mpsc::sync_channel(1);
    sender
        .try_send(DnsRequest {
            host: host.into(),
            port,
            deadline,
            result,
        })
        .map_err(|_| "PLC 主机名解析暂不可用")?;
    reply
        .recv_timeout(remaining(deadline)?)
        .map_err(|_| "PLC 主机名解析超时")?
        .map_err(|error| format!("PLC 主机名解析失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Shutdown, TcpListener};
    use std::thread::JoinHandle;

    fn peer(action: impl FnOnce(TcpStream) + Send + 'static) -> (u16, JoinHandle<()>) {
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
            action(stream);
        });
        (port, handle)
    }

    fn recv(stream: &mut TcpStream) -> Vec<u8> {
        let mut header = [0; 4];
        stream.read_exact(&mut header).unwrap();
        assert_eq!(header[..2], [3, 0]);
        let len = u16::from_be_bytes([header[2], header[3]]);
        assert!((7..=487).contains(&len));
        let mut body = vec![0; usize::from(len) - 4];
        stream.read_exact(&mut body).unwrap();
        body
    }

    fn packet(body: &[u8]) -> Vec<u8> {
        let [high, low] = ((body.len() + 4) as u16).to_be_bytes();
        [&[3, 0, high, low][..], body].concat()
    }

    fn ack(reference: [u8; 2], parameters: &[u8], data: &[u8]) -> Vec<u8> {
        let mut body = vec![2, 0xf0, 0x80, 0x32, 3, 0, 0, reference[0], reference[1]];
        body.extend_from_slice(&(parameters.len() as u16).to_be_bytes());
        body.extend_from_slice(&(data.len() as u16).to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(parameters);
        body.extend_from_slice(data);
        packet(&body)
    }

    fn handshake(stream: &mut TcpStream, rack_slot: u8, tpdu_exponent: u8, size: u16) {
        assert_eq!(
            recv(stream),
            [17, 0xe0, 0, 0, 0, 1, 0, 0xc0, 1, 10, 0xc1, 2, 1, 0, 0xc2, 2, 1, rack_slot]
        );
        stream
            .write_all(&packet(&[9, 0xd0, 0, 1, 0, 7, 0, 0xc0, 1, tpdu_exponent]))
            .unwrap();
        let setup = recv(stream);
        let offer = (480u16).min((1u16 << tpdu_exponent) - 3).to_be_bytes();
        assert_eq!(
            setup,
            [
                2, 0xf0, 0x80, 0x32, 1, 0, 0, 0, 1, 0, 8, 0, 0, 0xf0, 0, 0, 1, 0, 1, offer[0],
                offer[1]
            ]
        );
        let size = size.to_be_bytes();
        stream
            .write_all(&ack([0, 1], &[0xf0, 0, 0, 1, 0, 1, size[0], size[1]], &[]))
            .unwrap();
    }

    fn expect_item(
        stream: &mut TcpStream,
        reference: u8,
        function: u8,
        word_length: u8,
        count: u8,
        address: [u8; 3],
        data: &[u8],
    ) {
        let [len_hi, len_lo] = (data.len() as u16).to_be_bytes();
        let expected = [
            2,
            0xf0,
            0x80,
            0x32,
            1,
            0,
            0,
            0,
            reference,
            0,
            14,
            len_hi,
            len_lo,
            function,
            1,
            0x12,
            0x0a,
            0x10,
            word_length,
            0,
            count,
            0,
            133,
            0x84,
            address[0],
            address[1],
            address[2],
        ];
        assert_eq!(recv(stream), [&expected[..], data].concat());
    }

    #[test]
    fn splits_legacy_strings_and_writes_only_the_configured_bit() {
        let bytes: Vec<_> = (0..=255).rev().collect();
        let expected = bytes.clone();
        let (port, handle) = peer(move |mut stream| {
            handshake(&mut stream, 0x47, 10, 240);
            for (reference, count, address, offset) in [
                (2, 222, [0x0f, 0x02, 0x10], 0),
                (3, 34, [0x0f, 0x09, 0], 222),
            ] {
                expect_item(&mut stream, reference, 4, 2, count, address, &[]);
                let length = (u16::from(count) * 8).to_be_bytes();
                let response = ack(
                    [0, reference],
                    &[4, 1],
                    &[
                        &[0xff, 4, length[0], length[1]][..],
                        &expected[offset..offset + usize::from(count)],
                    ]
                    .concat(),
                );
                // The first write ends before the end of the TPKT header.
                stream.write_all(&response[..3]).unwrap();
                stream.write_all(&response[3..]).unwrap();
            }
            for (reference, count, address, offset) in [
                (4, 212, [0x0f, 0x02, 0x10], 0),
                (5, 44, [0x0f, 0x08, 0xb0], 212),
            ] {
                let length = (u16::from(count) * 8).to_be_bytes();
                expect_item(
                    &mut stream,
                    reference,
                    5,
                    2,
                    count,
                    address,
                    &[
                        &[0, 4, length[0], length[1]][..],
                        &expected[offset..offset + usize::from(count)],
                    ]
                    .concat(),
                );
                stream
                    .write_all(&ack([0, reference], &[5, 1], &[0xff]))
                    .unwrap();
            }
            // The two bit writes address different bits of the same byte.
            // A whole-byte write or any preparatory read fails these checks.
            expect_item(
                &mut stream,
                6,
                5,
                1,
                1,
                [0x0f, 0x02, 0x11],
                &[0, 3, 0, 1, 0],
            );
            stream.write_all(&ack([0, 6], &[5, 1], &[0xff])).unwrap();
            expect_item(
                &mut stream,
                7,
                5,
                1,
                1,
                [0x0f, 0x02, 0x12],
                &[0, 3, 0, 1, 1],
            );
            stream.write_all(&ack([0, 7], &[5, 1], &[0xff])).unwrap();
        });
        let mut client = S7Transport::connect("127.0.0.1", port, 2, 7).unwrap();
        let start = 0x1e042;
        assert_eq!(client.read_bytes(133, start, 256).unwrap(), bytes);
        client.write_bytes(133, start, &bytes).unwrap();
        client.write_bit(133, start, 1, false).unwrap();
        client.write_bit(133, start, 2, true).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn honors_a_short_cotp_offer_and_checks_24_bit_addresses() {
        let (port, handle) = peer(|mut stream| {
            handshake(&mut stream, 1, 7, 120);
            expect_item(&mut stream, 2, 4, 2, 1, [0xff, 0xff, 0xf8], &[]);
            stream
                .write_all(&ack([0, 2], &[4, 1], &[0xff, 9, 0, 1, 51, 0]))
                .unwrap();
            expect_item(
                &mut stream,
                3,
                5,
                1,
                1,
                [0xff, 0xff, 0xff],
                &[0, 3, 0, 1, 1],
            );
            stream.write_all(&ack([0, 3], &[5, 1], &[0xff])).unwrap();
        });
        let mut client = S7Transport::connect("localhost", port, 0, 1).unwrap();
        assert_eq!(client.pdu_bytes, 120);
        assert!(client
            .read_bytes(133, MAX_DB_BYTE, 2)
            .unwrap_err()
            .contains("24 位"));
        assert!(client
            .write_bytes(133, MAX_DB_BYTE, &[1, 2])
            .unwrap_err()
            .contains("24 位"));
        assert!(client
            .write_bit(133, MAX_DB_BYTE, 8, true)
            .unwrap_err()
            .contains("0 至 7"));
        assert_eq!(client.read_bytes(133, MAX_DB_BYTE, 1).unwrap(), [51]);
        client.write_bit(133, MAX_DB_BYTE, 7, true).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn checks_refusals_and_rejects_truncated_or_inconsistent_replies() {
        let mut oversized = ack([0, 2], &[4, 1], &[0xff, 4, 0, 8, 52]);
        oversized[2..4].copy_from_slice(&u16::MAX.to_be_bytes());
        let mut inconsistent = ack([0, 2], &[4, 1], &[0xff, 4, 0, 8, 52]);
        inconsistent[16] = 6;
        let mut truncated = ack([0, 2], &[4, 1], &[0xff, 4, 0, 8, 52]);
        truncated.pop();
        for (response, reason, truncated_packet) in [
            (oversized, "TPKT", false),
            (inconsistent, "S7 确认长度", false),
            (truncated, "截断", true),
            (
                ack([0, 3], &[4, 1], &[0xff, 4, 0, 8, 52]),
                "请求序号",
                false,
            ),
            (
                ack([0, 2], &[4, 1], &[0xff, 4, 0, 16, 52]),
                "数据长度",
                false,
            ),
            (ack([0, 2], &[4, 1], &[5, 0, 0, 0]), "0x05", false),
        ] {
            let (port, handle) = peer(move |mut stream| {
                handshake(&mut stream, 1, 10, 240);
                expect_item(&mut stream, 2, 4, 2, 1, [0, 0, 0], &[]);
                stream.write_all(&response).unwrap();
                if truncated_packet {
                    // The client needs EOF only when promised bytes are missing.
                    // Other malformed headers let it close the socket immediately.
                    stream.shutdown(Shutdown::Write).unwrap();
                }
            });
            let mut client = S7Transport::connect("127.0.0.1", port, 0, 1).unwrap();
            let error = client.read_bytes(133, 0, 1).unwrap_err();
            assert!(error.contains(reason), "{error} did not contain {reason}");
            assert!(client.stream.is_none());
            handle.join().unwrap();
        }
    }

    #[test]
    fn write_refusal_keeps_accurate_prefix_and_never_retries() {
        let (port, handle) = peer(|mut stream| {
            handshake(&mut stream, 1, 10, 240);
            let mut payload = [0x55; 216];
            payload[..4].copy_from_slice(&[0, 4, 6, 0xa0]);
            expect_item(&mut stream, 2, 5, 2, 212, [0, 0, 0], &payload);
            stream.write_all(&ack([0, 2], &[5, 1], &[0xff])).unwrap();
            expect_item(&mut stream, 3, 5, 2, 1, [0, 6, 0xa0], &[0, 4, 0, 8, 0x55]);
            stream.write_all(&ack([0, 3], &[5, 1], &[5])).unwrap();
            assert_eq!(stream.read(&mut [0u8; 1]).unwrap(), 0);
        });
        let mut client = S7Transport::connect("127.0.0.1", port, 0, 1).unwrap();
        let error = client.write_bytes(133, 0, &[0x55; 213]).unwrap_err();
        assert!(error.contains("已确认 212 字节") && error.contains("0x05"));
        handle.join().unwrap();
    }

    #[test]
    fn confirmed_bit_write_distinguishes_refusal_from_lost_ack() {
        let (port, handle) = peer(|mut stream| {
            handshake(&mut stream, 1, 10, 240);
            expect_item(&mut stream, 2, 5, 1, 1, [0, 0, 3], &[0, 3, 0, 1, 1]);
            stream.write_all(&ack([0, 2], &[5, 1], &[5])).unwrap();
        });
        let mut client = S7Transport::connect("127.0.0.1", port, 0, 1).unwrap();
        assert!(matches!(client.write_bit_confirmed(133, 0, 8, true), Err(PlcWriteError::Refused(_))));
        assert!(matches!(client.write_bit_confirmed(133, MAX_DB_BYTE + 1, 0, true), Err(PlcWriteError::Refused(_))));
        assert!(matches!(client.write_bit_confirmed(133, 0, 3, true), Err(PlcWriteError::Refused(error)) if error.contains("0x05")));
        handle.join().unwrap();

        let (port, handle) = peer(|mut stream| {
            handshake(&mut stream, 1, 10, 240);
            expect_item(&mut stream, 2, 5, 1, 1, [0, 0, 3], &[0, 3, 0, 1, 0]);
        });
        let mut client = S7Transport::connect("127.0.0.1", port, 0, 1).unwrap();
        assert!(matches!(client.write_bit_confirmed(133, 0, 3, false), Err(PlcWriteError::Uncertain(_))));
        handle.join().unwrap();
    }

    #[test]
    fn a_trickled_reply_cannot_extend_the_operation_deadline() {
        let (port, handle) = peer(|mut stream| {
            handshake(&mut stream, 1, 10, 240);
            expect_item(&mut stream, 2, 4, 2, 1, [0, 0, 0], &[]);
            for byte in ack([0, 2], &[4, 1], &[0xff, 4, 0, 8, 52]) {
                if stream.write_all(&[byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(35));
            }
        });
        let mut client = S7Transport::connect("127.0.0.1", port, 0, 1).unwrap();
        client.operation_timeout = Duration::from_millis(140);
        let start = Instant::now();
        assert!(client.read_bytes(133, 0, 1).unwrap_err().contains("超时"));
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(client.stream.is_none());
        handle.join().unwrap();
    }

    #[test]
    fn rejects_a_plc_exceeding_the_negotiated_cotp_capacity() {
        let (port, handle) = peer(|mut stream| handshake(&mut stream, 1, 7, 240));
        let error = S7Transport::connect("127.0.0.1", port, 0, 1).err().unwrap();
        assert!(error.contains("PDU 协商长度"));
        handle.join().unwrap();
    }
}
