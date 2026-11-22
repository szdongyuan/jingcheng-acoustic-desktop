//! Copy report inputs out of the live database before opening or analysing audio.

use std::{path::Path, sync::Arc};

use rusqlite::{params, params_from_iter, types::ToSqlOutput, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::database;

const MAX_CONFIG_BYTES: i64 = 8 * 1024 * 1024;
const MAX_CALIBRATION_BYTES: i64 = 2 * 1024 * 1024;

pub(super) type CancelCheck = database::QueryCancellation;

pub(super) struct Input {
    pub(super) sequence: i64,
    pub(super) audio_data_id: String,
    pub(super) file_path: String,
    pub(super) sample_rate: i64,
    pub(super) config_content: Option<String>,
    pub(super) config_too_large: bool,
}

pub(super) fn snapshot(
    database_path: &Path,
    store: &mut Connection,
    filters: &Value,
    cancelled: CancelCheck,
    mut progress: impl FnMut(u64),
) -> Result<(u64, Connection), String> {
    let source = database::open_report_source(database_path, Arc::clone(&cancelled))?;
    let dest = store.transaction().map_err(db_error)?;
    dest.execute_batch(
        "CREATE TABLE inputs (
             sequence INTEGER PRIMARY KEY,
             audio_data_id TEXT NOT NULL, file_path TEXT NOT NULL, sample_rate INTEGER NOT NULL,
             record_date TEXT, product_model TEXT, barcode TEXT, label TEXT, label_source TEXT,
             analyse_config TEXT, config_content TEXT, config_too_large INTEGER NOT NULL
         );
         CREATE TABLE calibration (hardware_id INTEGER PRIMARY KEY, mic_cal TEXT);",
    )
    .map_err(db_error)?;
    let parameters = json!({"filters": filters});
    let count =
        database::with_record_filter(&source, &parameters, Some(cancelled.clone()), |filter| {
            let tx = source.unchecked_transaction().map_err(db_error)?;
            let count = copy_inputs(&tx, &dest, filter, &cancelled, &mut progress)?;
            if count > 0 {
                copy_calibration(&tx, &dest, &cancelled)?;
            }
            tx.commit().map_err(db_error)?;
            Ok(count)
        })?;
    check_cancelled(&cancelled)?;
    dest.commit().map_err(db_error)?;
    source.progress_handler(1_000, Some(move || cancelled()));
    Ok((count, source))
}

pub(super) fn verify_input(source: &Connection, input: &Input) -> Result<bool, String> {
    source.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM audio_data_table WHERE audio_data_id=?1 COLLATE BINARY
         AND file_path=?2 COLLATE BINARY AND sample_rate=?3 AND config_content COLLATE BINARY IS ?4)",
    ).map_err(db_error)?.query_row(params![
        input.audio_data_id, input.file_path, input.sample_rate, input.config_content,
    ], |row| row.get(0)).map_err(db_error)
}

fn copy_inputs(
    source: &Connection,
    dest: &Connection,
    mut filter: database::RecordFilter,
    cancelled: &CancelCheck,
    progress: &mut impl FnMut(u64),
) -> Result<u64, String> {
    // Bound a single corrupt config without losing the rest of the report.
    // Insert its metadata so the detail can name the failed recording.
    let mut select = source.prepare(&format!(
        "SELECT audio_data_id, file_path, sample_rate, record_date, product_model, barcode,
           labels, label_source, analyse_config,
           CASE WHEN length(CAST(config_content AS BLOB)) <= {MAX_CONFIG_BYTES} THEN config_content END,
           coalesce(length(CAST(config_content AS BLOB)) > {MAX_CONFIG_BYTES}, 0)
         FROM audio_data_table{} ORDER BY {}", filter.clause, database::RECORD_ORDER,
    )).map_err(db_error)?;
    let mut rows = select
        .query(params_from_iter(filter.args.drain(..)))
        .map_err(db_error)?;
    let mut insert = dest
        .prepare(
            "INSERT INTO inputs (audio_data_id, file_path, sample_rate, record_date, product_model,
           barcode, label, label_source, analyse_config, config_content, config_too_large)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .map_err(db_error)?;
    let mut count = 0;
    while let Some(row) = rows.next().map_err(db_error)? {
        check_cancelled(cancelled)?;
        let values = (0..11)
            .map(|index| row.get_ref(index).map(ToSqlOutput::Borrowed))
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        insert.execute(params_from_iter(values)).map_err(db_error)?;
        count += 1;
        if count % 32 == 0 {
            progress(count);
        }
    }
    progress(count);
    Ok(count)
}

