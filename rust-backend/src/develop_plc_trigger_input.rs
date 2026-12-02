//! Read-only develop PLC trigger/workorder primitives.
//!
//! A plan comes from one configuration database read transaction. A polling
//! owner must keep exactly one S7 transport and one tracker per station. Poll
//! returns the host observation before any workorder I/O, so a future audio
//! owner can reserve the corresponding stream generation immediately. These
//! QPC/Instant observations are not a PLC physical-edge timestamp. Polling can
//! miss pulses and an S7 workorder assembled from separate reads is not an
//! atomic PLC snapshot. This module never resets a bit or writes a PLC DB.

use std::time::Instant;

use jingchen_backend::audio_generation::ActiveAudioGeneration;
use jingchen_backend::config_id_history::{is_generation, ConfigIdHistory};
use jingchen_backend::plc_trigger::{
    DetectedTrigger, Observation, PlcTriggerTracker, TriggerError, TriggerId,
};
use jingchen_backend::qpc_alignment::QpcClock;
use rusqlite::{types::ValueRef, Connection, Row, Transaction};

use crate::develop_plc_layout::{INPUT_MODEL_READ_BYTES, INPUT_SN_READ_BYTES, MAX_DB_BYTE};
use crate::plc_profile::{ConnectionSettings, DEFAULT_DB};
use crate::plc_transport::PlcTransport;

const SN_BYTES: usize = INPUT_SN_READ_BYTES as usize;
const MODEL_BYTES: usize = INPUT_MODEL_READ_BYTES as usize;
const MAX_OFFSET_BYTES: usize = 64;
const MAX_STATION_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BitAddress {
    byte: u32,
    bit: u8,
}

/// Immutable input routing facts, including the database's observed config
/// generation. A caller must separately protect against later config edits,
/// DB replacement and an old process which does not respect that protection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrozenPlcInput {
    pub(crate) config_id: i64,
    pub(crate) config_generation: Option<String>,
    pub(crate) plc_id: i64,
    pub(crate) station: String,
    pub(crate) settings: ConnectionSettings,
    pub(crate) connect_on_startup: bool,
    pub(crate) db: u16,
    start: BitAddress,
    sn: Option<u32>,
    model: Option<u32>,
    speed: Option<u32>,
    torque: crate::develop_torque::FrozenTorqueConfig,
}

impl FrozenPlcInput {
    /// Frozen input coordinates for validating a same-snapshot output map.
    pub(crate) fn start_bit(&self) -> (u32, u8) {
        (self.start.byte, self.start.bit)
    }

    /// SN STRING, model STRING and REAL speed offsets respectively.
    pub(crate) fn workorder_offsets(&self) -> (Option<u32>, Option<u32>, Option<u32>) {
        (self.sn, self.model, self.speed)
    }

    pub(crate) fn torque_offset(&self) -> Option<u32> {
        self.torque.offset.filter(|_| self.torque.enabled)
    }

    pub(crate) fn torque_configured(&self) -> bool {
        self.torque.is_configured()
    }

    /// `expected_generation=None` accepts the current observed generation;
    /// when supplied, the exact persisted generation must match. All rows and
    /// the generation witness are read under the same SQLite snapshot.
    pub(crate) fn load(
        conn: &Connection,
        config_id: i64,
        expected_generation: Option<&str>,
    ) -> Result<Self, String> {
        let tx = conn
            .unchecked_transaction()
            .map_err(|error| format!("无法建立 PLC 配置快照：{error}"))?;
        let plan = Self::load_in_transaction(&tx, config_id, expected_generation)?;
        tx.commit()
            .map_err(|error| format!("无法结束 PLC 配置快照：{error}"))?;
        Ok(plan)
    }

    /// Read under the caller's existing configuration transaction, so a
    /// multi-station plan can freeze every route and capture geometry against
    /// one common SQLite snapshot without a nested transaction.
    pub(crate) fn load_in_transaction(
        tx: &Transaction<'_>,
        config_id: i64,
        expected_generation: Option<&str>,
    ) -> Result<Self, String> {
        if config_id <= 0 || expected_generation.is_some_and(|value| !is_generation(value)) {
            return Err("配置编号或代数无效".into());
        }
        Self::read_on(tx, config_id, expected_generation)
    }

