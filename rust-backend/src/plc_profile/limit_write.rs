//! S7 data-block writes for the explicitly selected saved configuration.

use super::{
    develop_mappings, optional_column, overlaps, parse_address_fields, read_string_capacity,
    saved_offsets, Address, ConnectionSettings, Field, Mapping, DEFAULT_DB, DEFAULT_POLL_MS,
    DEFAULT_RACK, DEFAULT_RECONNECT_MS, DEFAULT_SLOT, MAX_STRING_CAPACITY,
};
use crate::develop_plc_layout::{
    contract_for_plc, installed_declarations, Declarations, TORQUE_FIELD,
};
use crate::plc_limit_values::LimitValues;
use crate::plc_transport::{PlcTransport, PlcWriteError};
use rusqlite::{Connection, Row};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

const MODEL_FIELD: &str = "res_product_model_offset";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LimitWriteOutcome {
    pub(crate) confirmed: Vec<&'static str>,
    pub(crate) status: LimitWriteStatus,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LimitWriteStatus {
    Written,
    NoWritableFields,
    Refused {
        field: Option<&'static str>,
        error: String,
    },
    Cancelled,
    Uncertain {
        field: &'static str,
        error: String,
    },
}

pub(crate) struct LimitWritePlan {
    pub(crate) plc_id: i64,
    pub(crate) connection: ConnectionSettings,
    fields: Vec<LimitField>,
    protected: Vec<ProtectedField>,
    protected_plc_ids: BTreeSet<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringSize {
    Live,
    Declared,
}

struct LimitField {
    mapping: Mapping,
    string_size: StringSize,
    encoded: Vec<u8>,
}

impl LimitField {
    fn write_byte(&self) -> u32 {
        match self.mapping.address {
            Address::Real { byte } => byte,
            // Keep the S7 STRING capacity byte and the unused tail intact.
            Address::Text { byte, .. } => byte + 1,
            _ => unreachable!("limits only write REAL or STRING"),
        }
    }

    fn refuse(&self, error: String) -> LimitWriteStatus {
        LimitWriteStatus::Refused {
            field: Some(self.mapping.name),
            error,
        }
    }
}

#[derive(Clone, Copy)]
struct ProtectedField {
    plc_id: i64,
    mapping: Mapping,
    string_size: StringSize,
}

impl LimitWritePlan {
    pub(crate) fn has_writable_fields(&self) -> bool {
        !self.fields.is_empty()
    }

    pub(crate) fn protects_plc(&self, id: i64) -> bool {
        self.protected_plc_ids.contains(&id)
    }

    pub(crate) fn load(conn: &Connection, values: LimitValues) -> Result<Self, String> {
        Self::load_layout(conn, values, None)
    }

    /// Freeze all shared-DB addresses against the same SQLite snapshot as the limits.
    pub(crate) fn load_develop(
        conn: &Connection,
        values: LimitValues,
        protocol_dir: Option<&Path>,
    ) -> Result<Self, String> {
        Self::load_layout(conn, values, Some(&installed_declarations(protocol_dir)?))
    }

    fn load_layout(
        conn: &Connection,
        values: LimitValues,
        declarations: Option<&Declarations>,
    ) -> Result<Self, String> {
        let plc_id = values.plc_id;
        let connection = load_connection(conn, plc_id)?;
        let (own, string_size) = load_mappings(conn, plc_id, declarations)?;
        let mut fields = Vec::new();
        for (name, value) in values.reals {
            let Some(&mapping) = own
                .iter()
                .find(|mapping| mapping.name == name && mapping.field == Field::Limit)
            else {
                continue;
            };
            if !value.is_finite() {
                return Err(format!("PLC 字段 {name} 的限值无效"));
            }
            fields.push(LimitField {
                mapping,
                string_size,
                encoded: value.to_be_bytes().to_vec(),
            });
        }
        if let Some(&mapping) = own.iter().find(|mapping| mapping.name == MODEL_FIELD) {
            let model = values.model.as_bytes();
            if !model.is_ascii()
                || model.contains(&0)
                || model.len() > usize::from(MAX_STRING_CAPACITY)
            {
                return Err("PLC 机种须为有效的 S7 STRING ASCII 文本".into());
            }
            let mut encoded = Vec::with_capacity(1 + model.len());
            encoded.push(model.len() as u8);
            encoded.extend_from_slice(model);
            fields.push(LimitField {
                mapping,
                string_size,
                encoded,
            });
        }

        let mut plan = Self {
            plc_id,
            connection,
            fields,
            protected: Vec::new(),
            protected_plc_ids: BTreeSet::from([plc_id]),
        };
        if declarations.is_some() || !plan.fields.is_empty() {
            plan.protect(plc_id, own, string_size)?;
            plan.protect_peers(conn, declarations)?;
        }
        Ok(plan)
    }

    /// Report only complete S7 field acknowledgments. Reads and writes each
    /// have a cancellation boundary, with no retry of a submitted field.
    pub(crate) fn publish(
        &self,
        io: &mut impl PlcTransport,
        cancelled: impl Fn() -> bool,
    ) -> LimitWriteOutcome {
        let mut confirmed = Vec::new();
        let status = self.publish_fields(io, &cancelled, &mut confirmed);
        LimitWriteOutcome { confirmed, status }
    }

    fn publish_fields(
        &self,
        io: &mut impl PlcTransport,
        cancelled: &impl Fn() -> bool,
        confirmed: &mut Vec<&'static str>,
    ) -> LimitWriteStatus {
        if cancelled() {
            return LimitWriteStatus::Cancelled;
        }
        if self.fields.is_empty() {
            return LimitWriteStatus::NoWritableFields;
        }

        // Read each relevant STRING header once before any mutation. A
        // later field rechecks the headers it can touch after earlier writes.
        let mut capacities = BTreeMap::new();
        let layouts: Result<Vec<_>, _> = self
            .fields
            .iter()
            .map(|field| self.validate_field(field, io, cancelled, &mut capacities))
            .collect();
        let layouts = match layouts {
            Ok(layouts) => layouts,
            Err(status) => return status,
        };

        for (index, (field, original)) in self.fields.iter().zip(layouts).enumerate() {
            if index != 0 {
                capacities.clear();
                match self.validate_field(field, io, cancelled, &mut capacities) {
                    Ok(now) if now == original => {}
                    Ok(_) => return field.refuse("PLC S7 STRING 容量在同步期间发生变化".into()),
                    Err(status) => return status,
                }
            }
            if cancelled() {
                return LimitWriteStatus::Cancelled;
            }
            match io.write_bytes_confirmed(self.connection.db, field.write_byte(), &field.encoded) {
                Ok(()) => confirmed.push(field.mapping.name),
                Err(PlcWriteError::Refused(error)) => return field.refuse(error),
                Err(PlcWriteError::Uncertain(error)) => {
                    return LimitWriteStatus::Uncertain {
                        field: field.mapping.name,
                        error,
                    }
                }
            }
        }
        LimitWriteStatus::Written
    }

    fn validate_field(
        &self,
        field: &LimitField,
        io: &mut impl PlcTransport,
        cancelled: &impl Fn() -> bool,
        capacities: &mut BTreeMap<u32, u8>,
    ) -> Result<Range<u64>, LimitWriteStatus> {
        let range = self.live_range(
            field,
            field.mapping,
            field.string_size,
            true,
            io,
            cancelled,
            capacities,
        )?;
        if let Address::Text { .. } = field.mapping.address {
            let capacity = (range.end - range.start) as usize / 8 - 2;
            if field.encoded.len() - 1 > capacity {
                return Err(field.refuse("PLC 机种字段的 S7 STRING 容量不足".into()));
            }
        }
        for protected in &self.protected {
            if protected.is_same_field(self.plc_id, field.mapping)
                || !overlaps(
                    &range,
                    &possible_bits(protected.mapping.address, protected.string_size),
                )
            {
                continue;
            }
            let other = self.live_range(
                field,
                protected.mapping,
                protected.string_size,
                false,
                io,
                cancelled,
                capacities,
            )?;
            if overlaps(&range, &other) {
                return Err(field.refuse(overlap_error(self.plc_id, field.mapping, *protected)));
            }
        }
        Ok(range)
    }

    fn live_range(
        &self,
        field: &LimitField,
        mapping: Mapping,
        size: StringSize,
        write_target: bool,
        io: &mut impl PlcTransport,
        cancelled: &impl Fn() -> bool,
        capacities: &mut BTreeMap<u32, u8>,
    ) -> Result<Range<u64>, LimitWriteStatus> {
        let Address::Text {
            byte,
            capacity: bound,
        } = mapping.address
        else {
            return Ok(mapping.address.bits());
        };
        if size == StringSize::Declared && !write_target {
            return Ok(mapping.address.bits());
        }
        let capacity = if let Some(&capacity) = capacities.get(&byte) {
            capacity
        } else {
            if cancelled() {
                return Err(LimitWriteStatus::Cancelled);
            }
            let capacity = read_string_capacity(io, self.connection.db, byte, mapping.name)
                .map_err(|error| field.refuse(error))?;
            capacities.insert(byte, capacity);
            capacity
        };
        if size == StringSize::Declared && capacity != bound {
            return Err(
                field.refuse("PLC res_product_model_offset STRING 容量与现场协议声明不符".into())
            );
        }
        Ok(Address::Text {
            byte,
            capacity: capacity.max(bound),
        }
        .bits())
    }

    fn protect(
        &mut self,
        plc_id: i64,
        mappings: Vec<Mapping>,
        string_size: StringSize,
    ) -> Result<(), String> {
        for mapping in mappings {
            let protected = ProtectedField {
                plc_id,
                mapping,
                string_size,
            };
            let mut relevant = false;
            for write in &self.fields {
                if protected.is_same_field(self.plc_id, write.mapping) {
                    continue;
                }
                if overlaps(&write.mapping.address.bits(), &mapping.address.bits()) {
                    return Err(overlap_error(self.plc_id, write.mapping, protected));
                }
                relevant |= overlaps(
                    &possible_bits(write.mapping.address, write.string_size),
                    &possible_bits(mapping.address, string_size),
                );
            }
            if relevant {
                self.protected.push(protected);
            }
        }
        Ok(())
    }

    fn protect_peers(
        &mut self,
        conn: &Connection,
        declarations: Option<&Declarations>,
    ) -> Result<(), String> {
        let mut statement = conn
            .prepare("SELECT * FROM main.plc_table WHERE id <> ?1 ORDER BY id")
            .map_err(db_error)?;
        let mut rows = statement.query([self.plc_id]).map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let host = row
                .get_ref("plc_ip")
                .map_err(db_error)?
                .as_str_or_null()
                .ok()
                .flatten()
                .unwrap_or("");
            if ConnectionSettings::parse_endpoint(host) != Some(self.connection.endpoint) {
                continue;
            }
            let peer = read_settings(row, false)?;
            if !peer.shares_database(&self.connection) {
                continue;
            }
            let id = row.get("id").map_err(db_error)?;
            self.protected_plc_ids.insert(id);
            let (mappings, string_size) = load_mappings(conn, id, declarations)?;
            self.protect(id, mappings, string_size)?;
        }
        Ok(())
    }
}

impl ProtectedField {
    fn is_same_field(self, plc_id: i64, target: Mapping) -> bool {
        self.plc_id == plc_id && self.mapping.name == target.name
    }
}

fn possible_bits(address: Address, size: StringSize) -> Range<u64> {
    match address {
        Address::Text { byte, .. } if size == StringSize::Live => Address::Text {
            byte,
            capacity: MAX_STRING_CAPACITY,
        }
        .bits(),
        _ => address.bits(),
    }
}

fn overlap_error(plc_id: i64, field: Mapping, other: ProtectedField) -> String {
    format!(
        "PLC {plc_id} 字段 {} 与 PLC {} 字段 {} 的地址重叠",
        field.name, other.plc_id, other.mapping.name
    )
}

fn db_error(error: impl std::fmt::Display) -> String {
    format!("无法读取 PLC 限值地址配置：{error}")
}

fn load_connection(conn: &Connection, plc_id: i64) -> Result<ConnectionSettings, String> {
    let mut statement = conn
        .prepare("SELECT * FROM main.plc_table WHERE id = ?1 LIMIT 2")
        .map_err(db_error)?;
    let mut rows = statement.query([plc_id]).map_err(db_error)?;
    let row = rows
        .next()
        .map_err(db_error)?
        .ok_or("所选配置未绑定本机 PLC")?;
    let settings = read_settings(row, true)?;
    if rows.next().map_err(db_error)?.is_some() {
        return Err("所选 PLC 工位不唯一".into());
    }
    Ok(settings)
}

fn read_settings(row: &Row<'_>, include_timers: bool) -> Result<ConnectionSettings, String> {
    let number = |name, default| {
        optional_column::<i64>(row, name)
            .map(|value| value.unwrap_or(default))
            .map_err(db_error)
    };
    let (poll, reconnect) = if include_timers {
        (
            number("plc_poll_interval_ms", DEFAULT_POLL_MS)?,
            number("plc_reconnect_interval_ms", DEFAULT_RECONNECT_MS)?,
        )
    } else {
        (DEFAULT_POLL_MS, DEFAULT_RECONNECT_MS)
    };
    let ip = row
        .get_ref("plc_ip")
        .map_err(db_error)?
        .as_str_or_null()
        .map_err(db_error)?
        .unwrap_or("");
    ConnectionSettings::parse(
        ip,
        number("plc_rack", DEFAULT_RACK)?,
        number("plc_slot", DEFAULT_SLOT)?,
        number("plc_db_number", DEFAULT_DB)?,
        poll,
        reconnect,
    )
}

fn load_mappings(
    conn: &Connection,
    plc_id: i64,
    declarations: Option<&Declarations>,
) -> Result<(Vec<Mapping>, StringSize), String> {
    let offsets = saved_offsets(conn, plc_id, declarations.is_some())?;
    let value_at = |name| offsets.get(name).map(String::as_str);
    let Some(declarations) = declarations else {
        return Ok((parse_address_fields(value_at)?, StringSize::Live));
    };
    let contract = contract_for_plc(conn, plc_id, declarations)?;
    let mut mappings = develop_mappings(value_at, contract, true)?;
    if let Some(byte) = crate::develop_torque::enabled_offset(conn, plc_id)? {
        mappings.push(Mapping {
            field: Field::Torque,
            name: TORQUE_FIELD,
            address: Address::Real { byte },
        });
    }
    let size = if contract.is_some() {
        StringSize::Declared
    } else {
        StringSize::Live
    };
    Ok((mappings, size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    const UP: &str = "res_spl_limit_up_offset";
    const DOWN: &str = "res_spl_limit_down_offset";

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE plc_table (id INTEGER PRIMARY KEY, plc_ip TEXT, plc_rack INTEGER, plc_slot INTEGER, plc_db_number INTEGER);
             CREATE TABLE plc_field_offset_table (plc_id INTEGER PRIMARY KEY, start_signal_offset TEXT,
                 res_finish_signal_offset TEXT, sn_code_offset TEXT, res_product_model_offset TEXT,
                 res_spl_limit_up_offset TEXT, res_spl_limit_down_offset TEXT);
             INSERT INTO plc_table VALUES (1, '127.0.0.1:102', 0, 1, 7);
             INSERT INTO plc_field_offset_table (plc_id) VALUES (1);").unwrap();
        conn
    }

    fn values() -> LimitValues {
        LimitValues {
            plc_id: 1,
            model: "M1".into(),
            reals: [
                (UP, 0.0),
                (DOWN, -1.0),
                ("res_loudness_limit_up_offset", 4.0),
                ("res_loudness_limit_down_offset", 1.0),
                ("res_vibrate_limit_up_offset", -1.0),
                ("res_vibrate_limit_down_offset", -1.0),
                ("res_ai_score_limit_down_offset", -1.0),
            ],
        }
    }

    #[derive(Clone, Copy)]
    enum Fail {
        Refused(usize),
        LostAck(usize),
    }

    struct Memory {
        data: [u8; 256],
        reads: Vec<(u32, usize)>,
        attempts: Vec<(u32, Vec<u8>)>,
        fail: Option<Fail>,
        after_first: Option<(usize, u8)>,
        cancel_after_write: Option<Rc<Cell<bool>>>,
    }

    impl Default for Memory {
        fn default() -> Self {
            Self {
                data: [0; 256],
                reads: Vec::new(),
                attempts: Vec::new(),
                fail: None,
                after_first: None,
                cancel_after_write: None,
            }
        }
    }

    impl PlcTransport for Memory {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            assert_eq!(db, 7);
            self.reads.push((start, len));
            Ok(self.data[start as usize..start as usize + len].to_vec())
        }

        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
            panic!("limits need a typed write acknowledgment")
        }

        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            panic!("limit writes must never touch handshake bits")
        }

        fn write_bytes_confirmed(
            &mut self,
            db: u16,
            start: u32,
            data: &[u8],
        ) -> Result<(), PlcWriteError> {
            assert_eq!(db, 7);
            let index = self.attempts.len();
            self.attempts.push((start, data.to_vec()));
            if matches!(self.fail, Some(Fail::Refused(n)) if n == index) {
                return Err(PlcWriteError::Refused("S7 negative ACK".into()));
            }
            self.data[start as usize..start as usize + data.len()].copy_from_slice(data);
            if matches!(self.fail, Some(Fail::LostAck(n)) if n == index) {
                return Err(PlcWriteError::Uncertain("S7 reply lost".into()));
            }
            if index == 0 {
                if let Some((byte, value)) = self.after_first {
                    self.data[byte] = value;
                }
                if let Some(cancel) = &self.cancel_after_write {
                    cancel.set(true);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn writes_real_then_string_without_handshake_and_preserves_adjacent_bytes() {
        let conn = fixture();
        conn.execute_batch(
            "UPDATE plc_field_offset_table SET res_spl_limit_up_offset='136.0',
            res_spl_limit_down_offset='140', res_product_model_offset='104' WHERE plc_id=1;",
        )
        .unwrap();
        let plan = LimitWritePlan::load(&conn, values()).unwrap();
        let mut io = Memory::default();
        io.data[0] = 0x91;
        io.data[104..110].copy_from_slice(&[8, 4, b'A', b'B', b'C', b'D']);
        let actual = plan.publish(&mut io, || false);
        assert_eq!(
            actual,
            LimitWriteOutcome {
                confirmed: vec![UP, DOWN, MODEL_FIELD],
                status: LimitWriteStatus::Written
            }
        );
        assert_eq!(
            io.attempts,
            vec![
                (136, 0.0_f32.to_be_bytes().to_vec()),
                (140, (-1.0_f32).to_be_bytes().to_vec()),
                (105, vec![2, b'M', b'1'])
            ]
        );
        assert_eq!(&io.data[104..110], &[8, 2, b'M', b'1', b'C', b'D']);
        assert_eq!(io.data[0], 0x91);
    }

    #[test]
    fn a_live_overlap_or_insufficient_model_capacity_refuses_the_entire_request() {
        let conn = fixture();
        conn.execute_batch("UPDATE plc_field_offset_table SET res_spl_limit_up_offset='136', res_product_model_offset='200' WHERE plc_id=1;
            INSERT INTO plc_table VALUES (2, '   127.0.0.1  ', 0, 1, 7);
            INSERT INTO plc_field_offset_table (plc_id,sn_code_offset) VALUES (2,'134');").unwrap();
        let plan = LimitWritePlan::load(&conn, values()).unwrap();
        let mut io = Memory::default();
        io.data[134] = 8;
        io.data[200] = 8;
        let outcome = plan.publish(&mut io, || false);
        assert!(matches!(
            outcome.status,
            LimitWriteStatus::Refused {
                field: Some(UP),
                ..
            }
        ));
        assert!(outcome.confirmed.is_empty() && io.attempts.is_empty());

        // A similarly mapped register in another DB does not reserve space.
        conn.execute_batch("UPDATE plc_table SET plc_db_number=8 WHERE id=2;")
            .unwrap();
        let plan = LimitWritePlan::load(&conn, values()).unwrap();
        let mut io = Memory::default();
        io.data[200] = 1;
        let outcome = plan.publish(&mut io, || false);
        assert!(matches!(
            outcome.status,
            LimitWriteStatus::Refused {
                field: Some(MODEL_FIELD),
                ..
            }
        ));
        assert_eq!(io.reads, vec![(200, 2)]);
        assert!(outcome.confirmed.is_empty() && io.attempts.is_empty());
    }

    #[test]
    fn collisions_between_two_limit_fields_or_with_a_bit_are_rejected_offline() {
        let conn = fixture();
        conn.execute_batch("UPDATE plc_field_offset_table SET res_spl_limit_up_offset='136', res_spl_limit_down_offset='138' WHERE plc_id=1;").unwrap();
        assert!(LimitWritePlan::load(&conn, values())
            .err()
            .unwrap()
            .contains(DOWN));
        conn.execute_batch("UPDATE plc_field_offset_table SET res_spl_limit_down_offset=NULL, start_signal_offset='138.2' WHERE plc_id=1;").unwrap();
        assert!(LimitWritePlan::load(&conn, values())
            .err()
            .unwrap()
            .contains("start_signal_offset"));
    }

    #[test]
    fn nack_and_lost_ack_preserve_only_the_confirmed_prefix_and_never_retry() {
        let conn = fixture();
        conn.execute_batch(
            "UPDATE plc_field_offset_table SET res_spl_limit_up_offset='136',
            res_spl_limit_down_offset='140', res_product_model_offset='104' WHERE plc_id=1;",
        )
        .unwrap();
        let plan = LimitWritePlan::load(&conn, values()).unwrap();
        for fail in [Fail::Refused(1), Fail::LostAck(1)] {
            let mut io = Memory {
                fail: Some(fail),
                ..Memory::default()
            };
            io.data[104] = 8;
            let outcome = plan.publish(&mut io, || false);
            assert_eq!(outcome.confirmed, vec![UP]);
            match fail {
                Fail::Refused(_) => assert!(matches!(
                    outcome.status,
                    LimitWriteStatus::Refused {
                        field: Some(DOWN),
                        ..
                    }
                )),
                Fail::LostAck(_) => assert!(matches!(
                    outcome.status,
                    LimitWriteStatus::Uncertain { field: DOWN, .. }
                )),
            }
            assert_eq!(io.attempts.len(), 2);
            assert_eq!(io.data[105], 0);
        }
    }

    #[test]
    fn changed_native_string_and_cancellation_stop_after_the_acknowledged_field() {
        let conn = fixture();
        conn.execute_batch(
            "UPDATE plc_field_offset_table SET res_spl_limit_up_offset='136',
            res_spl_limit_down_offset='152', sn_code_offset='144' WHERE plc_id=1;",
        )
        .unwrap();
        let plan = LimitWritePlan::load(&conn, values()).unwrap();
        let mut io = Memory {
            after_first: Some((144, 20)),
            ..Memory::default()
        };
        io.data[144] = 4;
        let outcome = plan.publish(&mut io, || false);
        assert_eq!(outcome.confirmed, vec![UP]);
        assert!(matches!(
            outcome.status,
            LimitWriteStatus::Refused {
                field: Some(DOWN),
                ..
            }
        ));
        assert_eq!(io.attempts.len(), 1);

        let cancelled = Rc::new(Cell::new(false));
        let mut io = Memory {
            cancel_after_write: Some(cancelled.clone()),
            ..Memory::default()
        };
        io.data[144] = 4;
        let outcome = plan.publish(&mut io, || cancelled.get());
        assert_eq!(
            outcome,
            LimitWriteOutcome {
                confirmed: vec![UP],
                status: LimitWriteStatus::Cancelled
            }
        );
        assert_eq!(io.attempts.len(), 1);
    }

    #[test]
    fn missing_limit_offsets_do_not_perform_db_io() {
        let conn = fixture();
        let mut io = Memory::default();
        let plan = LimitWritePlan::load(&conn, values()).unwrap();
        assert_eq!(
            plan.publish(&mut io, || false).status,
            LimitWriteStatus::NoWritableFields
        );
        assert!(io.attempts.is_empty() && io.reads.is_empty());
    }
}
