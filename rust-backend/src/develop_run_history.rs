//! Read-only projection of develop's run persistence database.
//!
//! The archive projects database rows. The result history can also read the
//! four card measurements and two averages from verified analysis results.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use rusqlite::{
    limits::Limit, params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags,
    OptionalExtension, Row, Transaction,
};
use serde::{
    de::{Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{json, value::RawValue, Value};

use crate::ai_settings::MAX_MULTI_AI_MODELS;
use crate::develop_run_judgment::{develop_run_id, develop_uuid, read_saved_result};

const APPLICATION_ID: i64 = 1_245_924_688;
const DEFAULT_PAGE_SIZE: usize = 20;
const MAX_PAGE_SIZE: usize = 32;
const MAX_ARCHIVE_PAGE_SIZE: usize = 200;
const MAX_SELECTED_CONFIGS: usize = 100;
const MAX_SNAPSHOT_BYTES: i64 = 1024 * 1024;
const MAX_SHORT_TEXT_BYTES: usize = 4096;
const QUERY_WINDOW: Duration = Duration::from_secs(2);
const CARD_RESULT_BYTES: u64 = 12 * 1024 * 1024;
const CARD_SUMMARY_CACHE_CAPACITY: usize = 512;
const CARD_SUMMARY_SETTLE_WINDOW: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Serialize)]
struct ArchiveAiModelScore {
    display_name: String,
    is_deciding: bool,
    is_headline: bool,
    status: String,
    score: Option<f64>,
    passed: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ArchiveAiSummary {
    score: Option<f64>,
    models: Option<Vec<ArchiveAiModelScore>>,
}

#[derive(Clone, Eq, PartialEq, Hash)]
struct CardSummaryCacheKey {
    base_dir: PathBuf,
    attempt_id: String,
    judgment: String,
    stored_result: String,
}

struct CachedCardSummaryEntry {
    key: CardSummaryCacheKey,
    artifact_meta: Option<(PathBuf, u64, SystemTime)>,
    displayed_config_id: Option<i64>,
    summary: Option<HistoryCardSummary>,
    archive_ai: ArchiveAiSummary,
}

#[derive(Default)]
struct CardSummaryCache {
    entries: VecDeque<CachedCardSummaryEntry>,
}

impl CardSummaryCache {
    fn get_if_valid(
        &mut self,
        key: &CardSummaryCacheKey,
    ) -> Option<(Option<i64>, Option<HistoryCardSummary>, ArchiveAiSummary)> {
        let index = self.entries.iter().position(|entry| &entry.key == key)?;
        if let Some((path, expected_len, expected_mtime)) = &self.entries[index].artifact_meta {
            let Ok(meta) = fs::symlink_metadata(path) else {
                self.entries.remove(index);
                return None;
            };
            let Ok(modified) = meta.modified() else {
                self.entries.remove(index);
                return None;
            };
            if !meta.is_file() || meta.len() != *expected_len || modified != *expected_mtime {
                self.entries.remove(index);
                return None;
            }
        }
        let entry = self.entries.remove(index).expect("located cache index");
        let result = (
            entry.displayed_config_id,
            entry.summary.clone(),
            entry.archive_ai.clone(),
        );
        self.entries.push_back(entry);
        Some(result)
    }

    fn insert(&mut self, entry: CachedCardSummaryEntry) {
        if let Some(index) = self.entries.iter().position(|existing| existing.key == entry.key) {
            self.entries.remove(index);
        } else if self.entries.len() >= CARD_SUMMARY_CACHE_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }
}

fn card_summary_cache() -> &'static Mutex<CardSummaryCache> {
    static CACHE: OnceLock<Mutex<CardSummaryCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CardSummaryCache::default()))
}

fn settled_artifact_metadata(
    db_path: &Path,
    stored_result: &str,
) -> Option<Option<(PathBuf, u64, SystemTime)>> {
    #[derive(Deserialize)]
    struct ArtifactPathHint<'a> {
        schema: &'a str,
        artifact_file: &'a str,
        compressed_bytes: u64,
    }
    if !stored_result.contains("analysis-result-artifact/v1")
        && stored_result.trim_start().starts_with('{')
    {
        return Some(None);
    }
    let hint = serde_json::from_str::<ArtifactPathHint<'_>>(stored_result).ok()?;
    if hint.schema != "analysis-result-artifact/v1" {
        return None;
    }
    let path = db_path.parent()?.join("run_results").join(hint.artifact_file);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() != hint.compressed_bytes {
        return None;
    }
    let modified = meta.modified().ok()?;
    let settled = SystemTime::now()
        .duration_since(modified)
        .ok()
        .is_some_and(|age| age >= CARD_SUMMARY_SETTLE_WINDOW);
    settled.then_some(Some((path, hint.compressed_bytes, modified)))
}

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    accepted_at: String,
    run_id: String,
}

struct Query {
    selected: Vec<i64>,
    limit: usize,
    cursor: Option<Cursor>,
    run_id: Option<String>,
    include_summaries: bool,
    archive: Option<ArchiveFilters>,
}

impl Query {
    fn parse(params: &Value, archive: Option<ArchiveFilters>) -> Result<Self> {
        let ids: &[Value] = if archive.is_some() {
            &[]
        } else {
            params["config_ids"]
                .as_array()
                .filter(|values| values.len() <= MAX_SELECTED_CONFIGS)
                .ok_or_else(|| invalid("请选择至多 100 个历史配置"))?
        };
        let mut seen = BTreeSet::new();
        let mut selected = Vec::with_capacity(ids.len());
        for id in ids {
            let id = id
                .as_str()
                .and_then(|text| {
                    let number = text.parse::<i64>().ok()?;
                    (number > 0 && number.to_string() == text).then_some(number)
                })
                .filter(|id| seen.insert(*id))
                .ok_or_else(|| invalid("历史配置 ID 无效或重复"))?;
            selected.push(id);
        }
        let max_limit = if archive.is_some() { MAX_ARCHIVE_PAGE_SIZE } else { MAX_PAGE_SIZE };
        let limit = match params.get("limit") {
            None => DEFAULT_PAGE_SIZE,
            Some(value) => value
                .as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .filter(|count| (1..=max_limit).contains(count))
                .ok_or_else(|| invalid(&format!("每页记录数应为 1 至 {max_limit}")))?,
        };
        let cursor = match params.get("cursor") {
            Some(value) if !value.is_null() => {
                let cursor: Cursor = serde_json::from_value(value.clone())
                    .map_err(|_| invalid("历史记录翻页位置无效"))?;
                if bounded_text(&cursor.accepted_at, 64).is_none()
                    || bounded_text(&cursor.run_id, 128).is_none()
                {
                    return Err(invalid("历史记录翻页位置无效"));
                }
                Some(cursor)
            }
            _ => None,
        };
        let run_id = match params.get("run_id") {
            None => None,
            Some(value) if archive.is_none() && cursor.is_none() => Some(value.as_str()
                .filter(|id| develop_run_id(id))
                .ok_or_else(|| invalid("运行记录 ID 无效"))?.to_owned()),
            Some(_) => return Err(invalid("精确运行记录查询不支持翻页或归档筛选")),
        };
        Ok(Self {
            selected,
            limit,
            cursor,
            run_id,
            include_summaries: archive.is_none() && params["include_summaries"] == true,
            archive,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ArchiveFilters {
    sn: Option<String>,
    model: Option<String>,
    model_exact: Option<String>,
    fault_type: Option<String>,
    judgment: Option<String>,
    judgments: Option<Vec<String>>,
    accepted_from_utc: Option<String>,
    accepted_before_utc: Option<String>,
}

impl ArchiveFilters {
    fn parse(value: Option<&Value>) -> Result<Self> {
        let filters: Self = value.map_or(Ok(Self::default()), |value| {
            serde_json::from_value(value.clone()).map_err(|_| invalid("数据管理筛选参数无效"))
        })?;
        if [&filters.sn, &filters.model, &filters.model_exact, &filters.fault_type]
            .into_iter()
            .flatten()
            .any(|text| bounded_text(text, MAX_SHORT_TEXT_BYTES).is_none())
            || !matches!(
                filters.judgment.as_deref(),
                None | Some("PASS" | "FAIL" | "unjudged")
            )
            || (filters.model.is_some() && filters.model_exact.is_some())
            || filters.judgments.as_ref().is_some_and(|values| {
                filters.judgment.is_some() || values.len() > 3
                    || values.iter().any(|value| !matches!(value.as_str(), "PASS" | "FAIL" | "unjudged"))
                    || values.iter().collect::<BTreeSet<_>>().len() != values.len()
            })
            || [&filters.accepted_from_utc, &filters.accepted_before_utc]
                .into_iter()
                .flatten()
                .any(|value| !valid_filter_time(value))
            || matches!((&filters.accepted_from_utc, &filters.accepted_before_utc), (Some(from), Some(before)) if from >= before)
        {
            return Err(invalid("请核对数据管理筛选条件"));
        }
        Ok(filters)
    }
}

fn valid_filter_time(value: &str) -> bool {
    value.len() == 19
        && value.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
        10 => byte == b'T',
            13 | 16 => byte == b':',
            _ => byte.is_ascii_digit(),
        })
}

#[allow(dead_code)]
pub(crate) fn list(db_path: &Path, params: &Value) -> Result<Value> {
    list_with_cancellation(db_path, params, || false)
}

pub(crate) fn list_with_cancellation(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value> {
    read_history(db_path, Query::parse(params, None)?, cancelled)
}

pub(crate) fn archive_with_cancellation(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value> {
    let filters = ArchiveFilters::parse(params.get("filters"))?;
    read_history(db_path, Query::parse(params, Some(filters))?, cancelled)
}

const MAX_SELECT_IDS: usize = 10_000;

pub(crate) fn archive_select_ids_with_cancellation(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value> {
    let filters = ArchiveFilters::parse(params.get("filters"))?;
    let limit = match params.get("limit") {
        None => MAX_SELECT_IDS,
        Some(value) => value
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| (1..=MAX_SELECT_IDS).contains(count))
            .ok_or_else(|| invalid(&format!("全选记录数应为 1 至 {MAX_SELECT_IDS}")))?,
    };
    if cancelled() {
        return Err(cancelled_error());
    }
    let Some(mut conn) = open_read_only(db_path)? else {
        return Ok(json!({
            "available": false,
            "reason": "database_missing",
            "run_ids": [],
            "total_matched": 0,
            "truncated": false
        }));
    };
    let deadline = Instant::now() + QUERY_WINDOW;
    let interrupt = cancelled.clone();
    conn.progress_handler(500, Some(move || interrupt() || Instant::now() >= deadline));
    let result = (|| -> Result<(Vec<String>, i64, bool)> {
        let tx = conn.transaction().map_err(db_error)?;
        schema_version(&tx)?;
        let mut conditions = Vec::new();
        let mut args = Vec::new();
        push_archive_filters(&filters, &mut conditions, &mut args);
        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let total_matched: i64 = tx
            .query_row(
                &format!("SELECT COUNT(*) FROM main.run {where_clause}"),
                params_from_iter(&args),
                |row| row.get(0),
            )
            .map_err(db_error)?;
        args.push(SqlValue::Integer((limit + 1) as i64));
        let sql = format!(
            "SELECT run_id FROM main.run {where_clause}
             ORDER BY accepted_at COLLATE BINARY DESC, run_id COLLATE BINARY DESC LIMIT ?"
        );
        let mut run_ids = {
            let mut stmt = tx.prepare(&sql).map_err(db_error)?;
            let mapped = stmt
                .query_map(params_from_iter(&args), |row| row.get::<_, String>(0))
                .map_err(db_error)?;
            mapped.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)?
        };
        let truncated = run_ids.len() > limit;
        run_ids.truncate(limit);
        tx.commit().map_err(db_error)?;
        Ok((run_ids, total_matched, truncated))
    })();
    if cancelled() {
        return Err(cancelled_error());
    }
    if Instant::now() >= deadline && result.is_err() {
        return Err((
            "RUN_HISTORY_TIMEOUT",
            "运行历史读取超时，请缩小查询范围后重试".into(),
        ));
    }
    let (run_ids, total_matched, truncated) = result?;
    Ok(json!({
        "available": true,
        "run_ids": run_ids,
        "total_matched": total_matched,
        "truncated": truncated,
    }))
}

fn read_history(
    db_path: &Path,
    query: Query,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value> {
    if cancelled() {
        return Err(cancelled_error());
    }
    let Some(mut conn) = open_read_only(db_path)? else {
        return Ok(
            json!({"available":false,"reason":"database_missing","entries":[],"next_cursor":null}),
        );
    };
    let deadline = Instant::now() + QUERY_WINDOW;
    let interrupt = cancelled.clone();
    conn.progress_handler(500, Some(move || interrupt() || Instant::now() >= deadline));

    let result = snapshot(&mut conn, &query, &|| {
        cancelled() || Instant::now() >= deadline
    });
    if cancelled() {
        return Err(cancelled_error());
    }
    if Instant::now() >= deadline && result.is_err() {
        return Err((
            "RUN_HISTORY_TIMEOUT",
            "运行历史读取超时，请缩小查询范围后重试".into(),
        ));
    }
    let (schema_version, rows, next_cursor) = result?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        if cancelled() {
            return Err(cancelled_error());
        }
        let summary = query.include_summaries.then(|| row.card_summary(db_path, &cancelled)).flatten();
        let archive_ai = query.archive.is_some().then(|| row.archive_ai_summary(db_path, &cancelled));
        entries.push(row.wire(summary, archive_ai));
    }
    if cancelled() {
        return Err(cancelled_error());
    }
    Ok(json!({
        "available":true, "schema_version":schema_version,
        "entries":entries, "next_cursor":next_cursor,
    }))
}

pub(crate) fn open_read_only(path: &Path) -> Result<Option<Connection>> {
    if !path.is_absolute() {
        return Err(invalid("运行历史需要绝对数据库路径"));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err((
                "RUN_HISTORY_DATABASE",
                "运行历史数据库路径并非普通文件".into(),
            ))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(db_error(error)),
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db_error)?;
    conn.busy_timeout(Duration::from_millis(25))
        .map_err(db_error)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 4 * 1024 * 1024);
    conn.pragma_update(Some(rusqlite::DatabaseName::Main), "query_only", true)
        .map_err(db_error)?;
    Ok(Some(conn))
}

pub(crate) fn schema_version(conn: &Connection) -> Result<i64> {
    let application_id: i64 = conn
        .pragma_query_value(
            Some(rusqlite::DatabaseName::Main),
            "application_id",
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let version: i64 = conn
        .pragma_query_value(Some(rusqlite::DatabaseName::Main), "user_version", |row| {
            row.get(0)
        })
        .map_err(db_error)?;
    let has_tables: bool = conn.query_row(
        "SELECT count(*)=3 FROM main.sqlite_schema WHERE type='table' AND name IN ('run','audio','analysis_attempt')",
        [], |row| row.get(0),
    ).map_err(db_error)?;
    if application_id != APPLICATION_ID || !matches!(version, 2 | 3) || !has_tables {
        return Err((
            "RUN_HISTORY_SCHEMA",
            "数据库并非受支持的 develop 运行库（版本 2 或 3）".into(),
        ));
    }
    Ok(version)
}

const RUN_PROJECTION: &str = "
    run_id,config_id,ingress_kind,trigger_source,state,judgment,judgment_source,
    fault_type,causal_revision,manual_judgment_revision,accepted_at,terminal_at,terminal_code,terminal_summary,
    CASE WHEN typeof(config_snapshot_json)='text' AND length(CAST(config_snapshot_json AS BLOB))<=?
         THEN config_snapshot_json END AS frozen_config";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RunRow {
    pub(crate) run_id: String,
    pub(crate) config_id: i64,
    pub(crate) ingress_kind: String,
    trigger_source: String,
    pub(crate) state: String,
    pub(crate) judgment: Option<String>,
    pub(crate) judgment_source: String,
    pub(crate) fault_type: Option<String>,
    pub(crate) causal_revision: i64,
    pub(crate) manual_judgment_revision: Option<i64>,
    accepted_at: String,
    terminal_at: Option<String>,
    terminal_code: Option<String>,
    terminal_summary: Option<String>,
    pub(crate) config_snapshot_json: Option<String>,
}

impl RunRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            run_id: row.get("run_id")?,
            config_id: row.get("config_id")?,
            ingress_kind: row.get("ingress_kind")?,
            trigger_source: row.get("trigger_source")?,
            state: row.get("state")?,
            judgment: row.get("judgment")?,
            judgment_source: row.get("judgment_source")?,
            fault_type: row.get("fault_type")?,
            causal_revision: row.get("causal_revision")?,
            manual_judgment_revision: row.get("manual_judgment_revision")?,
            accepted_at: row.get("accepted_at")?,
            terminal_at: row.get("terminal_at")?,
            terminal_code: row.get("terminal_code")?,
            terminal_summary: row.get("terminal_summary")?,
            config_snapshot_json: row.get("frozen_config")?,
        })
    }

    fn cursor(&self) -> Result<Cursor> {
        if bounded_text(&self.accepted_at, 64).is_none()
            || bounded_text(&self.run_id, 128).is_none()
        {
            return Err((
                "RUN_HISTORY_SCHEMA",
                "运行历史有无法继续分页的时间或记录编号".into(),
            ));
        }
        Ok(Cursor {
            accepted_at: self.accepted_at.clone(),
            run_id: self.run_id.clone(),
        })
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AudioRow {
    audio_id: String,
    source_kind: String,
    container_format: String,
    sample_rate_hz: u32,
    channel_count: u16,
    frame_count: String,
    duration_ms: String,
    closed_verified_at: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AttemptRow {
    pub(crate) attempt_id: String,
    pub(crate) audio_id: String,
    attempt_kind: String,
    state: String,
    pub(crate) judgment: Option<String>,
    error_code: Option<String>,
    queued_at: String,
    started_at: Option<String>,
    terminal_at: Option<String>,
    has_result_payload: bool,
    pub(crate) audio_matches_run: bool,
    #[serde(skip_serializing)]
    pub(crate) stored_result: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DashboardSnapshot {
    pub(crate) run: RunRow,
    pub(crate) audio: Option<AudioRow>,
    pub(crate) attempt: Option<AttemptRow>,
}

/// The latest successful analysis and its audio association must be read in
/// the same SQLite snapshot as the exact selected run and frozen config.
pub(crate) fn dashboard_snapshot(
    conn: &mut Connection,
    run_id: &str,
) -> Result<Option<DashboardSnapshot>> {
    let tx = conn.transaction().map_err(db_error)?;
    schema_version(&tx)?;
    let run = tx
        .query_row(
            &format!("SELECT {RUN_PROJECTION} FROM main.run WHERE run_id=?2 COLLATE BINARY"),
            params![MAX_SNAPSHOT_BYTES, run_id],
            RunRow::read,
        )
        .optional()
        .map_err(db_error)?;
    let Some(run) = run else {
        return Ok(None);
    };
    let audio = audio_for_run(&tx, &run.run_id)?;
    let attempt = attempt_for_run(
        &tx,
        &run.run_id,
        audio.as_ref().map(|audio| audio.audio_id.as_str()),
        true,
    )?;
    tx.commit().map_err(db_error)?;
    Ok(Some(DashboardSnapshot {
        run,
        audio,
        attempt,
    }))
}

struct ProjectedRun {
    run: RunRow,
    audio: Option<AudioRow>,
    latest_attempt: Option<AttemptRow>,
    latest_successful_attempt: Option<AttemptRow>,
}

#[derive(Deserialize)]
struct SavedCardReviewMeta {
    #[serde(default)]
    ai_result: Option<Value>,
}

#[derive(Deserialize)]
struct SavedCardReview {
    displayed_config_id: Option<i64>,
    summary_payload: Option<HistoryCardSummary>,
    #[serde(default)]
    ai_score: Option<Value>,
    #[serde(default)]
    review: Option<SavedCardReviewMeta>,
}

#[derive(Deserialize)]
struct LegacyInlineReview {
    #[serde(default)]
    schema: Option<String>,
    #[serde(default)]
    judgment: Option<Value>,
    result: SavedCardReview,
}

fn unit_ai_score(value: Option<f64>) -> Option<f64> {
    value.filter(|score| score.is_finite() && (0.0..=1.0).contains(score))
}

fn archive_ai_from_review(review: &SavedCardReview) -> ArchiveAiSummary {
    if let Some(models) = review
        .summary_payload
        .as_ref()
        .and_then(|summary| summary.ai_models.as_ref())
    {
        let headline_score = models
            .iter()
            .find(|model| model.is_headline)
            .and_then(|model| unit_ai_score(model.score));
        let model_scores = (models.len() > 1).then(|| {
            models
                .iter()
                .map(|model| ArchiveAiModelScore {
                    display_name: model.display_name.0.clone(),
                    is_deciding: model.is_deciding,
                    is_headline: model.is_headline,
                    status: model.status.0.clone(),
                    score: unit_ai_score(model.score),
                    passed: model.passed,
                })
                .collect()
        });
        return ArchiveAiSummary {
            score: headline_score,
            models: model_scores,
        };
    }
    if let Some(ai_result) = review
        .review
        .as_ref()
        .and_then(|meta| meta.ai_result.as_ref())
        .filter(|value| !value.is_null())
    {
        let score = ai_result
            .as_object()
            .filter(|obj| {
                matches!(
                    obj.get("status").and_then(Value::as_str),
                    Some("success" | "partial_fault" | "fault")
                )
            })
            .and_then(|obj| unit_ai_score(obj.get("score").and_then(Value::as_f64)));
        return ArchiveAiSummary {
            score,
            models: None,
        };
    }
    let score = unit_ai_score(review.ai_score.as_ref().and_then(Value::as_f64)).or_else(|| {
        review.summary_payload.as_ref().and_then(|summary| {
            summary
                .rows
                .iter()
                .find(|row| row["item_key"] == "ai")
                .and_then(|row| unit_ai_score(row["actual_value"].as_f64()))
        })
    });
    ArchiveAiSummary {
        score,
        models: None,
    }
}

#[derive(Clone, Serialize)]
struct HistoryCardSummary {
    rows: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ai_models: Option<Vec<HistoryAiModelSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ai_strategy: Option<HistoryAiStrategySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steady_segment: Option<jingchen_backend::record_analysis::ChannelSteadySegmentAnalysis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steady_segment_channel_label: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    steady_segment_failures: Vec<SteadySegmentCardFailure>,
}

#[derive(Clone, PartialEq, Serialize)]
struct AiText(String);

impl<'de> Deserialize<'de> for AiText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Text;
        impl Visitor<'_> for Text {
            type Value = AiText;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("short AI summary text")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> std::result::Result<AiText, E> {
                if text.len() > MAX_SHORT_TEXT_BYTES || text.contains('\0') {
                    return Err(E::custom("invalid AI summary text"));
                }
                Ok(AiText(text.to_owned()))
            }
        }
        deserializer.deserialize_str(Text)
    }
}

