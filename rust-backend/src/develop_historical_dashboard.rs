//! Read one selected develop run's saved analysis. The result attachment is
//! independent of replay audio and of the run's current manual judgment.

use std::{
    io::{self, Write},
    path::Path,
    time::{Duration, Instant},
};

use rusqlite::Connection;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};

use crate::{
    develop_run_history::{dashboard_snapshot, open_read_only, DashboardSnapshot},
    develop_run_judgment::{develop_run_id, develop_uuid, read_saved_result, VerifiedSavedResult},
};

const MAX_RESULT_READ_BYTES: u64 = 12 * 1024 * 1024;
const MAX_RESULT_WIRE_BYTES: usize = 12 * 1024 * 1024;
const DB_READ_WINDOW: Duration = Duration::from_secs(2);

type HistoryError = (&'static str, String);
type Result<T> = std::result::Result<T, HistoryError>;

struct Selection<'a> {
    run_id: &'a str,
    config_id: i64,
    causal_revision: i64,
    manual_judgment_revision: Option<i64>,
    attempt_id: Option<&'a str>,
}

impl<'a> Selection<'a> {
    fn read(params: &'a Value) -> Result<Self> {
        let run_id = params["run_id"]
            .as_str()
            .filter(|id| develop_run_id(id))
            .ok_or_else(|| invalid("历史运行编号无效"))?;
        let config_id = exact_revision(&params["config_id"], false)
            .ok_or_else(|| invalid("历史运行配置编号无效"))?;
        let expected = params["expected"]
            .as_object()
            .filter(|object| object.len() == 3)
            .ok_or_else(|| invalid("需要当前选中运行的版本和分析尝试"))?;
        let causal_revision = expected
            .get("causal_revision")
            .and_then(|value| exact_revision(value, true))
            .ok_or_else(|| invalid("历史运行版本无效"))?;
        let manual_judgment_revision = match expected.get("manual_judgment_revision") {
            Some(Value::Null) => None,
            Some(value) => {
                Some(exact_revision(value, false).ok_or_else(|| invalid("人工判定版本无效"))?)
            }
            None => return Err(invalid("缺少人工判定版本")),
        };
        let attempt_id = match expected.get("latest_successful_attempt_id") {
            Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .filter(|id| develop_uuid(id))
                    .ok_or_else(|| invalid("已选中的分析尝试编号无效"))?,
            ),
            None => return Err(invalid("缺少最近一次成功分析尝试")),
        };
        Ok(Self {
            run_id,
            config_id,
            causal_revision,
            manual_judgment_revision,
            attempt_id,
        })
    }

    fn check(&self, found: &DashboardSnapshot) -> Result<()> {
        if self.run_id != found.run.run_id
            || self.config_id != found.run.config_id
            || self.causal_revision != found.run.causal_revision
            || self.manual_judgment_revision != found.run.manual_judgment_revision
            || self.attempt_id
                != found
                    .attempt
                    .as_ref()
                    .map(|attempt| attempt.attempt_id.as_str())
        {
            return Err(stale());
        }
        Ok(())
    }
}