fn copy_calibration(
    source: &Connection,
    dest: &Connection,
    cancelled: &CancelCheck,
) -> Result<(), String> {
    let mut select = source
        .prepare(&format!(
            "SELECT hardware_id, CASE WHEN length(CAST(mic_cal AS BLOB)) <= {MAX_CALIBRATION_BYTES}
                                  THEN mic_cal END FROM input_hardware_table",
        ))
        .map_err(db_error)?;
    let mut rows = select.query([]).map_err(db_error)?;
    let mut insert = dest
        .prepare("INSERT INTO calibration VALUES (?, ?)")
        .map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        check_cancelled(cancelled)?;
        let id: i64 = row.get(0).map_err(db_error)?;
        let calibration: Option<String> = row.get(1).map_err(db_error)?;
        insert.execute(params![id, calibration]).map_err(db_error)?;
    }
    Ok(())
}

pub(super) fn input_after(store: &Connection, sequence: i64) -> Result<Option<Input>, String> {
    store.prepare_cached(
        "SELECT sequence, audio_data_id, file_path, sample_rate, config_content, config_too_large
         FROM inputs WHERE sequence > ? ORDER BY sequence LIMIT 1",
    ).map_err(db_error)?.query_row([sequence], |row| Ok(Input {
        sequence: row.get(0)?, audio_data_id: row.get(1)?, file_path: row.get(2)?,
        sample_rate: row.get(3)?, config_content: row.get(4)?, config_too_large: row.get(5)?,
    })).optional().map_err(db_error)
}

pub(super) fn calibration(store: &Connection, hardware_id: Option<i64>) -> Result<Value, String> {
    let Some(hardware_id) = hardware_id else {
        return Ok(Value::Null);
    };
    let content: Option<String> = store
        .prepare_cached("SELECT mic_cal FROM calibration WHERE hardware_id = ?")
        .map_err(db_error)?
        .query_row([hardware_id], |row| row.get(0))
        .optional()
        .map_err(db_error)?
        .flatten();
    Ok(content
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or(Value::Null))
}

pub(super) fn models(source: &Connection, parameters: &Value) -> Result<Value, String> {
    let query = parameters["query"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    let page = page(parameters);
    let page_size = page_size(parameters);
    let pattern = format!(
        "%{}%",
        query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let predicate = "product_model IS NOT NULL AND trim(product_model) != '' AND product_model LIKE ? ESCAPE '\\'";
    let tx = source.unchecked_transaction().map_err(db_error)?;
    let total: u64 = tx
        .query_row(
            &format!(
                "SELECT count(DISTINCT product_model) FROM audio_data_table WHERE {predicate}"
            ),
            [&pattern],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let models = {
        let mut statement = tx
            .prepare(&format!(
                "SELECT DISTINCT product_model FROM audio_data_table WHERE {predicate}
             ORDER BY product_model COLLATE NOCASE, product_model LIMIT ? OFFSET ?",
            ))
            .map_err(db_error)?;
        let rows = statement
            .query_map(params![pattern, page_size, (page - 1) * page_size], |row| {
                row.get::<_, String>(0)
            })
            .map_err(db_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?
    };
    tx.commit().map_err(db_error)?;
    Ok(json!({"models": models, "total": total, "page": page, "page_size": page_size}))
}

pub(super) fn page(parameters: &Value) -> u64 {
    parameters["page"]
        .as_u64()
        .unwrap_or(1)
        .clamp(1, i64::MAX as u64 / 200)
}

pub(super) fn page_size(parameters: &Value) -> u64 {
    parameters["page_size"].as_u64().unwrap_or(50).clamp(1, 200)
}

fn check_cancelled(cancelled: &CancelCheck) -> Result<(), String> {
    if cancelled() {
        return Err("统计已取消".into());
    }
    Ok(())
}

fn db_error(error: rusqlite::Error) -> String {
    format!("无法读取历史统计数据：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_record_must_still_reference_the_path_and_config_when_opened() {
        let source = Connection::open_in_memory().unwrap();
        source
            .execute_batch(
                "CREATE TABLE audio_data_table (audio_data_id TEXT PRIMARY KEY, file_path TEXT,
                sample_rate INTEGER, config_content TEXT, labels TEXT);
             INSERT INTO audio_data_table VALUES ('1', 'fixture.wav', 48000, '{}', 'OK');",
            )
            .unwrap();
        let input = Input {
            sequence: 1,
            audio_data_id: "1".into(),
            file_path: "fixture.wav".into(),
            sample_rate: 48000,
            config_content: Some("{}".into()),
            config_too_large: false,
        };
        assert!(verify_input(&source, &input).unwrap());
        source
            .execute("UPDATE audio_data_table SET labels='NG'", [])
            .unwrap();
        assert!(verify_input(&source, &input).unwrap());
        source
            .execute(
                "UPDATE audio_data_table SET config_content=?",
                [r#"{"different":1}"#],
            )
            .unwrap();
        assert!(!verify_input(&source, &input).unwrap());
    }
}
