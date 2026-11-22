//! Measurement rows and completed report projections in the job's private SQLite store.

use jingchen_backend::record_analysis::{
    archive_metrics::{ArchiveMeasurements, ArchiveMetric},
    ChannelRole,
};
use rusqlite::{params, Connection, Row, Statement};
use serde_json::{json, Value};

use super::{query, statistics};

const MAX_METRIC_VALUES: usize = 1_000_000;
const MAX_TEXT_BYTES: usize = 32 * 1024;
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const RECORD_ISSUE: (&str, &str, &str) = ("__record__", "记录状态", "");

pub(super) fn initialize(store: &Connection) -> Result<(), String> {
    store
        .execute_batch(
            "PRAGMA foreign_keys=ON;
         CREATE TABLE report_values (
             id INTEGER PRIMARY KEY,
             sequence INTEGER NOT NULL REFERENCES inputs(sequence), source_channel INTEGER NOT NULL,
             channel_label TEXT NOT NULL, metric_key TEXT NOT NULL, metric_label TEXT NOT NULL,
             metric_value REAL, metric_unit TEXT NOT NULL, status TEXT NOT NULL, error_message TEXT
         );
         CREATE INDEX report_values_order ON report_values(sequence,source_channel,metric_key,id);
         CREATE INDEX report_values_metrics ON report_values(metric_key,sequence,source_channel,id)
             WHERE status='ok';
         CREATE TABLE report_failures (result_id INTEGER PRIMARY KEY REFERENCES report_values(id));
         CREATE TABLE report_outliers (
             id INTEGER PRIMARY KEY, result_id INTEGER NOT NULL REFERENCES report_values(id),
             audio_data_id TEXT NOT NULL, source_channel INTEGER NOT NULL, metric_key TEXT NOT NULL,
             UNIQUE(audio_data_id,source_channel,metric_key)
         );",
        )
        .map_err(db_error)
}

const INSERT: &str = "INSERT INTO report_values(sequence,source_channel,channel_label,metric_key,
    metric_label,metric_value,metric_unit,status,error_message) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)";

pub(super) fn append(
    store: &mut Connection,
    sequence: i64,
    mut measurements: ArchiveMeasurements,
) -> Result<(), String> {
    let roles = measurements
        .observations
        .iter()
        .map(|item| item.role)
        .chain(measurements.issues.iter().map(|issue| issue.role));
    let mixed_pair = roles.clone().any(|role| role == ChannelRole::Sound)
        && roles.clone().any(|role| role == ChannelRole::Vibration);
    measurements
        .observations
        .retain(|item| item.value.is_finite());
    if measurements.observations.is_empty() && measurements.issues.is_empty() {
        return append_issue(store, sequence, true, "没有可用的有限指标值");
    }
    // Match legacy ordering within one record. Logical WAV column order
    // may be different from the marked physical input channel order.
    measurements
        .observations
        .sort_by_key(|item| (item.source_channel, item.metric.definition().0));
    let tx = store.transaction().map_err(db_error)?;
    {
        let mut insert = tx.prepare(INSERT).map_err(db_error)?;
        for item in measurements.observations {
            let (key, label, unit) = item.metric.definition();
            insert
                .execute(params![
                    sequence,
                    item.source_channel,
                    channel_label(item.source_channel, item.role, mixed_pair),
                    key,
                    label,
                    item.value,
                    unit,
                    "ok",
                    Option::<&str>::None
                ])
                .map_err(db_error)?;
        }
        for issue in measurements.issues {
            add_issue(
                &mut insert,
                sequence,
                i64::from(issue.source_channel),
                &channel_label(issue.source_channel, issue.role, mixed_pair),
                issue.metric,
                issue.skipped,
                &issue.message,
            )?;
        }
    }
    tx.commit().map_err(db_error)
}

pub(super) fn append_issue(
    store: &Connection,
    sequence: i64,
    skipped: bool,
    message: &str,
) -> Result<(), String> {
    let mut insert = store.prepare_cached(INSERT).map_err(db_error)?;
    add_issue(&mut insert, sequence, -1, "记录", None, skipped, message)
}

