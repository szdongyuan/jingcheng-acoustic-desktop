//! Frozen develop PLC output layout and deterministic, read-only encoding.
//!
//! This module never writes a PLC. Its declared contract is an in-memory
//! assertion by the caller, not evidence that an actual PLC program uses it.
//! The station owner must independently verify the endpoint, negotiated
//! protocol, current STRING headers, handshake semantics, and its durable
//! write-intent/unknown-outcome rules before sending any resulting operation.

use std::num::NonZeroU16;
use std::ops::Range;

use rusqlite::{types::ValueRef, Row, Transaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::develop_plc_trigger_input::FrozenPlcInput;
use crate::plc_transport::PlcTransport;

use crate::develop_plc_layout::{
    check_torque_overlap, fits_db, overlaps, start_bit_range, torque_range, INPUT_MODEL_READ_BYTES,
    INPUT_SN_READ_BYTES, MAX_DB_BYTE, OUTPUT_SN_NEEDS_INPUT,
};
pub(crate) use crate::develop_plc_layout::{DeclaredOutputContract, ErrorEncoding};

const MAX_OFFSET_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Field {
    Start,
    Current,
    Speed,
    InputSn,
    InputModel,
    Testing,
    Finish,
    Error,
    OutputSn,
    Result,
    Score,
    Spl,
    Loudness,
    Vibration,
    AiScore,
    OutputModel,
    SplLimitUp,
    SplLimitDown,
    LoudnessLimitUp,
    LoudnessLimitDown,
    VibrationLimitUp,
    VibrationLimitDown,
    AiScoreLimitDown,
}

impl Field {
    fn is_input_string(self) -> bool {
        matches!(self, Self::InputSn | Self::InputModel)
    }

    // Explicit, permanent identifiers in the v1 canonical layout encoding.
    fn layout_tag(self) -> u8 {
        match self {
            Self::Start => 1,
            Self::Current => 2,
            Self::Speed => 3,
            Self::InputSn => 4,
            Self::InputModel => 5,
            Self::Testing => 6,
            Self::Finish => 7,
            Self::Error => 8,
            Self::OutputSn => 9,
            Self::Result => 10,
            Self::Score => 11,
            Self::Spl => 12,
            Self::Loudness => 13,
            Self::Vibration => 14,
            Self::AiScore => 15,
            Self::OutputModel => 16,
            Self::SplLimitUp => 17,
            Self::SplLimitDown => 18,
            Self::LoudnessLimitUp => 19,
            Self::LoudnessLimitDown => 20,
            Self::VibrationLimitUp => 21,
            Self::VibrationLimitDown => 22,
            Self::AiScoreLimitDown => 23,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Address {
    Bit { byte: u32, bit: u8 },
    Int16 { byte: u32 },
    Real32 { byte: u32 },
    String { byte: u32, capacity: u8 },
}

impl Address {
    fn bits(self) -> Range<u64> {
        let (byte, bit, width) = match self {
            Self::Bit { byte, bit } => (byte, bit, 1),
            Self::Int16 { byte } => (byte, 0, 16),
            Self::Real32 { byte } => (byte, 0, 32),
            Self::String { byte, capacity } => (byte, 0, (u64::from(capacity) + 2) * 8),
        };
        start_bit_range(byte, bit, width)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mapping {
    field: Field,
    address: Address,
}

/// A caller may persist this expected header along with the frozen contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StringHeader {
    pub(crate) field: Field,
    pub(crate) db: u16,
    pub(crate) byte: u32,
    pub(crate) capacity: u8,
}

#[derive(Debug)]
pub(crate) enum StringHeaderError {
    Transport(String),
    Layout(String),
}

impl StringHeaderError {
    fn into_detail(self) -> String {
        match self {
            Self::Transport(detail) | Self::Layout(detail) => detail,
        }
    }
}

/// An expected read-only bit observation. Separate reads do not make a PLC
/// cycle atomic or establish that an external writer could not intervene.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpectedBit {
    pub(crate) field: Field,
    pub(crate) db: u16,
    pub(crate) byte: u32,
    pub(crate) bit: u8,
    pub(crate) value: bool,
}

/// Bytes are already in S7 big-endian form. A String operation updates the
/// length byte and body at `header_byte + 1`; the max/capacity byte is not
/// overwritten. A deserialized operation is untrusted: the future sender
/// must compare it with the exact regenerated frozen plan and durable intent,
/// and must never execute it without a separate write permit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum S7Write {
    Bit {
        field: Field,
        db: u16,
        byte: u32,
        bit: u8,
        value: bool,
    },
    Int16 {
        field: Field,
        db: u16,
        byte: u32,
        big_endian: [u8; 2],
    },
    Real32 {
        field: Field,
        db: u16,
        byte: u32,
        big_endian: [u8; 4],
    },
    String {
        field: Field,
        db: u16,
        header_byte: u32,
        capacity: u8,
        length_and_body: Vec<u8>,
    },
}

/// Error codes are nonzero and must fit the signed S7 INT range. A caller
/// cannot produce a true result bit together with an error verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Pass,
    Fail,
    Error(NonZeroU16),
}

/// A configured output requires an actual value. Missing/invalid values are
/// errors even for an abnormal result; this module never fabricates zeroes.
#[derive(Default, Clone, Debug)]
pub(crate) struct OutputValues {
    pub(crate) sn: Option<String>,
    pub(crate) score: Option<f64>,
    pub(crate) spl: crate::plc_profile::AcousticPeak,
    pub(crate) loudness: crate::plc_profile::AcousticPeak,
    pub(crate) vibration: Option<f64>,
    pub(crate) ai_score: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrozenPlcOutput {
    station: FrozenPlcInput,
    contract: DeclaredOutputContract,
    mappings: Vec<Mapping>,
    headers: Vec<StringHeader>,
}

impl FrozenPlcOutput {
    /// `station` must have been loaded from this same caller-owned config
    /// transaction. The transaction does not prove later PLC layout stability.
    pub(crate) fn load_in_transaction(
        tx: &Transaction<'_>,
        station: &FrozenPlcInput,
        contract: DeclaredOutputContract,
    ) -> Result<Self, String> {
        let mut mappings = Vec::new();
        let (start_byte, start_bit) = station.start_bit();
        mappings.push(Mapping {
            field: Field::Start,
            address: Address::Bit {
                byte: start_byte,
                bit: start_bit,
            },
        });
        let mut query = tx.prepare(
            "SELECT current_value_offset,res_testing_signal_offset,res_finish_signal_offset,\
             res_error_code_offset,res_sn_code_offset,res_result_offset,res_score_offset,res_spl_offset,\
             res_loudness_offset,res_vibrate_data_offset,res_ai_score_offset,res_product_model_offset,\
             res_spl_limit_up_offset,res_spl_limit_down_offset,res_loudness_limit_up_offset,\
             res_loudness_limit_down_offset,res_vibrate_limit_up_offset,res_vibrate_limit_down_offset,\
             res_ai_score_limit_down_offset FROM main.plc_field_offset_table WHERE plc_id=?1 LIMIT 2",
        ).map_err(db_error)?;
        let mut rows = query.query([station.plc_id]).map_err(db_error)?;
        let row = rows
            .next()
            .map_err(db_error)?
            .ok_or("PLC 缺少输出地址映射")?;
        let (sn, model, speed) = station.workorder_offsets();
        let output_sn = offset(row, "res_sn_code_offset")?;
        if (output_sn.is_some() || contract.output_sn_capacity.is_some()) && sn.is_none() {
            return Err(OUTPUT_SN_NEEDS_INPUT.into());
        }
        add_declared_string(
            &mut mappings,
            Field::InputSn,
            sn,
            contract.input_sn_capacity,
            INPUT_SN_READ_BYTES,
        )?;
        add_declared_string(
            &mut mappings,
            Field::InputModel,
            model,
            contract.input_model_capacity,
            INPUT_MODEL_READ_BYTES,
        )?;
        if let Some(byte) = speed {
            mappings.push(Mapping {
                field: Field::Speed,
                address: Address::Real32 { byte },
            });
        }

        add_optional_real(&mut mappings, row, "current_value_offset", Field::Current)?;
        for (column, field) in [
            ("res_testing_signal_offset", Field::Testing),
            ("res_finish_signal_offset", Field::Finish),
            ("res_result_offset", Field::Result),
        ] {
            let text = offset(row, column)?.ok_or_else(|| format!("PLC 缺少必需字段 {column}"))?;
            let (byte, bit) =
                parse_bit(&text).ok_or_else(|| format!("PLC 字段 {column} 的位地址无效"))?;
            mappings.push(Mapping {
                field,
                address: Address::Bit { byte, bit },
            });
        }
        let error = offset(row, "res_error_code_offset")?.ok_or("PLC 缺少必需错误码地址")?;
        let error_byte = parse_byte(&error).ok_or("PLC 错误码字节地址无效")?;
        let error_address = match contract.error_encoding {
            ErrorEncoding::Int16 => Address::Int16 { byte: error_byte },
            ErrorEncoding::S7String { capacity } => {
                valid_capacity(capacity, 1, "错误码")?;
                Address::String {
                    byte: error_byte,
                    capacity,
                }
            }
        };
        mappings.push(Mapping {
            field: Field::Error,
            address: error_address,
        });

        let output_sn = output_sn
            .as_deref()
            .map(|text| parse_byte(text).ok_or("PLC 返回 SN 字节地址无效"))
            .transpose()?;
        let output_model = offset(row, "res_product_model_offset")?
            .map(|text| parse_byte(&text).ok_or("PLC 返回型号字节地址无效"))
            .transpose()?;
        add_declared_string(
            &mut mappings,
            Field::OutputSn,
            output_sn,
            contract.output_sn_capacity,
            INPUT_SN_READ_BYTES,
        )?;
        add_declared_string(
            &mut mappings,
            Field::OutputModel,
            output_model,
            contract.output_model_capacity,
            1,
        )?;

        for (column, field) in [
            ("res_score_offset", Field::Score),
            ("res_spl_offset", Field::Spl),
            ("res_loudness_offset", Field::Loudness),
            ("res_vibrate_data_offset", Field::Vibration),
            ("res_ai_score_offset", Field::AiScore),
            ("res_spl_limit_up_offset", Field::SplLimitUp),
            ("res_spl_limit_down_offset", Field::SplLimitDown),
            ("res_loudness_limit_up_offset", Field::LoudnessLimitUp),
            ("res_loudness_limit_down_offset", Field::LoudnessLimitDown),
            ("res_vibrate_limit_up_offset", Field::VibrationLimitUp),
            ("res_vibrate_limit_down_offset", Field::VibrationLimitDown),
            ("res_ai_score_limit_down_offset", Field::AiScoreLimitDown),
        ] {
            add_optional_real(&mut mappings, row, column, field)?;
        }
        if rows.next().map_err(db_error)?.is_some() {
            return Err("PLC 输出地址映射重复".into());
        }
        validate_ranges(&mappings)?;
        // Torque does not participate in the commissioned layout digest.
        if let Some(byte) = station.torque_offset() {
            check_torque_overlap(
                byte,
                mappings
                    .iter()
                    .map(|mapping| (format!("{:?}", mapping.field), mapping.address.bits())),
            )?;
        }
        let headers = mappings
            .iter()
            .filter_map(|mapping| match mapping.address {
                Address::String { byte, capacity } => Some(StringHeader {
                    field: mapping.field,
                    db: station.db,
                    byte,
                    capacity,
                }),
                _ => None,
            })
            .collect();
        Ok(Self {
            station: station.clone(),
            contract,
            mappings,
            headers,
        })
    }

    pub(crate) fn station(&self) -> &FrozenPlcInput {
        &self.station
    }
    pub(crate) fn contract(&self) -> DeclaredOutputContract {
        self.contract
    }
    pub(crate) fn string_headers(&self) -> &[StringHeader] {
        &self.headers
    }

    /// Versioned, deterministic binary identity for the complete declared
    /// input/output layout. No machine-dependent Hash/Debug formatting or
    /// JSON number conversion is involved. The protocol revision is tracked
    /// separately by the station selection/effect journal.
    pub(crate) fn canonical_layout(&self) -> Vec<u8> {
        let mut output = b"jingchen/develop-plc/output-layout/v1\0".to_vec();
        output.extend_from_slice(&self.station.config_id.to_be_bytes());
        output.extend_from_slice(&self.station.plc_id.to_be_bytes());
        match &self.station.config_generation {
            None => output.push(0),
            Some(generation) => {
                output.push(1);
                output.extend_from_slice(&(generation.len() as u64).to_be_bytes());
                output.extend_from_slice(generation.as_bytes());
            }
        }
        let settings = &self.station.settings;
        output.extend_from_slice(&settings.endpoint.ip().octets());
        output.extend_from_slice(&settings.endpoint.port().to_be_bytes());
        output.extend_from_slice(&[settings.rack, settings.slot]);
        output.extend_from_slice(&self.station.db.to_be_bytes());
        output.extend_from_slice(&[INPUT_SN_READ_BYTES, INPUT_MODEL_READ_BYTES]);
        match self.contract.error_encoding {
            ErrorEncoding::Int16 => output.extend_from_slice(&[1, 0]),
            ErrorEncoding::S7String { capacity } => output.extend_from_slice(&[2, capacity]),
        }
        for value in [
            self.contract.input_sn_capacity,
            self.contract.input_model_capacity,
            self.contract.output_sn_capacity,
            self.contract.output_model_capacity,
        ] {
            match value {
                None => output.extend_from_slice(&[0, 0]),
                Some(capacity) => output.extend_from_slice(&[1, capacity]),
            }
        }
        let mut mappings = self.mappings.clone();
        mappings.sort_by_key(|mapping| mapping.field.layout_tag());
        output.extend_from_slice(&(mappings.len() as u16).to_be_bytes());
        for mapping in mappings {
            output.push(mapping.field.layout_tag());
            match mapping.address {
                Address::Bit { byte, bit } => {
                    output.push(1);
                    output.extend_from_slice(&byte.to_be_bytes());
                    output.push(bit);
                }
                Address::Int16 { byte } => {
                    output.push(2);
                    output.extend_from_slice(&byte.to_be_bytes());
                    output.push(0);
                }
                Address::Real32 { byte } => {
                    output.push(3);
                    output.extend_from_slice(&byte.to_be_bytes());
                    output.push(0);
                }
                Address::String { byte, capacity } => {
                    output.push(4);
                    output.extend_from_slice(&byte.to_be_bytes());
                    output.push(capacity);
                }
            }
        }
        output
    }

    /// Matches develop_plc_feedback::fingerprint_layout(canonical_layout()).
    /// This is a content identity, not proof that the PLC uses this layout.
    pub(crate) fn layout_fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"jingchen/develop-plc/feedback-layout/v1\0");
        hash.update(self.canonical_layout());
        hash.finalize().into()
    }

    /// Check live input spans before operations that do not use output STRINGs.
    pub(crate) fn check_input_string_headers(&self, io: &mut impl PlcTransport) -> Result<(), String> {
        self.check_input_string_headers_typed(io).map_err(StringHeaderError::into_detail)
    }

    pub(crate) fn check_input_string_headers_typed(
        &self,
        io: &mut impl PlcTransport,
    ) -> Result<(), StringHeaderError> {
        self.headers.iter().filter(|header| header.field.is_input_string())
            .try_for_each(|header| self.check_string_header_entry(io, header))
    }

    /// Read-only check against the same serialized station transport. It does
    /// not lock the PLC program: a later header change is still possible.
    pub(crate) fn check_string_headers(&self, io: &mut impl PlcTransport) -> Result<(), String> {
        self.headers.iter().try_for_each(|header| self.check_string_header_entry(io, header))
            .map_err(StringHeaderError::into_detail)
    }

    fn check_string_header_entry(
        &self,
        io: &mut impl PlcTransport,
        header: &StringHeader,
    ) -> Result<(), StringHeaderError> {
        check_mapped_string_header(io, header, &self.mappings, self.station.torque_offset())
    }

    /// First independent operation, conventionally sent once after admission.
    pub(crate) fn testing_start(&self) -> S7Write {
        self.bit_write(Field::Testing, true)
            .expect("required testing bit")
    }

    /// Exact ordered operations only; the effect journal and live station
    /// owner must authorize them and preserve unknown outcomes separately.
    pub(crate) fn reset_writes(&self) -> [S7Write; 2] {
        [
            self.bit_write(Field::Testing, true)
                .expect("required testing bit"),
            self.bit_write(Field::Start, false)
                .expect("required start bit"),
        ]
    }

    pub(crate) fn expected_before_reset(&self) -> [ExpectedBit; 2] {
        [
            self.expected_bit(Field::Start, true),
            self.expected_bit(Field::Finish, false),
        ]
    }

    pub(crate) fn expected_after_reset(&self) -> [ExpectedBit; 3] {
        [
            self.expected_bit(Field::Start, false),
            self.expected_bit(Field::Testing, true),
            self.expected_bit(Field::Finish, false),
        ]
    }

    pub(crate) fn expected_after_completion(&self) -> [ExpectedBit; 2] {
        [
            self.expected_bit(Field::Finish, true),
            self.expected_bit(Field::Testing, false),
        ]
    }

    /// Original develop order: error, optional SN, result, each configured
    /// metric, finish=true, then testing=false. The caller must durably stage
    /// the exact sequence and handle partial/unknown writes independently.
    pub(crate) fn completion(
        &self,
        verdict: Verdict,
        values: &OutputValues,
    ) -> Result<Vec<S7Write>, String> {
        let code: i16 = match verdict {
            Verdict::Pass | Verdict::Fail => 0,
            Verdict::Error(value) => {
                i16::try_from(value.get()).map_err(|_| "PLC 异常码超出 INT 范围")?
            }
        };
        let error = self.find(Field::Error).ok_or("PLC 错误码地址缺失")?;
        let mut writes = Vec::with_capacity(10);
        writes.push(match error {
            Address::Int16 { byte } => S7Write::Int16 {
                field: Field::Error,
                db: self.station.db,
                byte,
                big_endian: code.to_be_bytes(),
            },
            Address::String { byte, capacity } => string_write(
                Field::Error,
                self.station.db,
                byte,
                capacity,
                &code.to_string(),
            )?,
            _ => return Err("PLC 错误码编码无效".into()),
        });
        if let Some(Address::String { byte, capacity }) = self.find(Field::OutputSn) {
            let sn = values
                .sn
                .as_deref()
                .ok_or("PLC 返回 SN 已配置但本次工单没有 SN")?;
            writes.push(string_write(
                Field::OutputSn,
                self.station.db,
                byte,
                capacity,
                sn,
            )?);
        }
        writes.push(
            self.bit_write(Field::Result, verdict == Verdict::Pass)
                .ok_or("PLC 结果位缺失")?,
        );
        let peak = |value: crate::plc_profile::AcousticPeak| {
            value.register_value(verdict == Verdict::Fail)
        };
        for (field, value) in [
            (Field::Score, values.score),
            (Field::Spl, peak(values.spl)),
            (Field::Loudness, peak(values.loudness)),
            (Field::Vibration, values.vibration),
            (Field::AiScore, values.ai_score),
        ] {
            if let Some(Address::Real32 { byte }) = self.find(field) {
                let value =
                    value.ok_or_else(|| format!("PLC {:?} 已配置但本次指标不可用", field))?;
                let real = value as f32;
                if !value.is_finite() || !real.is_finite() || (value != 0.0 && real == 0.0) {
                    return Err(format!("PLC {:?} 无法安全表示为 REAL", field));
                }
                writes.push(S7Write::Real32 {
                    field,
                    db: self.station.db,
                    byte,
                    big_endian: real.to_be_bytes(),
                });
            }
        }
        writes.push(
            self.bit_write(Field::Finish, true)
                .ok_or("PLC 完成位缺失")?,
        );
        writes.push(
            self.bit_write(Field::Testing, false)
                .ok_or("PLC 测试中位缺失")?,
        );
        Ok(writes)
    }

    pub(crate) fn limit_writes(
        &self,
        model: &str,
        reals: &[(&str, f32); 7],
    ) -> Result<Vec<S7Write>, String> {
        let mut writes = Vec::with_capacity(8);
        for (name, value) in reals {
            let Some(field) = limit_real_field(name) else {
                continue;
            };
            if let Some(Address::Real32 { byte }) = self.find(field) {
                if !value.is_finite() {
                    return Err(format!("PLC {:?} 限值不是有限 REAL 数值", field));
                }
                writes.push(S7Write::Real32 {
                    field,
                    db: self.station.db,
                    byte,
                    big_endian: value.to_be_bytes(),
                });
            }
        }
        if let Some(Address::String { byte, capacity }) = self.find(Field::OutputModel) {
            if model.is_ascii()
                && !model.as_bytes().contains(&0)
                && model.len() <= usize::from(capacity)
            {
                writes.push(string_write(
                    Field::OutputModel,
                    self.station.db,
                    byte,
                    capacity,
                    model,
                )?);
            }
        }
        Ok(writes)
    }

    fn find(&self, field: Field) -> Option<Address> {
        self.mappings
            .iter()
            .find(|mapping| mapping.field == field)
            .map(|mapping| mapping.address)
    }

    fn bit_write(&self, field: Field, value: bool) -> Option<S7Write> {
        let Address::Bit { byte, bit } = self.find(field)? else {
            return None;
        };
        Some(S7Write::Bit {
            field,
            db: self.station.db,
            byte,
            bit,
            value,
        })
    }

    fn expected_bit(&self, field: Field, value: bool) -> ExpectedBit {
        let Address::Bit { byte, bit } = self.find(field).expect("required handshake bit") else {
            unreachable!("handshake mapping is a bit")
        };
        ExpectedBit {
            field,
            db: self.station.db,
            byte,
            bit,
            value,
        }
    }
}

/// A station without a result output plan can still write a torque rule value.
/// Check its live input strings against that write's address.
pub(crate) fn check_torque_input_string_headers(
    station: &FrozenPlcInput,
    io: &mut impl PlcTransport,
) -> Result<(), String> {
    let Some(torque) = station.torque_offset() else {
        return Ok(());
    };
    let (sn, model, _) = station.workorder_offsets();
    for (field, byte, capacity) in [
        (Field::InputSn, sn, INPUT_SN_READ_BYTES),
        (Field::InputModel, model, INPUT_MODEL_READ_BYTES),
    ] {
        if let Some(byte) = byte {
            let header = StringHeader { field, db: station.db, byte, capacity };
            check_mapped_string_header(io, &header, &[], Some(torque))
                .map_err(StringHeaderError::into_detail)?;
        }
    }
    Ok(())
}

fn check_mapped_string_header(
    io: &mut impl PlcTransport,
    header: &StringHeader,
    mappings: &[Mapping],
    torque_offset: Option<u32>,
) -> Result<(), StringHeaderError> {
    let bytes = io.read_bytes(header.db, header.byte, 2).map_err(|error| {
        StringHeaderError::Transport(format!("PLC {:?} STRING 头读取失败：{error}", header.field))
    })?;
    let [max, len] = bytes.as_slice() else {
        return Err(StringHeaderError::Layout(format!(
            "PLC {:?} STRING 头长度不符：需要 2 字节，实际 {} 字节", header.field, bytes.len()
        )));
    };
    let is_input = header.field.is_input_string();
    let valid_capacity = if is_input { (1..=254).contains(max) } else { *max == header.capacity };
    if !valid_capacity || len > max {
        return Err(StringHeaderError::Layout(format!(
            "PLC {:?} STRING 容量或长度不符：实际 [{max}, {len}]，声明容量 {}", header.field, header.capacity
        )));
    }
    if is_input {
        let live_range = Address::String { byte: header.byte, capacity: *max }.bits();
        if !fits_db(&live_range) {
            return Err(StringHeaderError::Layout(format!(
                "PLC {:?} STRING 实际容量 {max} 超出 DB 范围", header.field
            )));
        }
        if let Some(other) = mappings.iter().find(|mapping| {
            mapping.field != header.field && overlaps(&live_range, &mapping.address.bits())
        }) {
            return Err(StringHeaderError::Layout(format!(
                "PLC {:?} STRING 实际容量 {max} 与其他字段 {:?} 重叠", header.field, other.field
            )));
        }
        if torque_offset.and_then(torque_range).is_some_and(|range| overlaps(&live_range, &range)) {
            return Err(StringHeaderError::Layout(format!(
                "PLC {:?} STRING 实际容量 {max} 与扭矩字段重叠", header.field
            )));
        }
    }
    Ok(())
}

fn db_error(error: rusqlite::Error) -> String {
    format!("读取 PLC 输出配置失败：{error}")
}

fn offset(row: &Row<'_>, column: &str) -> Result<Option<String>, String> {
    match row.get_ref(column).map_err(db_error)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) if bytes.len() <= MAX_OFFSET_BYTES && !bytes.contains(&0) => {
            let text =
                std::str::from_utf8(bytes).map_err(|_| format!("PLC {column} 不是有效文本"))?;
            if text.is_empty() {
                return Ok(None);
            }
            let text = text.trim();
            if text.is_empty() {
                return Err(format!("PLC {column} 的地址不能仅包含空白"));
            }
            Ok(Some(text.to_owned()))
        }
        _ => Err(format!("PLC {column} 的类型或长度无效")),
    }
}