// Nullable fields are required on the wire: a missing field is not an explicit null.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HistoryAiModelSummary {
    order: usize,
    toolchain_id: AiText,
    display_name: AiText,
    is_deciding: bool,
    status: AiText,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    score: Option<f64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    threshold: Option<f64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    passed: Option<bool>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    ai_label: Option<AiText>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    error_message: Option<AiText>,
    duration_ms: u64,
    is_headline: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HistoryAiStrategySummary {
    strategy: AiText,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    min_pass_count: Option<usize>,
    deciding_count: usize,
    deciding_passed_count: usize,
    advisory_count: usize,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    headline_toolchain_id: Option<AiText>,
}

// Serde also accepts positional arrays for derived structs. Artifacts must use objects.
struct AiObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for AiObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = AiObject<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("AI summary object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(AiObject)
            }
        }
        deserializer.deserialize_map(Object(std::marker::PhantomData))
    }
}

struct CardAiModels(Vec<HistoryAiModelSummary>);

impl<'de> Deserialize<'de> for CardAiModels {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Models;
        impl<'de> Visitor<'de> for Models {
            type Value = CardAiModels;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bounded AI model summaries")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<CardAiModels, A::Error> {
                let mut models: Vec<HistoryAiModelSummary> = Vec::new();
                while models.len() < MAX_MULTI_AI_MODELS {
                    let Some(AiObject(model)) =
                        seq.next_element::<AiObject<HistoryAiModelSummary>>()?
                    else {
                        break;
                    };
                    let valid_outcome = match (
                        model.status.0.as_str(),
                        model.score,
                        model.threshold,
                        model.passed,
                        &model.error_message,
                    ) {
                        ("success", Some(score), Some(threshold), Some(passed), None) => {
                            passed == (score >= threshold)
                        }
                        ("missing_score", None, Some(_), None, Some(_)) => true,
                        (
                            "timeout" | "process_error" | "protocol_error",
                            None,
                            None,
                            None,
                            Some(_),
                        ) => model.ai_label.is_none(),
                        _ => false,
                    };
                    if !valid_outcome
                        || model.order != models.len()
                        || model.toolchain_id.0.trim().is_empty()
                        || model.display_name.0.trim().is_empty()
                        || models
                            .iter()
                            .any(|prior| prior.toolchain_id == model.toolchain_id)
                        || [model.score, model.threshold]
                            .into_iter()
                            .flatten()
                            .any(|v| !(0.0..=1.0).contains(&v))
                        || model
                            .error_message
                            .as_ref()
                            .is_some_and(|text| text.0.trim().is_empty())
                    {
                        return Err(A::Error::custom("invalid AI model summary"));
                    }
                    models.push(model);
                }
                if models.is_empty()
                    || (models.len() == MAX_MULTI_AI_MODELS
                        && seq.next_element::<IgnoredAny>()?.is_some())
                {
                    return Err(A::Error::custom("invalid AI model count"));
                }
                Ok(CardAiModels(models))
            }
        }
        deserializer.deserialize_seq(Models)
    }
}

// Absent for legacy cards; explicit null or a partial pair is malformed.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

#[derive(Clone, Serialize)]
struct SteadySegmentCardFailure {
    channel_label: String,
    reason: Option<String>,
}

fn card_channel_label(raw: &Value) -> Option<String> {
    let label = bounded_text(raw.as_str()?, 128)?.trim();
    (label != "--").then(|| label.to_owned())
}

fn card_failure(raw: &Value, reason_field: &str) -> Option<SteadySegmentCardFailure> {
    Some(SteadySegmentCardFailure {
        channel_label: card_channel_label(raw.get("channel_label")?)?,
        reason: pick_value_text(raw.get(reason_field), None),
    })
}

struct CardFailures(Vec<SteadySegmentCardFailure>);

impl<'de> Deserialize<'de> for CardFailures {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Failures;
        impl<'de> Visitor<'de> for Failures {
            type Value = CardFailures;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("steady-segment failure list")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error> {
                let mut failures = Vec::new();
                while failures.len() < 16 {
                    let Some(raw) = sequence.next_element::<Value>()? else { return Ok(CardFailures(failures)); };
                    failures.extend(card_failure(&raw, "reason"));
                }
                while sequence.next_element::<IgnoredAny>()?.is_some() {}
                Ok(CardFailures(failures))
            }
        }
        deserializer.deserialize_seq(Failures)
    }
}