    fn read_on(
        conn: &Connection,
        config_id: i64,
        expected_generation: Option<&str>,
    ) -> Result<Self, String> {
        let config_generation = ConfigIdHistory::read(conn)?.generation(config_id)?;
        if expected_generation
            .is_some_and(|expected| config_generation.as_deref() != Some(expected))
        {
            return Err("配置代数已变化".into());
        }

        let plc_id = {
            let mut query = conn
                .prepare("SELECT config_id,plc_id FROM main.test_config_table WHERE config_id=?1 LIMIT 2")
                .map_err(db_error)?;
            let mut rows = query.query([config_id]).map_err(db_error)?;
            let row = rows.next().map_err(db_error)?.ok_or("所选配置不存在")?;
            if !matches!(row.get_ref(0).map_err(db_error)?, ValueRef::Integer(id) if id == config_id)
            {
                return Err("配置身份无效".into());
            }
            let plc_id = match row.get_ref(1).map_err(db_error)? {
                ValueRef::Integer(id) if id > 0 => id,
                _ => return Err("所选配置没有有效的 PLC 绑定".into()),
            };
            if rows.next().map_err(db_error)?.is_some() {
                return Err("配置身份重复".into());
            }
            plc_id
        };

        let (station, settings, db, connect_on_startup) = {
            let has_startup: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo('plc_table','main') WHERE name='plc_open_state' COLLATE NOCASE)",
                    [],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            let startup = if has_startup { "plc_open_state" } else { "NULL" };
            let mut query = conn
                .prepare(&format!(
                    "SELECT id,plc_name,plc_ip,plc_rack,plc_slot,plc_db_number,\
                 plc_poll_interval_ms,plc_reconnect_interval_ms,{startup} AS startup_flag \
                 FROM main.plc_table WHERE id=?1 LIMIT 2",
                ))
                .map_err(db_error)?;
            let mut rows = query.query([plc_id]).map_err(db_error)?;
            let row = rows.next().map_err(db_error)?.ok_or("绑定的 PLC 不存在")?;
            if !matches!(row.get_ref("id").map_err(db_error)?, ValueRef::Integer(id) if id == plc_id)
            {
                return Err("PLC 身份无效".into());
            }
            let station = optional_text(row, "plc_name", MAX_STATION_BYTES)?
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| format!("PLC {plc_id}"));
            // Validate the length and SQLite type before the common parser
            // examines the endpoint; do not materialize an unbounded value.
            let _ = optional_text(row, "plc_ip", 256)?;
            let settings = crate::plc_settings::read_link_settings(row)?;
            let db = match row.get_ref("plc_db_number").map_err(db_error)? {
                ValueRef::Null => DEFAULT_DB,
                ValueRef::Integer(db) => db,
                _ => return Err("PLC 数据块号无效".into()),
            };
            let db = u16::try_from(db).map_err(|_| "PLC 数据块号超出范围")?;
            let connect_on_startup = matches!(row.get_ref("startup_flag").map_err(db_error)?, ValueRef::Integer(1));
            if rows.next().map_err(db_error)?.is_some() {
                return Err("PLC 身份重复".into());
            }
            (station, settings, db, connect_on_startup)
        };

        let (start, sn, model, speed) = {
            let mut query = conn.prepare(
                "SELECT start_signal_offset,sn_code_offset,product_model_offset,rotation_speed_offset \
                 FROM main.plc_field_offset_table WHERE plc_id=?1 LIMIT 2",
            ).map_err(db_error)?;
            let mut rows = query.query([plc_id]).map_err(db_error)?;
            let row = rows
                .next()
                .map_err(db_error)?
                .ok_or("绑定的 PLC 缺少地址映射")?;
            let start = optional_text(row, "start_signal_offset", MAX_OFFSET_BYTES)?
                .and_then(|value| parse_bit(&value))
                .ok_or("PLC 开始位地址为空或无效")?;
            let sn = optional_offset(row, "sn_code_offset", SN_BYTES + 2)?;
            let model = optional_offset(row, "product_model_offset", MODEL_BYTES + 2)?;
            let speed = optional_offset(row, "rotation_speed_offset", 4)?;
            if rows.next().map_err(db_error)?.is_some() {
                return Err("PLC 地址映射重复".into());
            }
            (start, sn, model, speed)
        };

        let torque = crate::develop_torque::FrozenTorqueConfig::load(conn, plc_id)?;

        Ok(Self {
            config_id,
            config_generation,
            plc_id,
            station,
            settings,
            connect_on_startup,
            db,
            start,
            sn,
            model,
            speed,
            torque,
        })
    }
}

