//! Editing the legacy configuration's recording and analysis window.
//!
//! The global form can also save a name in the same transaction. The caller authenticates
//! the user and must exclude capture and competing storage work. A displayed
//! snapshot is checked again under the write transaction so another editor's
//! changes are not silently overwritten. It is not a durable row identity:
//! external delete/reinsert with identical values still needs arbitration.

use rusqlite::{params, types::ValueRef, Connection, Transaction, TransactionBehavior};
use serde::Deserialize;

pub type ConfigError = (&'static str, String);
type Result<T> = std::result::Result<T, ConfigError>;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimingSnapshot {
    pub config_name: String,
    pub record_duration: f64,
    pub analysis_duration: f64,
    pub analysis_window_offset_ms: i64,
    pub allow_incomplete_recording_analysis: i64,
    pub updated_time: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimingEdit {
    /// Decimal seconds preserve legacy values that have more than two places.
    pub record_seconds: String,
    pub analysis_seconds: String,
    pub analysis_window_offset_ms: u32,
    pub allow_incomplete_recording_analysis: bool,
}

fn error(code: &'static str, message: impl Into<String>) -> ConfigError {
    (code, message.into())
}
fn db_error(error_value: impl std::fmt::Display) -> ConfigError {
    error(
        "DATABASE_ERROR",
        format!("配置数据库操作失败：{error_value}"),
    )
}

// Compare the same decimal quantities as the legacy Decimal validation,
// without binary rounding making an exactly fitting window appear too long.
const DECIMAL_SCALE: u128 = 100_000_000_000_000_000;
fn decimal_seconds(text: &str) -> Option<(u128, f64)> {
    if text.is_empty() || text.len() > 24 {
        return None;
    }
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > 17
        || (text.contains('.') && fraction.is_empty())
    {
        return None;
    }
    let whole = whole.parse::<u128>().ok()?;
    let fractional = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u128>().ok()?
    };
    let scaled = whole
        .checked_mul(DECIMAL_SCALE)?
        .checked_add(fractional.checked_mul(10u128.pow(17 - fraction.len() as u32))?)?;
    if !(DECIMAL_SCALE / 10..=3600 * DECIMAL_SCALE).contains(&scaled) {
        return None;
    }
    let numeric = text.parse::<f64>().ok()?;
    numeric.is_finite().then_some((scaled, numeric))
}

type DecimalParts = (Vec<u8>, i32);

/// Match the legacy comparison of decimal recording, duration and offset.
pub fn window_fits(record: f64, analysis: f64, offset_ms: u64) -> bool {
    let (Some(record), Some(analysis)) = (decimal_parts(record), decimal_parts(analysis)) else {
        return false;
    };
    window_within(record, analysis, (integer_digits(offset_ms), -3), 1).unwrap_or(false)
}

/// Compare the same decimal endpoint with actual recorded frames, avoiding a
/// rounded division of frame count by sample rate at the last frame.
pub(crate) fn window_fits_recorded_frames(
    recorded_frames: u64,
    rate: u32,
    analysis: f64,
    offset_ms: f64,
) -> bool {
    let (Some(analysis), Some((offset_digits, offset_exp))) =
        (decimal_parts(analysis), decimal_parts(offset_ms))
    else {
        return false;
    };
    window_within(
        (integer_digits(recorded_frames), 0),
        analysis,
        (offset_digits, offset_exp - 3),
        rate,
    )
    .unwrap_or(false)
}

/// Project an offline window to whole sample frames. Compare the exact
/// decimal sum with EOF before clipping so a binary sum such as 0.1 + 0.2
/// cannot cause a truncation warning for a window that fits exactly.
pub(crate) fn decimal_audio_window_frames(
    start_seconds: f64,
    duration_seconds: f64,
    rate: u32,
    available_frames: u64,
) -> Option<(u64, u64, bool)> {
    let start = decimal_parts(start_seconds)?;
    let duration = decimal_parts(duration_seconds)?;
    let base = start.1.min(duration.1).min(0);
    let fractional = usize::try_from(base.checked_neg()?).ok()?;
    let whole = |digits: &[u8]| {
        let start = digits.len().min(fractional);
        digits[start..]
            .iter()
            .rev()
            .try_fold(0u64, |value, &digit| {
                value.checked_mul(10)?.checked_add(u64::from(digit))
            })
    };
    let start_digits = window_sum(start.clone(), (vec![0], 0), base, rate)?;
    let start_frame = whole(&start_digits)?;
    let end_digits = window_sum(duration, start, base, rate)?;
    let end_frame = whole(&end_digits);
    let clamped = end_frame.is_none_or(|end| {
        end > available_frames
            || (end == available_frames
                && end_digits.iter().take(fractional).any(|&digit| digit != 0))
    });
    Some((
        start_frame,
        end_frame.unwrap_or(available_frames).min(available_frames),
        clamped,
    ))
}

// Use the shortest decimal representation for the saved float, as in
// Decimal(str(value)) in the legacy timing validator.
fn decimal_parts(number: f64) -> Option<DecimalParts> {
    if number == 0.0 {
        return Some((vec![0], 0));
    }
    let text = number.to_string();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (text.as_str(), 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let digits = whole
        .bytes()
        .chain(fraction.bytes())
        .rev()
        .map(|byte| byte - b'0')
        .collect();
    Some((
        digits,
        exponent.checked_sub(i32::try_from(fraction.len()).ok()?)?,
    ))
}

fn integer_digits(value: u64) -> Vec<u8> {
    value
        .to_string()
        .bytes()
        .rev()
        .map(|byte| byte - b'0')
        .collect()
}

fn align_decimal(digits: DecimalParts, base: i32) -> Option<Vec<u8>> {
    let (digits, exponent) = digits;
    let zeros = usize::try_from(exponent.checked_sub(base)?).ok()?;
    if zeros > 1024 || digits.len().checked_add(zeros)? > 2048 {
        return None;
    }
    let mut aligned = vec![0; zeros];
    aligned.extend(digits);
    trim_zeros(&mut aligned);
    Some(aligned)
}

fn trim_zeros(digits: &mut Vec<u8>) {
    while digits.len() > 1 && digits.last() == Some(&0) {
        digits.pop();
    }
}

fn window_within(
    limit: DecimalParts,
    analysis: DecimalParts,
    offset: DecimalParts,
    multiplier: u32,
) -> Option<bool> {
    let base = limit.1.min(analysis.1).min(offset.1);
    let limit = align_decimal(limit, base)?;
    let sum = window_sum(analysis, offset, base, multiplier)?;
    Some(
        sum.len() < limit.len()
            || (sum.len() == limit.len() && sum.iter().rev().cmp(limit.iter().rev()).is_le()),
    )
}

fn window_sum(
    analysis: DecimalParts,
    offset: DecimalParts,
    base: i32,
    multiplier: u32,
) -> Option<Vec<u8>> {
    let offset = align_decimal(offset, base)?;
    let mut sum = align_decimal(analysis, base)?;
    sum.resize(sum.len().max(offset.len()), 0);
    let mut carry = 0;
    for (index, digit) in sum.iter_mut().enumerate() {
        let value = u64::from(*digit + offset.get(index).copied().unwrap_or(0))
            * u64::from(multiplier)
            + carry;
        *digit = (value % 10) as u8;
        carry = value / 10;
    }
    while carry > 0 {
        sum.push((carry % 10) as u8);
        carry /= 10;
    }
    trim_zeros(&mut sum);
    Some(sum)
}

fn snapshot(tx: &Transaction<'_>, id: i64) -> Result<TimingSnapshot> {
    let mut statement = tx.prepare("SELECT config_name,record_duration,analysis_duration,analysis_window_offset_ms,allow_incomplete_recording_analysis,updated_time FROM main.test_config_table WHERE config_id=?1")
        .map_err(db_error)?;
    let mut rows = statement.query([id]).map_err(db_error)?;
    let row = rows
        .next()
        .map_err(db_error)?
        .ok_or_else(|| error("NOT_FOUND", "配置不存在或已被删除"))?;
    let value = TimingSnapshot {
        config_name: row.get(0).map_err(db_error)?,
        record_duration: row.get(1).map_err(db_error)?,
        analysis_duration: row.get(2).map_err(db_error)?,
        analysis_window_offset_ms: row.get(3).map_err(db_error)?,
        allow_incomplete_recording_analysis: row.get(4).map_err(db_error)?,
        updated_time: row.get(5).map_err(db_error)?,
    };
    if rows.next().map_err(db_error)?.is_some() {
        return Err(error("INVALID_SCHEMA", "配置 ID 不唯一"));
    }
    Ok(value)
}

fn same_snapshot(left: &TimingSnapshot, right: &TimingSnapshot) -> bool {
    left.config_name == right.config_name
        && left.record_duration.to_bits() == right.record_duration.to_bits()
        && left.analysis_duration.to_bits() == right.analysis_duration.to_bits()
        && left.analysis_window_offset_ms == right.analysis_window_offset_ms
        && left.allow_incomplete_recording_analysis == right.allow_incomplete_recording_analysis
        && left.updated_time == right.updated_time
}

fn has_golden_binding(tx: &Transaction<'_>, id: i64) -> Result<bool> {
    const FIELDS: [&str; 8] = [
        "golden_sample_path",
        "golden_sample_label",
        "golden_sample_source_channel",
        "golden_sample_start_sample",
        "golden_sample_num_samples",
        "golden_sample_start_ms",
        "golden_sample_duration_ms",
        "golden_sample_sample_rate",
    ];
    let mut statement = tx
        .prepare("PRAGMA main.table_info(channel_config_table)")
        .map_err(db_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db_error)?;
    if !columns.iter().any(|column| column == "config_id") {
        return Err(error("INVALID_SCHEMA", "通道配置表缺少配置 ID"));
    }
    let fields: Vec<&str> = FIELDS
        .into_iter()
        .filter(|field| columns.iter().any(|column| column == field))
        .collect();
    if fields.is_empty() {
        return Ok(false);
    }
    let query = format!(
        "SELECT {} FROM main.channel_config_table WHERE config_id=?1",
        fields.join(",")
    );
    let mut statement = tx.prepare(&query).map_err(db_error)?;
    let mut rows = statement.query([id]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        for index in 0..fields.len() {
            match row.get_ref(index).map_err(db_error)? {
                ValueRef::Null => {}
                ValueRef::Text(bytes)
                    if std::str::from_utf8(bytes).is_ok_and(|value| value.trim().is_empty()) => {}
                _ => return Ok(true),
            }
        }
    }
    Ok(false)
}

/// Save validated timing fields and return whether the row changed.
pub fn update_timing(
    conn: &mut Connection,
    config_id: i64,
    expected: &TimingSnapshot,
    edit: TimingEdit,
) -> Result<bool> {
    update_global(conn, config_id, expected, edit, None)
}

pub fn update_global(
    conn: &mut Connection,
    config_id: i64,
    expected: &TimingSnapshot,
    edit: TimingEdit,
    name: Option<&str>,
) -> Result<bool> {
    if !conn.is_autocommit() {
        return Err(error(
            "EXISTING_TRANSACTION",
            "不能在已有数据库事务内修改配置",
        ));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let changed = apply_global(&tx, config_id, expected, edit, name)?;
    tx.commit().map_err(|error_value| {
        error(
            "COMMIT_UNCERTAIN",
            format!("配置提交结果未确认，请重新查询：{error_value}"),
        )
    })?;
    Ok(changed)
}

/// Apply the timing fields in a transaction managed by the configuration editor.
pub fn apply_global(
    tx: &Transaction<'_>,
    config_id: i64,
    expected: &TimingSnapshot,
    edit: TimingEdit,
    name: Option<&str>,
) -> Result<bool> {
    let name = name.map(crate::config_create::config_name).transpose()?;
    let invalid = || {
        error(
            "INVALID_ARGUMENT",
            "分析起始时间加分析时长不能超过录音时长；时长须为 0.1–3600 秒",
        )
    };
    let (record_scaled, record) = decimal_seconds(&edit.record_seconds).ok_or_else(invalid)?;
    let (analysis_scaled, analysis) =
        decimal_seconds(&edit.analysis_seconds).ok_or_else(invalid)?;
    // SQLite stores IEEE-754 REAL values. The legacy validator compares the
    // shortest decimal representation of those stored floats, so check it as
    // well: conversion can round the two ends in opposite directions.
    let (stored_record_scaled, _) = decimal_seconds(&record.to_string()).ok_or_else(invalid)?;
    let (stored_analysis_scaled, _) = decimal_seconds(&analysis.to_string()).ok_or_else(invalid)?;
    if config_id <= 0
        || expected.config_name.len() > 4096
        || !expected.record_duration.is_finite()
        || !expected.analysis_duration.is_finite()
        || ![0, 1].contains(&expected.allow_incomplete_recording_analysis)
        || edit.analysis_window_offset_ms > 3_600_000
        || analysis_scaled + u128::from(edit.analysis_window_offset_ms) * (DECIMAL_SCALE / 1000)
            > record_scaled
        || stored_analysis_scaled
            + u128::from(edit.analysis_window_offset_ms) * (DECIMAL_SCALE / 1000)
            > stored_record_scaled
    {
        return Err(error(
            "INVALID_ARGUMENT",
            "分析起始时间加分析时长不能超过录音时长；时长须为 0.1–3600 秒",
        ));
    }
    let current = snapshot(tx, config_id)?;
    if !same_snapshot(&current, expected) {
        return Err(error("STALE_CONFIG", "配置已被其他操作修改，请刷新后重试"));
    }
    let name = name.unwrap_or(&current.config_name);
    let renaming = name != current.config_name;
    if renaming && crate::config_create::duplicate(tx, name, Some(config_id))? {
        return Err(error("DUPLICATE_NAME", format!("配置名称「{name}」已存在")));
    }
    let offset = i64::from(edit.analysis_window_offset_ms);
    let incomplete = i64::from(edit.allow_incomplete_recording_analysis);
    if analysis.to_bits() != current.analysis_duration.to_bits()
        && has_golden_binding(tx, config_id)?
    {
        return Err(error(
            "GOLDEN_REBIND_REQUIRED",
            "该配置绑定了黄金样本。请先清除绑定，保存新分析时长后再绑定匹配的样本。",
        ));
    }
    let changed = renaming || record.to_bits() != current.record_duration.to_bits()
        || analysis.to_bits() != current.analysis_duration.to_bits()
        || offset != current.analysis_window_offset_ms
        || incomplete != current.allow_incomplete_recording_analysis;
    if changed {
        let before = tx.total_changes();
        let count = if renaming {
            tx.execute("UPDATE main.test_config_table SET config_name=?6,record_duration=?1,analysis_duration=?2,analysis_window_offset_ms=?3,allow_incomplete_recording_analysis=?4,updated_time=datetime('now','+8 hours') WHERE config_id=?5",
                params![record, analysis, offset, incomplete, config_id, name])
        } else {
            tx.execute("UPDATE main.test_config_table SET record_duration=?1,analysis_duration=?2,analysis_window_offset_ms=?3,allow_incomplete_recording_analysis=?4,updated_time=datetime('now','+8 hours') WHERE config_id=?5",
                params![record, analysis, offset, incomplete, config_id])
        }.map_err(db_error)?;
        if count != 1 || tx.total_changes().checked_sub(before) != Some(1) {
            return Err(error(
                "UNEXPECTED_SIDE_EFFECT",
                "保存配置时发生额外修改，已回滚",
            ));
        }
        let after = snapshot(tx, config_id)?;
        if after.config_name != name
            || after.record_duration.to_bits() != record.to_bits()
            || after.analysis_duration.to_bits() != analysis.to_bits()
            || after.analysis_window_offset_ms != offset
            || after.allow_incomplete_recording_analysis != incomplete
        {
            return Err(error(
                "UNEXPECTED_SIDE_EFFECT",
                "保存后的配置内容异常，已回滚",
            ));
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,config_name TEXT,record_duration REAL,analysis_duration REAL,analysis_window_offset_ms INTEGER,allow_incomplete_recording_analysis INTEGER,updated_time TEXT,extra TEXT); CREATE TABLE channel_config_table(config_id INTEGER,golden_sample_path TEXT,golden_sample_num_samples INTEGER); INSERT INTO test_config_table VALUES(1,'机器A',5,3,0,0,'old','keep');").unwrap();
        conn
    }
    fn original() -> TimingSnapshot {
        TimingSnapshot {
            config_name: "机器A".into(),
            record_duration: 5.0,
            analysis_duration: 3.0,
            analysis_window_offset_ms: 0,
            allow_incomplete_recording_analysis: 0,
            updated_time: Some("old".into()),
        }
    }
    fn edit() -> TimingEdit {
        TimingEdit {
            record_seconds: "6.00".into(),
            analysis_seconds: "4.00".into(),
            analysis_window_offset_ms: 200,
            allow_incomplete_recording_analysis: true,
        }
    }
    #[test]
    fn updates_only_timing_fields_and_rejects_stale_snapshot() {
        let mut conn = setup();
        assert!(update_timing(&mut conn, 1, &original(), edit()).unwrap());
        let row: (f64,f64,i64,i64,String) = conn.query_row("SELECT record_duration,analysis_duration,analysis_window_offset_ms,allow_incomplete_recording_analysis,extra FROM test_config_table WHERE config_id=1", [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))).unwrap();
        assert_eq!(row, (6.0, 4.0, 200, 1, "keep".into()));
        assert_eq!(
            update_timing(&mut conn, 1, &original(), edit())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
    }
    #[test]
    fn saves_name_and_window_together_and_keeps_the_old_values_on_duplicate_name() {
        let mut conn = setup();
        conn.execute("INSERT INTO test_config_table(config_id,config_name) VALUES(2,'机器B')", []).unwrap();
        assert_eq!(
            update_global(&mut conn, 1, &original(), edit(), Some("机器B")).unwrap_err().0,
            "DUPLICATE_NAME"
        );
        let read = |db: &Connection| db.query_row(
            "SELECT config_name,record_duration,analysis_duration FROM test_config_table WHERE config_id=1", [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, f64>(2)?)),
        ).unwrap();
        assert_eq!(read(&conn), ("机器A".into(), 5.0, 3.0));
        assert!(update_global(&mut conn, 1, &original(), edit(), Some(" 机器C ")).unwrap());
        assert_eq!(read(&conn), ("机器C".into(), 6.0, 4.0));
    }
    #[test]
    fn golden_binding_blocks_analysis_duration_change_but_not_recording_window() {
        let mut conn = setup();
        conn.execute(
            "INSERT INTO channel_config_table VALUES(1,'golden.wav',144000)",
            [],
        )
        .unwrap();
        assert_eq!(
            update_timing(&mut conn, 1, &original(), edit())
                .unwrap_err()
                .0,
            "GOLDEN_REBIND_REQUIRED"
        );
        let mut unchanged = edit();
        unchanged.analysis_seconds = "3".into();
        assert!(update_timing(&mut conn, 1, &original(), unchanged).unwrap());
    }
    #[test]
    fn invalid_window_and_trigger_side_effect_leave_row_unchanged() {
        let mut conn = setup();
        let mut invalid = edit();
        invalid.analysis_window_offset_ms = 3000;
        assert_eq!(
            update_timing(&mut conn, 1, &original(), invalid)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        conn.execute_batch("CREATE TABLE side_effect(x INTEGER); CREATE TRIGGER mutate AFTER UPDATE ON test_config_table BEGIN INSERT INTO side_effect VALUES(1); END;").unwrap();
        assert_eq!(
            update_timing(&mut conn, 1, &original(), edit())
                .unwrap_err()
                .0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM side_effect", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT record_duration FROM test_config_table", [], |row| {
                row.get::<_, f64>(0)
            })
            .unwrap(),
            5.0
        );
    }
    #[test]
    fn unchanged_values_do_not_touch_timestamp() {
        let mut conn = setup();
        let unchanged = TimingEdit {
            record_seconds: "5".into(),
            analysis_seconds: "3".into(),
            analysis_window_offset_ms: 0,
            allow_incomplete_recording_analysis: false,
        };
        assert!(!update_timing(&mut conn, 1, &original(), unchanged).unwrap());
        assert_eq!(
            conn.query_row("SELECT updated_time FROM test_config_table", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "old"
        );
    }

    #[test]
    fn decimal_boundaries_and_legacy_precision_are_not_rounded_away() {
        let mut conn = setup();
        conn.execute(
            "UPDATE test_config_table SET analysis_duration=3.001 WHERE config_id=1",
            [],
        )
        .unwrap();
        let mut expected = original();
        expected.analysis_duration = 3.001;
        let mut values = edit();
        values.record_seconds = "3.301".into();
        values.analysis_seconds = "3.001".into();
        values.analysis_window_offset_ms = 300;
        assert!(update_timing(&mut conn, 1, &expected, values).unwrap());
        assert_eq!(
            conn.query_row(
                "SELECT analysis_duration FROM test_config_table",
                [],
                |row| row.get::<_, f64>(0)
            )
            .unwrap()
            .to_bits(),
            3.001_f64.to_bits()
        );
        assert!(decimal_seconds("0.10000000000000000").is_some());
        assert!(decimal_seconds("3.000000000000000001").is_none());
        assert!(decimal_seconds("1e1").is_none());
        let mut rounded = edit();
        rounded.analysis_seconds = "72.00703300742001586".into();
        rounded.record_seconds = "79.09803300742001586".into();
        rounded.analysis_window_offset_ms = 7091;
        assert_eq!(
            update_timing(&mut setup(), 1, &original(), rounded)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
    }
}
