//! Today statistics from the original develop run database.
//!
//! The original schema has no terminal-time index, and its validator requires
//! the exact index set. A bounded, cancellable aggregate is therefore used on
//! a background reader; this module never changes the database or runs in an
//! audio callback. SQLite/OS I/O already in progress cannot be force-cancelled.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusqlite::{functions::FunctionFlags, params, types::ValueRef, Connection};
use serde_json::{json, Value};

use crate::develop_run_history::{open_read_only, schema_version};

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;
const QUERY_WINDOW: Duration = Duration::from_secs(2);
const MAX_EXACT_JS_INTEGER: i64 = 9_007_199_254_740_991;

/// Caller must run this outside the dispatcher/audio threads and cancel when
/// capture or the authenticated session changes. No missing DB becomes zero.
pub(crate) fn read_with_cancellation(
    path: &Path,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> Result<Value> {
    let cancelled = Arc::new(Mutex::new(cancelled));
    if stopped(&cancelled) {
        return Err(cancel_error());
    }
    let Some(mut conn) = open_read_only(path)? else {
        return if stopped(&cancelled) {
            Err(cancel_error())
        } else {
            Ok(json!({"available":false,"reason":"database_missing",
                "total":null,"ok":null,"ng":null,"abnormal":null}))
        };
    };
    if stopped(&cancelled) {
        return Err(cancel_error());
    }
    let now = unix_seconds(SystemTime::now())?;
    let deadline = Instant::now() + QUERY_WINDOW;
    let interrupt = Arc::clone(&cancelled);
    conn.progress_handler(
        500,
        Some(move || stopped(&interrupt) || Instant::now() >= deadline),
    );
    let mut result = count_at(&mut conn, now);
    let after = unix_seconds(SystemTime::now())?;
    if result.is_ok() && local_business_day(now) != local_business_day(after)
        && !stopped(&cancelled) && Instant::now() < deadline
    {
        result = count_at(&mut conn, after);
    }
    conn.progress_handler(0, None::<fn() -> bool>);
    if stopped(&cancelled) {
        return Err(cancel_error());
    }
    if Instant::now() >= deadline {
        return Err((
            "TODAY_STATISTICS_TIMEOUT",
            "今日统计读取超时，请稍后重试".into(),
        ));
    }
    result
}

fn local_business_day(epoch: i64) -> i128 {
    (i128::from(epoch) + 8 * 60 * 60).div_euclid(24 * 60 * 60)
}

fn stopped<F: Fn() -> bool>(cancelled: &Mutex<F>) -> bool {
    cancelled.lock().map_or(true, |check| check())
}

fn unix_seconds(time: SystemTime) -> Result<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(value) => i64::try_from(value.as_secs()).map_err(|_| clock_error()),
        Err(value) => {
            let duration = value.duration();
            let seconds = i64::try_from(duration.as_secs()).map_err(|_| clock_error())?;
            seconds
                .checked_neg()
                .and_then(|value| value.checked_sub(i64::from(duration.subsec_nanos() != 0)))
                .ok_or_else(clock_error)
        }
    }
}