impl<'de> Deserialize<'de> for HistoryCardSummary {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct SavedSummary {
            #[serde(default, deserialize_with = "card_metric_rows")]
            rows: CardMetricRows,
            #[serde(default, deserialize_with = "present")]
            ai_models: Option<CardAiModels>,
            #[serde(default, deserialize_with = "present")]
            ai_strategy: Option<AiObject<HistoryAiStrategySummary>>,
            steady_segment: Option<jingchen_backend::record_analysis::ChannelSteadySegmentAnalysis>,
            steady_segment_channel_label: Option<Value>,
            steady_segment_failures: Option<CardFailures>,
        }
        let saved = SavedSummary::deserialize(deserializer)?;
        let ai_strategy = saved.ai_strategy.map(|AiObject(strategy)| strategy);
        let ai_models = match (saved.ai_models, &ai_strategy) {
            (None, None) => None,
            (Some(CardAiModels(models)), Some(strategy)) => {
                let deciding = models.iter().filter(|m| m.is_deciding);
                let count = deciding.clone().count();
                let passed = deciding.clone().filter(|m| m.passed == Some(true)).count();
                let headline = if count == 0 {
                    Some(&models[0])
                } else {
                    deciding
                        .filter_map(|m| m.score.map(|score| (score, m)))
                        .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap())
                        .map(|(_, m)| m)
                };
                let valid_strategy = match (strategy.strategy.0.as_str(), strategy.min_pass_count) {
                    ("all_pass" | "any_pass", None) => true,
                    ("at_least_n", Some(n)) => (1..=count).contains(&n),
                    _ => false,
                };
                let headline_id = headline.map(|m| &m.toolchain_id);
                if !valid_strategy
                    || strategy.deciding_count != count
                    || strategy.deciding_passed_count != passed
                    || strategy.advisory_count != models.len() - count
                    || strategy.headline_toolchain_id.as_ref() != headline_id
                    || models
                        .iter()
                        .any(|m| m.is_headline != (Some(&m.toolchain_id) == headline_id))
                {
                    return Err(D::Error::custom("invalid AI strategy summary"));
                }
                Some(models)
            }
            _ => return Err(D::Error::custom("incomplete AI summary")),
        };
        let CardMetricRows { metrics, legacy_failure } = saved.rows;
        Ok(Self {
            rows: metrics,
            ai_models,
            ai_strategy,
            steady_segment: saved.steady_segment,
            steady_segment_channel_label: saved.steady_segment_channel_label.as_ref().and_then(card_channel_label),
            steady_segment_failures: match saved.steady_segment_failures {
                Some(CardFailures(failures)) => failures,
                None => legacy_failure.into_iter().collect(),
            },
        })
    }
}

#[derive(Default)]
struct CardMetricRows {
    metrics: Vec<Value>,
    legacy_failure: Option<SteadySegmentCardFailure>,
}

fn card_metric_rows<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<CardMetricRows, D::Error> {
    struct CardRows;
    impl<'de> Visitor<'de> for CardRows {
        type Value = CardMetricRows;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("history summary rows")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error> {
            const KEYS: [&str; 6] = ["spl", "loudness", "stft_score", "ai", "spl_average", "loudness_average"];
            let mut metrics: [Option<Value>; KEYS.len()] = Default::default();
            let mut legacy_failure = None;
            while let Some(row) = sequence.next_element::<Value>()? {
                let Some(key) = row["item_key"].as_str() else { continue };
                if key == "steady_segment" && legacy_failure.is_none()
                    && row["status"].as_str().is_some_and(|status| matches!(status, "NG" | "FAIL"))
                {
                    legacy_failure = card_failure(&row, "detail");
                }
                let Some(index) = KEYS.iter().position(|entry| *entry == key) else { continue };
                // The original cards use the first average and the last row
                // for each table item. Keep only the fields rendered there.
                if index >= 4 && metrics[index].is_some() { continue }
                let mut compact = serde_json::Map::new();
                compact.insert("item_key".into(), json!(key));
                for field in ["actual_display", "actual_value", "current_display", "channel_label", "status", "result_display"] {
                    if let Some(value) = row.get(field).filter(|value| {
                        value.is_number() || value.as_str().is_some_and(|text| bounded_text(text, MAX_SHORT_TEXT_BYTES).is_some())
                    }) {
                        compact.insert(field.into(), value.clone());
                    }
                }
                if let Some(constrained) = row.get("constrained").filter(|value| value.is_boolean()) {
                    compact.insert("constrained".into(), constrained.clone());
                }
                metrics[index] = Some(Value::Object(compact));
            }
            Ok(CardMetricRows { metrics: metrics.into_iter().flatten().collect(), legacy_failure })
        }
    }
    deserializer.deserialize_seq(CardRows)
}

impl ProjectedRun {
    fn cached_review(
        &self,
        db_path: &Path,
        cancelled: &impl Fn() -> bool,
    ) -> Option<(Option<HistoryCardSummary>, ArchiveAiSummary)> {
        let attempt = self.latest_successful_attempt.as_ref()?;
        if !attempt.audio_matches_run || !develop_uuid(&attempt.audio_id) {
            return None;
        }
        let stored_result = attempt.stored_result.as_deref()?;
        let judgment = attempt.judgment.as_deref()?;
        let cache_key = db_path.parent().map(|base_dir| CardSummaryCacheKey {
            base_dir: base_dir.to_path_buf(),
            attempt_id: attempt.attempt_id.clone(),
            judgment: judgment.to_owned(),
            stored_result: stored_result.to_owned(),
        });
        if let Some(key) = &cache_key {
            if let Ok(mut cache) = card_summary_cache().lock() {
                if let Some((displayed_config_id, summary, archive_ai)) = cache.get_if_valid(key) {
                    if cancelled() {
                        return None;
                    }
                    if displayed_config_id.is_some_and(|id| id != self.run.config_id) {
                        return None;
                    }
                    return Some((summary, archive_ai));
                }
            }
        }
        let (displayed_config_id, summary, archive_ai) = match read_saved_result::<SavedCardReview>(
            db_path,
            stored_result,
            &attempt.attempt_id,
            judgment,
            CARD_RESULT_BYTES,
            cancelled,
        ) {
            Ok(verified) => {
                let review = verified.result;
                let archive_ai = archive_ai_from_review(&review);
                (review.displayed_config_id, review.summary_payload, archive_ai)
            }
            Err(_) => {
                // Legacy pre-envelope inline payloads (`{"result":{"ai_score":...}}`) omit top-level
                // `judgment`. Never fall back for artifact references or mismatched judgments, and
                // keep `runs.history`'s `summary_payload` strictly gated on verified envelopes.
                if cancelled() || stored_result.contains("analysis-result-artifact/v1") {
                    return None;
                }
                let legacy = serde_json::from_str::<LegacyInlineReview>(stored_result).ok()?;
                if legacy.schema.as_deref() == Some("analysis-result-artifact/v1")
                    || legacy.judgment.is_some()
                {
                    return None;
                }
                let archive_ai = archive_ai_from_review(&legacy.result);
                (legacy.result.displayed_config_id, None, archive_ai)
            }
        };
        if let (Some(key), Some(artifact_meta)) =
            (cache_key, settled_artifact_metadata(db_path, stored_result))
        {
            if let Ok(mut cache) = card_summary_cache().lock() {
                cache.insert(CachedCardSummaryEntry {
                    key,
                    artifact_meta,
                    displayed_config_id,
                    summary: summary.clone(),
                    archive_ai: archive_ai.clone(),
                });
            }
        }
        if displayed_config_id.is_some_and(|id| id != self.run.config_id) {
            return None;
        }
        Some((summary, archive_ai))
    }

    fn card_summary(&self, db_path: &Path, cancelled: &impl Fn() -> bool) -> Option<HistoryCardSummary> {
        self.cached_review(db_path, cancelled)?.0
    }

    fn archive_ai_summary(&self, db_path: &Path, cancelled: &impl Fn() -> bool) -> ArchiveAiSummary {
        self.cached_review(db_path, cancelled)
            .map(|(_, archive_ai)| archive_ai)
            .unwrap_or_default()
    }

    fn wire(self, summary: Option<HistoryCardSummary>, archive_ai: Option<ArchiveAiSummary>) -> Value {
        let run = self.run;
        let (frozen, judgment_permitted) = frozen_fields(run.config_snapshot_json.as_deref(), run.config_id);
        let flags = if crate::develop_run_judgment::develop_run_id(&run.run_id)
            && crate::develop_run_judgment::valid_terminal_revision(
                &run.state,
                run.judgment.as_deref(),
                &run.judgment_source,
                run.causal_revision,
                run.manual_judgment_revision,
                run.terminal_at.as_deref(),
            )
            && !self
                .latest_attempt
                .as_ref()
                .is_some_and(|attempt| matches!(attempt.state.as_str(), "QUEUED" | "RUNNING"))
            && judgment_permitted
        {
            self.latest_successful_attempt
                .as_ref()
                .filter(|attempt| attempt.audio_matches_run)
                .map_or((false, false), |attempt| {
                    crate::develop_run_judgment::manual_result_hint(
                        attempt.stored_result.as_deref(),
                        &attempt.attempt_id,
                        attempt.judgment.as_deref(),
                    )
                })
        } else {
            (false, false)
        };

        let selected_channels = (run.ingress_kind == "CAPTURED")
            .then_some(frozen.selected_channels)
            .flatten();
        let vibration_view_channel_index = (run.ingress_kind == "CAPTURED")
            .then_some(frozen.vibration_view_channel_index)
            .flatten();
        let default_playback_channel = self
            .audio
            .as_ref()
            .filter(|audio| audio.channel_count > 1)
            .and_then(|audio| match run.ingress_kind.as_str() {
                "CAPTURED" => selected_channels
                    .as_ref()
                    .filter(|channels| channels.len() == usize::from(audio.channel_count))
                    .and_then(|channels| {
                        let vibration = frozen.vibration_channels.as_deref()?;
                        channels.iter().copied()
                            .find(|channel| !vibration.contains(channel))
                    }),
                "IMPORTED" => frozen.import_primary_acoustic_channel
                    .filter(|&channel| channel < audio.channel_count)
                    // Preserve the raw WAV fallback for historical imports only.
                    .or_else(|| (!frozen.explicit_vibration_roles).then_some(0)),
                _ => None,
            });
        let fault_label = match run.judgment.as_deref() {
            Some("PASS") => Some("良品"),
            Some("FAIL") => Some(run.fault_type.as_deref().unwrap_or("不良")),
            _ => None,
        };
        let mut entry = json!({
            "run_id":run.run_id,"config_id":run.config_id.to_string(),
            "config_name":frozen.config_name,"sn":frozen.sn,"model":frozen.model,
            "torque":frozen.torque,"torque_source":frozen.torque_source,"torque_status":frozen.torque_status,
            "config_snapshot_available":frozen.available,"fault_types":frozen.fault_types,
            "selected_channels":selected_channels,
            "vibration_view_channel_index":vibration_view_channel_index,
            "default_playback_channel":default_playback_channel,
            "manual_judgment_buttons_visible":frozen.manual_judgment_buttons_visible,
            "manual_judgment_target_available":flags.0,"manual_judgment_allowed":flags.1,
            "ingress_kind":run.ingress_kind,"trigger_source":run.trigger_source,
            "state":run.state,"judgment":run.judgment,"judgment_source":run.judgment_source,
            "fault_type":run.fault_type,"fault_label":fault_label,
            "causal_revision":run.causal_revision.to_string(),
            "manual_judgment_revision":run.manual_judgment_revision.map(|revision| revision.to_string()),
            "accepted_at":run.accepted_at,"terminal_at":run.terminal_at,
            "terminal_code":run.terminal_code,"terminal_summary":run.terminal_summary,
            "audio":self.audio,"latest_attempt":self.latest_attempt,
            "latest_successful_attempt":self.latest_successful_attempt,
        });
        if let Some(summary) = summary {
            entry["summary_payload"] = json!(summary);
        }
        if let Some(ai) = archive_ai {
            entry["ai_score"] = json!(ai.score);
            entry["ai_model_scores"] = json!(ai.models);
        }
        entry
    }
}

#[derive(Default)]
struct FrozenFields {
    available: bool,
    config_name: Option<String>,
    sn: Option<String>,
    model: Option<String>,
    torque: Option<f64>,
    torque_source: Option<String>,
    torque_status: Option<String>,
    fault_types: Option<Vec<String>>,
    selected_channels: Option<Vec<u16>>,
    vibration_view_channel_index: Option<u16>,
    vibration_channels: Option<Vec<u16>>,
    explicit_vibration_roles: bool,
    import_primary_acoustic_channel: Option<u16>,
    manual_judgment_buttons_visible: Option<bool>,
}

#[derive(Default, Deserialize)]
struct CompactConfig {
    config_id: Option<Value>,
    config_name: Option<Value>,
    label: Option<Value>,
    fault_types: Option<Value>,
    selected_channels: Option<Value>,
    vibration_view_channel_index: Option<Value>,
    vibration_channel_indices: Option<Value>,
    manual_judgment_buttons_visible: Option<Value>,
}

#[derive(Default, Deserialize)]
struct CompactWorkorder {
    sn: Option<Value>,
    sn_code: Option<Value>,
    model: Option<Value>,
    product_model: Option<Value>,
    torque: Option<Value>,
    torque_source: Option<Value>,
    #[serde(rename = "torqueSource")]
    torque_source_camel: Option<Value>,
    torque_status: Option<Value>,
    #[serde(rename = "torqueStatus")]
    torque_status_camel: Option<Value>,
}

struct CompactSnapshot {
    schema: Option<String>,
    config_present: bool,
    config_valid_object: bool,
    config: CompactConfig,
    workorder_is_object: bool,
    workorder: Option<CompactWorkorder>,
    channel_mapping: Option<CompactChannelMapping>,
    has_analysis_object: bool,
    unknown_top_level: bool,
    root_config: CompactConfig,
}

struct CompactSnapshotSeed(Option<CompactSnapshot>);

