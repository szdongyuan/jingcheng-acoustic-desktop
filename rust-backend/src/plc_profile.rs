//! Legacy S7 station mapping. Resolve STRING capacities before writing so an
//! output cannot overwrite the bytes of a neighboring field.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row};

use crate::plc_transport::PlcTransport;

mod limit_write;
pub(crate) use limit_write::{LimitWriteOutcome, LimitWritePlan, LimitWriteStatus};

pub(crate) use crate::develop_plc_layout::overlaps;
use crate::develop_plc_layout::{
    contract_for_plc, fits_db, installed_declarations, minimum_string_capacity, start_bit_range,
    DeclaredOutputContract, ErrorEncoding, MAX_DB_BYTE as MAX_BYTE_OFFSET, MAX_STRING_CAPACITY,
    OUTPUT_SN_NEEDS_INPUT,
};
const DEFAULT_PORT: u16 = 102;
pub(crate) const DEFAULT_RACK: i64 = 0;
pub(crate) const DEFAULT_SLOT: i64 = 1;
pub(crate) const DEFAULT_DB: i64 = 1;
pub(crate) const DEFAULT_POLL_MS: i64 = 200;
pub(crate) const DEFAULT_RECONNECT_MS: i64 = 3000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Field {
    Start,
    Finish,
    Sn,
    Model,
    Current,
    Error,
    ResultSn,
    ResultModel,
    Pass,
    Spl,
    Vibration,
    Score,
    Loudness,
    AiScore,
    Limit,
    Speed,
    Testing,
    Torque,
}

#[derive(Clone, Copy)]
enum Kind {
    Bit,
    Text,
    Real,
    Int16,
}

const DEVELOP_OFFSETS: &[(Field, &str, Kind)] = &[
    (Field::Speed, "rotation_speed_offset", Kind::Real),
    (Field::Testing, "res_testing_signal_offset", Kind::Bit),
];

pub(crate) fn develop_offset_names() -> impl Iterator<Item = &'static str> {
    layout_fields(true).map(|&(_, name, _)| name)
}

fn layout_fields(develop: bool) -> impl Iterator<Item = &'static (Field, &'static str, Kind)> {
    OFFSETS
        .iter()
        .chain(develop.then_some(DEVELOP_OFFSETS).into_iter().flatten())
}

const OFFSETS: &[(Field, &str, Kind)] = &[
    (Field::Start, "start_signal_offset", Kind::Bit),
    (Field::Finish, "res_finish_signal_offset", Kind::Bit),
    (Field::Sn, "sn_code_offset", Kind::Text),
    (Field::Model, "product_model_offset", Kind::Text),
    (Field::Current, "current_value_offset", Kind::Real),
    (Field::Error, "res_error_code_offset", Kind::Text),
    (Field::ResultSn, "res_sn_code_offset", Kind::Text),
    (Field::ResultModel, "res_product_model_offset", Kind::Text),
    (Field::Pass, "res_result_offset", Kind::Bit),
    (Field::Spl, "res_spl_offset", Kind::Real),
    (Field::Vibration, "res_vibrate_data_offset", Kind::Real),
    (Field::Score, "res_score_offset", Kind::Real),
    (Field::Loudness, "res_loudness_offset", Kind::Real),
    (Field::AiScore, "res_ai_score_offset", Kind::Real),
    (Field::Limit, "res_spl_limit_up_offset", Kind::Real),
    (Field::Limit, "res_spl_limit_down_offset", Kind::Real),
    (Field::Limit, "res_loudness_limit_up_offset", Kind::Real),
    (Field::Limit, "res_loudness_limit_down_offset", Kind::Real),
    (Field::Limit, "res_vibrate_limit_up_offset", Kind::Real),
    (Field::Limit, "res_vibrate_limit_down_offset", Kind::Real),
    (Field::Limit, "res_ai_score_limit_down_offset", Kind::Real),
];

pub(crate) fn offset_names() -> impl Iterator<Item = &'static str> {
    OFFSETS.iter().map(|&(_, name, _)| name)
}

impl Field {
    fn written(self) -> bool {
        !matches!(
            self,
            Self::Sn | Self::Model | Self::Current | Self::Limit | Self::Speed
        )
    }
}

#[derive(Clone, Copy)]
enum Address {
    Bit { byte: u32, bit: u8 },
    Text { byte: u32, capacity: u8 },
    Real { byte: u32 },
    Int16 { byte: u32 },
}

impl Address {
    fn parse(value: &str, kind: Kind) -> Option<Self> {
        let (byte, suffix) = value.trim().split_once('.').unwrap_or((value.trim(), ""));
        let byte: u32 = byte.parse().ok()?;
        if byte > MAX_BYTE_OFFSET {
            return None;
        }
        if matches!(kind, Kind::Bit) {
            let bit: u8 = suffix.parse().ok()?;
            return (bit < 8).then_some(Self::Bit { byte, bit });
        }
        if !suffix.bytes().all(|digit| digit == b'0') {
            return None;
        }
        Some(match kind {
            Kind::Text => Self::Text { byte, capacity: 0 },
            Kind::Real => Self::Real { byte },
            Kind::Int16 => Self::Int16 { byte },
            Kind::Bit => unreachable!(),
        })
    }

    fn bits(self) -> Range<u64> {
        let (byte, bit, width) = match self {
            Self::Bit { byte, bit } => (byte, bit, 1),
            Self::Text { byte, capacity } => (byte, 0, (u64::from(capacity) + 2) * 8),
            Self::Real { byte } => (byte, 0, 32),
            Self::Int16 { byte } => (byte, 0, 16),
        };
        start_bit_range(byte, bit, width)
    }
}

#[derive(Clone, Copy)]
struct Mapping {
    field: Field,
    name: &'static str,
    address: Address,
}

#[derive(Clone, Copy)]
struct BitAddress {
    byte: u32,
    bit: u8,
}

impl BitAddress {
    fn bits(self) -> Range<u64> {
        Address::Bit {
            byte: self.byte,
            bit: self.bit,
        }
        .bits()
    }
}

#[derive(Clone)]
pub(crate) struct Profile {
    pub(crate) plc_id: i64,
    pub(crate) station: String,
    pub(crate) endpoint: SocketAddrV4,
    pub(crate) rack: u8,
    pub(crate) slot: u8,
    pub(crate) poll: Duration,
    pub(crate) reconnect: Duration,
    db: u16,
    start: BitAddress,
    finish: Option<BitAddress>,
    mappings: Vec<Mapping>,
}

pub(crate) struct PlcProtocol {
    db: u16,
    start: BitAddress,
    finish: Option<BitAddress>,
    mappings: Vec<Mapping>,
    neighbor_strings: Vec<NeighborString>,
}

struct NeighborString {
    plc_id: i64,
    name: &'static str,
    byte: u32,
}