fn decimal(value: &str) -> Option<u32> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn parse_bit(value: &str) -> Option<(u32, u8)> {
    let (byte, bit) = value.split_once('.')?;
    let byte = decimal(byte)?;
    let bit = decimal(bit)?;
    (byte <= MAX_DB_BYTE && bit < 8).then_some((byte, bit as u8))
}

fn parse_byte(value: &str) -> Option<u32> {
    let (byte, suffix) = value
        .split_once('.')
        .map_or((value, None), |(byte, suffix)| (byte, Some(suffix)));
    if suffix.is_some_and(|suffix| suffix.is_empty() || !suffix.bytes().all(|byte| byte == b'0')) {
        return None;
    }
    let byte = decimal(byte)?;
    (byte <= MAX_DB_BYTE).then_some(byte)
}

fn valid_capacity(capacity: u8, min: u8, name: &str) -> Result<(), String> {
    if !crate::develop_plc_layout::valid_capacity(Some(capacity), min) {
        return Err(format!("PLC {name} STRING 声明容量无效"));
    }
    Ok(())
}

fn add_declared_string(
    mappings: &mut Vec<Mapping>,
    field: Field,
    byte: Option<u32>,
    declared: Option<u8>,
    min: u8,
) -> Result<(), String> {
    match (byte, declared) {
        (None, None) => Ok(()),
        (Some(byte), Some(capacity)) => {
            valid_capacity(capacity, min, &format!("{field:?}"))?;
            mappings.push(Mapping {
                field,
                address: Address::String { byte, capacity },
            });
            Ok(())
        }
        _ => Err(format!("PLC {field:?} 地址与显式 STRING 容量未一一对应")),
    }
}