fn db_error(error: rusqlite::Error) -> String {
    format!("读取 PLC 配置失败：{error}")
}

fn optional_text(row: &Row<'_>, column: &str, max: usize) -> Result<Option<String>, String> {
    match row.get_ref(column).map_err(db_error)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) if bytes.len() <= max && !bytes.contains(&0) => {
            let text = std::str::from_utf8(bytes).map_err(|_| format!("{column} 不是有效文本"))?;
            Ok(Some(text.to_owned()))
        }
        _ => Err(format!("{column} 的类型或长度无效")),
    }
}

fn decimal(text: &str) -> Option<u32> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse::<u32>().ok())
        .flatten()
}

fn parse_bit(value: &str) -> Option<BitAddress> {
    let (byte, bit) = value.trim().split_once('.')?;
    let byte = decimal(byte)?;
    let bit = decimal(bit)?;
    (byte <= MAX_DB_BYTE && bit < 8).then_some(BitAddress {
        byte,
        bit: bit as u8,
    })
}

fn parse_byte(value: &str, width: usize) -> Option<u32> {
    let value = value.trim();
    let (byte, suffix) = value
        .split_once('.')
        .map_or((value, None), |(byte, suffix)| (byte, Some(suffix)));
    if suffix.is_some_and(|suffix| suffix.is_empty() || !suffix.bytes().all(|byte| byte == b'0')) {
        return None;
    }
    let byte = decimal(byte)?;
    let width = u32::try_from(width).ok()?;
    (width != 0 && byte.checked_add(width)? <= MAX_DB_BYTE + 1).then_some(byte)
}

fn optional_offset(row: &Row<'_>, column: &str, width: usize) -> Result<Option<u32>, String> {
    match optional_text(row, column, MAX_OFFSET_BYTES)? {
        None => Ok(None),
        Some(value) if value.is_empty() => Ok(None),
        Some(value) => parse_byte(&value, width)
            .map(Some)
            .ok_or_else(|| format!("PLC 字段 {column} 的字节地址无效或超出范围")),
    }
}

/// A successful poll binds one read-completion observation to the exact
/// frozen station. QPC and Instant are sampled consecutively, not atomically.
#[derive(Debug)]
pub(crate) struct StartObservation {
    pub(crate) level: bool,
    pub(crate) observed_at: Instant,
    pub(crate) observation: Observation,
}

/// When the clock fails after a successful read, retain its observed level and
/// local Instant; it cannot be promoted into a bound QPC trigger.
#[derive(Debug)]
pub(crate) enum PollFailure {
    Read(String),
    Clock {
        level: bool,
        observed_at: Instant,
        detail: String,
    },
    Tracker {
        level: bool,
        observed_at: Instant,
        error: TriggerError,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ObservedWorkorder {
    /// Preserve the exact observed event; a later edge may not replace it.
    pub(crate) trigger: DetectedTrigger,
    pub(crate) config_id: i64,
    pub(crate) plc_id: i64,
    /// None means no offset was configured; Some("") is a configured empty value.
    pub(crate) sn: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) rotation_speed: Option<f32>,
    pub(crate) torque: Option<f32>,
    pub(crate) torque_source: Option<String>,
    pub(crate) torque_status: Option<String>,
}

impl PartialEq for ObservedWorkorder {
    fn eq(&self, other: &Self) -> bool {
        self.trigger == other.trigger
            && self.config_id == other.config_id
            && self.plc_id == other.plc_id
            && self.sn == other.sn
            && self.model == other.model
            && self.rotation_speed.map(f32::to_bits) == other.rotation_speed.map(f32::to_bits)
            && self.torque.map(f32::to_bits) == other.torque.map(f32::to_bits)
            && self.torque_source == other.torque_source
            && self.torque_status == other.torque_status
    }
}

impl Eq for ObservedWorkorder {}

pub(crate) struct TriggerReader {
    plan: FrozenPlcInput,
    tracker: PlcTriggerTracker,
    // Bind the separately sampled Instant to the exact pending QPC event.
    // Callers cannot attach an Instant from a different poll to that event.
    detected_at: Option<(DetectedTrigger, Instant)>,
}

impl TriggerReader {
    /// The caller supplies a station-owner generation which must never be
    /// reused. Audio-generation publication belongs to the source owner.
    pub(crate) fn new(plan: FrozenPlcInput, station_generation: u64) -> Result<Self, TriggerError> {
        Ok(Self {
            plan,
            tracker: PlcTriggerTracker::new(station_generation)?,
            detected_at: None,
        })
    }