impl<'de> Deserialize<'de> for CompactSnapshotSeed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct RootVisitor;
        impl<'de> Visitor<'de> for RootVisitor {
            type Value = CompactSnapshotSeed;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("frozen snapshot object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
                let mut state = CompactSnapshot {
                    schema: None,
                    config_present: false,
                    config_valid_object: false,
                    config: CompactConfig::default(),
                    workorder_is_object: false,
                    workorder: None,
                    channel_mapping: None,
                    has_analysis_object: false,
                    unknown_top_level: false,
                    root_config: CompactConfig::default(),
                };
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "schema" => {
                            state.schema = map.next_value::<Option<Value>>()?.and_then(|v| v.as_str().map(str::to_owned));
                        }
                        "config" => {
                            state.config_present = true;
                            if let Ok(cfg) = map.next_value::<CompactConfig>() {
                                state.config_valid_object = true;
                                state.config = cfg;
                            }
                        }
                        "workorder" => {
                            if let Ok(workorder) = map.next_value::<CompactWorkorder>() {
                                state.workorder_is_object = true;
                                state.workorder = Some(workorder);
                            }
                        }
                        "channel_mapping" => {
                            state.channel_mapping = map.next_value::<CompactChannelMapping>().ok();
                        }
                        "analysis" => {
                            state.has_analysis_object = map.next_value::<ObjectOnly>().is_ok();
                        }
                        "config_id" => {
                            state.unknown_top_level = true;
                            state.root_config.config_id = map.next_value::<Option<Value>>()?;
                        }
                        "config_name" => {
                            state.unknown_top_level = true;
                            state.root_config.config_name = map.next_value::<Option<Value>>()?;
                        }
                        "label" => {
                            state.unknown_top_level = true;
                            state.root_config.label = map.next_value::<Option<Value>>()?;
                        }
                        "fault_types" => {
                            state.unknown_top_level = true;
                            state.root_config.fault_types = map.next_value::<Option<Value>>()?;
                        }
                        "selected_channels" => {
                            state.unknown_top_level = true;
                            state.root_config.selected_channels = map.next_value::<Option<Value>>()?;
                        }
                        "vibration_view_channel_index" => {
                            state.unknown_top_level = true;
                            state.root_config.vibration_view_channel_index = map.next_value::<Option<Value>>()?;
                        }
                        "vibration_channel_indices" => {
                            state.unknown_top_level = true;
                            state.root_config.vibration_channel_indices = map.next_value::<Option<Value>>()?;
                        }
                        "manual_judgment_buttons_visible" => {
                            state.unknown_top_level = true;
                            state.root_config.manual_judgment_buttons_visible = map.next_value::<Option<Value>>()?;
                        }
                        _ => {
                            state.unknown_top_level = true;
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(CompactSnapshotSeed(Some(state)))
            }
        }
        deserializer.deserialize_any(RootVisitor).or(Ok(CompactSnapshotSeed(None)))
    }
}

#[derive(Default)]
struct CompactChannelMapping {
    schema: Option<Value>,
    source_channel_count: Option<Value>,
    assignments: Option<Value>,
}

impl<'de> Deserialize<'de> for CompactChannelMapping {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct MappingVisitor;
        impl<'de> Visitor<'de> for MappingVisitor {
            type Value = CompactChannelMapping;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
                let mut mapping = CompactChannelMapping::default();
                while let Some(key) = map.next_key::<String>()? {
                    let field = match key.as_str() {
                        "schema" => &mut mapping.schema,
                        "source_channel_count" => &mut mapping.source_channel_count,
                        "assignments" => &mut mapping.assignments,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    // Like IgnoredAny, RawValue consumes even JSON that Value cannot
                    // represent (e.g. 1e400). Only playback hints need parsed values.
                    let raw = map.next_value::<&'de RawValue>()?;
                    *field = serde_json::from_str(raw.get()).ok();
                }
                Ok(mapping)
            }
        }
        deserializer.deserialize_map(MappingVisitor)
    }
}

impl CompactChannelMapping {
    fn primary_acoustic_channel(&self, selected: &[u16], vibration: &[u16]) -> Option<u16> {
        if self.schema.as_ref()?.as_str() != Some("audio-import-map/v2") {
            return None;
        }
        let count = parse_channel_index(self.source_channel_count.as_ref()?)?;
        let mut wav_channels = BTreeSet::new();
        let mut config_to_wav = HashMap::new();
        let mut chart_channel: Option<u16> = None;
        for assignment in self.assignments.as_ref()?.as_array()? {
            if assignment.as_object()?.len() != 3 {
                return None;
            }
            let wav = parse_channel_index(assignment.get("wav_channel_index")?)?;
            if wav >= count || !wav_channels.insert(wav) {
                return None;
            }
            let target = assignment.get("channel_index")?;
            match assignment.get("mode")?.as_str()? {
                "config" => {
                    if config_to_wav.insert(parse_channel_index(target)?, wav).is_some() {
                        return None;
                    }
                }
                "chart" if target.is_null() => {
                    chart_channel = Some(chart_channel.map_or(wav, |previous| previous.min(wav)));
                }
                "ignore" if target.is_null() => {}
                _ => return None,
            }
        }
        selected.iter().copied()
            .filter(|channel| !vibration.contains(channel))
            .find_map(|channel| config_to_wav.get(&channel).copied())
            .or(chart_channel)
    }
}

struct ObjectOnly;
impl<'de> Deserialize<'de> for ObjectOnly {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct ObjectVisitor;
        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = ObjectOnly;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(ObjectOnly)
            }
        }
        deserializer.deserialize_map(ObjectVisitor)
    }
}

fn frozen_fields(source: Option<&str>, config_id: i64) -> (FrozenFields, bool) {
    let Some(text) = source else {
        return (FrozenFields::default(), false);
    };
    let Ok(CompactSnapshotSeed(Some(parsed))) = serde_json::from_str::<CompactSnapshotSeed>(text) else {
        return (FrozenFields::default(), false);
    };
    if parsed.config_present && !parsed.config_valid_object {
        return (FrozenFields::default(), false);
    }
    let config = if parsed.config_present { &parsed.config } else { &parsed.root_config };
    if config
        .config_id
        .as_ref()
        .is_some_and(|id| id.as_i64().or_else(|| id.as_str()?.parse().ok()) != Some(config_id))
    {
        return (FrozenFields::default(), false);
    }
    let names = config
        .fault_types
        .as_ref()
        .or(parsed.root_config.fault_types.as_ref());
    let fault_types = names
        .and_then(|names| serde_json::from_value::<Vec<String>>(names.clone()).ok())
        .and_then(|names| crate::fault_types::normalize_fault_types(&names).ok());
    let selected_channels = config
        .selected_channels
        .as_ref()
        .and_then(parse_selected_channels);
    let vibration_view_channel_index = config.vibration_view_channel_index.as_ref()
        .and_then(parse_channel_index);
    let vibration_channels = if let Some(explicit) = &config.vibration_channel_indices {
        jingchen_backend::legacy_config::parse_config_channel_roles(&json!({
            "vibration_channel_indices": explicit,
            "vibration_view_channel_index": config.vibration_view_channel_index,
        }))
        .and_then(|roles| {
            if let Some(selected) = &selected_channels {
                jingchen_backend::legacy_config::validate_frozen_channel_roles(selected, &roles)?;
            }
            Ok(roles.vibration_channels)
        }).ok()
    } else {
        Some(vibration_view_channel_index.into_iter().collect())
    };
    let import_primary_acoustic_channel = parsed.channel_mapping.as_ref().and_then(|mapping| {
        mapping.primary_acoustic_channel(
            selected_channels.as_deref().unwrap_or_default(),
            vibration_channels.as_deref()?,
        )
    });
    let visible_bool = config
        .manual_judgment_buttons_visible
        .as_ref()
        .and_then(Value::as_bool);
    let config_name = pick_value_text(config.config_name.as_ref(), config.label.as_ref());
    let judgment_permitted = parsed.schema.as_deref() == Some("analysis-input/v1")
        && !parsed.unknown_top_level
        && parsed.config_present
        && parsed.config_valid_object
        && parsed.workorder_is_object
        && parsed.channel_mapping.is_some()
        && parsed.has_analysis_object
        && config_id > 0
        && config.config_id.as_ref().and_then(Value::as_i64) == Some(config_id)
        && config.config_name.as_ref().and_then(Value::as_str).is_some_and(|name| !name.trim().is_empty() && !name.contains('\0'))
        && config.fault_types.is_some()
        && fault_types.is_some()
        && visible_bool == Some(true);

    let workorder = parsed.workorder.as_ref();
    let fields = FrozenFields {
        available: true,
        config_name,
        sn: workorder.and_then(|w| pick_value_text(w.sn.as_ref(), w.sn_code.as_ref())),
        model: workorder.and_then(|w| pick_value_text(w.model.as_ref(), w.product_model.as_ref())),
        torque: workorder
            .and_then(|w| w.torque.as_ref())
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite()),
        torque_source: workorder.and_then(|w| pick_value_text(w.torque_source.as_ref(), w.torque_source_camel.as_ref())),
        torque_status: workorder.and_then(|w| pick_value_text(w.torque_status.as_ref(), w.torque_status_camel.as_ref())),
        fault_types,
        selected_channels,
        vibration_view_channel_index,
        vibration_channels,
        explicit_vibration_roles: config.vibration_channel_indices.is_some(),
        import_primary_acoustic_channel,
        manual_judgment_buttons_visible: visible_bool,
    };
    (fields, judgment_permitted)
}

fn parse_channel_index(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|n| u16::try_from(n).ok())
}

fn parse_selected_channels(value: &Value) -> Option<Vec<u16>> {
    let items = value.as_array()?;
    if items.is_empty() || items.len() > 256 {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut channels = Vec::with_capacity(items.len());
    for item in items {
        let ch = parse_channel_index(item)?;
        if !seen.insert(ch) {
            return None;
        }
        channels.push(ch);
    }
    Some(channels)
}

fn pick_value_text(primary: Option<&Value>, alternate: Option<&Value>) -> Option<String> {
    [primary, alternate].into_iter().flatten().find_map(|value| {
        bounded_text(value.as_str()?, MAX_SHORT_TEXT_BYTES).map(|text| text.trim().to_owned())
    })
}

fn bounded_text(text: &str, limit: usize) -> Option<&str> {
    (!text.trim().is_empty() && text.len() <= limit && !text.contains('\0')).then_some(text)
}

fn snapshot(
    conn: &mut Connection,
    query: &Query,
    cancelled: &impl Fn() -> bool,
) -> Result<(i64, Vec<ProjectedRun>, Option<Cursor>)> {
    let tx = conn.transaction().map_err(db_error)?;
    let version = schema_version(&tx)?;
    let mut rows = run_page(&tx, query)?;
    let more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let next_cursor = if more {
        rows.last().map(RunRow::cursor).transpose()?
    } else {
        None
    };

    if cancelled() {
        return Err(cancelled_error());
    }
    for run in &rows {
        run.cursor()?;
    }
    let run_ids: Vec<&str> = rows.iter().map(|run| run.run_id.as_str()).collect();
    let mut audios = audios_for_runs(&tx, &run_ids)?;
    if cancelled() {
        return Err(cancelled_error());
    }
    let mut latest_attempts = attempts_for_runs(&tx, &run_ids, &audios, false)?;
    if cancelled() {
        return Err(cancelled_error());
    }
    let mut successful_attempts = attempts_for_runs(&tx, &run_ids, &audios, true)?;
    let mut projected = Vec::with_capacity(rows.len());
    for run in rows {
        if cancelled() {
            return Err(cancelled_error());
        }
        let audio = audios.remove(&run.run_id);
        let latest_attempt = latest_attempts.remove(&run.run_id);
        let latest_successful_attempt = successful_attempts.remove(&run.run_id);
        projected.push(ProjectedRun {
            run,
            audio,
            latest_attempt,
            latest_successful_attempt,
        });
    }
    tx.commit().map_err(db_error)?;
    Ok((version, projected, next_cursor))
}

fn push_archive_filters(archive: &ArchiveFilters, filters: &mut Vec<String>, args: &mut Vec<SqlValue>) {
    if let Some(values) = &archive.judgments {
        let conditions: Vec<_> = values
            .iter()
            .map(|value| match value.as_str() {
                "PASS" => "judgment='PASS'",
                "FAIL" => "judgment='FAIL'",
                _ => "judgment IS NULL",
            })
            .collect();
        filters.push(if conditions.is_empty() {
            "0".into()
        } else {
            format!("({})", conditions.join(" OR "))
        });
    }
    if let Some(judgment) = archive.judgment.as_deref() {
        if judgment == "unjudged" {
            filters.push("judgment IS NULL".into());
        } else {
            filters.push("judgment=? COLLATE BINARY".into());
            args.push(SqlValue::Text(judgment.into()));
        }
    }
    if let Some(value) = &archive.fault_type {
        let mut conditions = vec!["instr(lower(coalesce(fault_type,'')),lower(?))>0"];
        let needle = value.to_ascii_lowercase();
        if "良品".contains(&needle) {
            conditions.push("judgment='PASS'");
        }
        if ["不良", "ng", "不良（ng）", "不良(ng)"]
            .iter()
            .any(|name| name.contains(&needle))
        {
            conditions.push("(judgment='FAIL' AND trim(coalesce(fault_type,''))='')");
        }
        filters.push(format!("({})", conditions.join(" OR ")));
        args.push(SqlValue::Text(value.clone()));
    }
    for (value, condition) in [
        (&archive.accepted_from_utc, "accepted_at COLLATE BINARY>=?"),
        (&archive.accepted_before_utc, "accepted_at COLLATE BINARY<?"),
    ] {
        if let Some(value) = value {
            filters.push(condition.into());
            args.push(SqlValue::Text(value.clone()));
        }
    }
    for (value, primary, legacy, exact) in [
        (&archive.sn, "sn", "sn_code", false),
        (&archive.model, "model", "product_model", false),
        (&archive.model_exact, "model", "product_model", true),
    ] {
        if let Some(value) = value {
            let field = format!(
                "CASE WHEN typeof(config_snapshot_json)='text'
                     AND length(CAST(config_snapshot_json AS BLOB))<=? AND json_valid(config_snapshot_json)
                     THEN coalesce(json_extract(config_snapshot_json,'$.workorder.{primary}'),
                          json_extract(config_snapshot_json,'$.workorder.{legacy}')) END"
            );
            filters.push(if exact {
                format!("({field})=? COLLATE NOCASE")
            } else {
                format!("instr(lower({field}),lower(?))>0")
            });
            args.push(SqlValue::Integer(MAX_SNAPSHOT_BYTES));
            args.push(SqlValue::Text(value.clone()));
        }
    }
}

fn run_page(tx: &Transaction<'_>, query: &Query) -> Result<Vec<RunRow>> {
    if query.archive.is_none() && query.selected.is_empty() {
        return Ok(Vec::new());
    }
    let mut filters = Vec::new();
    let mut args = Vec::with_capacity(query.selected.len() + 4);
    args.push(SqlValue::Integer(MAX_SNAPSHOT_BYTES));
    if let Some(archive) = &query.archive {
        push_archive_filters(archive, &mut filters, &mut args);
    } else {
        let placeholders = vec!["?"; query.selected.len()].join(",");
        filters.push(format!("config_id IN ({placeholders})"));
        args.extend(query.selected.iter().copied().map(SqlValue::Integer));
    }
    if let Some(run_id) = &query.run_id {
        filters.push("run_id = ?".into());
        args.push(SqlValue::Text(run_id.clone()));
    }
    if let Some(cursor) = &query.cursor {
        args.push(SqlValue::Text(cursor.accepted_at.clone()));
        args.push(SqlValue::Text(cursor.run_id.clone()));
        filters.push("(accepted_at COLLATE BINARY,run_id COLLATE BINARY)<(?,?)".into());
    }
    let where_clause = if filters.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", filters.join(" AND "))
    };
    args.push(SqlValue::Integer((query.limit + 1) as i64));
    let sql = format!(
        "SELECT {RUN_PROJECTION} FROM main.run {where_clause}
         ORDER BY accepted_at COLLATE BINARY DESC,run_id COLLATE BINARY DESC LIMIT ?",
    );
    let mut stmt = tx.prepare(&sql).map_err(db_error)?;
    let rows = stmt
        .query_map(params_from_iter(&args), RunRow::read)
        .map_err(db_error)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)
}