impl NeighborString {
    fn bits(&self, capacity: u8) -> Range<u64> {
        Address::Text {
            byte: self.byte,
            capacity,
        }
        .bits()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PlcWorkorder {
    pub(crate) sn: String,
    pub(crate) model: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct PublishedResult {
    pub(crate) outcome: &'static str,
    pub(crate) audio_data_id: Option<String>,
    pub(crate) error_code: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ResultMetrics {
    pub(crate) stft_score: StftScore,
    pub(crate) max_spl_db: AcousticPeak,
    pub(crate) max_loudness_sone: AcousticPeak,
    pub(crate) vibration_rms: Option<f64>,
    pub(crate) ai_score: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum StftScore {
    #[default]
    Unavailable,
    Disabled,
    Measured(f64),
}

/// Provenance for a single PLC acoustic register, before REAL encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AcousticPeak {
    Measured(f64),
    SegmentationFailed,
    #[default]
    Unavailable,
}

impl AcousticPeak {
    pub(crate) fn reduce(channels: impl Iterator<Item = (Option<f64>, bool)>) -> Self {
        let (mut measured, mut failed, mut unavailable) = (None, false, false);
        for (value, segmentation_failed) in channels {
            match value {
                Some(value) if value.is_finite() => {
                    measured = Some(measured.map_or(value, |old: f64| old.max(value)))
                }
                None if segmentation_failed => failed = true,
                _ => unavailable = true,
            }
        }
        match measured {
            Some(peak) => Self::Measured(peak),
            None if failed && !unavailable => Self::SegmentationFailed,
            None => Self::Unavailable,
        }
    }

    pub(crate) fn register_value(self, is_ng: bool) -> Option<f64> {
        match self {
            Self::Measured(value) => Some(value),
            Self::SegmentationFailed if is_ng => Some(-1.0),
            Self::SegmentationFailed | Self::Unavailable => None,
        }
    }
}

pub(crate) struct ResultValues {
    pub(crate) summary: PublishedResult,
    pub(crate) metrics: ResultMetrics,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionSettings {
    pub(crate) endpoint: SocketAddrV4,
    pub(crate) rack: u8,
    pub(crate) slot: u8,
    db: u16,
    poll: Duration,
    pub(crate) reconnect: Duration,
}

impl ConnectionSettings {
    pub(crate) fn poll_interval(&self) -> Duration {
        self.poll
    }

    pub(crate) fn shares_database(&self, other: &Self) -> bool {
        (self.endpoint, self.rack, self.slot, self.db)
            == (other.endpoint, other.rack, other.slot, other.db)
    }

    pub(crate) fn parse(
        host: &str,
        rack: i64,
        slot: i64,
        db: i64,
        poll: i64,
        reconnect: i64,
    ) -> Result<Self, String> {
        let endpoint = Self::parse_endpoint(host)
            .ok_or_else(|| "PLC 地址必须是 IPv4 地址，可附带端口".to_owned())?;
        let rack = u8::try_from(rack)
            .ok()
            .filter(|&number| number < 8)
            .ok_or_else(|| "PLC 机架号必须在 0 至 7 之间".to_owned())?;
        let slot = u8::try_from(slot)
            .ok()
            .filter(|&number| number < 32)
            .ok_or_else(|| "PLC 槽号必须在 0 至 31 之间".to_owned())?;
        let db = u16::try_from(db).map_err(|_| "PLC 数据块号超出范围")?;
        let interval = |value, name| {
            u64::try_from(value)
                .ok()
                .filter(|&ms| ms != 0)
                .map(Duration::from_millis)
                .ok_or_else(|| format!("PLC {name}必须为正数"))
        };
        Ok(Self {
            endpoint,
            rack,
            slot,
            db,
            poll: interval(poll, "轮询间隔")?,
            reconnect: interval(reconnect, "重连间隔")?,
        })
    }

    fn parse_endpoint(host: &str) -> Option<SocketAddrV4> {
        let host = host.trim();
        host.parse::<SocketAddrV4>()
            .or_else(|_| {
                host.parse::<Ipv4Addr>()
                    .map(|ip| SocketAddrV4::new(ip, DEFAULT_PORT))
            })
            .ok()
            .filter(|endpoint| endpoint.port() != 0)
    }
}

fn optional_column<T: rusqlite::types::FromSql>(
    row: &Row<'_>,
    name: &str,
) -> rusqlite::Result<Option<T>> {
    match row.as_ref().column_index(name) {
        Ok(index) => row.get(index),
        Err(rusqlite::Error::InvalidColumnName(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CurrentInput {
    pub(crate) endpoint: SocketAddrV4,
    pub(crate) rack: u8,
    pub(crate) slot: u8,
    pub(crate) db: u16,
    pub(crate) address: u32,
    pub(crate) poll: Duration,
}

impl CurrentInput {
    /// Read only the configured station and its REAL current address. A meter
    /// can use a station without factory start, finish or result mappings.
    pub(crate) fn load(conn: &Connection, plc_id: i64) -> Result<Self, String> {
        let db_error = |error| format!("无法读取 PLC 电流配置：{error}");
        let mut statement = conn
            .prepare(
                "SELECT p.*, o.current_value_offset FROM main.plc_table p
             LEFT JOIN main.plc_field_offset_table o ON o.plc_id=p.id WHERE p.id=?1",
            )
            .map_err(db_error)?;
        let mut rows = statement.query([plc_id]).map_err(db_error)?;
        let row = rows
            .next()
            .map_err(db_error)?
            .ok_or("未找到已绑定的 PLC 电流工位")?;
        let host: Option<String> = row.get("plc_ip").map_err(db_error)?;
        let rack: Option<i64> = row.get("plc_rack").map_err(db_error)?;
        let slot: Option<i64> = row.get("plc_slot").map_err(db_error)?;
        let db: Option<i64> = row.get("plc_db_number").map_err(db_error)?;
        let poll: Option<i64> = optional_column(row, "plc_poll_interval_ms").map_err(db_error)?;
        let offset: Option<String> = row.get("current_value_offset").map_err(db_error)?;
        if rows.next().map_err(db_error)?.is_some() {
            return Err("PLC 电流工位或地址映射不唯一".into());
        }
        let settings = ConnectionSettings::parse(
            host.as_deref().unwrap_or(""),
            rack.unwrap_or(DEFAULT_RACK),
            slot.unwrap_or(DEFAULT_SLOT),
            db.unwrap_or(DEFAULT_DB),
            poll.unwrap_or(DEFAULT_POLL_MS),
            DEFAULT_RECONNECT_MS,
        )?;
        let address = offset
            .as_deref()
            .and_then(|value| Address::parse(value, Kind::Real))
            .filter(|address| address.bits().end <= (u64::from(MAX_BYTE_OFFSET) + 1) * 8);
        let Some(Address::Real { byte }) = address else {
            return Err("PLC 电流 REAL 地址为空、无效或超出数据块范围".into());
        };
        Ok(Self {
            endpoint: settings.endpoint,
            rack: settings.rack,
            slot: settings.slot,
            db: settings.db,
            address: byte,
            poll: settings.poll,
        })
    }
}

impl Profile {
    pub(crate) fn load(conn: &Connection, config_id: i64) -> Result<Self, String> {
        let (plc_id, station, host, rack, slot, db, poll, reconnect) = conn
            .query_row(
                "SELECT p.id, p.plc_name, p.plc_ip, p.plc_rack, p.plc_slot, p.plc_db_number,
                        p.plc_poll_interval_ms, p.plc_reconnect_interval_ms
                   FROM test_config_table c JOIN plc_table p ON c.plc_id = p.id
                  WHERE c.config_id = ?1",
                [config_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("无法读取 PLC 绑定：{error}"))?
            .ok_or_else(|| "所选配置未绑定本机 PLC".to_owned())?;
        let ConnectionSettings {
            endpoint,
            rack,
            slot,
            db,
            poll,
            reconnect,
        } = ConnectionSettings::parse(
            host.as_deref().unwrap_or(""),
            rack.unwrap_or(DEFAULT_RACK),
            slot.unwrap_or(DEFAULT_SLOT),
            db.unwrap_or(DEFAULT_DB),
            poll.unwrap_or(DEFAULT_POLL_MS),
            reconnect.unwrap_or(DEFAULT_RECONNECT_MS),
        )?;
        let raw = conn
            .query_row(
                "SELECT * FROM plc_field_offset_table WHERE plc_id = ?1",
                [plc_id],
                |row| {
                    offset_names()
                        .map(|name| optional_column::<String>(row, name).map(|value| (name, value)))
                        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
                },
            )
            .optional()
            .map_err(|error| format!("无法读取 PLC 地址映射：{error}"))?
            .ok_or_else(|| "所选 PLC 缺少地址映射".to_owned())?;
        let mappings = parse_mappings(|name| raw[name].as_deref())?;
        let bit = |field| {
            let address = mappings
                .iter()
                .find(|mapping| mapping.field == field)?
                .address;
            if let Address::Bit { byte, bit } = address {
                Some(BitAddress { byte, bit })
            } else {
                None
            }
        };
        let start = bit(Field::Start).ok_or_else(|| "PLC 缺少开始位地址".to_owned())?;
        let finish = bit(Field::Finish);
        Ok(Self {
            plc_id,
            station: station
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| format!("PLC {plc_id}")),
            endpoint,
            rack,
            slot,
            poll,
            reconnect,
            db,
            start,
            finish,
            mappings,
        })
    }

    fn same_memory_domain(&self, peer: &Self) -> bool {
        (self.endpoint, self.rack, self.slot, self.db)
            == (peer.endpoint, peer.rack, peer.slot, peer.db)
    }

    /// STRING headers are always two bytes. Bodies are resolved on connection.
    pub(crate) fn validate_static_peer(&self, peer: &Self) -> Result<(), String> {
        if self.plc_id != peer.plc_id && self.same_memory_domain(peer) {
            check_peer_ranges(self.plc_id, &self.mappings, peer.plc_id, &peer.mappings)?;
        }
        Ok(())
    }

    pub(crate) fn bind_for_arm(
        &self,
        io: &mut impl PlcTransport,
        profiles: &[Self],
        stopping: impl Fn() -> bool,
    ) -> Result<PlcProtocol, String> {
        let mut capacities = BTreeMap::new();
        let mappings = self.resolve_mappings(io, &mut capacities, &stopping)?;
        let mut resolved: Vec<(i64, Vec<Mapping>)> = Vec::new();
        let mut neighbors = BTreeMap::new();
        for peer in profiles
            .iter()
            .filter(|peer| self.plc_id != peer.plc_id && self.same_memory_domain(peer))
        {
            let peer_mappings = peer
                .resolve_mappings(io, &mut capacities, &stopping)
                .map_err(|message| format!("PLC {}：{message}", peer.plc_id))?;
            check_peer_ranges(self.plc_id, &mappings, peer.plc_id, &peer_mappings)?;
            for (checked_id, checked_mappings) in &resolved {
                check_peer_ranges(peer.plc_id, &peer_mappings, *checked_id, checked_mappings)?;
            }
            for mapping in &peer_mappings {
                if let Address::Text { byte, .. } = mapping.address {
                    let neighbor = NeighborString {
                        plc_id: peer.plc_id,
                        name: mapping.name,
                        byte,
                    };
                    let possible = neighbor.bits(MAX_STRING_CAPACITY);
                    if mappings
                        .iter()
                        .any(|own| own.field.written() && overlaps(&own.address.bits(), &possible))
                    {
                        neighbors.entry(byte).or_insert(neighbor);
                    }
                }
            }
            resolved.push((peer.plc_id, peer_mappings));
        }
        Ok(PlcProtocol {
            db: self.db,
            start: self.start,
            finish: self.finish,
            mappings,
            neighbor_strings: neighbors.into_values().collect(),
        })
    }

    fn resolve_mappings(
        &self,
        io: &mut impl PlcTransport,
        capacities: &mut BTreeMap<u32, u8>,
        stopping: impl Fn() -> bool,
    ) -> Result<Vec<Mapping>, String> {
        let mut mappings = self.mappings.clone();
        for mapping in &mut mappings {
            if let Address::Text { byte, capacity } = &mut mapping.address {
                if stopping() {
                    return Err("PLC 监听正在停止".into());
                }
                *capacity = if let Some(&max) = capacities.get(byte) {
                    max
                } else {
                    let max = read_string_capacity(io, self.db, *byte, mapping.name)?;
                    capacities.insert(*byte, max);
                    max
                };
            }
        }
        check_ranges(&mappings, false)?;
        Ok(mappings)
    }

    #[cfg(test)]
    fn bind(
        &self,
        io: &mut impl PlcTransport,
        stopping: impl Fn() -> bool,
    ) -> Result<PlcProtocol, String> {
        self.bind_for_arm(io, &[], stopping)
    }
}

fn read_string_capacity(
    io: &mut impl PlcTransport,
    db: u16,
    byte: u32,
    name: &str,
) -> Result<u8, String> {
    let header = io.read_bytes(db, byte, 2)?;
    match header.as_slice() {
        &[max, length]
            if (1..=MAX_STRING_CAPACITY).contains(&max)
                && length <= max
                && byte + u32::from(max) + 1 <= MAX_BYTE_OFFSET =>
        {
            Ok(max)
        }
        _ => Err(format!("PLC 字段 {name} 未配置有效的 S7 STRING")),
    }
}

pub(crate) enum EditorLayout {
    Legacy,
    Develop(Option<DeclaredOutputContract>),
}

impl EditorLayout {
    pub(crate) fn load(
        conn: &Connection,
        develop: bool,
        plc_id_for_torque_check: Option<i64>,
        protocol_dir: Option<&Path>,
    ) -> Result<Self, String> {
        if !develop {
            return Ok(Self::Legacy);
        }
        // Profile editing without enabled torque can repair a layout; strict
        // declaration parity is checked at publication and commissioning.
        let contract = match plc_id_for_torque_check {
            Some(id) => contract_for_plc(conn, id, &installed_declarations(protocol_dir)?)?,
            None => None,
        };
        Ok(Self::Develop(contract))
    }

    fn torque_mappings<'a>(
        &self,
        value_at: impl Fn(&'static str) -> Option<&'a str>,
    ) -> Result<Vec<Mapping>, String> {
        match self {
            Self::Develop(contract) => develop_mappings(value_at, *contract, false),
            // Include the persisted speed/testing fields even on legacy DBs.
            // Use known STRING minimums for torque protection, but keep the
            // legacy error field a STRING and never consult develop declarations.
            Self::Legacy => parse_layout(layout_fields(true), value_at, |_, name, kind, _| {
                Ok((kind, minimum_string_capacity(name)))
            }),
        }
    }

    pub(crate) fn check_torque<'a>(
        &self,
        value_at: impl Fn(&'static str) -> Option<&'a str>,
        byte: u32,
    ) -> Result<(), String> {
        check_torque_mappings(byte, &self.torque_mappings(value_at)?)
    }

    pub(crate) fn validate_profile<'a>(
        &self,
        value_at: impl Fn(&'static str) -> Option<&'a str>,
        torque: Option<u32>,
    ) -> Result<(), String> {
        if matches!(self, Self::Legacy) {
            parse_mappings(&value_at)?;
            return torque.map_or(Ok(()), |byte| self.check_torque(value_at, byte));
        }
        if value_at("res_sn_code_offset").is_some() && value_at("sn_code_offset").is_none() {
            return Err(OUTPUT_SN_NEEDS_INPUT.into());
        }
        let mappings = self.torque_mappings(&value_at)?;
        if let Some(byte) = torque {
            check_torque_mappings(byte, &mappings)?;
        }
        if value_at("res_testing_signal_offset").is_some()
            && value_at("res_finish_signal_offset").is_none()
        {
            return Err("已配置 PLC 测试中位，需要配置完成位".into());
        }
        validate_mappings(&mappings, true)
    }
}

fn parse_mappings<'a>(
    value_at: impl Fn(&'static str) -> Option<&'a str>,
) -> Result<Vec<Mapping>, String> {
    let mappings = parse_address_fields(value_at)?;
    validate_mappings(&mappings, false)?;
    Ok(mappings)
}

fn validate_mappings(mappings: &[Mapping], reserve_speed: bool) -> Result<(), String> {
    check_ranges(mappings, reserve_speed)?;
    if !mappings
        .iter()
        .any(|mapping| mapping.field == Field::Finish)
        && mappings
            .iter()
            .any(|mapping| mapping.field.written() && mapping.field != Field::Start)
    {
        return Err("已配置 PLC 结果字段，需要配置完成位".into());
    }
    Ok(())
}

fn check_torque_mappings(byte: u32, mappings: &[Mapping]) -> Result<(), String> {
    crate::develop_plc_layout::check_torque_overlap(
        byte,
        mappings
            .iter()
            .map(|mapping| (mapping.name, mapping.address.bits())),
    )
}

pub(crate) fn saved_offsets(
    conn: &Connection,
    plc_id: i64,
    develop: bool,
) -> Result<BTreeMap<&'static str, String>, String> {
    let db_error = |error: rusqlite::Error| format!("无法读取 PLC 地址映射：{error}");
    let mut statement = conn
        .prepare_cached("SELECT * FROM main.plc_field_offset_table WHERE plc_id = ?1 LIMIT 2")
        .map_err(db_error)?;
    let mut rows = statement.query([plc_id]).map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(BTreeMap::new());
    };
    let mut offsets = BTreeMap::new();
    for &(_, name, _) in layout_fields(develop) {
        if let Some(value) = optional_column::<String>(row, name).map_err(db_error)? {
            offsets.insert(name, value);
        }
    }
    if rows.next().map_err(db_error)?.is_some() {
        return Err(format!("PLC {plc_id} 地址映射不唯一"));
    }
    Ok(offsets)
}

fn develop_mappings<'a>(
    value_at: impl Fn(&'static str) -> Option<&'a str>,
    contract: Option<DeclaredOutputContract>,
    strict_parity: bool,
) -> Result<Vec<Mapping>, String> {
    parse_layout(layout_fields(true), value_at, |field, name, kind, value| {
        let shape = match (field, kind) {
            (Field::Error, _) => match contract.map(|contract| contract.error_encoding) {
                Some(ErrorEncoding::S7String { capacity }) => (Kind::Text, capacity),
                _ => (Kind::Int16, 0),
            },
            (_, Kind::Text) => {
                let capacity = contract.and_then(|contract| contract.capacity(name));
                if strict_parity && contract.is_some() && value.is_some() != capacity.is_some() {
                    return Err(format!("PLC {name} 地址与显式 STRING 容量未一一对应"));
                }
                (
                    Kind::Text,
                    capacity.unwrap_or_else(|| minimum_string_capacity(name)),
                )
            }
            _ => (kind, 0),
        };
        Ok(shape)
    })
}

fn parse_address_fields<'a>(
    value_at: impl Fn(&'static str) -> Option<&'a str>,
) -> Result<Vec<Mapping>, String> {
    parse_layout(OFFSETS.iter(), value_at, |_, _, kind, _| Ok((kind, 0)))
}

fn parse_layout<'a>(
    fields: impl Iterator<Item = &'static (Field, &'static str, Kind)>,
    value_at: impl Fn(&'static str) -> Option<&'a str>,
    shape: impl Fn(Field, &'static str, Kind, Option<&str>) -> Result<(Kind, u8), String>,
) -> Result<Vec<Mapping>, String> {
    let mut mappings = Vec::new();
    for &(field, name, kind) in fields {
        let value = value_at(name)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let (kind, capacity) = shape(field, name, kind, value)?;
        let Some(value) = value else {
            continue;
        };
        let address = match Address::parse(value, kind) {
            Some(Address::Text { byte, .. }) => Address::Text { byte, capacity },
            Some(address) => address,
            None => return Err(format!("PLC 字段 {name} 的地址无效：{value}")),
        };
        if !fits_db(&address.bits()) {
            return Err(format!("PLC 字段 {name} 超出 DB 地址范围"));
        }
        mappings.push(Mapping {
            field,
            name,
            address,
        });
    }
    Ok(mappings)
}

fn check_ranges(mappings: &[Mapping], reserve_speed: bool) -> Result<(), String> {
    for (index, mapping) in mappings.iter().enumerate() {
        let range = mapping.address.bits();
        if range.end > (u64::from(MAX_BYTE_OFFSET) + 1) * 8 {
            return Err(format!("PLC 字段 {} 超出 DB 地址范围", mapping.name));
        }
        for other in &mappings[..index] {
            // Within a Develop profile, reserve the speed bytes even against reads.
            let overlaps_speed = reserve_speed
                && (mapping.field == Field::Speed || other.field == Field::Speed)
                && overlaps(&range, &other.address.bits());
            if overlaps_speed || mappings_overlap(mapping, other) {
                return Err(format!(
                    "PLC 字段 {} 与 {} 的地址重叠",
                    mapping.name, other.name
                ));
            }
        }
    }
    Ok(())
}

fn check_peer_ranges(
    plc_id: i64,
    mappings: &[Mapping],
    peer_id: i64,
    peer_mappings: &[Mapping],
) -> Result<(), String> {
    for mapping in mappings {
        if let Some(peer) = peer_mappings
            .iter()
            .find(|peer| mappings_overlap(mapping, peer))
        {
            return Err(format!(
                "PLC {plc_id} 字段 {} 与 PLC {peer_id} 字段 {} 的地址重叠",
                mapping.name, peer.name
            ));
        }
    }
    Ok(())
}

fn mappings_overlap(left: &Mapping, right: &Mapping) -> bool {
    (left.field.written() || right.field.written())
        && overlaps(&left.address.bits(), &right.address.bits())
}

enum Write {
    Bit(BitAddress, bool),
    Bytes(u32, Vec<u8>),
    Real(u32, f32),
}

impl PlcProtocol {
    pub(crate) fn start(&self, io: &mut impl PlcTransport) -> Result<bool, String> {
        self.read_bit(io, self.start)
    }

    pub(crate) fn finish(&self, io: &mut impl PlcTransport) -> Result<bool, String> {
        self.finish
            .map_or(Ok(false), |address| self.read_bit(io, address))
    }

    fn read_bit(&self, io: &mut impl PlcTransport, address: BitAddress) -> Result<bool, String> {
        let bytes = io.read_bytes(self.db, address.byte, 1)?;
        bytes
            .first()
            .map(|byte| byte & (1 << address.bit) != 0)
            .ok_or_else(|| "PLC 位读取长度无效".to_owned())
    }

    pub(crate) fn reset_start(&self, io: &mut impl PlcTransport) -> Result<(), String> {
        io.write_bit(self.db, self.start.byte, self.start.bit, false)
    }

    /// Verify the start-bit layout before the caller acquires its write permit.
    pub(crate) fn verify_reset_layout(
        &self,
        io: &mut impl PlcTransport,
        stopping: impl Fn() -> bool,
    ) -> Result<(), String> {
        let start = self.start.bits();
        self.verify_neighbor_strings(io, |candidate| overlaps(&start, candidate), stopping)
    }

    fn verify_neighbor_strings(
        &self,
        io: &mut impl PlcTransport,
        touches_write: impl Fn(&Range<u64>) -> bool,
        stopping: impl Fn() -> bool,
    ) -> Result<(), String> {
        for neighbor in &self.neighbor_strings {
            if !touches_write(&neighbor.bits(MAX_STRING_CAPACITY)) {
                continue;
            }
            if stopping() {
                return Err("PLC 写入前的地址检查已中断".into());
            }
            let capacity = read_string_capacity(io, self.db, neighbor.byte, neighbor.name)
                .map_err(|message| format!("PLC {}：{message}", neighbor.plc_id))?;
            if touches_write(&neighbor.bits(capacity)) {
                return Err(format!(
                    "PLC {} 字段 {} 的 S7 STRING 范围与当前写入地址重叠",
                    neighbor.plc_id, neighbor.name
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn workorder(&self, io: &mut impl PlcTransport) -> Result<PlcWorkorder, String> {
        let mut read = |field| -> Result<String, String> {
            let Some(mapping) = self.mappings.iter().find(|mapping| mapping.field == field) else {
                return Ok(String::new());
            };
            let Address::Text { byte, capacity } = mapping.address else {
                unreachable!()
            };
            let data = io.read_bytes(self.db, byte, usize::from(capacity) + 2)?;
            let ([max, length], bytes) = data
                .split_first_chunk::<2>()
                .ok_or_else(|| format!("PLC 字段 {} 的字符串头不完整", mapping.name))?;
            let text = (*max == capacity && length <= max)
                .then(|| bytes.get(..usize::from(*length)))
                .flatten()
                .filter(|text| text.is_ascii() && !text.contains(&0))
                .ok_or_else(|| format!("PLC 字段 {} 的字符串无效", mapping.name))?;
            Ok(String::from_utf8(text.to_vec()).expect("ASCII validated"))
        };
        Ok(PlcWorkorder {
            sn: read(Field::Sn)?,
            model: read(Field::Model)?,
        })
    }

    /// The finish bit is the commit marker. If any field or finish write has
    /// an unknown outcome, the caller must retain the run for inspection.
    pub(crate) fn publish(
        &self,
        io: &mut impl PlcTransport,
        order: &PlcWorkorder,
        mut values: ResultValues,
        stopping: impl Fn() -> bool,
    ) -> Result<PublishedResult, String> {
        let Some(finish) = self.finish else {
            return Ok(values.summary);
        };
        if self.finish(io)? || self.start(io)? {
            return Err("PLC 握手位已变化，当前结果需要核对".into());
        }
        for mapping in &self.mappings {
            if let Address::Text { byte, capacity } = mapping.address {
                if stopping() {
                    return Err("PLC 回写在开始前被中断".into());
                }
                let header = io.read_bytes(self.db, byte, 2)?;
                if !matches!(header.as_slice(), [max, length] if *max == capacity && length <= max)
                {
                    return Err(format!("PLC 字段 {} 的字符串定义已变化", mapping.name));
                }
            }
        }
        let is_ng = values.summary.outcome == "ng" && values.summary.error_code == "0";
        let real_value = |field| {
            match field {
                Field::Score => match values.metrics.stft_score {
                    StftScore::Measured(value) => Some(value),
                    // Deliberately disabled telemetry uses the legacy marker.
                    StftScore::Disabled => Some(-1.0),
                    StftScore::Unavailable => None,
                },
                Field::Spl => values.metrics.max_spl_db.register_value(is_ng),
                Field::Loudness => values.metrics.max_loudness_sone.register_value(is_ng),
                Field::Vibration => values.metrics.vibration_rms,
                Field::AiScore => values.metrics.ai_score,
                _ => None,
            }
            .map(|value| value as f32)
            .filter(|value| value.is_finite())
        };
        let has_missing_metric = self.mappings.iter().any(|mapping| {
            mapping.field.written()
                && matches!(mapping.address, Address::Real { .. })
                && real_value(mapping.field).is_none()
        });
        if has_missing_metric && values.summary.error_code == "0" {
            values.summary.error_code = "2";
            values.summary.outcome = "error";
        }
        if values.summary.error_code != "0"
            && !self
                .mappings
                .iter()
                .any(|mapping| mapping.field == Field::Error)
        {
            return Err("PLC 缺少错误码字段，当前结果需要人工核对".into());
        }
        let mut writes = Vec::new();
        for mapping in self.mappings.iter().filter(|mapping| {
            mapping.field.written() && !matches!(mapping.field, Field::Start | Field::Finish)
        }) {
            let write = match mapping.address {
                Address::Bit { byte, bit } => {
                    Write::Bit(BitAddress { byte, bit }, values.summary.outcome == "ok")
                }
                Address::Text { byte, capacity } => {
                    let value = match mapping.field {
                        Field::Error => values.summary.error_code,
                        Field::ResultSn => &order.sn,
                        Field::ResultModel => &order.model,
                        _ => unreachable!(),
                    };
                    if value.len() > usize::from(capacity) {
                        return Err(format!("PLC 字段 {} 容量不足", mapping.name));
                    }
                    let mut bytes = Vec::with_capacity(value.len() + 1);
                    bytes.push(value.len() as u8);
                    bytes.extend_from_slice(value.as_bytes());
                    Write::Bytes(byte + 1, bytes)
                }
                Address::Real { byte } => {
                    let Some(value) = real_value(mapping.field) else {
                        continue;
                    };
                    Write::Real(byte, value)
                }
                Address::Int16 { .. } => unreachable!("legacy results do not use INT16"),
            };
            writes.push((mapping.address.bits(), write));
        }
        let finish_range = finish.bits();
        let touches_publication = |candidate: &Range<u64>| {
            overlaps(&finish_range, candidate)
                || writes.iter().any(|(range, _)| overlaps(range, candidate))
        };
        self.verify_neighbor_strings(io, &touches_publication, &stopping)?;
        for (index, (range, write)) in writes.iter().enumerate() {
            if index != 0 {
                self.verify_neighbor_strings(
                    io,
                    |candidate| overlaps(range, candidate),
                    &stopping,
                )?;
            }
            if stopping() {
                return Err("PLC 回写在完成前被中断".into());
            }
            match write {
                Write::Bit(address, level) => {
                    io.write_bit(self.db, address.byte, address.bit, *level)?
                }
                Write::Bytes(byte, data) => io.write_bytes(self.db, *byte, data)?,
                Write::Real(byte, value) => io.write_bytes(self.db, *byte, &value.to_be_bytes())?,
            }
        }
        if !writes.is_empty() {
            // Growth during field writes must not receive a finish commit.
            self.verify_neighbor_strings(io, touches_publication, &stopping)?;
        }
        if self.finish(io)? || self.start(io)? {
            return Err("PLC 写入期间握手位已变化".into());
        }
        if stopping() {
            return Err("PLC 回写在完成位提交前被中断".into());
        }
        io.write_bit(self.db, finish.byte, finish.bit, true)?;
        Ok(values.summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Operation {
        Bytes(u32, Vec<u8>),
        Bit(u32, u8, bool),
    }

    struct Memory {
        bytes: [u8; 160],
        reads: Vec<(u32, usize)>,
        writes: Vec<Operation>,
        new_request_after_write: bool,
        grow_string_after_write: Option<(usize, u8)>,
    }

    impl Memory {
        fn new() -> Self {
            let mut bytes = [0; 160];
            bytes[0] = 0x80;
            bytes[4] = 16;
            bytes[60] = 8;
            bytes[72] = 24;
            Self {
                bytes,
                reads: Vec::new(),
                writes: Vec::new(),
                new_request_after_write: false,
                grow_string_after_write: None,
            }
        }

        fn after_write(&mut self) {
            if let Some((byte, capacity)) = self.grow_string_after_write.take() {
                self.bytes[byte] = capacity;
            }
        }
    }

    impl PlcTransport for Memory {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            assert_eq!(db, 1);
            self.reads.push((start, len));
            Ok(self.bytes[start as usize..start as usize + len].to_vec())
        }
        fn write_bytes(&mut self, db: u16, start: u32, data: &[u8]) -> Result<(), String> {
            assert_eq!(db, 1);
            self.bytes[start as usize..start as usize + data.len()].copy_from_slice(data);
            self.writes.push(Operation::Bytes(start, data.to_vec()));
            if self.new_request_after_write {
                self.bytes[0] |= 1;
            }
            self.after_write();
            Ok(())
        }
        fn write_bit(&mut self, db: u16, byte: u32, bit: u8, state: bool) -> Result<(), String> {
            assert_eq!(db, 1);
            let mask = 1 << bit;
            let old = &mut self.bytes[byte as usize];
            *old = (*old & !mask) | if state { mask } else { 0 };
            self.writes.push(Operation::Bit(byte, bit, state));
            self.after_write();
            Ok(())
        }
    }

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE test_config_table(config_id INTEGER, plc_id INTEGER);
            CREATE TABLE plc_table(id INTEGER, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER,
                plc_reconnect_interval_ms INTEGER);
            CREATE TABLE plc_field_offset_table(plc_id INTEGER, start_signal_offset TEXT,
                res_finish_signal_offset TEXT, res_result_offset TEXT, sn_code_offset TEXT,
                res_error_code_offset TEXT, res_sn_code_offset TEXT, res_loudness_offset TEXT);
            INSERT INTO test_config_table VALUES (2,7);
            INSERT INTO plc_table VALUES (7,'Line','192.0.2.1',0,1,1,50,200);
            INSERT INTO plc_field_offset_table VALUES (7,'0.0','0.1','0.2','4','60','72',NULL);
        ",
        )
        .unwrap();
        conn
    }

    fn order() -> PlcWorkorder {
        PlcWorkorder {
            sn: " SN-3 ".into(),
            model: "".into(),
        }
    }

    fn with_peer() -> Connection {
        let conn = fixture();
        conn.execute_batch(
            "INSERT INTO test_config_table VALUES (3,8);
             INSERT INTO plc_table VALUES (8,'Peer','192.0.2.1:102',0,1,1,50,200);
             INSERT INTO plc_field_offset_table VALUES (8,'0.3','0.4','0.5','24',NULL,NULL,NULL);",
        )
        .unwrap();
        conn
    }

    fn ok() -> ResultValues {
        ResultValues {
            summary: PublishedResult {
                outcome: "ok",
                audio_data_id: Some("audio_3".into()),
                error_code: "0",
            },
            metrics: ResultMetrics {
                max_spl_db: AcousticPeak::Measured(65.0),
                ..ResultMetrics::default()
            },
        }
    }

    #[test]
    fn typed_shared_byte_and_strings_keep_unrelated_bytes_and_finish_last() {
        let profile = Profile::load(&fixture(), 2).unwrap();
        assert_eq!(profile.endpoint.port(), 102);
        let mut io = Memory::new();
        let protocol = profile.bind(&mut io, || false).unwrap();
        let sn = order().sn;
        io.bytes[5] = sn.len() as u8;
        io.bytes[6..6 + sn.len()].copy_from_slice(sn.as_bytes());
        assert_eq!(protocol.workorder(&mut io).unwrap(), order());
        io.bytes[0] |= 1;
        protocol.reset_start(&mut io).unwrap();
        let result = protocol.publish(&mut io, &order(), ok(), || false).unwrap();
        assert_eq!(result.outcome, "ok");
        assert_eq!(io.bytes[0], 0x86);
        assert_eq!(io.bytes[72], 24);
        assert_eq!(io.bytes[73], sn.len() as u8);
        assert_eq!(io.writes.first(), Some(&Operation::Bit(0, 0, false)));
        assert_eq!(io.writes.last(), Some(&Operation::Bit(0, 1, true)));
        assert!(io.writes.contains(&Operation::Bytes(61, vec![1, b'0'])));
    }

    #[test]
    fn changed_string_layout_or_early_new_request_cannot_commit_finish() {
        let profile = Profile::load(&fixture(), 2).unwrap();
        let mut io = Memory::new();
        let protocol = profile.bind(&mut io, || false).unwrap();
        io.bytes[72] = 2;
        assert!(protocol.publish(&mut io, &order(), ok(), || false).is_err());
        assert!(io.writes.is_empty());
        io.bytes[72] = 24;
        io.new_request_after_write = true;
        assert!(protocol.publish(&mut io, &order(), ok(), || false).is_err());
        assert_eq!(io.bytes[0] & 3, 1);
        assert!(!io.writes.contains(&Operation::Bit(0, 1, true)));
    }

    #[test]
    fn overlapping_resolved_string_is_rejected_and_unavailable_metric_is_an_error() {
        let conn = fixture();
        conn.execute(
            "UPDATE plc_field_offset_table SET res_loudness_offset='120'",
            [],
        )
        .unwrap();
        let profile = Profile::load(&conn, 2).unwrap();
        let mut io = Memory::new();
        io.bytes[4] = 90;
        assert!(profile.bind(&mut io, || false).is_err());
        assert!(io.writes.is_empty());
        io.bytes[4] = 16;
        let protocol = profile.bind(&mut io, || false).unwrap();
        let result = protocol.publish(&mut io, &order(), ok(), || false).unwrap();
        assert_eq!((result.outcome, result.error_code), ("error", "2"));
        assert!(!io
            .writes
            .iter()
            .any(|op| matches!(op, Operation::Bytes(120, _))));
        assert_eq!(io.writes.last(), Some(&Operation::Bit(0, 1, true)));

        let mut io = Memory::new();
        let protocol = profile.bind(&mut io, || false).unwrap();
        let mut values = ok();
        values.metrics.max_loudness_sone = AcousticPeak::Measured(2.75);
        let result = protocol
            .publish(&mut io, &order(), values, || false)
            .unwrap();
        assert_eq!((result.outcome, result.error_code), ("ok", "0"));
        assert!(io
            .writes
            .contains(&Operation::Bytes(120, 2.75_f32.to_be_bytes().to_vec())));
        assert_eq!(io.writes.last(), Some(&Operation::Bit(0, 1, true)));
    }

    #[test]
    fn steady_segment_failed_outputs_are_ng_not_equipment_errors() {
        let conn = fixture();
        conn.execute_batch(
            "ALTER TABLE plc_field_offset_table ADD COLUMN res_spl_offset TEXT;
            UPDATE plc_field_offset_table SET res_loudness_offset='120',res_spl_offset='124';",
        )
        .unwrap();
        let profile = Profile::load(&conn, 2).unwrap();
        for (other, expected) in [
            (None, ("ng", "0")),
            (Some(Some(72.0)), ("ng", "0")),
            (Some(None), ("error", "2")),
        ] {
            let mut io = Memory::new();
            let protocol = profile.bind(&mut io, || false).unwrap();
            let mut values = ok();
            values.summary.outcome = "ng";
            let peak = AcousticPeak::reduce(
                std::iter::once((None, true)).chain(other.map(|value| (value, false))),
            );
            values.metrics.max_loudness_sone = peak;
            values.metrics.max_spl_db = peak;
            let result = protocol
                .publish(&mut io, &order(), values, || false)
                .unwrap();
            assert_eq!((result.outcome, result.error_code), expected);
            if let Some(value) = match other {
                None => Some(-1.0_f32),
                Some(Some(value)) => Some(value as f32),
                _ => None,
            } {
                assert_eq!(io.bytes[120..124], value.to_be_bytes());
                assert_eq!(io.bytes[124..128], value.to_be_bytes());
            } else {
                assert!(!io
                    .writes
                    .iter()
                    .any(|write| matches!(write, Operation::Bytes(120 | 124, _))));
            }
            assert!(io.writes.contains(&Operation::Bit(0, 2, false)));
            assert_eq!(io.writes.last(), Some(&Operation::Bit(0, 1, true)));
        }
    }

    #[test]
    fn measured_stft_score_and_ai_score_use_their_own_real_addresses_before_finish() {
        let conn = fixture();
        conn.execute_batch(
            "ALTER TABLE plc_field_offset_table ADD COLUMN res_score_offset TEXT;
             ALTER TABLE plc_field_offset_table ADD COLUMN res_ai_score_offset TEXT;
             UPDATE plc_field_offset_table SET res_error_code_offset=NULL,
                 res_score_offset='120',res_ai_score_offset='124';",
        )
        .unwrap();
        let profile = Profile::load(&conn, 2).unwrap();
        let mut io = Memory::new();
        let protocol = profile.bind(&mut io, || false).unwrap();
        let mut values = ok();
        values.metrics.ai_score = Some(0.92);
        assert!(protocol
            .publish(&mut io, &order(), values, || false)
            .is_err());
        assert!(io.writes.is_empty());

        let mut values = ok();
        values.metrics.stft_score = StftScore::Measured(73.125);
        values.metrics.ai_score = Some(0.92);
        let result = protocol
            .publish(&mut io, &order(), values, || false)
            .unwrap();
        assert_eq!((result.outcome, result.error_code), ("ok", "0"));
        assert_eq!(io.bytes[120..124], 73.125_f32.to_be_bytes());
        assert_eq!(io.bytes[124..128], 0.92_f32.to_be_bytes());
        assert_eq!(io.writes.last(), Some(&Operation::Bit(0, 1, true)));

        let mut io = Memory::new();
        io.bytes[120..124].copy_from_slice(&73.125_f32.to_be_bytes());
        let protocol = profile.bind(&mut io, || false).unwrap();
        let mut values = ok();
        values.metrics.stft_score = StftScore::Disabled;
        values.metrics.ai_score = Some(0.92);
        let result = protocol
            .publish(&mut io, &order(), values, || false)
            .unwrap();
        assert_eq!((result.outcome, result.error_code), ("ok", "0"));
        assert_eq!(io.bytes[120..124], (-1.0_f32).to_be_bytes());
        assert_eq!(io.writes.last(), Some(&Operation::Bit(0, 1, true)));
    }

    #[test]
    fn profile_validation_still_allows_read_only_pairs_other_than_develop_speed() {
        let value_at = |field| match field {
            "rotation_speed_offset" => Some("2.0"),
            "current_value_offset" | "sn_code_offset" => Some("4.0"),
            _ => None,
        };
        EditorLayout::Legacy
            .validate_profile(value_at, None)
            .unwrap();
        EditorLayout::Develop(None)
            .validate_profile(
                |field| match field {
                    "rotation_speed_offset" => Some("30.0"),
                    _ => value_at(field),
                },
                None,
            )
            .unwrap();
    }

    #[test]
    fn peers_in_the_same_db_can_share_speed_unless_one_writes_its_bytes() {
        let layout = |start, finish| {
            develop_mappings(
                |field| match field {
                    "start_signal_offset" => Some(start),
                    "res_finish_signal_offset" => Some(finish),
                    "rotation_speed_offset" => Some("2.0"),
                    _ => None,
                },
                None,
                false,
            )
            .unwrap()
        };
        let own = layout("0.0", "0.1");
        let peer = layout("0.2", "0.3");
        check_peer_ranges(1, &own, 2, &peer).unwrap();

        let peer_writes_speed = layout("0.2", "5.7");
        let error = check_peer_ranges(1, &own, 2, &peer_writes_speed).unwrap_err();
        assert!(
            error.contains("rotation_speed_offset") && error.contains("res_finish_signal_offset"),
            "{error}"
        );
    }

    #[test]
    fn shared_db_allows_independent_bits_and_reads_each_shared_string_header_once() {
        let conn = with_peer();
        conn.execute(
            "UPDATE plc_field_offset_table SET sn_code_offset='4' WHERE plc_id=8",
            [],
        )
        .unwrap();
        let own = Profile::load(&conn, 2).unwrap();
        let peer = Profile::load(&conn, 3).unwrap();
        own.validate_static_peer(&peer).unwrap();
        let mut io = Memory::new();
        let protocol = own
            .bind_for_arm(&mut io, &[own.clone(), peer], || false)
            .unwrap();
        assert_eq!(io.reads, [(4, 2), (60, 2), (72, 2)]);
        io.bytes[0] = 0b1011_1001;
        protocol.verify_reset_layout(&mut io, || false).unwrap();
        protocol.reset_start(&mut io).unwrap();
        assert_eq!(io.reads.len(), 3);
        assert_eq!(io.bytes[0], 0b1011_1000);

        for conflicting in ["0.2", "4.7"] {
            conn.execute(
                "UPDATE plc_field_offset_table SET start_signal_offset=?1 WHERE plc_id=8",
                [conflicting],
            )
            .unwrap();
            // The second field hits the other profile's read-only header.
            // Give this peer an independent read so its own layout is valid.
            conn.execute(
                "UPDATE plc_field_offset_table SET sn_code_offset='24' WHERE plc_id=8",
                [],
            )
            .unwrap();
            assert!(own
                .validate_static_peer(&Profile::load(&conn, 3).unwrap())
                .is_err());
        }
    }

    #[test]
    fn other_plc_memory_domains_do_not_resolve_peer_headers() {
        let conn = with_peer();
        let own = Profile::load(&conn, 2).unwrap();
        let mut baseline = Profile::load(&conn, 3).unwrap();
        // The peer header at byte 24 is invalid in this fake DB.
        let mut io = Memory::new();
        assert!(own
            .bind_for_arm(&mut io, &[baseline.clone()], || false)
            .is_err());
        assert!(io.reads.contains(&(24, 2)));
        baseline.mappings[0].address = own.mappings[0].address;
        let other_domains = [
            Profile {
                db: 2,
                ..baseline.clone()
            },
            Profile {
                rack: 1,
                ..baseline.clone()
            },
            Profile {
                slot: 2,
                ..baseline.clone()
            },
            Profile {
                endpoint: "192.0.2.1:1102".parse().unwrap(),
                ..baseline.clone()
            },
            Profile {
                endpoint: "192.0.2.2:102".parse().unwrap(),
                ..baseline
            },
        ];
        for peer in other_domains {
            own.validate_static_peer(&peer).unwrap();
            let mut io = Memory::new();
            own.bind_for_arm(&mut io, &[peer], || false).unwrap();
            assert_eq!(io.reads, [(4, 2), (60, 2), (72, 2)]);
        }
    }

    #[test]
    fn exact_string_capacity_blocks_peer_overlap_and_later_start_bit_growth() {
        let conn = with_peer();
        conn.execute(
            "UPDATE plc_field_offset_table SET start_signal_offset='36.0' WHERE plc_id=7",
            [],
        )
        .unwrap();
        let own = Profile::load(&conn, 2).unwrap();
        let peer = Profile::load(&conn, 3).unwrap();
        own.validate_static_peer(&peer).unwrap();
        let mut io = Memory::new();
        io.bytes[24] = 11;
        let message = own
            .bind_for_arm(&mut io, &[peer.clone()], || false)
            .err()
            .unwrap();
        assert!(message.contains("sn_code_offset"));
        assert!(message.contains("start_signal_offset"));
        assert!(io.writes.is_empty());

        io.bytes[24] = 8;
        io.bytes[36] = 0b0000_0101;
        let protocol = own.bind_for_arm(&mut io, &[peer], || false).unwrap();
        io.bytes[24] = 10;
        protocol.verify_reset_layout(&mut io, || false).unwrap();
        io.bytes[25] = 11;
        assert!(protocol.verify_reset_layout(&mut io, || false).is_err());
        io.bytes[25] = 0;
        io.bytes[24] = 11;
        assert!(protocol.verify_reset_layout(&mut io, || false).is_err());
        assert!(io.writes.is_empty());
        io.bytes[24] = 10;
        assert!(protocol.verify_reset_layout(&mut io, || true).is_err());
        protocol.verify_reset_layout(&mut io, || false).unwrap();
        protocol.reset_start(&mut io).unwrap();
        assert_eq!(io.bytes[36], 0b0000_0100);
        assert_eq!(io.writes, [Operation::Bit(36, 0, false)]);
    }

    #[test]
    fn growing_peer_strings_prevent_result_writes_and_finish_commit() {
        let conn = with_peer();
        conn.execute(
            "UPDATE plc_field_offset_table SET res_finish_signal_offset='50.1' WHERE plc_id=7",
            [],
        )
        .unwrap();
        let own = Profile::load(&conn, 2).unwrap();
        let peer = Profile::load(&conn, 3).unwrap();
        let mut io = Memory::new();
        io.bytes[24] = 8;
        let protocol = own.bind_for_arm(&mut io, &[peer], || false).unwrap();

        io.bytes[24] = 40;
        assert!(protocol.publish(&mut io, &order(), ok(), || false).is_err());
        assert!(io.writes.is_empty());

        io.bytes[24] = 8;
        io.grow_string_after_write = Some((24, 55));
        assert!(protocol.publish(&mut io, &order(), ok(), || false).is_err());
        assert_eq!(io.writes, [Operation::Bytes(61, vec![1, b'0'])]);

        io.writes.clear();
        io.bytes[24] = 8;
        io.grow_string_after_write = Some((24, 25));
        assert!(protocol.publish(&mut io, &order(), ok(), || false).is_err());
        assert!(!io.writes.contains(&Operation::Bit(50, 1, true)));
        assert!(io
            .writes
            .iter()
            .any(|op| matches!(op, Operation::Bytes(73, _))));
    }
}