    pub(crate) fn plan(&self) -> &FrozenPlcInput {
        &self.plan
    }
    pub(crate) fn tracker(&self) -> &PlcTriggerTracker {
        &self.tracker
    }

    pub(crate) fn observed_at_for(&self, event: DetectedTrigger) -> Option<Instant> {
        self.detected_at
            .filter(|(detected, _)| *detected == event)
            .map(|(_, observed_at)| observed_at)
    }

    /// The supervising actor may record/resolve tracker states explicitly.
    /// This module itself never submits, acknowledges, resets or writes.
    pub(crate) fn tracker_mut(&mut self) -> &mut PlcTriggerTracker {
        &mut self.tracker
    }

    /// The station owner must call this for every closed/replaced transport,
    /// even when no read was attempted. The next successful level is a
    /// baseline, not an edge. A fresh TCP connection does not erase a pending
    /// trigger or the recorded observation gap.
    pub(crate) fn disconnected(&mut self) {
        self.tracker.disconnected();
    }

    /// Read only the start bit and immediately sample the host clocks. Return
    /// before reading the workorder or doing SQLite, disk or capture I/O.
    /// `io` must be the station owner's serialized transport connected to this
    /// plan's exact endpoint/rack/slot; the transport trait cannot prove that
    /// binding, and this primitive does not authorize swapping transports.
    pub(crate) fn poll_start(
        &mut self,
        io: &mut impl PlcTransport,
        audio: &ActiveAudioGeneration,
        clock: &QpcClock,
    ) -> Result<StartObservation, PollFailure> {
        let level = match read_start(io, &self.plan) {
            Ok(level) => level,
            Err(detail) => {
                self.tracker.disconnected();
                return Err(PollFailure::Read(detail));
            }
        };
        let bound = audio.stamp_plc_level(level, clock);
        let observed_at = Instant::now();
        let bound = match bound {
            Ok(bound) => bound,
            Err(error) => {
                self.tracker.disconnected();
                return Err(PollFailure::Clock {
                    level,
                    observed_at,
                    detail: error.to_string(),
                });
            }
        };
        let observation =
            self.tracker
                .observe_bound(bound)
                .map_err(|error| PollFailure::Tracker {
                    level,
                    observed_at,
                    error,
                })?;
        if let Observation::Detected(event) = observation {
            self.detected_at = Some((event, observed_at));
        }
        Ok(StartObservation {
            level,
            observed_at,
            observation,
        })
    }