fn exact_revision(value: &Value, allow_zero: bool) -> Option<i64> {
    let wire = value.as_str()?;
    let number = wire.parse::<i64>().ok()?;
    (number >= i64::from(!allow_zero) && number.to_string() == wire).then_some(number)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenEnvelope {
    schema: String,
    config: Map<String, Value>,
    workorder: Map<String, Value>,
    channel_mapping: Map<String, Value>,
    analysis: Map<String, Value>,
}

impl FrozenEnvelope {
    fn read(snapshot: &DashboardSnapshot) -> Result<Self> {
        let unavailable = || {
            (
                "RUN_HISTORY_DASHBOARD_CONFIG",
                "已选中的历史运行缺少有效的冻结配置".into(),
            )
        };
        let stored = snapshot
            .run
            .config_snapshot_json
            .as_deref()
            .ok_or_else(unavailable)?;
        let frozen: Self = serde_json::from_str(stored).map_err(|_| unavailable())?;
        if frozen.schema != "analysis-input/v1"
            || frozen
                .config
                .get("config_id")
                .is_some_and(|value| value.as_i64() != Some(snapshot.run.config_id))
        {
            return Err(unavailable());
        }
        Ok(frozen)
    }
}

/// Keep the original Python chart and summary formats. The shaped saved
/// config and import labels are required to describe chart-only WAV lanes.
#[derive(Deserialize, Serialize)]
struct SavedReview {
    #[serde(default, deserialize_with = "present_object")]
    summary_payload: Option<Map<String, Value>>,
    #[serde(default, deserialize_with = "present_object")]
    chart_payload: Option<Map<String, Value>>,
    #[serde(default, deserialize_with = "present_object")]
    config_payload: Option<Map<String, Value>>,
    #[serde(default, deserialize_with = "present_object")]
    review: Option<Map<String, Value>>,
    #[serde(default)]
    analysis_window: Option<[f64; 2]>,
    #[serde(default)]
    displayed_config_id: Option<i64>,
}

fn present_object<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Map<String, Value>>, D::Error> {
    Map::deserialize(deserializer).map(Some)
}

impl SavedReview {
    fn matches(&self, config_id: i64) -> bool {
        self.displayed_config_id.is_none_or(|id| id == config_id)
            && self.analysis_window.is_none_or(|[start, end]| {
                start.is_finite() && end.is_finite() && start >= 0.0 && end > start
            })
            && self.chart_payload.as_ref().is_none_or(|charts| {
                charts.iter().all(|(channel, chart)| {
                    // Imported chart-only lanes can have generated IDs. Keep
                    // their exact saved IDs rather than renumbering the channels.
                    channel
                        .parse::<i64>()
                        .is_ok_and(|id| channel == &id.to_string())
                        && chart.is_object()
                })
            })
    }

    fn has_charts(&self) -> bool {
        self.chart_payload.as_ref().is_some_and(|charts| {
            charts
                .values()
                .any(|chart| chart.as_object().is_some_and(|chart| !chart.is_empty()))
        })
    }
}

pub(crate) fn read_with_cancellation(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value> {
    check_cancelled(&cancelled)?;
    let selection = Selection::read(params)?;
    let mut conn = open_read_only(db_path)?.ok_or_else(|| {
        (
            "RUN_HISTORY_DATABASE_MISSING",
            "未找到独立运行数据库".into(),
        )
    })?;
    let snapshot = select(&mut conn, &selection, &cancelled)?;
    let frozen = FrozenEnvelope::read(&snapshot)?;
    let (saved, result_message) = load_review(db_path, &snapshot, &cancelled)?;
    check_cancelled(&cancelled)?;
    if select(&mut conn, &selection, &cancelled)? != snapshot {
        return Err(stale());
    }
    let review = saved.as_ref().map(|saved| &saved.result);
    let (result_state, charts_state, charts_message) = match review {
        Some(review) if review.has_charts() => ("saved", "saved", None),
        Some(_) => (
            "saved",
            "not_saved",
            Some("尚无已保存图表，可刷新读取后来保存的结果"),
        ),
        None if snapshot.attempt.is_none() => ("not_saved", "not_saved", None),
        None => ("unavailable", "unavailable", None),
    };
    let result = json!({
        "run_id": snapshot.run.run_id,
        "config_id": snapshot.run.config_id.to_string(),
        "causal_revision": snapshot.run.causal_revision.to_string(),
        "manual_judgment_revision": snapshot.run.manual_judgment_revision.map(|revision| revision.to_string()),
        "latest_successful_attempt_id": snapshot.attempt.as_ref().map(|attempt| &attempt.attempt_id),
        "original_analysis_judgment": snapshot.attempt.as_ref().and_then(|attempt| attempt.judgment.as_deref()),
        "state": snapshot.run.state,
        "ingress_kind": snapshot.run.ingress_kind,
        "judgment": snapshot.run.judgment,
        "judgment_source": snapshot.run.judgment_source,
        "fault_type": snapshot.run.fault_type,
        "frozen_config": frozen.config,
        "frozen_analysis": frozen.analysis,
        "frozen_channel_mapping": frozen.channel_mapping,
        "workorder": frozen.workorder,
        "audio": snapshot.audio,
        "review": review,
        "result_state": result_state,
        "result_message": result_message,
        "charts_state": charts_state,
        "charts_message": charts_message,
    });
    cap_wire(&result)?;
    check_cancelled(&cancelled)?;
    Ok(result)
}

fn select(
    conn: &mut Connection,
    selection: &Selection<'_>,
    cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
) -> Result<DashboardSnapshot> {
    let deadline = Instant::now() + DB_READ_WINDOW;
    let interrupt = cancelled.clone();
    conn.progress_handler(500, Some(move || interrupt() || Instant::now() >= deadline));
    let result = dashboard_snapshot(conn, selection.run_id);
    conn.progress_handler(0, None::<fn() -> bool>);
    check_cancelled(cancelled)?;
    if Instant::now() >= deadline && result.is_err() {
        return Err((
            "RUN_HISTORY_DASHBOARD_TIMEOUT",
            "历史图表索引读取超时".into(),
        ));
    }
    let snapshot = result?.ok_or_else(|| (
        "RUN_HISTORY_DASHBOARD_NOT_FOUND",
        "所选运行记录不存在或已删除".into(),
    ))?;
    selection.check(&snapshot)?;
    Ok(snapshot)
}

type LoadedReview = (
    Option<VerifiedSavedResult<SavedReview>>,
    Option<&'static str>,
);

fn load_review(
    db_path: &Path,
    snapshot: &DashboardSnapshot,
    cancelled: &impl Fn() -> bool,
) -> Result<LoadedReview> {
    let Some(attempt) = &snapshot.attempt else {
        return Ok((None, Some("未保存成功分析结果")));
    };
    if !attempt.audio_matches_run || !develop_uuid(&attempt.audio_id) {
        return Ok((None, Some("已保存分析结果与本次录音凭据不匹配")));
    }
    let Some((stored, judgment)) = attempt
        .stored_result
        .as_deref()
        .zip(attempt.judgment.as_deref())
    else {
        return Ok((None, Some("已保存分析结果缺失或内容超过可读取范围")));
    };
    let saved = read_saved_result::<SavedReview>(
        db_path,
        stored,
        &attempt.attempt_id,
        judgment,
        MAX_RESULT_READ_BYTES,
        cancelled,
    );
    check_cancelled(cancelled)?;
    match saved {
        Ok(saved) if saved.result.matches(snapshot.run.config_id) => Ok((Some(saved), None)),
        Ok(_) => Ok((None, Some("已保存分析结果的配置或图表内容无效"))),
        Err(("RUN_HISTORY_RESULT_TOO_LARGE", _)) => {
            Ok((None, Some("已保存分析结果超过单次历史图表显示容量")))
        }
        Err(_) => Ok((None, Some("已保存分析结果不可用（文件缺失或损坏）"))),
    }
}

/// Keep headroom below Electron's 16 MiB limit without allocating another
/// full copy of the result. Returning an oversized line would fail the bridge.
fn cap_wire(value: &Value) -> Result<()> {
    struct Remaining(usize);
    impl Write for Remaining {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("historical dashboard reply too large"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Remaining(MAX_RESULT_WIRE_BYTES), value).map_err(|_| {
        (
            "RUN_HISTORY_RESULT_TOO_LARGE",
            "已保存图表超过单次历史图表显示容量".into(),
        )
    })
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err((
            "RUN_HISTORY_DASHBOARD_CANCELLED",
            "历史图表读取已取消".into(),
        ));
    }
    Ok(())
}

fn invalid(message: &str) -> HistoryError {
    ("INVALID_ARGUMENT", message.into())
}

fn stale() -> HistoryError {
    (
        "RUN_HISTORY_DASHBOARD_STALE",
        "已选中的运行或分析结果已变化，请刷新历史记录".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use rusqlite::params;
    use sha2::{Digest, Sha256};
    use std::{fs, path::PathBuf};

    const RUN: &str = "12345678-1234-4321-8234-123456781001";
    const OTHER_RUN: &str = "12345678-1234-4321-8234-123456781002";
    const AUDIO: &str = "12345678-1234-4321-8234-123456782001";
    const OTHER_AUDIO: &str = "12345678-1234-4321-8234-123456782002";
    const FIRST: &str = "12345678-1234-4321-8234-123456783001";
    const LATEST: &str = "12345678-1234-4321-8234-123456783002";
    const CONFIG_ID: i64 = 9_007_199_254_740_993;

    fn fixture() -> (tempfile::TempDir, PathBuf, Connection) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run_v2.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=3;
             CREATE TABLE run (
                run_id TEXT PRIMARY KEY, config_id INTEGER, ingress_kind TEXT, trigger_source TEXT,
                state TEXT, judgment TEXT, judgment_source TEXT, fault_type TEXT, causal_revision INTEGER,
                manual_judgment_revision INTEGER, accepted_at TEXT, terminal_at TEXT,
                terminal_code TEXT, terminal_summary TEXT, config_snapshot_json TEXT
             );
             CREATE TABLE audio (audio_id TEXT PRIMARY KEY, run_id TEXT UNIQUE, source_kind TEXT,
                container_format TEXT, sample_rate_hz INTEGER, channel_count INTEGER, frame_count INTEGER,
                duration_ms INTEGER, closed_verified_at TEXT);
             CREATE TABLE analysis_attempt (
                attempt_id TEXT PRIMARY KEY, run_id TEXT, audio_id TEXT, attempt_kind TEXT,
                state TEXT, judgment TEXT, error_code TEXT, queued_at TEXT, started_at TEXT,
                terminal_at TEXT, result_payload_json TEXT
             );",
        ).unwrap();
        let snapshot = json!({
            "schema":"analysis-input/v1",
            "config":{"config_id":CONFIG_ID,"config_name":"原冻结配置","selected_channels":[4],
                "manual_judgment_buttons_visible":true,"fault_types":[]},
            "workorder":{"sn":"S01","model":"M01"},
            "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":[4]},
            "analysis":{"window_start_seconds":0.125,"window_end_seconds":1.125,
                "algorithm_revision":"legacy-judgment/v1","execution_timeout_seconds":30.0,
                "queue_timeout_seconds":null,"toolchain":null}
        });
        conn.execute(
            "INSERT INTO run VALUES (?1,?2,'CAPTURED','MANUAL','SUCCEEDED','FAIL','MANUAL','敲击',8,9,
                '2026-10-01T00:00:00.000000Z','2026-10-01T00:00:03.000000Z','OK',NULL,?3)",
            params![RUN,CONFIG_ID,snapshot.to_string()],
        ).unwrap();
        conn.execute(
            "INSERT INTO audio VALUES (?1,?2,'CAPTURED_AUDIO','WAV_PCM',48000,1,72000,1500,
                '2026-10-01T00:00:02.000000Z')",
            params![AUDIO, RUN],
        )
        .unwrap();
        (root, path, conn)
    }

    fn request(attempt: Option<&str>) -> Value {
        json!({"run_id":RUN,"config_id":CONFIG_ID.to_string(),"expected":{
            "causal_revision":"8","manual_judgment_revision":"9","latest_successful_attempt_id":attempt,
        }})
    }

    fn review(charts: Value) -> Value {
        json!({
            "judgment":"PASS","result":{
                "displayed_config_id":CONFIG_ID,"analysis_window":[0.125,1.125],
                "summary_payload":{"overall_label":"PASS","rows":[]},
                "chart_payload":charts,
                "review":{"ai_result":{"status":"ok","ai_label":"良品","score":92.75}},
            },
        })
    }

    fn attempt(conn: &Connection, id: &str, audio_id: &str, terminal_at: &str, payload: &str) {
        conn.execute(
            "INSERT INTO analysis_attempt
             VALUES (?1,?2,?3,'INITIAL','SUCCEEDED','PASS',NULL,'2026-10-01T00:00:00.000000Z',
                '2026-10-01T00:00:01.000000Z',?4,?5)",
            params![id, RUN, audio_id, terminal_at, payload],
        )
        .unwrap();
    }

    fn artifact(path: &Path, id: &str, raw: &Value) -> (PathBuf, String) {
        let raw = raw.to_string();
        let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
        let leaf = format!("{id}.{digest}.json.zlib");
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(raw.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        let directory = path.parent().unwrap().join("run_results");
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join(&leaf);
        fs::write(&file, &compressed).unwrap();
        let reference = json!({"schema":"analysis-result-artifact/v1",
            "codec":"zlib","artifact_file":leaf,"sha256":digest,"judgment":"PASS",
            "compressed_bytes":compressed.len(),"uncompressed_bytes":raw.len()})
        .to_string();
        (file, reference)
    }

    #[test]
    fn reads_original_compressed_charts_after_manual_rejudgment_without_accessing_wav() {
        let (_root, path, conn) = fixture();
        let charts = json!({"4":{"fft":{"frequencies_hz":[200.0,400.0],"levels_db":[16.25,8.0]}}});
        let (_, reference) = artifact(&path, LATEST, &review(charts.clone()));
        attempt(
            &conn,
            LATEST,
            AUDIO,
            "2026-10-01T00:00:04.000000Z",
            &reference,
        );
        let found = read_with_cancellation(&path, &request(Some(LATEST)), || false).unwrap();
        assert_eq!(found["config_id"], CONFIG_ID.to_string());
        assert_eq!(found["frozen_config"]["config_name"], "原冻结配置");
        assert_eq!(found["workorder"]["sn"], "S01");
        assert_eq!(found["judgment"], "FAIL");
        assert_eq!(found["original_analysis_judgment"], "PASS");
        assert_eq!(found["review"]["chart_payload"], charts);
        assert_eq!(found["charts_state"], "saved");
        assert_eq!(found["audio"]["audio_id"], AUDIO);
    }

    #[test]
    fn missing_latest_artifact_does_not_fall_back_and_inline_decision_is_distinct() {
        let (_root, path, conn) = fixture();
        let empty = read_with_cancellation(&path, &request(None), || false).unwrap();
        assert_eq!(empty["result_state"], "not_saved");
        let first = review(json!({})).to_string();
        attempt(&conn, FIRST, AUDIO, "2026-10-01T00:00:04.000000Z", &first);
        let interim = read_with_cancellation(&path, &request(Some(FIRST)), || false).unwrap();
        assert_eq!(interim["result_state"], "saved");
        assert_eq!(interim["charts_state"], "not_saved");

        let (file, reference) = artifact(&path, LATEST, &review(json!({"4":{"spl":{}}})));
        attempt(
            &conn,
            LATEST,
            AUDIO,
            "2026-10-01T00:00:05.000000Z",
            &reference,
        );
        fs::remove_file(file).unwrap();
        assert_eq!(
            read_with_cancellation(&path, &request(Some(FIRST)), || false)
                .unwrap_err()
                .0,
            "RUN_HISTORY_DASHBOARD_STALE"
        );
        let missing = read_with_cancellation(&path, &request(Some(LATEST)), || false).unwrap();
        assert_eq!(missing["latest_successful_attempt_id"], LATEST);
        assert_eq!(missing["result_state"], "unavailable");
        assert!(missing["review"].is_null());
    }

    #[test]
    fn deleted_run_reports_not_found_instead_of_stale_revision() {
        let (_root, path, conn) = fixture();
        let selected = request(None);
        conn.execute("UPDATE run SET causal_revision=causal_revision+1 WHERE run_id=?1", [RUN]).unwrap();
        assert_eq!(read_with_cancellation(&path, &selected, || false).unwrap_err().0, "RUN_HISTORY_DASHBOARD_STALE");
        conn.execute("DELETE FROM run WHERE run_id=?1", [RUN]).unwrap();
        assert_eq!(read_with_cancellation(&path, &selected, || false).unwrap_err(),
            ("RUN_HISTORY_DASHBOARD_NOT_FOUND", "所选运行记录不存在或已删除".into()));
    }

    #[test]
    fn rejects_a_run_from_another_selection_and_never_opens_another_attempts_payload() {
        let (_root, path, conn) = fixture();
        conn.execute(
            "INSERT INTO run SELECT ?1,12,ingress_kind,trigger_source,state,judgment,judgment_source,
                fault_type,causal_revision,manual_judgment_revision,accepted_at,terminal_at,terminal_code,
                terminal_summary,config_snapshot_json FROM run WHERE run_id=?2",
            params![OTHER_RUN, RUN],
        ).unwrap();
        conn.execute(
            "INSERT INTO audio VALUES (?1,?2,'CAPTURED_AUDIO','WAV_PCM',48000,1,72000,1500,
                '2026-10-01T00:00:02.000000Z')",
            params![OTHER_AUDIO, OTHER_RUN],
        )
        .unwrap();
        let (_, wrong_attempt_reference) = artifact(&path, FIRST, &review(json!({"4":{"spl":{}}})));
        attempt(
            &conn,
            LATEST,
            AUDIO,
            "2026-10-01T00:00:05.000000Z",
            &wrong_attempt_reference,
        );
        let selected = request(Some(LATEST));
        let mut wrong = selected.clone();
        wrong["config_id"] = json!("12");
        assert_eq!(
            read_with_cancellation(&path, &wrong, || false)
                .unwrap_err()
                .0,
            "RUN_HISTORY_DASHBOARD_STALE"
        );
        wrong = selected.clone();
        wrong["run_id"] = json!(OTHER_RUN);
        assert_eq!(
            read_with_cancellation(&path, &wrong, || false)
                .unwrap_err()
                .0,
            "RUN_HISTORY_DASHBOARD_STALE"
        );
        let result = read_with_cancellation(&path, &selected, || false).unwrap();
        assert!(result["review"].is_null());
        assert_eq!(result["result_state"], "unavailable");

        let (_, right_attempt_reference) =
            artifact(&path, LATEST, &review(json!({"4":{"spl":{}}})));
        conn.execute(
            "UPDATE analysis_attempt SET audio_id=?1,result_payload_json=?2 WHERE attempt_id=?3",
            params![OTHER_AUDIO, right_attempt_reference, LATEST],
        )
        .unwrap();
        let result = read_with_cancellation(&path, &selected, || false).unwrap();
        assert!(result["review"].is_null());
        assert!(result["result_message"]
            .as_str()
            .unwrap()
            .contains("录音凭据不匹配"));
    }
}