fn count_at(conn: &mut Connection, epoch: i64) -> Result<Value> {
    conn.create_scalar_function(
        "jingchen_valid_terminal_utc",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| Ok(matches!(context.get_raw(0), ValueRef::Text(bytes) if valid_timestamp(bytes))),
    )
    .map_err(db_error)?;
    let tx = conn.transaction().map_err(db_error)?;
    let version = schema_version(&tx)?;
    // All inputs are UTC seconds, so SQLite's local timezone and DST settings
    // cannot affect the fixed UTC+08 business date.
    let (day, start, end): (Option<String>, Option<String>, Option<String>) = tx.query_row(
        "SELECT strftime('%Y-%m-%d',?1,'unixepoch','+8 hours'),
                strftime('%Y-%m-%dT%H:%M:%S.000000Z',?1,'unixepoch','+8 hours','start of day','-8 hours'),
                strftime('%Y-%m-%dT%H:%M:%S.000000Z',?1,'unixepoch','+8 hours','start of day','+1 day','-8 hours')",
        [epoch], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).map_err(db_error)?;
    let (day, start, end) = match (day, start, end) {
        (Some(day), Some(start), Some(end))
            if valid_timestamp(start.as_bytes()) && valid_timestamp(end.as_bytes()) =>
        {
            (day, start, end)
        }
        _ => return Err(clock_error()),
    };
    let (total, ok, ng, abnormal, invalid): (i64, i64, i64, i64, i64) = tx.query_row(
        "SELECT
           COUNT(CASE WHEN terminal_at COLLATE BINARY>=?1 AND terminal_at COLLATE BINARY<?2 THEN 1 END),
           COUNT(CASE WHEN terminal_at COLLATE BINARY>=?1 AND terminal_at COLLATE BINARY<?2 AND judgment COLLATE BINARY='PASS' THEN 1 END),
           COUNT(CASE WHEN terminal_at COLLATE BINARY>=?1 AND terminal_at COLLATE BINARY<?2 AND judgment COLLATE BINARY='FAIL' THEN 1 END),
           COUNT(CASE WHEN terminal_at COLLATE BINARY>=?1 AND terminal_at COLLATE BINARY<?2
                AND CASE WHEN judgment COLLATE BINARY='PASS' OR judgment COLLATE BINARY='FAIL' THEN 0 ELSE 1 END=1 THEN 1 END),
           COUNT(CASE WHEN NOT jingchen_valid_terminal_utc(terminal_at) THEN 1 END)
         FROM main.run WHERE state COLLATE BINARY IN ('SUCCEEDED','NO_RESULT','FAILED','CANCELED','INTERRUPTED')
           AND terminal_at IS NOT NULL",
        params![start, end], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
    ).map_err(db_error)?;
    if invalid != 0 {
        return Err((
            "TODAY_STATISTICS_TIMESTAMP_INVALID",
            "运行库存在无效的终态 UTC 时间，无法确认今日统计".into(),
        ));
    }
    if [total, ok, ng, abnormal]
        .iter()
        .any(|&value| !(0..=MAX_EXACT_JS_INTEGER).contains(&value))
        || ok
            .checked_add(ng)
            .and_then(|value| value.checked_add(abnormal))
            != Some(total)
    {
        return Err((
            "TODAY_STATISTICS_INVALID",
            "今日统计数量超出可精确显示范围".into(),
        ));
    }
    tx.commit().map_err(db_error)?;
    Ok(
        json!({"available":true,"schema_version":version,"local_date":day,
        "total":total,"ok":ok,"ng":ng,"abnormal":abnormal}),
    )
}

/// Python's widget accepts UTC timestamps with one to six fractional digits;
/// the durable writer normally emits six. Invalid dates are never silently
/// omitted from an otherwise seemingly exact result.
fn valid_timestamp(value: &[u8]) -> bool {
    if !(22..=27).contains(&value.len())
        || value[4] != b'-'
        || value[7] != b'-'
        || value[10] != b'T'
        || value[13] != b':'
        || value[16] != b':'
        || value[19] != b'.'
        || value[value.len() - 1] != b'Z'
        || !value[20..value.len() - 1].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    fn number(value: &[u8]) -> Option<u32> {
        value.iter().try_fold(0u32, |number, byte| {
            if byte.is_ascii_digit() {
                Some(number * 10 + u32::from(*byte - b'0'))
            } else {
                None
            }
        })
    }
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        number(&value[0..4]),
        number(&value[5..7]),
        number(&value[8..10]),
        number(&value[11..13]),
        number(&value[14..16]),
        number(&value[17..19]),
    ) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    year > 0 && day > 0 && day <= days && hour < 24 && minute < 60 && second < 60
}

fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("RUN_HISTORY_DATABASE", format!("读取今日统计失败：{error}"))
}
fn cancel_error() -> RpcError {
    ("TODAY_STATISTICS_CANCELLED", "今日统计读取已取消".into())
}
fn clock_error() -> RpcError {
    ("TODAY_STATISTICS_CLOCK", "系统时间超出今日统计范围".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn memory() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=3;
            CREATE TABLE run(state TEXT, judgment TEXT, terminal_at TEXT);
            CREATE TABLE audio(id INTEGER); CREATE TABLE analysis_attempt(id INTEGER);",
        )
        .unwrap();
        conn
    }

    fn epoch(conn: &Connection, utc: &str) -> i64 {
        conn.query_row("SELECT unixepoch(?1)", [utc], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn fixed_east_eight_day_counts_terminal_states_and_current_manual_judgments() {
        let mut conn = memory();
        conn.execute_batch(
            "INSERT INTO run VALUES
            ('SUCCEEDED','PASS','2026-11-21T15:59:59.999999Z'),
            ('SUCCEEDED','PASS','2026-11-21T16:00:00.000000Z'),
            ('SUCCEEDED','FAIL','2026-11-22T00:00:00.000001Z'),
            ('CANCELED',NULL,'2026-11-22T06:00:00.123Z'),
            ('INTERRUPTED',NULL,'2026-11-22T15:59:59.999999Z'),
            ('NO_RESULT',NULL,'2026-11-22T15:59:59.999999Z'),
            ('FAILED',NULL,'2026-11-22T16:00:00.000000Z'),
            ('ACTIVE',NULL,NULL);",
        )
        .unwrap();
        let now = epoch(&conn, "2026-11-22T08:00:00Z");
        let first = count_at(&mut conn, now).unwrap();
        assert_eq!(first["local_date"], "2026-11-22");
        assert_eq!(
            (
                first["total"].as_i64(),
                first["ok"].as_i64(),
                first["ng"].as_i64(),
                first["abnormal"].as_i64()
            ),
            (Some(5), Some(1), Some(1), Some(3))
        );
        conn.execute("UPDATE run SET judgment='FAIL' WHERE judgment='PASS' AND terminal_at='2026-11-21T16:00:00.000000Z'",[]).unwrap();
        let changed = count_at(&mut conn, now).unwrap();
        assert_eq!(
            (changed["ok"].as_i64(), changed["ng"].as_i64()),
            (Some(0), Some(2))
        );
        let next = epoch(&conn, "2026-11-22T16:00:00Z");
        let tomorrow = count_at(&mut conn, next).unwrap();
        assert_eq!(
            (
                tomorrow["local_date"].as_str(),
                tomorrow["total"].as_i64(),
                tomorrow["abnormal"].as_i64()
            ),
            (Some("2026-11-23"), Some(1), Some(1))
        );
    }

    #[test]
    fn malformed_terminal_date_is_not_silently_counted_or_ignored() {
        let mut conn = memory();
        let now = epoch(&conn, "2026-11-22T08:00:00Z");
        for invalid in [
            "2026-02-30T01:02:03.000000Z",
            "2026-11-22T08:00:00+00:00",
            "bad",
        ] {
            conn.execute("INSERT INTO run VALUES('FAILED',NULL,?1)", [invalid])
                .unwrap();
            assert_eq!(
                count_at(&mut conn, now).unwrap_err().0,
                "TODAY_STATISTICS_TIMESTAMP_INVALID"
            );
            conn.execute("DELETE FROM run", []).unwrap();
        }
        assert!(valid_timestamp(b"2024-02-29T23:59:59.1Z"));
        assert!(!valid_timestamp(b"2025-02-29T23:59:59.1Z"));
    }

    #[test]
    fn short_fraction_at_midnight_is_assigned_to_the_right_day() {
        let mut conn = memory();
        conn.execute_batch(
            "INSERT INTO run VALUES
            ('SUCCEEDED','PASS','2026-11-21T16:00:00.0Z'),
            ('SUCCEEDED','FAIL','2026-11-22T16:00:00.0Z');",
        )
        .unwrap();
        let day = epoch(&conn, "2026-11-22T08:00:00Z");
        let counts = count_at(&mut conn, day).unwrap();
        assert_eq!(
            (
                counts["total"].as_i64(),
                counts["ok"].as_i64(),
                counts["ng"].as_i64()
            ),
            (Some(1), Some(1), Some(0))
        );
        let next = epoch(&conn, "2026-11-22T16:00:00Z");
        let counts = count_at(&mut conn, next).unwrap();
        assert_eq!(
            (counts["total"].as_i64(), counts["ng"].as_i64()),
            (Some(1), Some(1))
        );
    }

    #[test]
    fn cancellation_and_missing_database_are_distinct() {
        let path = std::env::temp_dir().join("today-statistics-missing-fixture-never-created.db");
        assert_eq!(
            read_with_cancellation(&path, || true).unwrap_err().0,
            "TODAY_STATISTICS_CANCELLED"
        );
        let directory = tempfile::tempdir().unwrap();
        let missing =
            read_with_cancellation(&directory.path().join("missing.db"), || false).unwrap();
        assert_eq!(missing["available"], false);
        assert!(missing["total"].is_null());
    }

    #[test]
    fn cancellation_interrupts_a_running_sql_scan() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_v2.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=3;
            CREATE TABLE run(state TEXT, judgment TEXT, terminal_at TEXT);
            CREATE TABLE audio(id INTEGER); CREATE TABLE analysis_attempt(id INTEGER);
            WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<2000)
            INSERT INTO run SELECT 'FAILED',NULL,'2026-11-22T08:00:00.000000Z' FROM n;",
        )
        .unwrap();
        drop(conn);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let error = read_with_cancellation(&path, move || seen.fetch_add(1, Ordering::SeqCst) >= 2)
            .unwrap_err();
        assert_eq!(error.0, "TODAY_STATISTICS_CANCELLED");
        assert!(calls.load(Ordering::SeqCst) >= 3);
    }
}