fn audios_for_runs(tx: &Transaction<'_>, run_ids: &[&str]) -> Result<HashMap<String, AudioRow>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; run_ids.len()].join(",");
    let sql = format!(
        "SELECT run_id,audio_id,source_kind,container_format,sample_rate_hz,channel_count,
            frame_count,duration_ms,closed_verified_at
         FROM main.audio WHERE run_id COLLATE BINARY IN ({placeholders})"
    );
    let mut stmt = tx.prepare(&sql).map_err(db_error)?;
    let mut rows = stmt.query(params_from_iter(run_ids.iter().copied())).map_err(db_error)?;
    let mut result = HashMap::with_capacity(run_ids.len());
    while let Some(row) = rows.next().map_err(db_error)? {
        let run_id: String = row.get(0).map_err(db_error)?;
        let audio = AudioRow {
            audio_id: row.get(1).map_err(db_error)?,
            source_kind: row.get(2).map_err(db_error)?,
            container_format: row.get(3).map_err(db_error)?,
            sample_rate_hz: row.get(4).map_err(db_error)?,
            channel_count: row.get(5).map_err(db_error)?,
            frame_count: row.get::<_, u64>(6).map_err(db_error)?.to_string(),
            duration_ms: row.get::<_, u64>(7).map_err(db_error)?.to_string(),
            closed_verified_at: row.get(8).map_err(db_error)?,
        };
        if result.insert(run_id, audio).is_some() {
            return Err(("RUN_HISTORY_SCHEMA", "同一运行存在多条音频凭据".into()));
        }
    }
    Ok(result)
}

fn attempts_for_runs(
    tx: &Transaction<'_>,
    run_ids: &[&str],
    audios: &HashMap<String, AudioRow>,
    successful: bool,
) -> Result<HashMap<String, AttemptRow>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; run_ids.len()].join(",");
    let (state_filter, order) = if successful {
        ("AND state='SUCCEEDED'", "terminal_at DESC,attempt_id DESC")
    } else {
        ("", "queued_at DESC,attempt_id DESC")
    };
    let sql = format!(
        "SELECT run_id,attempt_id,audio_id,attempt_kind,state,judgment,error_code,queued_at,started_at,
            terminal_at,result_payload_json IS NOT NULL,
            CASE WHEN ? AND typeof(result_payload_json)='text' AND length(CAST(result_payload_json AS BLOB))<=?
                 THEN result_payload_json END
         FROM main.analysis_attempt
         WHERE run_id COLLATE BINARY IN ({placeholders}) {state_filter}
         ORDER BY run_id COLLATE BINARY,{order}"
    );
    let mut args = Vec::with_capacity(run_ids.len() + 2);
    args.push(SqlValue::Integer(i64::from(successful)));
    args.push(SqlValue::Integer(crate::develop_run_judgment::MAX_DB_RESULT_BYTES));
    args.extend(run_ids.iter().map(|id| SqlValue::Text((*id).to_owned())));
    let mut stmt = tx.prepare(&sql).map_err(db_error)?;
    let mut rows = stmt.query(params_from_iter(args)).map_err(db_error)?;
    let mut result = HashMap::with_capacity(run_ids.len());
    while let Some(row) = rows.next().map_err(db_error)? {
        let run_id: String = row.get(0).map_err(db_error)?;
        if result.contains_key(&run_id) {
            continue;
        }
        let audio_id: String = row.get(2).map_err(db_error)?;
        let audio_matches_run = audios
            .get(&run_id)
            .is_some_and(|audio| audio.audio_id == audio_id);
        result.insert(
            run_id,
            AttemptRow {
                attempt_id: row.get(1).map_err(db_error)?,
                audio_id,
                attempt_kind: row.get(3).map_err(db_error)?,
                state: row.get(4).map_err(db_error)?,
                judgment: row.get(5).map_err(db_error)?,
                error_code: row.get(6).map_err(db_error)?,
                queued_at: row.get(7).map_err(db_error)?,
                started_at: row.get(8).map_err(db_error)?,
                terminal_at: row.get(9).map_err(db_error)?,
                has_result_payload: row.get(10).map_err(db_error)?,
                audio_matches_run,
                stored_result: row.get(11).map_err(db_error)?,
            },
        );
    }
    Ok(result)
}

fn audio_for_run(tx: &Transaction<'_>, run_id: &str) -> Result<Option<AudioRow>> {
    let mut query = tx.prepare_cached(
        "SELECT audio_id,source_kind,container_format,sample_rate_hz,channel_count,
            frame_count,duration_ms,closed_verified_at FROM main.audio WHERE run_id=?1 COLLATE BINARY LIMIT 2",
    ).map_err(db_error)?;
    let mut rows = query.query([run_id]).map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(None);
    };
    let audio = AudioRow {
        audio_id: row.get(0).map_err(db_error)?,
        source_kind: row.get(1).map_err(db_error)?,
        container_format: row.get(2).map_err(db_error)?,
        sample_rate_hz: row.get(3).map_err(db_error)?,
        channel_count: row.get(4).map_err(db_error)?,
        frame_count: row.get::<_, u64>(5).map_err(db_error)?.to_string(),
        duration_ms: row.get::<_, u64>(6).map_err(db_error)?.to_string(),
        closed_verified_at: row.get(7).map_err(db_error)?,
    };
    if rows.next().map_err(db_error)?.is_some() {
        return Err(("RUN_HISTORY_SCHEMA", "同一运行存在多条音频凭据".into()));
    }
    Ok(Some(audio))
}

fn attempt_for_run(
    tx: &Transaction<'_>,
    run_id: &str,
    audio_id: Option<&str>,
    successful: bool,
) -> Result<Option<AttemptRow>> {
    let order = if successful {
        "AND state='SUCCEEDED' ORDER BY terminal_at DESC,attempt_id DESC"
    } else {
        "ORDER BY queued_at DESC,attempt_id DESC"
    };
    tx.prepare_cached(&format!(
        "SELECT attempt_id,audio_id,attempt_kind,state,judgment,error_code,queued_at,started_at,
            terminal_at,result_payload_json IS NOT NULL, audio_id=?2,
            CASE WHEN ?4 AND typeof(result_payload_json)='text' AND length(CAST(result_payload_json AS BLOB))<=?3
                 THEN result_payload_json END
         FROM main.analysis_attempt WHERE run_id=?1 COLLATE BINARY {order} LIMIT 1",
    ))
    .map_err(db_error)?
    .query_row(params![run_id, audio_id,crate::develop_run_judgment::MAX_DB_RESULT_BYTES,successful], |row| {
        Ok(AttemptRow {
            attempt_id: row.get(0)?,
            audio_id: row.get(1)?,
            attempt_kind: row.get(2)?,
            state: row.get(3)?,
            judgment: row.get(4)?,
            error_code: row.get(5)?,
            queued_at: row.get(6)?,
            started_at: row.get(7)?,
            terminal_at: row.get(8)?,
            has_result_payload: row.get(9)?,
            audio_matches_run: row.get::<_, Option<bool>>(10)?.unwrap_or(false),
            stored_result: row.get(11)?,
        })
    })
    .optional()
    .map_err(db_error)
}

fn cancelled_error() -> RpcError {
    ("RUN_HISTORY_CANCELLED", "运行历史读取已取消".into())
}