    /// Read workorder fields only for the same still-pending observed trigger.
    /// The returned fields are observations, not proof of an atomic workorder
    /// or a held PLC request; the future production actor must enforce that
    /// handshake and must not infer a missing field from a later trigger.
    pub(crate) fn read_workorder(
        &mut self,
        io: &mut impl PlcTransport,
        trigger: TriggerId,
    ) -> Result<ObservedWorkorder, String> {
        let event = self
            .tracker
            .pending()
            .filter(|pending| pending.event.id == trigger)
            .map(|pending| pending.event)
            .ok_or("工单请求不属于当前已观察的 PLC 触发")?;
        if self.tracker.observation_gap().is_some() || self.tracker.fault().is_some() {
            return Err("PLC 观测间断或故障，工单需要核对".into());
        }
        let result = (|| {
            let sn = read_optional_string(io, self.plan.db, self.plan.sn, SN_BYTES, "SN")?;
            let model =
                read_optional_string(io, self.plan.db, self.plan.model, MODEL_BYTES, "型号")?;
            let rotation_speed = match self.plan.speed {
                None => None,
                Some(offset) => {
                    let data = read_exact(io, self.plan.db, offset, 4, "转速")?;
                    let value = f32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                    if !value.is_finite() {
                        return Err("PLC 转速数值无效".into());
                    }
                    Some(if value == 0.0 { 0.0 } else { value })
                }
            };
            let observed_torque = crate::develop_torque::resolve_torque(
                io,
                self.plan.db,
                &self.plan.torque,
                sn.as_deref(),
                model.as_deref(),
            )?;
            Ok(ObservedWorkorder {
                trigger: event,
                config_id: self.plan.config_id,
                plc_id: self.plan.plc_id,
                sn,
                model,
                rotation_speed,
                torque: observed_torque.value,
                torque_source: observed_torque.source,
                torque_status: observed_torque.status,
            })
        })();
        if result.is_err() {
            // A failed/short/malformed read must never retain a trusted edge
            // baseline. The detected trigger itself remains pending.
            self.tracker.disconnected();
        }
        result
    }
}

fn read_exact(
    io: &mut impl PlcTransport,
    db: u16,
    byte: u32,
    len: usize,
    name: &str,
) -> Result<Vec<u8>, String> {
    let bytes = io
        .read_bytes(db, byte, len)
        .map_err(|error| format!("读取 PLC {name} 失败：{error}"))?;
    if bytes.len() != len {
        return Err(format!("读取 PLC {name} 长度不足或不匹配"));
    }
    Ok(bytes)
}

fn read_start(io: &mut impl PlcTransport, plan: &FrozenPlcInput) -> Result<bool, String> {
    let bytes = read_exact(io, plan.db, plan.start.byte, 1, "开始位")?;
    Ok(bytes[0] & (1 << plan.start.bit) != 0)
}

fn read_optional_string(
    io: &mut impl PlcTransport,
    db: u16,
    byte: Option<u32>,
    body_limit: usize,
    name: &str,
) -> Result<Option<String>, String> {
    let Some(byte) = byte else { return Ok(None) };
    let data = read_exact(io, db, byte, body_limit + 2, name)?;
    let capacity = data[0] as usize;
    let length = data[1] as usize;
    if capacity == 0 || capacity > 254 || length > capacity || length > body_limit {
        return Err(format!("PLC {name} 的 S7 STRING 头或长度无效"));
    }
    let body = &data[2..2 + length];
    if !body.is_ascii() || body.contains(&0) {
        return Err(format!("PLC {name} 不是有效的 ASCII 文本"));
    }
    let text = std::str::from_utf8(body).expect("ASCII is valid UTF-8");
    Ok(Some(text.trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER, plc_id INTEGER);
             CREATE TABLE plc_table(id INTEGER, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                 plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER,
                 plc_reconnect_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER, start_signal_offset TEXT,
                 sn_code_offset TEXT, product_model_offset TEXT, rotation_speed_offset TEXT);
             INSERT INTO test_config_table VALUES(1,11),(2,12);
             INSERT INTO plc_table VALUES(11,'工位 A','127.0.0.1:1102',0,1,7,50,3000),
                 (12,'工位 B','127.0.0.1:1103',0,1,8,50,3000);
             INSERT INTO plc_field_offset_table VALUES(11,'0.2','8.0','40.0','90.0'),
                 (12,'1.0',NULL,NULL,NULL);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn startup_permission_is_an_exact_frozen_plc_field() {
        let conn = fixture();
        assert!(!FrozenPlcInput::load(&conn, 1, None).unwrap().connect_on_startup);
        conn.execute_batch("ALTER TABLE plc_table ADD COLUMN plc_open_state;
            UPDATE plc_table SET plc_open_state=1 WHERE id=11;
            UPDATE plc_table SET plc_open_state='1' WHERE id=12;").unwrap();
        let enabled = FrozenPlcInput::load(&conn, 1, None).unwrap();
        assert!(enabled.connect_on_startup);
        assert!(!FrozenPlcInput::load(&conn, 2, None).unwrap().connect_on_startup);

        conn.execute_batch("UPDATE plc_table SET plc_open_state=0 WHERE id=11;
            UPDATE plc_table SET plc_open_state=1.0 WHERE id=12;").unwrap();
        assert!(enabled.connect_on_startup);
        assert!(!FrozenPlcInput::load(&conn, 1, None).unwrap().connect_on_startup);
        assert!(!FrozenPlcInput::load(&conn, 2, None).unwrap().connect_on_startup);
    }

    struct Memory {
        bytes: Vec<u8>,
        reads: Vec<(u16, u32, usize)>,
        failed: Option<u32>,
        short: Option<u32>,
    }

    impl Memory {
        fn new() -> Self {
            Self {
                bytes: vec![0; 128],
                reads: Vec::new(),
                failed: None,
                short: None,
            }
        }

        fn level(&mut self, high: bool) {
            if high {
                self.bytes[0] |= 1 << 2;
            } else {
                self.bytes[0] &= !(1 << 2);
            }
        }
    }

    impl PlcTransport for Memory {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            self.reads.push((db, start, len));
            if self.failed == Some(start) {
                return Err("injected read error".into());
            }
            let end = (start as usize).checked_add(len).ok_or("read overflow")?;
            let bytes = self
                .bytes
                .get(start as usize..end)
                .ok_or("outside fake DB")?;
            Ok(if self.short == Some(start) {
                bytes[..bytes.len() - 1].to_vec()
            } else {
                bytes.to_vec()
            })
        }
        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
            panic!("a read-only trigger plan must never write")
        }
        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            panic!("a read-only trigger plan must never reset a bit")
        }
    }

    #[test]
    fn plan_freezes_exact_binding_and_rejects_malformed_or_duplicate_rows() {
        let conn = fixture();
        let before = conn.total_changes();
        let plan = FrozenPlcInput::load(&conn, 1, None).unwrap();
        assert_eq!(conn.total_changes(), before);
        assert_eq!(
            (
                plan.config_id,
                plan.config_generation.as_deref(),
                plan.plc_id,
                plan.db
            ),
            (1, None, 11, 7)
        );
        assert_eq!(plan.station, "工位 A");
        assert_eq!(
            (plan.start, plan.sn, plan.model, plan.speed),
            (BitAddress { byte: 0, bit: 2 }, Some(8), Some(40), Some(90))
        );
        conn.execute(
            "UPDATE test_config_table SET plc_id=12 WHERE config_id=1",
            [],
        )
        .unwrap();
        assert_eq!(plan.plc_id, 11);
        assert_eq!(FrozenPlcInput::load(&conn, 1, None).unwrap().plc_id, 12);
        assert!(FrozenPlcInput::load(&conn, 1, Some(&"a".repeat(32))).is_err());

        conn.execute(
            "UPDATE plc_field_offset_table SET start_signal_offset='1.8' WHERE plc_id=12",
            [],
        )
        .unwrap();
        assert!(FrozenPlcInput::load(&conn, 1, None).is_err());
        conn.execute(
            "UPDATE plc_field_offset_table SET start_signal_offset='1.0',sn_code_offset='4.1' WHERE plc_id=12",
            [],
        )
        .unwrap();
        assert!(FrozenPlcInput::load(&conn, 1, None).is_err());
        conn.execute(
            "UPDATE plc_field_offset_table SET sn_code_offset=NULL WHERE plc_id=12",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plc_field_offset_table VALUES(12,'1.0',NULL,NULL,NULL)",
            [],
        )
        .unwrap();
        assert!(FrozenPlcInput::load(&conn, 1, None).is_err());
    }

    #[test]
    fn speed_offset_must_fit_four_bytes() {
        let conn = fixture();
        for offset in 2_097_148..=2_097_151 {
            conn.execute(
                "UPDATE plc_field_offset_table SET rotation_speed_offset=?1 WHERE plc_id=12",
                [format!("{offset}.0")],
            )
            .unwrap();
            let plan = FrozenPlcInput::load(&conn, 2, None);
            if offset == 2_097_148 {
                assert_eq!(plan.unwrap().speed, Some(offset));
            } else {
                assert!(
                    plan.unwrap_err().contains("rotation_speed_offset"),
                    "{offset}"
                );
            }
        }
    }

    #[test]
    fn observed_edge_precedes_workorder_reads_and_keeps_audio_generation() {
        let mut reader =
            TriggerReader::new(FrozenPlcInput::load(&fixture(), 1, None).unwrap(), 7).unwrap();
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        audio.publish(NonZeroU64::new(44).unwrap()).unwrap();
        let mut io = Memory::new();
        io.level(true);
        assert_eq!(
            reader
                .poll_start(&mut io, &audio, &clock)
                .unwrap()
                .observation,
            Observation::Baseline
        );
        io.level(false);
        assert_eq!(
            reader
                .poll_start(&mut io, &audio, &clock)
                .unwrap()
                .observation,
            Observation::Unchanged
        );
        io.level(true);
        let before = Instant::now();
        let observed = reader.poll_start(&mut io, &audio, &clock).unwrap();
        assert!(
            observed.level
                && observed.observed_at >= before
                && observed.observed_at <= Instant::now()
        );
        let Observation::Detected(event) = observed.observation else {
            panic!("rising edge missing")
        };
        assert_eq!((event.id.generation, event.id.sequence), (7, 1));
        assert_eq!(event.audio_generation, NonZeroU64::new(44));
        assert_eq!(io.reads, vec![(7, 0, 1), (7, 0, 1), (7, 0, 1)]);

        io.bytes[8] = 15;
        io.bytes[9] = 6;
        io.bytes[10..16].copy_from_slice(b" SN-A ");
        io.bytes[40] = 36;
        io.bytes[41] = 4;
        io.bytes[42..46].copy_from_slice(b"M-01");
        io.bytes[90..94].copy_from_slice(&(-321.25_f32).to_be_bytes());
        assert_eq!(
            reader.read_workorder(&mut io, event.id).unwrap(),
            ObservedWorkorder {
                trigger: event,
                config_id: 1,
                plc_id: 11,
                sn: Some("SN-A".into()),
                model: Some("M-01".into()),
                rotation_speed: Some(-321.25),
                torque: None,
                torque_source: None,
                torque_status: None,
            }
        );
        assert_eq!(&io.reads[3..], &[(7, 8, 17), (7, 40, 38), (7, 90, 4)]);
        assert!(reader
            .read_workorder(
                &mut io,
                TriggerId {
                    generation: 7,
                    sequence: 99
                }
            )
            .is_err());
    }

    #[test]
    fn failed_and_short_reads_keep_pending_and_reconnect_baseline() {
        let mut reader =
            TriggerReader::new(FrozenPlcInput::load(&fixture(), 1, None).unwrap(), 2).unwrap();
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        let mut io = Memory::new();
        assert_eq!(
            reader
                .poll_start(&mut io, &audio, &clock)
                .unwrap()
                .observation,
            Observation::Baseline
        );
        io.level(true);
        let Observation::Detected(event) = reader
            .poll_start(&mut io, &audio, &clock)
            .unwrap()
            .observation
        else {
            panic!("edge missing")
        };
        assert_eq!(event.audio_generation, None);
        io.failed = Some(8);
        assert!(reader.read_workorder(&mut io, event.id).is_err());
        assert_eq!(reader.tracker().pending().unwrap().event.id, event.id);
        assert!(reader.tracker().observation_gap().is_some());
        io.failed = None;
        assert!(matches!(
            reader
                .poll_start(&mut io, &audio, &clock)
                .unwrap()
                .observation,
            Observation::Reconnected {
                level: true,
                released: None
            }
        ));
        io.short = Some(0);
        assert!(matches!(
            reader.poll_start(&mut io, &audio, &clock),
            Err(PollFailure::Read(_))
        ));
        assert_eq!(reader.tracker().pending().unwrap().event.id, event.id);
        io.short = None;
        assert!(matches!(
            reader
                .poll_start(&mut io, &audio, &clock)
                .unwrap()
                .observation,
            Observation::Reconnected {
                level: true,
                released: None
            }
        ));
    }

    #[test]
    fn malformed_s7_strings_and_short_reads_are_not_fabricated_as_empty() {
        let mut io = Memory::new();
        assert_eq!(
            read_optional_string(&mut io, 7, None, SN_BYTES, "SN").unwrap(),
            None
        );
        io.bytes[8] = 15;
        io.bytes[9] = 0;
        assert_eq!(
            read_optional_string(&mut io, 7, Some(8), SN_BYTES, "SN").unwrap(),
            Some(String::new())
        );
        io.bytes[9] = 16;
        assert!(read_optional_string(&mut io, 7, Some(8), SN_BYTES, "SN").is_err());
        io.bytes[9] = 1;
        io.bytes[10] = 0xff;
        assert!(read_optional_string(&mut io, 7, Some(8), SN_BYTES, "SN").is_err());
        io.bytes[10] = 0;
        assert!(read_optional_string(&mut io, 7, Some(8), SN_BYTES, "SN").is_err());
        io.short = Some(8);
        assert!(read_optional_string(&mut io, 7, Some(8), SN_BYTES, "SN").is_err());
    }

    #[test]
    fn absent_offsets_do_not_issue_workorder_reads() {
        let mut reader =
            TriggerReader::new(FrozenPlcInput::load(&fixture(), 2, None).unwrap(), 3).unwrap();
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        let mut io = Memory::new();
        reader.poll_start(&mut io, &audio, &clock).unwrap();
        io.bytes[1] = 1;
        let Observation::Detected(event) = reader
            .poll_start(&mut io, &audio, &clock)
            .unwrap()
            .observation
        else {
            panic!("edge missing")
        };
        assert_eq!(
            reader.read_workorder(&mut io, event.id).unwrap(),
            ObservedWorkorder {
                trigger: event,
                config_id: 2,
                plc_id: 12,
                sn: None,
                model: None,
                rotation_speed: None,
                torque: None,
                torque_source: None,
                torque_status: None,
            }
        );
        assert_eq!(io.reads, vec![(8, 1, 1), (8, 1, 1)]);
    }

    fn pending_speed_order() -> (TriggerReader, Memory, DetectedTrigger) {
        let mut reader =
            TriggerReader::new(FrozenPlcInput::load(&fixture(), 1, None).unwrap(), 4).unwrap();
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        let mut io = Memory::new();
        io.bytes[8] = 15;
        io.bytes[40] = 36;
        reader.poll_start(&mut io, &audio, &clock).unwrap();
        io.level(true);
        let Observation::Detected(event) = reader
            .poll_start(&mut io, &audio, &clock)
            .unwrap()
            .observation
        else {
            panic!("edge missing")
        };
        (reader, io, event)
    }

    #[test]
    fn speed_reads_preserve_fractions_and_normalize_negative_zero() {
        let (mut reader, mut io, event) = pending_speed_order();
        for (value, expected) in [(1500.5_f32, 1500.5_f32), (-0.0, 0.0)] {
            io.bytes[90..94].copy_from_slice(&value.to_be_bytes());
            let order = reader.read_workorder(&mut io, event.id).unwrap();
            assert_eq!(order.rotation_speed.map(f32::to_bits), Some(expected.to_bits()));
        }
    }

    #[test]
    fn nonfinite_speed_keeps_original_trigger_pending_and_invalidates_baseline() {
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let (mut reader, mut io, event) = pending_speed_order();
            io.bytes[90..94].copy_from_slice(&value.to_be_bytes());
            assert_eq!(
                reader.read_workorder(&mut io, event.id).unwrap_err(),
                "PLC 转速数值无效"
            );
            assert_eq!(reader.tracker().pending().unwrap().event, event);
            assert!(reader.tracker().observation_gap().is_some());
            assert_eq!(
                reader.poll_start(&mut io, &audio, &clock).unwrap().observation,
                Observation::Reconnected { level: true, released: None }
            );
        }
    }