fn add_optional_real(
    mappings: &mut Vec<Mapping>,
    row: &Row<'_>,
    column: &str,
    field: Field,
) -> Result<(), String> {
    if let Some(text) = offset(row, column)? {
        let byte = parse_byte(&text).ok_or_else(|| format!("PLC 字段 {column} 的字节地址无效"))?;
        mappings.push(Mapping {
            field,
            address: Address::Real32 { byte },
        });
    }
    Ok(())
}

fn validate_ranges(mappings: &[Mapping]) -> Result<(), String> {
    for (index, mapping) in mappings.iter().enumerate() {
        let range = mapping.address.bits();
        if !fits_db(&range) {
            return Err(format!("PLC {:?} 超出 DB 范围", mapping.field));
        }
        for other in &mappings[..index] {
            if overlaps(&range, &other.address.bits()) {
                return Err(format!(
                    "PLC {:?} 与 {:?} 的地址重叠",
                    mapping.field, other.field
                ));
            }
        }
    }
    Ok(())
}

fn limit_real_field(name: &str) -> Option<Field> {
    match name {
        "res_spl_limit_up_offset" => Some(Field::SplLimitUp),
        "res_spl_limit_down_offset" => Some(Field::SplLimitDown),
        "res_loudness_limit_up_offset" => Some(Field::LoudnessLimitUp),
        "res_loudness_limit_down_offset" => Some(Field::LoudnessLimitDown),
        "res_vibrate_limit_up_offset" => Some(Field::VibrationLimitUp),
        "res_vibrate_limit_down_offset" => Some(Field::VibrationLimitDown),
        "res_ai_score_limit_down_offset" => Some(Field::AiScoreLimitDown),
        _ => None,
    }
}