fn invalid(message: &str) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("RUN_HISTORY_DATABASE", format!("无法读取运行历史：{error}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use sha2::{Digest, Sha256};
    use std::io::Write;

    fn multi_ai_card(count: usize) -> Value {
        let models: Vec<_> = (0..count).map(|order| json!({
            "order":order, "toolchain_id":format!("tool-{order}"), "display_name":"模型",
            "is_deciding":true, "status":"success", "score":0.75, "threshold":0.5, "passed":true,
            "ai_label":"OK", "error_message":null, "duration_ms":123, "is_headline":order == 0
        })).collect();
        json!({"rows":[{"item_key":"ai", "actual_value":0.75, "status":"OK"}], "ai_models":models,
            "ai_strategy":{"strategy":"at_least_n", "min_pass_count":1, "deciding_count":count,
                "deciding_passed_count":count, "advisory_count":0, "headline_toolchain_id":"tool-0"}})
    }

    #[test]
    fn multi_ai_card_round_trips_sixteen_models_and_omits_legacy_metadata() {
        let mut payload = multi_ai_card(16);
        payload["ai_models"][0]["display_name"] = json!("a".repeat(MAX_SHORT_TEXT_BYTES));
        let card = serde_json::from_str::<HistoryCardSummary>(&payload.to_string()).unwrap();
        assert_eq!(serde_json::to_value(card).unwrap(), payload);
        let legacy = json!({"rows":payload["rows"]});
        let card = serde_json::from_value::<HistoryCardSummary>(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(card).unwrap(), legacy);
    }

    #[test]
    fn multi_ai_card_requires_named_fields_not_positional_arrays() {
        for key in ["ai_models", "ai_strategy"] {
            let mut payload = multi_ai_card(1);
            let object = if key == "ai_models" {
                &mut payload[key][0]
            } else {
                &mut payload[key]
            };
            *object = Value::Array(object.as_object().unwrap().values().cloned().collect());
            assert!(
                serde_json::from_str::<HistoryCardSummary>(&payload.to_string()).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn multi_ai_card_accepts_fault_statuses_and_retains_the_first_advisory_headline() {
        let mut payload = multi_ai_card(4);
        let statuses = [
            "process_error",
            "protocol_error",
            "timeout",
            "missing_score",
        ];
        for (index, status) in statuses.into_iter().enumerate() {
            let model = &mut payload["ai_models"][index];
            model["is_deciding"] = json!(false);
            model["status"] = json!(status);
            model["passed"] = Value::Null;
            model["score"] = Value::Null;
            model["error_message"] = json!("未返回有效分数");
            if status != "missing_score" {
                model["threshold"] = Value::Null;
                model["ai_label"] = Value::Null;
            }
        }
        payload["rows"][0]
            .as_object_mut()
            .unwrap()
            .remove("actual_value");
        payload["ai_strategy"] = json!({"strategy":"all_pass", "min_pass_count":null, "deciding_count":0,
            "deciding_passed_count":0, "advisory_count":4, "headline_toolchain_id":"tool-0"});
        let card = serde_json::from_str::<HistoryCardSummary>(&payload.to_string()).unwrap();
        assert_eq!(serde_json::to_value(card).unwrap(), payload);
    }

    #[test]
    fn multi_ai_card_rejects_unbounded_invalid_or_inconsistent_metadata() {
        let reject = |value: &Value| {
            assert!(
                serde_json::from_str::<HistoryCardSummary>(&value.to_string()).is_err(),
                "accepted invalid multi-AI summary"
            );
        };
        reject(&multi_ai_card(17));
        reject(&multi_ai_card(0));
        let valid = multi_ai_card(2);
        for key in ["ai_models", "ai_strategy"] {
            let mut bad = valid.clone();
            bad.as_object_mut().unwrap().remove(key);
            reject(&bad);
            reject(&json!({key: null}));
        }
        let too_long = json!("界".repeat(MAX_SHORT_TEXT_BYTES / 3 + 1));
        for (key, value) in [
            ("status", json!("fault")),
            ("order", json!(0)),
            ("score", json!("NaN")),
            ("threshold", json!(1.01)),
            ("toolchain_id", json!("tool-0")),
            ("is_headline", json!(true)),
            ("display_name", too_long.clone()),
            ("ai_label", too_long.clone()),
            ("error_message", too_long.clone()),
            ("passed", Value::Null),
            ("duration_ms", json!(-1)),
            ("unknown", json!({})),
        ] {
            let mut bad = valid.clone();
            bad["ai_models"][1][key] = value;
            reject(&bad);
        }
        for (key, value) in [
            ("strategy", json!("majority")),
            ("strategy", json!({"at_least_n":null})),
            ("min_pass_count", json!(3)),
            ("deciding_count", json!(100)),
            ("advisory_count", json!(1)),
            ("deciding_passed_count", json!(0)),
            ("headline_toolchain_id", too_long),
        ] {
            let mut bad = valid.clone();
            bad["ai_strategy"][key] = value;
            reject(&bad);
        }
        let mut bad = valid.clone();
        bad["ai_models"][0]
            .as_object_mut()
            .unwrap()
            .remove("error_message");
        reject(&bad);
        let overflow = valid.to_string().replace("0.75", "1e999");
        assert!(serde_json::from_str::<HistoryCardSummary>(&overflow).is_err());
    }

    #[test]
    fn card_summary_preserves_only_boolean_constraint_provenance() {
        let summary: HistoryCardSummary = serde_json::from_value(json!({"rows":[
            {"item_key":"spl","status":"NG","constrained":true,"detail":"not a compact field"},
            {"item_key":"loudness","status":"OK","constrained":false},
            {"item_key":"stft_score","constrained":"true"},
            {"item_key":"ai","constrained":1},
            {"item_key":"spl_average"},
        ]})).unwrap();
        assert_eq!(serde_json::to_value(summary).unwrap(), json!({"rows":[
            {"item_key":"spl","status":"NG","constrained":true},
            {"item_key":"loudness","status":"OK","constrained":false},
            {"item_key":"stft_score"},
            {"item_key":"ai"},
            {"item_key":"spl_average"},
        ]}));
    }

    #[test]
    fn card_summary_forwards_failure_attribution_without_spending_metric_rows() {
        for (failed, measured) in [("CH1", "CH2"), ("CH2", "CH1")] {
            let mut saved = json!({
                "steady_segment_channel_label":" CH1 ",
                "steady_segment_failures":[{"channel_label":failed,"reason":"检测不到四段"}],
                "rows":[
                    {"item_key":"spl","channel_label":measured,"status":"OK","actual_display":"63.20 dB SPL","constrained":true},
                    {"item_key":"loudness"},{"item_key":"stft_score"},{"item_key":"ai"},
                    {"item_key":"spl_average"},{"item_key":"loudness_average"},
                    {"item_key":"steady_segment","channel_label":failed,"status":"NG","detail":"旧版分段失败"},
                ],
            });
            let card = |payload: &Value| serde_json::to_value(serde_json::from_value::<HistoryCardSummary>(payload.clone()).unwrap()).unwrap();
            let projected = card(&saved);
            assert_eq!(projected["steady_segment_channel_label"], "CH1");
            assert_eq!(projected["steady_segment_failures"], json!([{"channel_label":failed,"reason":"检测不到四段"}]));
            let rows = projected["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 6);
            assert_eq!(rows[0], saved["rows"][0]);
            saved.as_object_mut().unwrap().remove("steady_segment_failures");
            let legacy = card(&saved);
            assert_eq!(legacy["steady_segment_failures"], json!([{"channel_label":failed,"reason":"旧版分段失败"}]));
            assert_eq!(legacy["rows"], projected["rows"]);
        }
    }

    #[test]
    fn card_summary_bounds_failure_fields_and_ignores_passing_legacy_rows() {
        let too_long = "x".repeat(MAX_SHORT_TEXT_BYTES + 1);
        let mut failures = vec![json!({"channel_label":too_long}), json!({"channel_label":" -- "})];
        failures.extend((1..=18).map(|channel| json!({"channel_label":format!(" CH{channel} "),"reason":too_long})));
        let saved = json!({"steady_segment_channel_label":"--","steady_segment_failures":failures});
        let card = |payload| serde_json::to_value(serde_json::from_value::<HistoryCardSummary>(payload).unwrap()).unwrap();
        let projected = card(saved);
        assert!(projected.get("steady_segment_channel_label").is_none());
        let failures = projected["steady_segment_failures"].as_array().unwrap();
        assert_eq!(failures.len(), 16);
        assert_eq!(failures[0], json!({"channel_label":"CH1","reason":null}));
        assert_eq!(failures[15]["channel_label"], "CH16");
        let passing = card(json!({"rows":[{"item_key":"steady_segment","channel_label":"CH2","status":"OK"}]}));
        assert!(passing.get("steady_segment_failures").is_none());
    }

    pub(crate) fn run_fixture(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688;
             PRAGMA user_version=3;
             CREATE TABLE run (run_id TEXT NOT NULL PRIMARY KEY,config_id INTEGER NOT NULL,
                 ingress_kind TEXT,trigger_source TEXT,state TEXT,judgment TEXT,judgment_source TEXT,
                 fault_type TEXT,causal_revision INTEGER,manual_judgment_revision INTEGER,
                 accepted_at TEXT,terminal_at TEXT,terminal_code TEXT,terminal_summary TEXT,config_snapshot_json TEXT);
             CREATE TABLE audio (audio_id TEXT PRIMARY KEY,run_id TEXT UNIQUE,source_kind TEXT,
                 container_format TEXT,sample_rate_hz INTEGER,channel_count INTEGER,
                 frame_count INTEGER,duration_ms INTEGER,closed_verified_at TEXT,final_path TEXT);
             CREATE TABLE analysis_attempt (attempt_id TEXT PRIMARY KEY,run_id TEXT,audio_id TEXT,
                 attempt_kind TEXT,state TEXT,judgment TEXT,error_code TEXT,queued_at TEXT,
                 started_at TEXT,terminal_at TEXT,result_payload_json TEXT);
             CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY);
             INSERT INTO audio_data_table VALUES('legacy-only');",
        ).unwrap();
        conn
    }

    fn record(conn: &Connection, id: &str, config: i64, time: &str, snapshot: &Value) {
        conn.execute(
            "INSERT INTO run VALUES
              (?1,?2,'CAPTURED','PLC','SUCCEEDED','FAIL','MANUAL','转子碰擦',4,8,?3,
               '2026-11-22T00:00:04.000000Z','COMPLETED',NULL,?4)",
            params![id, config, time, snapshot.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn projects_captured_playback_defaults_in_history_and_archive() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let frozen = |channels: &[u16], vibration: Option<u64>| {
            json!({"selected_channels":channels,"vibration_view_channel_index":vibration})
        };
        let cases = [
            ("acoustic-first", json!({"config":frozen(&[1, 3], None)}), Some(2), None, Some(1)),
            ("vibration-first", json!({"config":frozen(&[3, 1], Some(3))}), Some(2), Some(3), Some(1)),
            ("multi-vibration", json!({"config":{"selected_channels":[7,3,6,2,1,0],
                "vibration_channel_indices":[7,3,2,1,0],"vibration_view_channel_index":3}}), Some(6), Some(3), Some(6)),
            ("legacy-root", frozen(&[3, 1], Some(3)), Some(2), Some(3), Some(1)),
            ("invalid-vibration", json!({"config":frozen(&[3, 1], Some(65536))}), Some(2), None, Some(3)),
            ("mono", json!({"config":frozen(&[0], None)}), Some(1), None, None),
            ("mismatched-count", json!({"config":frozen(&[1], None)}), Some(2), None, None),
            ("no-audio", json!({"config":frozen(&[3, 1], Some(3))}), None, Some(3), None),
        ];
        for (id, snapshot, count, _, _) in &cases {
            record(&conn, id, 7, "2026-11-22T00:00:01.000000Z", snapshot);
            if let Some(count) = count {
                conn.execute(
                    "INSERT INTO audio VALUES(?1,?2,'CAPTURED_AUDIO','WAV_PCM',48000,?3,
                     48000,1000,'2026-11-22T00:00:02.000000Z','fixture.wav')",
                    params![format!("audio-{id}"), id, count],
                ).unwrap();
            }
        }
        for reply in [
            list(&path, &json!({"config_ids":["7"]})).unwrap(),
            archive_with_cancellation(&path, &json!({}), || false).unwrap(),
        ] {
            let entries = reply["entries"].as_array().unwrap();
            for (id, _, _, vibration, expected) in &cases {
                let entry = entries.iter().find(|row| row["run_id"] == *id).unwrap();
                assert_eq!(entry.get("vibration_view_channel_index"), Some(&json!(vibration)), "{id}");
                assert_eq!(entry.get("default_playback_channel"), Some(&json!(expected)), "{id}");
            }
        }
    }

    #[test]
    fn task4_import_playback_skips_all_vibration_and_uses_frozen_acoustic_order() {
        let mut snapshot = json!({"config":{"selected_channels":[7,3,6,2,1,0],
            "vibration_view_channel_index":3,"vibration_channel_indices":[7,3]},
            "channel_mapping":{"schema":"audio-import-map/v2","source_channel_count":8,"assignments":[
                {"wav_channel_index":1,"mode":"config","channel_index":7},
                {"wav_channel_index":0,"mode":"config","channel_index":3},
                {"wav_channel_index":5,"mode":"config","channel_index":6},
                {"wav_channel_index":2,"mode":"config","channel_index":0},
                {"wav_channel_index":4,"mode":"chart","channel_index":null}
            ]}});
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        record(&conn, "imported", 7, "2026-11-22T00:00:01.000000Z", &snapshot);
        conn.execute_batch("UPDATE run SET ingress_kind='IMPORTED';
            INSERT INTO audio VALUES('audio-import','imported','IMPORTED_AUDIO','WAV_PCM',48000,8,
            48000,1000,'2026-11-22T00:00:02.000000Z','fixture.wav');").unwrap();
        let playback = || archive_with_cancellation(&path, &json!({}), || false).unwrap()["entries"][0]["default_playback_channel"].clone();
        assert_eq!(playback(), json!(5));
        let assignments = snapshot["channel_mapping"]["assignments"].as_array_mut().unwrap();
        let chart = assignments.pop().unwrap();
        assignments.truncate(2);
        conn.execute("UPDATE run SET config_snapshot_json=?1", [snapshot.to_string()]).unwrap();
        assert_eq!(playback(), Value::Null);
        snapshot["channel_mapping"]["assignments"].as_array_mut().unwrap().push(chart);
        conn.execute("UPDATE run SET config_snapshot_json=?1", [snapshot.to_string()]).unwrap();
        assert_eq!(playback(), json!(4));
    }

    #[test]
    fn projects_imported_playback_defaults_from_valid_wav_assignments_only() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let mut snapshot = json!({"schema":"analysis-input/v1",
            "config":{"selected_channels":[3,1,4],"vibration_view_channel_index":3},
            "channel_mapping":{"schema":"audio-import-map/v2","source_channel_count":2}});
        let assignment = |wav, mode, target: Option<u16>| json!({
            "wav_channel_index":wav,"mode":mode,"channel_index":target
        });
        let vibration = assignment(0, "config", Some(3));
        let acoustic = assignment(1, "config", Some(1));
        let chart = assignment(1, "chart", None);
        let first_chart = assignment(0, "chart", None);
        record(&conn, "imported", 7, "2026-11-22T00:00:01.000000Z", &snapshot);
        conn.execute_batch(
            "UPDATE run SET ingress_kind='IMPORTED';
             INSERT INTO audio VALUES('audio-import','imported','IMPORTED_AUDIO','WAV_PCM',48000,2,
             48000,1000,'2026-11-22T00:00:02.000000Z','fixture.wav');",
        ).unwrap();
        for (assignments, count, inferred, projected) in [
            (json!([vibration, acoustic]), 2, Some(1), 1),
            (json!([assignment(0, "config", Some(4)), acoustic]), 2, Some(1), 1),
            (json!([assignment(0, "config", Some(4)), chart]), 2, Some(0), 0),
            (json!([first_chart, acoustic]), 2, Some(1), 1),
            (json!([vibration, chart]), 2, Some(1), 1),
            (json!([chart, first_chart]), 2, Some(0), 0),
            (json!([chart, assignment(0, "ignore", None)]), 2, Some(1), 1),
            (json!([vibration, assignment(1, "ignore", None)]), 2, None, 0),
            (json!([acoustic, assignment(2, "chart", None)]), 2, None, 0),
            (json!([acoustic, assignment(1, "ignore", None)]), 2, None, 0),
            (json!([acoustic, assignment(0, "config", Some(1))]), 2, None, 0),
            (json!([acoustic, assignment(0, "chart", Some(3))]), 2, None, 0),
            (json!([acoustic, {"wav_channel_index":0,"mode":"chart"}]), 2, None, 0),
            (json!([acoustic, {"wav_channel_index":0,"mode":"ignore","channel_index":null,"extra":true}]), 2, None, 0),
            (json!([acoustic, false]), 2, None, 0),
            (json!([assignment(2, "config", Some(1))]), 3, Some(2), 0),
            (json!([acoustic]), 65536, None, 0),
        ] {
            snapshot["channel_mapping"]["assignments"] = assignments;
            snapshot["channel_mapping"]["source_channel_count"] = json!(count);
            let stored = snapshot.to_string();
            assert_eq!(frozen_fields(Some(&stored), 7).0.import_primary_acoustic_channel, inferred, "{snapshot}");
            conn.execute("UPDATE run SET config_snapshot_json=?1", [stored]).unwrap();
            let archive = archive_with_cancellation(&path, &json!({}), || false).unwrap();
            let entry = &archive["entries"][0];
            assert_eq!(entry.get("vibration_view_channel_index"), Some(&Value::Null));
            assert_eq!(entry["default_playback_channel"], json!(projected), "{snapshot}");
        }
    }

    #[test]
    fn only_channel_mapping_object_shape_affects_judgment_permission() {
        let envelope = r#"{"schema":"analysis-input/v1","config":{"config_id":7,"config_name":"冻结配置",
            "fault_types":[],"manual_judgment_buttons_visible":true},"workorder":{},"analysis":{},"channel_mapping":MAPPING}"#;
        for (mapping, permitted) in [
            ("null", false), ("[]", false), ("false", false), (r#""mapping""#, false),
            ("{}", true), (r#"{"other":[1,false,{}]}"#, true),
            (r#"{"schema":[],"source_channel_count":false,"assignments":{"not":"a list"}}"#, true),
            (r#"{"schema":null,"schema":"audio-import-map/v2","assignments":1e400}"#, true),
        ] {
            let snapshot = envelope.replace("MAPPING", mapping);
            assert_eq!(frozen_fields(Some(&snapshot), 7).1, permitted, "{mapping}");
        }
        let snapshot = envelope.replace("MAPPING", "{},\"vibration_view_channel_index\":3");
        assert!(!frozen_fields(Some(&snapshot), 7).1, "root config keys are not envelope keys");
    }

    #[test]
    fn exact_run_history_finds_off_page_runs_and_respects_the_config_filter() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let older = "00000000-0000-4000-8000-000000000001";
        let newer = "00000000-0000-4000-8000-000000000002";
        record(&conn, older, 7, "2026-11-22T00:00:01.000000Z", &json!({}));
        record(&conn, newer, 7, "2026-11-22T00:00:02.000000Z", &json!({}));
        let first = list(&path, &json!({"config_ids":["7"],"limit":1})).unwrap();
        assert_eq!(first["entries"][0]["run_id"], newer);
        let exact = list(&path, &json!({"config_ids":["7"],"limit":1,"run_id":older})).unwrap();
        let next = list(&path, &json!({"config_ids":["7"],"limit":1,"cursor":first["next_cursor"]})).unwrap();
        assert_eq!(exact["entries"], next["entries"]);
        assert_eq!(exact["next_cursor"], Value::Null);
        for request in [
            json!({"config_ids":["8"],"run_id":older}),
            json!({"config_ids":["7"],"run_id":"00000000-0000-4000-8000-000000000003"}),
        ] {
            let missing = list(&path, &request).unwrap();
            assert_eq!(missing["available"], true);
            assert_eq!(missing["entries"], json!([]));
        }
        assert!(list(&path, &json!({"config_ids":["7"],"run_id":"invalid"})).is_err());
        assert!(list(&path, &json!({"config_ids":["7"],"run_id":older,"cursor":first["next_cursor"]})).is_err());
        assert!(archive_with_cancellation(&path, &json!({"run_id":older}), || false).is_err());
    }

    #[test]
    fn reads_selected_runs_and_pages_exactly_on_timestamp_and_run_id() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let config = json!({"schema":"analysis-input/v1","config":{"config_id":7,"config_name":"冻结配置",
            "fault_types":["轴承异响","转子碰擦"],"manual_judgment_buttons_visible":true},
            "workorder":{"sn_code":"SN-0007","product_model":"M1"},"channel_mapping":{},
            "analysis":{"toolchain":{"package_dir":"not disclosed"}}});
        let first_time = "2026-11-22T00:00:03.000000Z";
        record(&conn, "b", 7, first_time, &config);
        record(&conn, "a", 7, first_time, &config);
        record(
            &conn,
            "unselected",
            99,
            first_time,
            &json!({"config":{"config_id":99,"config_name":"不要加载"}}),
        );
        record(
            &conn,
            "older",
            8,
            "2026-11-22T00:00:02.000000Z",
            &json!({"config":{"config_id":8,"label":"旧配置","fault_types":[]}}),
        );
        conn.execute_batch(
            "INSERT INTO audio VALUES('audio-b','b','CAPTURED_AUDIO','WAV_IEEE_FLOAT',48000,2,
                 144000,3000,'2026-11-22T00:00:03.000000Z','absent.wav');
             INSERT INTO analysis_attempt VALUES('attempt-ok','b','audio-b','INITIAL','SUCCEEDED',
                 'PASS',NULL,'2026-11-22T00:00:03.000000Z','2026-11-22T00:00:03.000000Z',
                 '2026-11-22T00:00:04.000000Z','{\"artifact\":\"absent.json\"}'),
                 ('attempt-failed','b','audio-b','REANALYSIS','FAILED',NULL,'ERROR',
                 '2026-11-22T00:00:05.000000Z',NULL,'2026-11-22T00:00:06.000000Z',NULL);",
        )
        .unwrap();

        let first = list(&path, &json!({"config_ids":["7","8"],"limit":1})).unwrap();
        assert_eq!(first["schema_version"], 3);
        let entry = &first["entries"][0];
        assert_eq!(entry["run_id"], "b");
        assert_eq!(entry["config_name"], "冻结配置");
        assert_eq!(entry["sn"], "SN-0007");
        assert_eq!(entry["model"], "M1");
        assert_eq!(entry["fault_label"], "转子碰擦");
        assert_eq!(entry["fault_types"], json!(["轴承异响", "转子碰擦"]));
        assert_eq!(entry["manual_judgment_buttons_visible"], true);
        assert_eq!(entry["manual_judgment_revision"], "8");
        assert_eq!(entry["audio"]["frame_count"], "144000");
        assert_eq!(entry["latest_attempt"]["attempt_id"], "attempt-failed");
        assert_eq!(entry["latest_successful_attempt"]["judgment"], "PASS");
        assert_eq!(
            entry["latest_successful_attempt"]["has_result_payload"],
            true
        );
        assert_eq!(
            entry["latest_successful_attempt"]["audio_matches_run"],
            true
        );
        assert!(!first.to_string().contains("absent"));
        assert!(!first.to_string().contains("package_dir"));

        let other = list(
            &path,
            &json!({"config_ids":["7","8"],"limit":2,"cursor":first["next_cursor"]}),
        )
        .unwrap();
        assert_eq!(other["entries"][0]["run_id"], "a");
        assert_eq!(other["entries"][0]["audio"], Value::Null);
        assert_eq!(other["entries"][1]["run_id"], "older");
        assert_eq!(other["entries"][1]["config_name"], "旧配置");
        assert_eq!(other["entries"][1]["fault_types"], json!([]));
        assert_eq!(
            other["entries"][1]["manual_judgment_buttons_visible"],
            Value::Null
        );
        assert_eq!(other["next_cursor"], Value::Null);
    }

    #[test]
    fn independent_store_absence_or_incompatible_schema_never_falls_back_to_legacy_audio() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let query = json!({"config_ids":["7"]});
        let missing = list(&path, &query).unwrap();
        assert_eq!(
            missing,
            json!({"available":false,"reason":"database_missing","entries":[],"next_cursor":null})
        );
        assert!(!path.exists());
        let conn = run_fixture(&path);
        conn.execute_batch("PRAGMA application_id=0").unwrap();
        assert_eq!(list(&path, &query).unwrap_err().0, "RUN_HISTORY_SCHEMA");
        conn.execute_batch("PRAGMA application_id=1245924688; PRAGMA user_version=2")
            .unwrap();
        assert_eq!(list(&path, &query).unwrap()["entries"], json!([]));
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        conn.execute_batch("PRAGMA user_version=99").unwrap();
        assert_eq!(list(&path, &query).unwrap_err().0, "RUN_HISTORY_SCHEMA");
    }

    #[test]
    fn invalid_frozen_metadata_stays_unknown_and_does_not_hide_run_judgment() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        record(
            &conn,
            "invalid-scope",
            7,
            "2026-11-22T00:00:03.000000Z",
            &json!({"config":{"config_id":44,"config_name":"另一配置","fault_types":["异响"],
                "manual_judgment_buttons_visible":true}}),
        );
        record(
            &conn,
            "missing-fields",
            7,
            "2026-11-22T00:00:02.000000Z",
            &json!({"config":{"config_id":7,"fault_types":["重","重"],"manual_judgment_buttons_visible":"true"}}),
        );
        conn.execute(
            "UPDATE run SET judgment='PASS',fault_type=NULL WHERE run_id='missing-fields'",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO analysis_attempt VALUES('orphan','missing-fields','different-audio','INITIAL','SUCCEEDED',
               'PASS',NULL,'t','t','t','{}');",
        ).unwrap();
        let result = list(&path, &json!({"config_ids":["7"]})).unwrap();
        let first = &result["entries"][0];
        assert_eq!(first["run_id"], "invalid-scope");
        assert_eq!(first["config_snapshot_available"], false);
        assert_eq!(first["config_name"], Value::Null);
        assert_eq!(first["fault_label"], "转子碰擦");
        let second = &result["entries"][1];
        assert_eq!(second["config_snapshot_available"], true);
        assert_eq!(second["fault_types"], Value::Null);
        assert_eq!(second["manual_judgment_buttons_visible"], Value::Null);
        assert_eq!(second["fault_label"], "良品");
        assert_eq!(
            second["latest_successful_attempt"]["audio_matches_run"],
            false
        );
        assert_eq!(
            list(&path, &json!({"config_ids":[]})).unwrap()["entries"],
            json!([])
        );
    }

    #[test]
    fn only_history_opt_in_reads_verified_card_metrics_from_the_matching_attempt() {
        const RUN: &str = "00000000-0000-4000-8000-000000000101";
        const AUDIO: &str = "00000000-0000-4000-8000-000000000201";
        const ATTEMPT: &str = "00000000-0000-4000-8000-000000000301";
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let accepted = "2026-11-22T00:00:03.000000Z";
        record(&conn, RUN, 7, accepted, &json!({"config":{"config_id":7}}));
        conn.execute(
            "INSERT INTO audio VALUES(?1,?2,'CAPTURED_AUDIO','WAV_PCM',48000,2,144000,3000,?3,'fixture.wav')",
            params![AUDIO, RUN, accepted],
        ).unwrap();
        let payload = json!({"judgment":"PASS","result":{
            "displayed_config_id":7, "chart_payload":{"unused_chart_key":[1,2]}, "summary_payload":{"rows":[
                {"item_key":"spl","actual_value":45.0},
                {"item_key":"spl","actual_display":"48 dB SPL","current_display":"1.6 A","status":"PASS","unused_key":"hidden"},
                {"item_key":"spl_average","actual_display":"34 dB SPL"},
                {"item_key":"spl_average","actual_display":"43 dB SPL"},
                {"item_key":"fft","actual_display":"not a history card metric"}
            ]}
        }}).to_string();
        let digest = format!("{:x}", Sha256::digest(payload.as_bytes()));
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(payload.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        let result_path = root.path().join("run_results");
        fs::create_dir(&result_path).unwrap();
        let artifact = format!("{ATTEMPT}.{digest}.json.zlib");
        fs::write(result_path.join(&artifact), &compressed).unwrap();
        let reference = json!({"schema":"analysis-result-artifact/v1","codec":"zlib","artifact_file":artifact,
            "sha256":digest,"compressed_bytes":compressed.len(),"uncompressed_bytes":payload.len(),"judgment":"PASS"});
        conn.execute(
            "INSERT INTO analysis_attempt VALUES(?1,?2,?3,'INITIAL','SUCCEEDED','PASS',NULL,?4,?4,?4,?5)",
            params![ATTEMPT, RUN, AUDIO, accepted, reference.to_string()],
        ).unwrap();

        let params = json!({"config_ids":["7"],"include_summaries":true});
        let verified = list(&path, &params).unwrap();
        assert_eq!(verified["entries"][0]["summary_payload"]["rows"], json!([
            {"item_key":"spl","actual_display":"48 dB SPL","current_display":"1.6 A","status":"PASS"},
            {"item_key":"spl_average","actual_display":"34 dB SPL"}
        ]));
        assert!(!verified.to_string().contains("unused_chart_key"));
        assert!(list(&path, &json!({"config_ids":["7"]})).unwrap()["entries"][0].get("summary_payload").is_none());
        assert!(archive_with_cancellation(&path, &params, || false).unwrap()["entries"][0].get("summary_payload").is_none());

        let mut tampered = compressed;
        tampered[0] ^= 1;
        fs::write(result_path.join(artifact), tampered).unwrap();
        let history = list(&path, &params).unwrap();
        assert_eq!(history["entries"][0]["run_id"], RUN);
        assert!(history["entries"][0].get("summary_payload").is_none());
    }

    #[test]
    fn archive_filters_fault_type_exact_model_and_selected_judgments() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let accepted = "2026-11-22T00:00:03.000000Z";
        for (id, model) in [("pass", "M1"), ("ng", "M1"), ("waiting", "M1"), ("other", "M10")] {
            record(&conn, id, 7, accepted, &json!({"workorder":{"sn":"SN-%_", "model":model}}));
        }
        conn.execute_batch("UPDATE run SET judgment='PASS',fault_type=NULL WHERE run_id='pass';
            UPDATE run SET judgment=NULL,fault_type=NULL WHERE run_id='waiting';").unwrap();

        let params = json!({"limit":200,"filters":{"judgments":["FAIL","unjudged"],"model_exact":"m1","sn":"sn-%_"}});
        let results = archive_with_cancellation(&path, &params, || false).unwrap();
        let ids: Vec<_> = results["entries"].as_array().unwrap().iter().map(|row| row["run_id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["waiting", "ng"]);

        let fault = archive_with_cancellation(&path, &json!({"filters":{"fault_type":"碰擦","model_exact":"M1"}}), || false).unwrap();
        assert_eq!(fault["entries"].as_array().unwrap().len(), 1);
        assert_eq!(fault["entries"][0]["run_id"], "ng");
        let good = archive_with_cancellation(&path, &json!({"filters":{"fault_type":"良品"}}), || false).unwrap();
        assert_eq!(good["entries"][0]["run_id"], "pass");
        let none = archive_with_cancellation(&path, &json!({"filters":{"judgments":[]}}), || false).unwrap();
        assert_eq!(none["entries"], json!([]));
        assert_eq!(archive_with_cancellation(&path, &json!({"limit":201}), || false).unwrap_err().0, "INVALID_ARGUMENT");
    }

    #[test]
    fn protects_filter_and_can_cancel_without_opening_database() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        for params in [
            json!({"config_ids":[1]}),
            json!({"config_ids":["7","7"]}),
            json!({"config_ids":["-1"]}),
            json!({"config_ids":["7"],"limit":33}),
            json!({"config_ids":["7"],"cursor":{"run_id":"missing-date"}}),
        ] {
            assert_eq!(list(&path, &params).unwrap_err().0, "INVALID_ARGUMENT");
        }
        assert_eq!(
            list_with_cancellation(&path, &json!({"config_ids":["7"]}), || true)
                .unwrap_err()
                .0,
            "RUN_HISTORY_CANCELLED"
        );
        assert!(!path.exists());
    }

    #[test]
    fn batched_snapshot_matches_multi_attempt_runs_and_caches_verified_summaries() {
        const RUN_A: &str = "00000000-0000-4000-8000-000000000401";
        const RUN_B: &str = "00000000-0000-4000-8000-000000000402";
        const AUDIO_A: &str = "00000000-0000-4000-8000-000000000501";
        const ATTEMPT_A1: &str = "00000000-0000-4000-8000-000000000601";
        const ATTEMPT_A2: &str = "00000000-0000-4000-8000-000000000602";
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let config = json!({
            "schema": "analysis-input/v1",
            "config": {
                "config_id": 7,
                "config_name": "批量测试",
                "selected_channels": [2, 5],
                "fault_types": ["异响"],
                "manual_judgment_buttons_visible": true
            },
            "workorder": {"sn": "SN-BATCH-1", "model": "M-BATCH"},
            "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": [2, 5]},
            "analysis": {"noise": vec![0.0; 64]}
        });
        record(&conn, RUN_A, 7, "2026-11-22T00:00:05.000000Z", &config);
        record(&conn, RUN_B, 7, "2026-11-22T00:00:04.000000Z", &config);
        conn.execute(
            "INSERT INTO audio VALUES(?1,?2,'CAPTURED_AUDIO','WAV_PCM',48000,2,144000,3000,'2026-11-22T00:00:05.000000Z','a.wav')",
            params![AUDIO_A, RUN_A],
        ).unwrap();

        let ai = multi_ai_card(2);
        let payload = json!({"judgment":"PASS","result":{
            "displayed_config_id":7,
            "summary_payload":{"ai_models":ai["ai_models"],"ai_strategy":ai["ai_strategy"],"rows":[
                {"item_key":"spl","actual_display":"66.50 dB SPL","status":"PASS"},
                {"item_key":"spl_average","actual_display":"61.00 dB SPL"}
            ]}
        }}).to_string();
        let digest = format!("{:x}", Sha256::digest(payload.as_bytes()));
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(payload.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        let result_dir = root.path().join("run_results");
        fs::create_dir(&result_dir).unwrap();
        let artifact_file = result_dir.join(format!("{ATTEMPT_A1}.{digest}.json.zlib"));
        fs::write(&artifact_file, &compressed).unwrap();
        let reference = json!({"schema":"analysis-result-artifact/v1","codec":"zlib",
            "artifact_file":format!("{ATTEMPT_A1}.{digest}.json.zlib"),
            "sha256":digest,"compressed_bytes":compressed.len(),"uncompressed_bytes":payload.len(),"judgment":"PASS"}).to_string();
        conn.execute_batch(&format!(
            "INSERT INTO analysis_attempt VALUES('{ATTEMPT_A1}','{RUN_A}','{AUDIO_A}','INITIAL','SUCCEEDED','PASS',NULL,'2026-11-22T00:00:05.000000Z','2026-11-22T00:00:05.000000Z','2026-11-22T00:00:06.000000Z','{}');
             INSERT INTO analysis_attempt VALUES('{ATTEMPT_A2}','{RUN_A}','{AUDIO_A}','REANALYSIS','FAILED',NULL,'ERR','2026-11-22T00:00:07.000000Z',NULL,'2026-11-22T00:00:08.000000Z',NULL);",
            reference.replace('\'', "''")
        )).unwrap();

        let params = json!({"config_ids":["7"],"include_summaries":true});
        let first = list(&path, &params).unwrap();
        assert_eq!(first["entries"].as_array().unwrap().len(), 2);
        assert_eq!(first["entries"][0]["run_id"], RUN_A);
        assert_eq!(first["entries"][0]["selected_channels"], json!([2, 5]));
        assert_eq!(first["entries"][0]["manual_judgment_target_available"], true);
        assert_eq!(first["entries"][0]["latest_attempt"]["attempt_id"], ATTEMPT_A2);
        assert_eq!(first["entries"][0]["latest_successful_attempt"]["attempt_id"], ATTEMPT_A1);
        assert_eq!(first["entries"][0]["summary_payload"]["rows"][0]["actual_display"], "66.50 dB SPL");
        assert_eq!(first["entries"][1]["run_id"], RUN_B);
        assert_eq!(first["entries"][1]["audio"], Value::Null);

        // Age cache settle window by waiting past CARD_SUMMARY_SETTLE_WINDOW, populate cache, then delete artifact.
        std::thread::sleep(Duration::from_millis(75));
        let cached_populate = list(&path, &params).unwrap();
        assert_eq!(cached_populate["entries"][0]["summary_payload"]["rows"][0]["actual_display"], "66.50 dB SPL");
        let cached_hit = list(&path, &params).unwrap();
        assert_eq!(cached_hit["entries"][0]["summary_payload"], cached_populate["entries"][0]["summary_payload"]);
        for key in ["ai_models", "ai_strategy"] {
            assert_eq!(cached_hit["entries"][0]["summary_payload"][key], ai[key]);
        }

        fs::remove_file(&artifact_file).unwrap();
        let after_delete = list(&path, &params).unwrap();
        assert!(after_delete["entries"][0].get("summary_payload").is_none());
    }

    #[test]
    fn archive_projects_verified_single_legacy_and_multi_ai_scores_without_summary_payload() {
        const RUN_MULTI: &str = "00000000-0000-4000-8000-000000000701";
        const RUN_MULTI_FAULT: &str = "00000000-0000-4000-8000-000000000702";
        const RUN_SINGLE: &str = "00000000-0000-4000-8000-000000000703";
        const RUN_LEGACY: &str = "00000000-0000-4000-8000-000000000704";
        const RUN_SKIPPED: &str = "00000000-0000-4000-8000-000000000705";
        const RUN_MISMATCH: &str = "00000000-0000-4000-8000-000000000706";
        const RUN_TAMPERED: &str = "00000000-0000-4000-8000-000000000707";
        const RUN_BAD_JUDGMENT: &str = "00000000-0000-4000-8000-000000000708";

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = run_fixture(&path);
        let result_dir = root.path().join("run_results");
        fs::create_dir(&result_dir).unwrap();
        let config = json!({
            "schema": "analysis-input/v1",
            "config": {"config_id": 7, "config_name": "归档AI评分"},
            "workorder": {"sn": "SN-AI", "model": "M-AI"},
            "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": [0]},
            "analysis": {}
        });

        let write_artifact = |attempt_id: &str, payload: &str, judgment: &str, tamper: bool| {
            let digest = format!("{:x}", Sha256::digest(payload.as_bytes()));
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(payload.as_bytes()).unwrap();
            let mut compressed = encoder.finish().unwrap();
            let file_name = format!("{attempt_id}.{digest}.json.zlib");
            let orig_len = compressed.len();
            if tamper {
                compressed[0] ^= 1;
            }
            fs::write(result_dir.join(&file_name), &compressed).unwrap();
            json!({
                "schema": "analysis-result-artifact/v1",
                "codec": "zlib",
                "artifact_file": file_name,
                "sha256": digest,
                "compressed_bytes": orig_len,
                "uncompressed_bytes": payload.len(),
                "judgment": judgment
            })
            .to_string()
        };

        let insert_run_with_payload = |run_id: &str, suffix: u32, accepted: &str, judgment: &str, payload_json: String| {
            let audio_id = format!("00000000-0000-4000-8000-{:012}", 8000 + suffix);
            let attempt_id = format!("00000000-0000-4000-8000-{:012}", 9000 + suffix);
            record(&conn, run_id, 7, accepted, &config);
            conn.execute(
                "INSERT INTO audio VALUES(?1,?2,'CAPTURED_AUDIO','WAV_PCM',48000,1,48000,1000,?3,'a.wav')",
                params![audio_id, run_id, accepted],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO analysis_attempt VALUES(?1,?2,?3,'INITIAL','SUCCEEDED',?4,NULL,?5,?5,?5,?6)",
                params![attempt_id, run_id, audio_id, judgment, accepted, payload_json],
            )
            .unwrap();
        };

        // 1. Multi-AI artifact (3 models: deciding 0.862, deciding headline 0.480, advisory 0.310)
        let multi_models = json!([
            {"order":0,"toolchain_id":"m1","display_name":"轴承模型","is_deciding":true,"status":"success","score":0.862,"threshold":0.6,"passed":true,"ai_label":"OK","error_message":null,"duration_ms":100,"is_headline":false},
            {"order":1,"toolchain_id":"m2","display_name":"啸叫模型","is_deciding":true,"status":"success","score":0.48,"threshold":0.55,"passed":false,"ai_label":"NG","error_message":null,"duration_ms":110,"is_headline":true},
            {"order":2,"toolchain_id":"m3","display_name":"参考模型","is_deciding":false,"status":"success","score":0.31,"threshold":0.65,"passed":false,"ai_label":"NG","error_message":null,"duration_ms":90,"is_headline":false}
        ]);
        let multi_strategy = json!({"strategy":"all_pass","min_pass_count":null,"deciding_count":2,"deciding_passed_count":1,"advisory_count":1,"headline_toolchain_id":"m2"});
        let multi_payload = json!({
            "judgment": "FAIL",
            "result": {
                "displayed_config_id": 7,
                "ai_score": 0.48,
                "review": {"ai_result": {"status": "success", "score": 0.48}},
                "summary_payload": {"rows": [{"item_key":"ai","actual_value":0.48,"status":"NG"}], "ai_models": multi_models, "ai_strategy": multi_strategy}
            }
        })
        .to_string();
        let multi_ref = write_artifact("00000000-0000-4000-8000-000000009001", &multi_payload, "FAIL", false);
        insert_run_with_payload(RUN_MULTI, 1, "2026-11-22T00:00:08.000000Z", "FAIL", multi_ref);

        // 2. Multi-AI where all deciding models timed out / errored (ai_score null, ai_model_scores retained)
        let fault_models = json!([
            {"order":0,"toolchain_id":"m1","display_name":"决定超时","is_deciding":true,"status":"timeout","score":null,"threshold":null,"passed":null,"ai_label":null,"error_message":"超时","duration_ms":5000,"is_headline":false},
            {"order":1,"toolchain_id":"m2","display_name":"仅参考正常","is_deciding":false,"status":"success","score":0.91,"threshold":0.5,"passed":true,"ai_label":"OK","error_message":null,"duration_ms":80,"is_headline":false}
        ]);
        let fault_strategy = json!({"strategy":"all_pass","min_pass_count":null,"deciding_count":1,"deciding_passed_count":0,"advisory_count":1,"headline_toolchain_id":null});
        let fault_payload = json!({
            "judgment": "FAIL",
            "result": {
                "displayed_config_id": 7,
                "ai_score": null,
                "review": {"ai_result": {"status": "fault", "score": null}},
                "summary_payload": {"rows": [], "ai_models": fault_models, "ai_strategy": fault_strategy}
            }
        })
        .to_string();
        let fault_ref = write_artifact("00000000-0000-4000-8000-000000009002", &fault_payload, "FAIL", false);
        insert_run_with_payload(RUN_MULTI_FAULT, 2, "2026-11-22T00:00:07.000000Z", "FAIL", fault_ref);

        // 3. Modern single-AI artifact
        let single_payload = json!({
            "judgment": "PASS",
            "result": {
                "displayed_config_id": 7,
                "ai_score": 0.862,
                "review": {"ai_result": {"status": "success", "score": 0.862}},
                "summary_payload": {"rows": [{"item_key":"ai","actual_value":0.862,"status":"OK"}]}
            }
        })
        .to_string();
        let single_ref = write_artifact("00000000-0000-4000-8000-000000009003", &single_payload, "PASS", false);
        insert_run_with_payload(RUN_SINGLE, 3, "2026-11-22T00:00:06.000000Z", "PASS", single_ref);

        // 4. Legacy inline JSON without outer judgment key (matches archive-ai-inference fixture)
        insert_run_with_payload(
            RUN_LEGACY,
            4,
            "2026-11-22T00:00:05.000000Z",
            "PASS",
            r#"{"result":{"ai_score":0.77}}"#.to_owned(),
        );

        // 5. Skipped AI (review.ai_result.status == "skipped" must return null even if top-level ai_score existed)
        let skipped_payload = json!({
            "judgment": "PASS",
            "result": {
                "displayed_config_id": 7,
                "ai_score": 0.55,
                "review": {"ai_result": {"status": "skipped", "score": null}}
            }
        })
        .to_string();
        let skipped_ref = write_artifact("00000000-0000-4000-8000-000000009005", &skipped_payload, "PASS", false);
        insert_run_with_payload(RUN_SKIPPED, 5, "2026-11-22T00:00:04.000000Z", "PASS", skipped_ref);

        // 6. Wrong displayed_config_id must fail closed
        let mismatch_payload = json!({
            "judgment": "PASS",
            "result": {"displayed_config_id": 999, "ai_score": 0.88, "review": {"ai_result": {"status": "success", "score": 0.88}}}
        })
        .to_string();
        let mismatch_ref = write_artifact("00000000-0000-4000-8000-000000009006", &mismatch_payload, "PASS", false);
        insert_run_with_payload(RUN_MISMATCH, 6, "2026-11-22T00:00:03.000000Z", "PASS", mismatch_ref);

        // 7. Tampered artifact must fail closed
        let tampered_ref = write_artifact("00000000-0000-4000-8000-000000009007", &single_payload, "PASS", true);
        insert_run_with_payload(RUN_TAMPERED, 7, "2026-11-22T00:00:02.000000Z", "PASS", tampered_ref);

        // 8. Inline payload with mismatched judgment must fail closed
        insert_run_with_payload(
            RUN_BAD_JUDGMENT,
            8,
            "2026-11-22T00:00:01.000000Z",
            "PASS",
            r#"{"judgment":"FAIL","result":{"ai_score":0.91}}"#.to_owned(),
        );

        let reply = archive_with_cancellation(&path, &json!({"limit": 20}), || false).unwrap();
        let entries = reply["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 8);
        for entry in entries {
            assert!(entry.get("summary_payload").is_none(), "archive must omit summary_payload");
        }
        assert_eq!(entries[0]["run_id"], RUN_MULTI);
        assert_eq!(entries[0]["ai_score"], json!(0.48));
        assert_eq!(entries[0]["ai_model_scores"], json!([
            {"display_name":"轴承模型","is_deciding":true,"is_headline":false,"status":"success","score":0.862,"passed":true},
            {"display_name":"啸叫模型","is_deciding":true,"is_headline":true,"status":"success","score":0.48,"passed":false},
            {"display_name":"参考模型","is_deciding":false,"is_headline":false,"status":"success","score":0.31,"passed":false}
        ]));

        assert_eq!(entries[1]["run_id"], RUN_MULTI_FAULT);
        assert_eq!(entries[1]["ai_score"], Value::Null);
        assert_eq!(entries[1]["ai_model_scores"].as_array().unwrap().len(), 2);
        assert_eq!(entries[1]["ai_model_scores"][0]["status"], "timeout");

        assert_eq!(entries[2]["run_id"], RUN_SINGLE);
        assert_eq!(entries[2]["ai_score"], json!(0.862));
        assert_eq!(entries[2]["ai_model_scores"], Value::Null);

        assert_eq!(entries[3]["run_id"], RUN_LEGACY);
        assert_eq!(entries[3]["ai_score"], json!(0.77));
        assert_eq!(entries[3]["ai_model_scores"], Value::Null);

        for (idx, run_id) in [(4, RUN_SKIPPED), (5, RUN_MISMATCH), (6, RUN_TAMPERED), (7, RUN_BAD_JUDGMENT)] {
            assert_eq!(entries[idx]["run_id"], run_id);
            assert_eq!(entries[idx]["ai_score"], Value::Null, "{run_id}");
            assert_eq!(entries[idx]["ai_model_scores"], Value::Null, "{run_id}");
        }

        // Verify runs.history stays unchanged (no archive-only fields injected)
        let history = list(&path, &json!({"config_ids":["7"]})).unwrap();
        assert!(history["entries"][0].get("ai_score").is_none());
        assert!(history["entries"][0].get("ai_model_scores").is_none());
    }
}
