use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

/// Convert one clock reading to calendar time and its original microseconds.
/// This query performs calendar conversion only, even inside a transaction.
pub fn timestamp_parts(
    conn: &Connection,
    time: SystemTime,
    offset_seconds: i64,
) -> Result<(String, u32), String> {
    let elapsed = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "系统时间早于 Unix 纪元")?;
    let seconds = i64::try_from(elapsed.as_secs()).ok()
        .and_then(|seconds| seconds.checked_add(offset_seconds))
        .ok_or("系统时间超出支持范围")?;
    let date: Option<String> = conn
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%S', ?1, 'unixepoch')",
            [seconds],
            |row| row.get(0),
        )
        .map_err(|error| format!("无法转换记录时间：{error}"))?;
    Ok((date.ok_or("系统时间超出支持范围")?, elapsed.subsec_micros()))
}