fn add_issue(
    insert: &mut Statement<'_>,
    sequence: i64,
    channel: i64,
    channel_label: &str,
    metric: Option<ArchiveMetric>,
    skipped: bool,
    message: &str,
) -> Result<(), String> {
    let (key, label, unit) = metric.map_or(RECORD_ISSUE, ArchiveMetric::definition);
    let status = if skipped { "skipped" } else { "failed" };
    let detail = if message.len() > MAX_TEXT_BYTES {
        let mut end = MAX_TEXT_BYTES - "…".len();
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &message[..end])
    } else {
        message.into()
    };
    insert
        .execute(params![
            sequence,
            channel,
            channel_label,
            key,
            label,
            Option::<f64>::None,
            unit,
            status,
            detail
        ])
        .map(|_| ())
        .map_err(db_error)
}

fn channel_label(source_channel: u16, role: ChannelRole, mixed_pair: bool) -> String {
    let number = u32::from(source_channel) + 1;
    match (mixed_pair, role) {
        (true, ChannelRole::Sound) => format!("麦克风(CH{number})"),
        (true, ChannelRole::Vibration) => format!("振动(CH{number})"),
        (false, _) => format!("CH{number}"),
    }
}

#[derive(Default)]
struct LabelCounts {
    ok: u64,
    ng: u64,
    not_labeled: u64,
}

fn count_labels(store: &Connection, cancelled: &dyn Fn() -> bool) -> Result<LabelCounts, String> {
    let mut counts = LabelCounts::default();
    let mut select = store
        .prepare("SELECT label FROM inputs ORDER BY sequence")
        .map_err(db_error)?;
    let mut rows = select.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        check_cancelled(cancelled)?;
        let value = row.get_ref(0).map_err(db_error)?;
        let label = match value {
            rusqlite::types::ValueRef::Text(text) => {
                std::str::from_utf8(text).map_err(|_| "历史标签不是有效的 UTF-8")?
            }
            _ => "",
        };
        // Same Python whitespace semantics as the simple page count.
        match label
            .trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
        {
            "OK" => counts.ok += 1,
            "NG" => counts.ng += 1,
            _ => counts.not_labeled += 1,
        }
    }
    Ok(counts)
}