    #[test]
    fn failed_and_short_four_byte_speed_reads_keep_original_trigger_pending() {
        for (failed, short, expected) in [
            (Some(90), None, "读取 PLC 转速 失败：injected read error"),
            (None, Some(90), "读取 PLC 转速 长度不足或不匹配"),
        ] {
            let (mut reader, mut io, event) = pending_speed_order();
            io.failed = failed;
            io.short = short;
            assert_eq!(reader.read_workorder(&mut io, event.id).unwrap_err(), expected);
            assert_eq!(io.reads.last(), Some(&(7, 90, 4)));
            assert_eq!(reader.tracker().pending().unwrap().event, event);
            assert!(reader.tracker().observation_gap().is_some());
        }
    }

    #[test]
    fn second_edge_is_retained_as_overflow_instead_of_overwriting_pending() {
        let mut reader =
            TriggerReader::new(FrozenPlcInput::load(&fixture(), 1, None).unwrap(), 2).unwrap();
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        let mut io = Memory::new();
        reader.poll_start(&mut io, &audio, &clock).unwrap();
        io.level(true);
        let Observation::Detected(first) = reader
            .poll_start(&mut io, &audio, &clock)
            .unwrap()
            .observation
        else {
            panic!("edge missing")
        };
        io.level(false);
        reader.poll_start(&mut io, &audio, &clock).unwrap();
        io.level(true);
        assert!(matches!(
            reader.poll_start(&mut io, &audio, &clock),
            Err(PollFailure::Tracker {
                error: TriggerError::PendingOverrun,
                ..
            })
        ));
        assert_eq!(reader.tracker().pending().unwrap().event.id, first.id);
        assert_eq!(reader.tracker().overflow().unwrap().id.sequence, 2);
    }
}