fn string_write(
    field: Field,
    db: u16,
    header_byte: u32,
    capacity: u8,
    value: &str,
) -> Result<S7Write, String> {
    if !value.is_ascii() || value.as_bytes().contains(&0) || value.len() > usize::from(capacity) {
        return Err(format!("PLC {:?} STRING 内容或长度无效", field));
    }
    let mut length_and_body = Vec::with_capacity(value.len() + 1);
    length_and_body.push(value.len() as u8);
    length_and_body.extend_from_slice(value.as_bytes());
    Ok(S7Write::String {
        field,
        db,
        header_byte,
        capacity,
        length_and_body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plc_profile::AcousticPeak;
    use std::collections::BTreeMap;

    use rusqlite::Connection;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER,plc_id INTEGER);
             CREATE TABLE plc_table(id INTEGER,plc_name TEXT,plc_ip TEXT,plc_rack INTEGER,plc_slot INTEGER,
                 plc_db_number INTEGER,plc_poll_interval_ms INTEGER,plc_reconnect_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER,start_signal_offset TEXT,
                 current_value_offset TEXT,rotation_speed_offset TEXT,sn_code_offset TEXT,product_model_offset TEXT,
                 res_testing_signal_offset TEXT,res_finish_signal_offset TEXT,res_error_code_offset TEXT,
                 res_sn_code_offset TEXT,res_result_offset TEXT,res_score_offset TEXT,res_spl_offset TEXT,
                 res_loudness_offset TEXT,res_vibrate_data_offset TEXT,res_ai_score_offset TEXT,
                 res_product_model_offset TEXT,res_spl_limit_up_offset TEXT,res_spl_limit_down_offset TEXT,
                 res_loudness_limit_up_offset TEXT,res_loudness_limit_down_offset TEXT,
                 res_vibrate_limit_up_offset TEXT,res_vibrate_limit_down_offset TEXT,res_ai_score_limit_down_offset TEXT);
             INSERT INTO test_config_table VALUES(1,11);
             INSERT INTO plc_table VALUES(11,'模拟 PLC','127.0.0.1:1102',0,1,7,50,3000);
             INSERT INTO plc_field_offset_table
                (plc_id,start_signal_offset,current_value_offset,rotation_speed_offset,sn_code_offset,product_model_offset,
                 res_testing_signal_offset,res_finish_signal_offset,res_error_code_offset,res_sn_code_offset,
                 res_result_offset,res_score_offset,res_spl_offset,res_loudness_offset,res_vibrate_data_offset,res_ai_score_offset)
             VALUES (11,'0.0','124.0','2.0','6.0','32.0','0.1','0.2','72.0','84.0','0.3','104.0','108.0','112.0','116.0','120.0');",
        ).unwrap();
        db
    }

    fn contract() -> DeclaredOutputContract {
        DeclaredOutputContract {
            error_encoding: ErrorEncoding::Int16,
            input_sn_capacity: Some(15),
            input_model_capacity: Some(36),
            output_sn_capacity: Some(15),
            output_model_capacity: None,
        }
    }

    fn load(db: &Connection, declared: DeclaredOutputContract) -> Result<FrozenPlcOutput, String> {
        let tx = db.unchecked_transaction().unwrap();
        let station = FrozenPlcInput::load_in_transaction(&tx, 1, None)?;
        let plan = FrozenPlcOutput::load_in_transaction(&tx, &station, declared)?;
        tx.commit().unwrap();
        Ok(plan)
    }

    fn values() -> OutputValues {
        OutputValues {
            sn: Some("SN-1".into()),
            score: Some(90.5),
            spl: AcousticPeak::Measured(70.0),
            loudness: AcousticPeak::Measured(1.5),
            vibration: Some(-0.0),
            ai_score: Some(99.25),
        }
    }

    #[test]
    fn result_sn_requires_an_input_and_capacity_for_all_read_bytes() {
        let db = fixture();
        let mut declared = contract();
        declared.output_sn_capacity = Some(8);
        assert_eq!(
            load(&db, declared).unwrap_err(),
            "PLC OutputSn STRING 声明容量无效"
        );
        db.execute("UPDATE plc_field_offset_table SET sn_code_offset=NULL", [])
            .unwrap();
        declared.output_sn_capacity = Some(16);
        assert_eq!(
            load(&db, declared).unwrap_err(),
            "已配置 PLC 返回 SN，必须同时配置输入 SN 地址"
        );
        db.execute(
            "UPDATE plc_field_offset_table SET res_sn_code_offset=NULL",
            [],
        )
        .unwrap();
        declared.input_sn_capacity = None;
        assert_eq!(
            load(&db, declared).unwrap_err(),
            "已配置 PLC 返回 SN，必须同时配置输入 SN 地址"
        );
        db.execute(
            "UPDATE plc_field_offset_table SET sn_code_offset='6', res_sn_code_offset='84'",
            [],
        )
        .unwrap();
        declared.input_sn_capacity = Some(15);
        assert!(load(&db, declared).is_ok());
    }

    #[test]
    fn torque_is_checked_against_string_bodies_but_not_included_in_digest() {
        let db = fixture();
        let before = load(&db, contract()).unwrap().layout_fingerprint();
        db.execute_batch("CREATE TABLE plc_torque_config_table(plc_id INTEGER, torque_offset TEXT, enabled INTEGER);
            INSERT INTO plc_torque_config_table VALUES(11,'128',1);").unwrap();
        assert_eq!(load(&db, contract()).unwrap().layout_fingerprint(), before);
        db.execute("UPDATE plc_torque_config_table SET torque_offset='90'", [])
            .unwrap();
        let error = load(&db, contract()).unwrap_err();
        assert!(
            error.contains("OutputSn") && error.contains("重叠"),
            "{error}"
        );
    }

    #[test]
    fn freezes_nonoverlapping_declared_fields_and_emits_develop_order() {
        let db = fixture();
        let before = db.total_changes();
        let plan = load(&db, contract()).unwrap();
        assert_eq!(db.total_changes(), before);
        assert_eq!(
            plan.string_headers()
                .iter()
                .map(|header| (header.field, header.byte, header.capacity))
                .collect::<Vec<_>>(),
            [
                (Field::InputSn, 6, 15),
                (Field::InputModel, 32, 36),
                (Field::OutputSn, 84, 15)
            ]
        );
        assert_eq!(
            plan.testing_start(),
            S7Write::Bit {
                field: Field::Testing,
                db: 7,
                byte: 0,
                bit: 1,
                value: true
            }
        );
        let writes = plan.completion(Verdict::Pass, &values()).unwrap();
        assert_eq!(
            writes,
            vec![
                S7Write::Int16 {
                    field: Field::Error,
                    db: 7,
                    byte: 72,
                    big_endian: 0_i16.to_be_bytes()
                },
                S7Write::String {
                    field: Field::OutputSn,
                    db: 7,
                    header_byte: 84,
                    capacity: 15,
                    length_and_body: b"\x04SN-1".to_vec()
                },
                S7Write::Bit {
                    field: Field::Result,
                    db: 7,
                    byte: 0,
                    bit: 3,
                    value: true
                },
                S7Write::Real32 {
                    field: Field::Score,
                    db: 7,
                    byte: 104,
                    big_endian: 90.5_f32.to_be_bytes()
                },
                S7Write::Real32 {
                    field: Field::Spl,
                    db: 7,
                    byte: 108,
                    big_endian: 70.0_f32.to_be_bytes()
                },
                S7Write::Real32 {
                    field: Field::Loudness,
                    db: 7,
                    byte: 112,
                    big_endian: 1.5_f32.to_be_bytes()
                },
                S7Write::Real32 {
                    field: Field::Vibration,
                    db: 7,
                    byte: 116,
                    big_endian: (-0.0_f32).to_be_bytes()
                },
                S7Write::Real32 {
                    field: Field::AiScore,
                    db: 7,
                    byte: 120,
                    big_endian: 99.25_f32.to_be_bytes()
                },
                S7Write::Bit {
                    field: Field::Finish,
                    db: 7,
                    byte: 0,
                    bit: 2,
                    value: true
                },
                S7Write::Bit {
                    field: Field::Testing,
                    db: 7,
                    byte: 0,
                    bit: 1,
                    value: false
                },
            ]
        );
        // Persist/reload keeps encoded f32 bits (including -0.0) and order.
        let encoded = serde_json::to_vec(&writes).unwrap();
        assert_eq!(
            serde_json::from_slice::<Vec<S7Write>>(&encoded).unwrap(),
            writes
        );
    }

    #[test]
    fn reset_sequence_and_expected_handshakes_are_explicit() {
        let plan = load(&fixture(), contract()).unwrap();
        assert_eq!(
            plan.reset_writes(),
            [
                S7Write::Bit {
                    field: Field::Testing,
                    db: 7,
                    byte: 0,
                    bit: 1,
                    value: true
                },
                S7Write::Bit {
                    field: Field::Start,
                    db: 7,
                    byte: 0,
                    bit: 0,
                    value: false
                },
            ]
        );
        assert_eq!(
            plan.expected_before_reset(),
            [
                ExpectedBit {
                    field: Field::Start,
                    db: 7,
                    byte: 0,
                    bit: 0,
                    value: true
                },
                ExpectedBit {
                    field: Field::Finish,
                    db: 7,
                    byte: 0,
                    bit: 2,
                    value: false
                },
            ]
        );
        assert_eq!(
            plan.expected_after_reset(),
            [
                ExpectedBit {
                    field: Field::Start,
                    db: 7,
                    byte: 0,
                    bit: 0,
                    value: false
                },
                ExpectedBit {
                    field: Field::Testing,
                    db: 7,
                    byte: 0,
                    bit: 1,
                    value: true
                },
                ExpectedBit {
                    field: Field::Finish,
                    db: 7,
                    byte: 0,
                    bit: 2,
                    value: false
                },
            ]
        );
        assert_eq!(
            plan.expected_after_completion(),
            [
                ExpectedBit {
                    field: Field::Finish,
                    db: 7,
                    byte: 0,
                    bit: 2,
                    value: true
                },
                ExpectedBit {
                    field: Field::Testing,
                    db: 7,
                    byte: 0,
                    bit: 1,
                    value: false
                },
            ]
        );
    }

    #[test]
    fn layout_hash_is_versioned_stable_and_covers_route_and_declared_fields() {
        let db = fixture();
        let original = load(&db, contract()).unwrap();
        let hex: String = original
            .layout_fingerprint()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        // The v1 fixture includes REAL speed at byte 2 and input SN at byte 6.
        assert_eq!(
            hex,
            "f833934730c14d3df7b79c4ed603432c6a3121916785d6e8bfe339f443a5522f"
        );
        assert_eq!(
            original.layout_fingerprint(),
            load(&db, contract()).unwrap().layout_fingerprint()
        );

        let mut different_capacity = contract();
        different_capacity.input_sn_capacity = Some(16);
        assert_ne!(
            original.layout_fingerprint(),
            load(&db, different_capacity).unwrap().layout_fingerprint()
        );
        let mut different_encoding = contract();
        different_encoding.error_encoding = ErrorEncoding::S7String { capacity: 8 };
        assert_ne!(
            original.layout_fingerprint(),
            load(&db, different_encoding).unwrap().layout_fingerprint()
        );
        db.execute(
            "UPDATE plc_field_offset_table SET res_score_offset='128.0'",
            [],
        )
        .unwrap();
        assert_ne!(
            original.layout_fingerprint(),
            load(&db, contract()).unwrap().layout_fingerprint()
        );
        db.execute(
            "UPDATE plc_field_offset_table SET res_score_offset='104.0'",
            [],
        )
        .unwrap();
        db.execute("UPDATE plc_table SET plc_ip='127.0.0.1:1104'", [])
            .unwrap();
        assert_ne!(
            original.layout_fingerprint(),
            load(&db, contract()).unwrap().layout_fingerprint()
        );
        db.execute(
            "UPDATE plc_table SET plc_ip='127.0.0.1:1102',plc_db_number=8",
            [],
        )
        .unwrap();
        assert_ne!(
            original.layout_fingerprint(),
            load(&db, contract()).unwrap().layout_fingerprint()
        );
    }

    #[test]
    fn verdict_and_declared_error_encoding_cannot_disagree() {
        let db = fixture();
        let plan = load(&db, contract()).unwrap();
        let failed = plan.completion(Verdict::Fail, &values()).unwrap();
        assert!(matches!(
            failed[0],
            S7Write::Int16 {
                big_endian: [0, 0],
                ..
            }
        ));
        assert!(matches!(
            failed[2],
            S7Write::Bit {
                field: Field::Result,
                value: false,
                ..
            }
        ));
        let error = plan
            .completion(Verdict::Error(NonZeroU16::new(2).unwrap()), &values())
            .unwrap();
        assert!(matches!(
            error[0],
            S7Write::Int16 {
                big_endian: [0, 2],
                ..
            }
        ));
        assert!(matches!(
            error[2],
            S7Write::Bit {
                field: Field::Result,
                value: false,
                ..
            }
        ));
        assert!(plan
            .completion(Verdict::Error(NonZeroU16::new(40_000).unwrap()), &values())
            .is_err());

        let mut string = contract();
        string.error_encoding = ErrorEncoding::S7String { capacity: 8 };
        let string_plan = load(&db, string).unwrap();
        let error = string_plan
            .completion(Verdict::Error(NonZeroU16::new(2).unwrap()), &values())
            .unwrap();
        assert_eq!(
            error[0],
            S7Write::String {
                field: Field::Error,
                db: 7,
                header_byte: 72,
                capacity: 8,
                length_and_body: b"\x012".to_vec()
            }
        );
    }

    #[test]
    fn steady_segment_failed_writes_both_real_sentinels_and_finishes_ng() {
        let plan = load(&fixture(), contract()).unwrap();
        let mut data = values();
        data.spl = AcousticPeak::SegmentationFailed;
        data.loudness = AcousticPeak::SegmentationFailed;
        let writes = plan.completion(Verdict::Fail, &data).unwrap();
        assert!(plan.completion(Verdict::Pass, &data).is_err());
        for field in [Field::Spl, Field::Loudness] {
            assert!(writes.iter().any(
                |write| matches!(write, S7Write::Real32 {field: output, big_endian, ..}
                if *output == field && *big_endian == (-1.0_f32).to_be_bytes())
            ));
        }
        assert!(matches!(
            writes[0],
            S7Write::Int16 {
                field: Field::Error,
                big_endian: [0, 0],
                ..
            }
        ));
        assert!(matches!(
            writes[2],
            S7Write::Bit {
                field: Field::Result,
                value: false,
                ..
            }
        ));
        assert!(matches!(
            writes[writes.len() - 2],
            S7Write::Bit {
                field: Field::Finish,
                value: true,
                ..
            }
        ));
        assert!(matches!(
            writes.last(),
            Some(S7Write::Bit {
                field: Field::Testing,
                value: false,
                ..
            })
        ));
        data.loudness = AcousticPeak::Unavailable;
        assert!(plan.completion(Verdict::Fail, &data).is_err());
    }

    #[test]
    fn missing_or_unrepresentable_values_never_generate_a_sequence() {
        let plan = load(&fixture(), contract()).unwrap();
        let mut data = values();
        data.spl = AcousticPeak::Unavailable;
        assert!(plan.completion(Verdict::Pass, &data).is_err());
        assert!(plan
            .completion(Verdict::Error(NonZeroU16::new(1).unwrap()), &data)
            .is_err());
        data.spl = AcousticPeak::Measured(f64::NAN);
        assert!(plan.completion(Verdict::Pass, &data).is_err());
        data.spl = AcousticPeak::Measured(f64::INFINITY);
        assert!(plan.completion(Verdict::Pass, &data).is_err());
        data.spl = AcousticPeak::Measured(f64::MIN_POSITIVE);
        assert!(plan.completion(Verdict::Pass, &data).is_err());
        data.spl = AcousticPeak::Measured(70.0);
        data.sn = None;
        assert!(plan.completion(Verdict::Pass, &data).is_err());
        data.sn = Some("0123456789abcdef".into());
        assert!(plan.completion(Verdict::Pass, &data).is_err());
        data.sn = Some("非 ASCII".into());
        assert!(plan.completion(Verdict::Pass, &data).is_err());
    }

    #[test]
    fn rejects_outputs_in_the_last_two_speed_bytes() {
        let db = fixture();
        for address in ["4.1", "5.1"] {
            db.execute(
                "UPDATE plc_field_offset_table SET res_testing_signal_offset=?1",
                [address],
            ).unwrap();
            let error = load(&db, contract()).unwrap_err();
            assert!(
                error.contains("Speed") && error.contains("Testing") && error.contains("重叠"),
                "{error}"
            );
        }
    }

    #[test]
    fn refuses_missing_fields_bad_capacities_and_any_overlapping_ranges() {
        for sql in [
            "UPDATE plc_field_offset_table SET res_testing_signal_offset=NULL",
            "UPDATE plc_field_offset_table SET res_finish_signal_offset=NULL",
            "UPDATE plc_field_offset_table SET res_result_offset=NULL",
            "UPDATE plc_field_offset_table SET res_error_code_offset=NULL",
            "UPDATE plc_field_offset_table SET rotation_speed_offset='0.0'",
            "UPDATE plc_field_offset_table SET product_model_offset='20.0'",
            "UPDATE plc_field_offset_table SET res_score_offset='124.0'",
            "UPDATE plc_field_offset_table SET res_error_code_offset='2097151.0'",
            "UPDATE plc_field_offset_table SET res_finish_signal_offset='0.8'",
            "UPDATE plc_field_offset_table SET res_ai_score_offset='   '",
        ] {
            let db = fixture();
            db.execute(sql, []).unwrap();
            assert!(load(&db, contract()).is_err(), "{sql}");
        }
        let mut short_input = contract();
        short_input.input_sn_capacity = Some(14);
        assert!(load(&fixture(), short_input).is_err());
        let mut missing_declaration = contract();
        missing_declaration.output_sn_capacity = None;
        assert!(load(&fixture(), missing_declaration).is_err());
        let mut overlapping_string = contract();
        overlapping_string.error_encoding = ErrorEncoding::S7String { capacity: 20 };
        assert!(load(&fixture(), overlapping_string).is_err());
    }

    struct Memory {
        headers: BTreeMap<u32, Vec<u8>>,
    }
    impl PlcTransport for Memory {
        fn read_bytes(&mut self, db: u16, start: u32, len: usize) -> Result<Vec<u8>, String> {
            assert_eq!((db, len), (7, 2));
            self.headers
                .get(&start)
                .cloned()
                .ok_or("missing header".into())
        }
        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
            panic!("output plan must not write")
        }
        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            panic!("output plan must not write")
        }
    }

    #[test]
    fn live_input_string_capacity_rejects_mapped_overlaps_torque_and_db_overflow() {
        for (byte, torque, conflict) in [
            (32, false, "Error"),
            (160, true, "扭矩"),
            (MAX_DB_BYTE - 37, false, "超出 DB 范围"),
        ] {
            let db = fixture();
            db.execute(
                "UPDATE plc_field_offset_table SET product_model_offset=?1, current_value_offset=NULL",
                [byte.to_string()],
            ).unwrap();
            if torque {
                db.execute_batch("CREATE TABLE plc_torque_config_table(plc_id INTEGER, torque_offset TEXT, enabled INTEGER);
                    INSERT INTO plc_torque_config_table VALUES(11,'200',1);").unwrap();
            }
            let plan = load(&db, contract()).unwrap();
            let mut io = Memory { headers: BTreeMap::from([
                (6, vec![16, 0]), (byte, vec![254, 3]), (84, vec![15, 0]),
            ]) };
            let error = plan.check_string_headers(&mut io).unwrap_err();
            assert!(error.contains("InputModel") && error.contains("254") && error.contains(conflict), "{error}");
        }
    }

    #[test]
    fn headers_require_exact_declared_capacities_without_any_write() {
        let db = fixture();
        db.execute("UPDATE plc_field_offset_table SET res_product_model_offset='160.0', product_model_offset='208.0'", []).unwrap();
        let mut declared = contract();
        declared.input_sn_capacity = Some(16);
        declared.output_model_capacity = Some(36);
        declared.error_encoding = ErrorEncoding::S7String { capacity: 6 };
        let plan = load(&db, declared).unwrap();
        let valid = BTreeMap::from([
            (6, vec![15, 0]), (208, vec![254, 3]), (72, vec![6, 0]),
            (84, vec![15, 0]), (160, vec![36, 0]),
        ]);
        let mut io = Memory { headers: valid.clone() };
        plan.check_string_headers(&mut io).unwrap();
        io.headers.insert(6, vec![17, 0]);
        plan.check_string_headers(&mut io).unwrap();
        for (address, field, capacity, actual) in [
            (6, "InputSn", 16, vec![0, 0]),
            (208, "InputModel", 36, vec![255, 1]),
            (208, "InputModel", 36, vec![36, 37]),
            (208, "InputModel", 36, vec![36]),
            (72, "Error", 6, vec![7, 0]),
            (84, "OutputSn", 15, vec![16, 0]),
            (84, "OutputSn", 15, vec![15, 16]),
            (160, "OutputModel", 36, vec![254, 0]),
        ] {
            io.headers = valid.clone();
            io.headers.insert(address, actual.clone());
            let error = plan.check_string_headers(&mut io).unwrap_err();
            assert!(error.contains(field), "{error}");
            if actual.len() == 2 {
                assert!(error.contains(&format!("{actual:?}")), "{error}");
                assert!(error.contains(&format!("声明容量 {capacity}")), "{error}");
            }
        }
    }

    #[test]
    fn limit_writes_emit_configured_real_limits_and_ascii_model() {
        let db = fixture();
        db.execute(
            "UPDATE plc_field_offset_table SET res_product_model_offset='160.0', res_spl_limit_up_offset='128.0', res_ai_score_limit_down_offset='132.0'",
            [],
        )
        .unwrap();
        let mut declared = contract();
        declared.output_model_capacity = Some(36);
        let plan = load(&db, declared).unwrap();
        let reals = [
            ("res_spl_limit_up_offset", 88.5_f32),
            ("res_spl_limit_down_offset", -1.0_f32),
            ("res_loudness_limit_up_offset", -1.0_f32),
            ("res_loudness_limit_down_offset", -1.0_f32),
            ("res_vibrate_limit_up_offset", -1.0_f32),
            ("res_vibrate_limit_down_offset", -1.0_f32),
            ("res_ai_score_limit_down_offset", 0.65_f32),
        ];
        let writes = plan.limit_writes("M-100", &reals).unwrap();
        assert_eq!(writes.len(), 3);
        assert!(matches!(
            writes[0],
            S7Write::Real32 {
                field: Field::SplLimitUp,
                db: 7,
                byte: 128,
                ..
            }
        ));
        assert!(matches!(
            writes[1],
            S7Write::Real32 {
                field: Field::AiScoreLimitDown,
                db: 7,
                byte: 132,
                ..
            }
        ));
        assert_eq!(
            writes[2],
            S7Write::String {
                field: Field::OutputModel,
                db: 7,
                header_byte: 160,
                capacity: 36,
                length_and_body: b"\x05M-100".to_vec(),
            }
        );
        // Non-ASCII fallback model skips OutputModel write rather than failing arm.
        let skipped = plan.limit_writes("中文配置", &reals).unwrap();
        assert_eq!(skipped.len(), 2);
    }
}