pub(super) fn summarize(
    store: &mut Connection,
    filters: &Value,
    generated_at: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, String> {
    check_cancelled(cancelled)?;
    let labels = count_labels(store, cancelled)?;
    let total = labels.ok + labels.ng + labels.not_labeled;
    let tx = store.transaction().map_err(db_error)?;
    // Distinct per status. A partially measured recording can count as both
    // valid and failed/skipped. This is the legacy report's count semantics.
    let (valid, skipped, failed): (u64, u64, u64) = tx
        .query_row(
            "SELECT count(DISTINCT CASE WHEN m.status='ok' THEN i.audio_data_id END),
                count(DISTINCT CASE WHEN m.status='skipped' THEN i.audio_data_id END),
                count(DISTINCT CASE WHEN m.status='failed' THEN i.audio_data_id END)
         FROM report_values m JOIN inputs i ON i.sequence=m.sequence",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(db_error)?;
    check_cancelled(cancelled)?;
    tx.execute_batch(
        "DELETE FROM report_failures;
         DELETE FROM report_outliers;
         INSERT INTO report_failures(result_id)
         SELECT min(m.id) FROM report_values m JOIN inputs i ON i.sequence=m.sequence
         WHERE m.status IN ('failed','skipped')
         GROUP BY i.audio_data_id,m.source_channel,m.metric_key,m.status,m.error_message;",
    )
    .map_err(db_error)?;
    let stats = distributions(&tx, cancelled)?;
    check_cancelled(cancelled)?;
    let failure_count = RowKind::Failure.count(&tx)?;
    let outlier_count = RowKind::Outlier.count(&tx)?;
    tx.commit().map_err(db_error)?;
    Ok(json!({
        "filters":filters,"generated_at":generated_at,"total_records":total,
        "valid_record_count":valid,"skipped_record_count":skipped,"failed_record_count":failed,
        "label_counts":{"ok":labels.ok,"ng":labels.ng,"not_labeled":labels.not_labeled},
        "stats":stats,"failure_count":failure_count,"outlier_count":outlier_count,
    }))
}

fn distributions(store: &Connection, cancelled: &dyn Fn() -> bool) -> Result<Vec<Value>, String> {
    let mut select = store
        .prepare(
            "SELECT id,metric_value FROM report_values WHERE status='ok' AND metric_key=?1
         ORDER BY sequence,source_channel,id",
        )
        .map_err(db_error)?;
    let mut mark_outlier = store
        .prepare(
            "INSERT INTO report_outliers(result_id,audio_data_id,source_channel,metric_key)
         SELECT m.id,i.audio_data_id,m.source_channel,m.metric_key
         FROM report_values m JOIN inputs i ON i.sequence=m.sequence WHERE m.id=?1
         ON CONFLICT(audio_data_id,source_channel,metric_key) DO NOTHING",
        )
        .map_err(db_error)?;
    let mut stats = Vec::with_capacity(ArchiveMetric::ALL.len());
    for metric in ArchiveMetric::ALL {
        check_cancelled(cancelled)?;
        let (key, label, unit) = metric.definition();
        let mut rows = select.query([key]).map_err(db_error)?;
        let mut values = Vec::new();
        let mut ids = Vec::<i64>::new();
        while let Some(row) = rows.next().map_err(db_error)? {
            check_cancelled(cancelled)?;
            if values.len() == MAX_METRIC_VALUES {
                return Err(format!("指标“{label}”超过 100 万条测值，请缩小筛选范围"));
            }
            ids.push(row.get(0).map_err(db_error)?);
            values.push(row.get(1).map_err(db_error)?);
        }
        drop(rows);
        if values.is_empty() {
            continue;
        }
        // Numeric values and their row IDs for one metric only. The rest
        // of the rows, including label/outlier detail, stay in SQLite.
        let distribution = statistics::compute(&values);
        check_cancelled(cancelled)?;
        for &index in &distribution.outlier_indices {
            check_cancelled(cancelled)?;
            mark_outlier.execute([ids[index]]).map_err(db_error)?;
        }
        let normal_available =
            !distribution.normal_x.is_empty() && !distribution.normal_y.is_empty();
        stats.push(json!({
            "group_key":json!(["metric",null,key,null]).to_string(),
            "product_model":"所选型号","channel_label":"全部通道",
            "metric_key":key,"metric_label":label,"metric_unit":unit,"n":distribution.n,
            "mean":distribution.mean,"std":distribution.std,"min":distribution.min,"max":distribution.max,
            "p5":distribution.p5,"p50":distribution.p50,"p95":distribution.p95,
            "histogram_bins":distribution.histogram_bins,"histogram_counts":distribution.histogram_counts,
            "normal_x":distribution.normal_x,"normal_y":distribution.normal_y,"normal_available":normal_available,
        }));
    }
    Ok(stats)
}

#[derive(Clone, Copy)]
pub(super) enum RowKind {
    All,
    Failure,
    Outlier,
}

const ROW_COLUMNS: &str = "SELECT i.audio_data_id,i.record_date,i.product_model,i.barcode,
    i.label,i.label_source,i.analyse_config,m.channel_label,m.metric_key,m.metric_label,
    m.metric_value,m.metric_unit,m.status,m.error_message ";

impl RowKind {
    fn rows_sql(self) -> &'static str {
        match self {
            Self::All => {
                "FROM report_values m JOIN inputs i ON i.sequence=m.sequence
                           ORDER BY m.sequence,m.source_channel,m.metric_key,m.id"
            }
            Self::Failure => {
                "FROM report_failures f JOIN report_values m ON m.id=f.result_id
                               JOIN inputs i ON i.sequence=m.sequence ORDER BY f.result_id"
            }
            Self::Outlier => {
                "FROM report_outliers o JOIN report_values m ON m.id=o.result_id
                               JOIN inputs i ON i.sequence=m.sequence ORDER BY o.id"
            }
        }
    }

    fn count(self, store: &Connection) -> Result<u64, String> {
        let sql = match self {
            Self::All => "SELECT count(*) FROM report_values",
            Self::Failure => "SELECT count(*) FROM report_failures",
            Self::Outlier => "SELECT count(*) FROM report_outliers",
        };
        store.query_row(sql, [], |row| row.get(0)).map_err(db_error)
    }
}

pub(super) fn page(
    store: &Connection,
    params: &Value,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, String> {
    check_cancelled(cancelled)?;
    let kind = match params["kind"].as_str() {
        Some("failure") => RowKind::Failure,
        Some("outlier") => RowKind::Outlier,
        _ => return Err("请选择失败、跳过或离群明细".into()),
    };
    let page = query::page(params);
    let page_size = query::page_size(params);
    let mut select = store
        .prepare(&format!(
            "{ROW_COLUMNS}{} LIMIT ?1 OFFSET ?2",
            kind.rows_sql()
        ))
        .map_err(db_error)?;
    let mut rows = select
        .query(params![page_size as i64, ((page - 1) * page_size) as i64])
        .map_err(db_error)?;
    let mut bytes = 0usize;
    let mut result = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        check_cancelled(cancelled)?;
        let entry = detail(row)?;
        bytes += serde_json::to_vec(&entry)
            .map_err(|error| error.to_string())?
            .len()
            + 1;
        if bytes > MAX_PAGE_BYTES {
            return Err("统计明细页过大，请减少每页条数".into());
        }
        result.push(entry);
    }
    let total = kind.count(store)?;
    Ok(json!({"page":page,"page_size":page_size,"total":total,"rows":result}))
}

pub(super) fn visit_rows(
    store: &Connection,
    kind: RowKind,
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(Value) -> Result<(), String>,
) -> Result<(), String> {
    check_cancelled(cancelled)?;
    let mut select = store
        .prepare(&format!("{ROW_COLUMNS}{}", kind.rows_sql()))
        .map_err(db_error)?;
    let mut rows = select.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        check_cancelled(cancelled)?;
        visit(detail(row)?)?;
    }
    check_cancelled(cancelled)
}

fn detail(row: &Row<'_>) -> Result<Value, String> {
    let text = |index| -> Result<Option<&str>, String> {
        match row.get_ref(index).map_err(db_error)? {
            rusqlite::types::ValueRef::Null => Ok(None),
            rusqlite::types::ValueRef::Text(bytes) if bytes.len() <= MAX_TEXT_BYTES => {
                std::str::from_utf8(bytes)
                    .map(Some)
                    .map_err(|_| "统计明细不是有效的 UTF-8".into())
            }
            _ => Err("统计明细文本字段格式无效或超过 32 KiB".into()),
        }
    };
    let numeric: Option<f64> = row.get(10).map_err(db_error)?;
    Ok(json!({
        "audio_data_id":text(0)?,"record_date":text(1)?,"product_model":text(2)?,"barcode":text(3)?,
        "label":text(4)?,"label_source":text(5)?,"analyse_config":text(6)?,"channel_label":text(7)?,
        "metric_key":text(8)?,"metric_label":text(9)?,"metric_value":numeric,"metric_unit":text(11)?,
        "status":text(12)?,"error_message":text(13)?,
    }))
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if cancelled() {
        Err("统计已取消".into())
    } else {
        Ok(())
    }
}

fn db_error(error: rusqlite::Error) -> String {
    format!("无法读取或保存临时统计结果：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::record_analysis::archive_metrics::{
        ArchiveMetricIssue, ArchiveObservation,
    };

    fn store() -> Connection {
        let store = Connection::open_in_memory().unwrap();
        store
            .execute_batch(
                "CREATE TABLE inputs (
                 sequence INTEGER PRIMARY KEY, audio_data_id TEXT NOT NULL, file_path TEXT NOT NULL,
                 sample_rate INTEGER NOT NULL, record_date TEXT, product_model TEXT, barcode TEXT,
                 label TEXT, label_source TEXT, analyse_config TEXT, config_content TEXT,
                 config_too_large INTEGER NOT NULL
             );",
            )
            .unwrap();
        initialize(&store).unwrap();
        store
    }

    fn input(store: &Connection, sequence: i64, id: &str, label: Option<&str>) {
        store.execute(
            "INSERT INTO inputs(sequence,audio_data_id,file_path,sample_rate,product_model,label,
                barcode,config_too_large) VALUES(?1,?2,'fixture.wav',48000,'M1',?3,'00042',0)",
            params![sequence,id,label],
        ).unwrap();
    }

    fn sound(value: f64) -> ArchiveObservation {
        ArchiveObservation {
            source_channel: 5,
            role: ChannelRole::Sound,
            metric: ArchiveMetric::SplAverage,
            value,
        }
    }

    #[test]
    fn summary_counts_overlapping_states_and_materializes_exact_paged_outliers() {
        let mut store = store();
        for value in 0..20 {
            let label = if value % 2 == 0 { "\u{1c} OK " } else { "NG" };
            let id = format!("record-{value}");
            input(&store, value + 1, &id, Some(label));
            append(
                &mut store,
                value + 1,
                ArchiveMeasurements {
                    observations: vec![sound(value as f64)],
                    issues: Vec::new(),
                },
            )
            .unwrap();
        }
        for _ in 0..2 {
            append_issue(&store, 1, false, "振动主频不可用").unwrap();
            append_issue(&store, 2, true, "无校准").unwrap();
        }
        let filters = json!({"product_models":["M1"]});
        let summary = summarize(&mut store, &filters, "本次生成", &|| false).unwrap();
        assert_eq!(summary["total_records"], 20);
        assert_eq!(summary["valid_record_count"], 20);
        assert_eq!(summary["failed_record_count"], 1);
        assert_eq!(summary["skipped_record_count"], 1);
        assert_eq!(
            summary["label_counts"],
            json!({"ok":10,"ng":10,"not_labeled":0})
        );
        assert_eq!(summary["failure_count"], 2);
        assert_eq!(summary["outlier_count"], 2);
        assert_eq!(summary["stats"][0]["n"], 20);
        assert_eq!(summary["stats"][0]["p50"], 9.5);
        assert_eq!(summary["filters"], filters);

        let low = page(
            &store,
            &json!({"kind":"outlier","page_size":1,"page":1}),
            &|| false,
        )
        .unwrap();
        let high = page(
            &store,
            &json!({"kind":"outlier","page_size":1,"page":2}),
            &|| false,
        )
        .unwrap();
        assert_eq!(low["total"], 2);
        assert_eq!(low["rows"][0]["audio_data_id"], "record-0");
        assert_eq!(high["rows"][0]["audio_data_id"], "record-19");
        let broken = page(&store, &json!({"kind":"failure"}), &|| false).unwrap();
        assert_eq!(broken["rows"].as_array().unwrap().len(), 2);
        assert_eq!(broken["rows"][1]["status"], "skipped");
        assert!(broken["rows"][0]["metric_value"].is_null());
    }

    #[test]
    fn export_streams_legacy_columns_with_frozen_physical_lane_labels() {
        let mut store = store();
        input(&store, 1, "rotation", None);
        append(
            &mut store,
            1,
            ArchiveMeasurements {
                observations: vec![
                    sound(60.0),
                    ArchiveObservation {
                        source_channel: 0,
                        role: ChannelRole::Vibration,
                        metric: ArchiveMetric::VibrationRms,
                        value: 0.2,
                    },
                ],
                issues: vec![ArchiveMetricIssue {
                    source_channel: 5,
                    role: ChannelRole::Sound,
                    metric: Some(ArchiveMetric::SplPeak),
                    skipped: true,
                    message: "缺少一个指标".into(),
                }],
            },
        )
        .unwrap();
        let mut entries = Vec::new();
        visit_rows(&store, RowKind::All, &|| false, |row| {
            entries.push(row);
            Ok(())
        })
        .unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["channel_label"], "振动(CH1)");
        assert_eq!(entries[1]["channel_label"], "麦克风(CH6)");
        assert_eq!(entries[1]["metric_key"], "spl_average_db");
        assert_eq!(entries[2]["metric_key"], "spl_peak_db");
        assert_eq!(entries[2]["status"], "skipped");
        assert!(entries[2]["metric_value"].is_null());
        assert_eq!(entries[2]["barcode"], "00042");
        assert!(entries[2]["label"].is_null());
        let keys = entries[2].as_object().unwrap();
        assert_eq!(keys.len(), 14);
        for key in [
            "audio_data_id",
            "record_date",
            "product_model",
            "barcode",
            "label",
            "label_source",
            "analyse_config",
            "channel_label",
            "metric_key",
            "metric_label",
            "metric_value",
            "metric_unit",
            "status",
            "error_message",
        ] {
            assert!(keys.contains_key(key), "{key}");
        }
        let summary = summarize(&mut store, &json!({}), "generated", &|| false).unwrap();
        assert_eq!(summary["valid_record_count"], 1);
        assert_eq!(summary["skipped_record_count"], 1);
        assert_eq!(summary["stats"].as_array().unwrap().len(), 2);
        let failure = page(&store, &json!({"kind":"failure"}), &|| false).unwrap();
        assert_eq!(failure["rows"][0], entries[2]);

        let cancelled = std::cell::Cell::new(false);
        assert!(visit_rows(&store, RowKind::All, &|| cancelled.get(), |_| {
            cancelled.set(true);
            Ok(())
        })
        .is_err());
        assert!(summarize(&mut store, &json!({}), "cancelled", &|| true).is_err());
    }
}
