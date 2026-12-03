//! Fault classification in Data Management edits the current verdict on
//! terminal archival rows, including those without a saved analysis.

use std::{collections::BTreeSet, path::Path, time::SystemTime};

use jingchen_backend::fault_type_codec::{normalize_json_fault_types, normalize_name};
use jingchen_backend::wall_clock::timestamp_parts;
use rusqlite::{named_params, params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{db_error, develop_run_id, invalid, open, schema_version, Result, MAX_DB_RESULT_BYTES};

const GOOD: &str = "良品";
const GENERIC_BAD: &str = "不良";
const MAX_SELECTION: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionsRequest {
    run_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    targets: Vec<RequestedTarget>,
    fault_type: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestedTarget {
    run_id: String,
    revision: String,
}

pub(crate) fn options(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool,
) -> Result<Value> {
    let request: OptionsRequest = serde_json::from_value(params.clone())
        .map_err(|_| invalid("请选择需要修改故障类型的运行"))?;
    validate_selection(request.run_ids.iter().map(String::as_str))?;
    check_cancelled(&cancelled)?;
    let mut conn = open(db_path, false)?;
    let tx = conn.transaction().map_err(db_error)?;
    schema_version(&tx)?;
    let mut targets = Vec::with_capacity(request.run_ids.len());
    for run_id in request.run_ids {
        check_cancelled(&cancelled)?;
        targets.push(read_target(&tx, &run_id)?);
    }
    tx.commit().map_err(db_error)?;
    let mut common = targets[0].choices();
    for target in &targets[1..] {
        let choices = target.choices();
        common.retain(|value| choices.contains(value));
    }
    check_cancelled(&cancelled)?;
    Ok(json!({"targets":targets.iter().map(Target::wire).collect::<Vec<_>>(),"fault_types":common}))
}

pub(crate) struct PreparedArchiveFaults {
    conn: Connection,
    targets: Vec<Target>,
    fault_type: String,
}

impl PreparedArchiveFaults {
    /// The dispatcher holds the session and all of these run-result leases
    /// before the repository is permitted to commit the change.
    pub(crate) fn run_ids(&self) -> impl Iterator<Item = &str> {
        self.targets.iter().map(|target| target.run_id.as_str())
    }
}

pub(crate) fn prepare(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool,
) -> Result<PreparedArchiveFaults> {
    let request: UpdateRequest = serde_json::from_value(params.clone())
        .map_err(|_| invalid("故障类型更新必须携带已核对的运行和版本"))?;
    validate_selection(request.targets.iter().map(|target| target.run_id.as_str()))?;
    if request.targets.iter().any(|target| {
        target.revision.len() != 64 || target.revision.bytes().any(|byte| !super::is_hex(byte))
    }) {
        return Err(invalid("运行故障类型版本无效"));
    }
    let fault_type = normalize_name(&request.fault_type)
        .map_err(|error| invalid(&error))?
        .to_owned();
    check_cancelled(&cancelled)?;
    let mut conn = open(db_path, true)?;
    let tx = conn.transaction().map_err(db_error)?;
    schema_version(&tx)?;
    let mut targets = Vec::with_capacity(request.targets.len());
    for item in request.targets {
        check_cancelled(&cancelled)?;
        let target = read_target(&tx, &item.run_id)?;
        if target.revision() != item.revision {
            return Err(stale(&item.run_id));
        }
        if !target.choices().iter().any(|name| name == &fault_type) {
            return Err((
                "ARCHIVE_FAULT_TYPE_MISMATCH",
                format!("运行 {} 的冻结配置不允许此故障类型", item.run_id),
            ));
        }
        target.next_revision()?;
        targets.push(target);
    }
    tx.commit().map_err(db_error)?;
    check_cancelled(&cancelled)?;
    Ok(PreparedArchiveFaults {
        conn,
        targets,
        fault_type,
    })
}

pub(crate) fn commit(
    mut prepared: PreparedArchiveFaults,
    cancelled: impl Fn() -> bool,
) -> Result<Value> {
    check_cancelled(&cancelled)?;
    let tx = prepared
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    schema_version(&tx)?;
    for target in &prepared.targets {
        check_cancelled(&cancelled)?;
        let current = read_target(&tx, &target.run_id).map_err(|error| match error.0 {
            "ARCHIVE_FAULT_TYPE_UNAVAILABLE" | "NOT_FOUND" => stale(&target.run_id),
            _ => error,
        })?;
        if &current != target {
            return Err(stale(&target.run_id));
        }
    }

    let (seconds, micros) = timestamp_parts(&tx, SystemTime::now(), 0).map_err(db_error)?;
    let now = format!("{seconds}.{micros:06}Z");
    let before = tx.total_changes();
    for target in &mut prepared.targets {
        check_cancelled(&cancelled)?;
        let (judgment, fault) = target.selection(&prepared.fault_type);
        let next_revision = target.next_revision()?;
        let updated = tx
            .execute(
                "UPDATE OR ABORT main.run
             SET judgment=:judgment, judgment_source='MANUAL', fault_type=:fault,
                 manual_judgment_revision=:next, judged_at=:now, updated_at=:now
             WHERE run_id COLLATE BINARY=:id AND state COLLATE BINARY=:state
               AND causal_revision=:causal AND manual_judgment_revision IS :manual",
                named_params! {
                    ":judgment":judgment, ":fault":fault, ":next":next_revision, ":now":now,
                    ":id":target.run_id, ":state":target.state,
                    ":causal":target.causal_revision, ":manual":target.manual_revision,
                },
            )
            .map_err(db_error)?;
        if updated != 1 {
            return Err(stale(&target.run_id));
        }
        target.judgment = Some(judgment.into());
        target.judgment_source = "MANUAL".into();
        target.fault_type = fault.map(str::to_owned);
        target.manual_revision = Some(next_revision);
        target.judged_at = Some(now.clone());
        target.updated_at.clone_from(&now);
    }
    if tx.total_changes().checked_sub(before) != Some(prepared.targets.len() as u64) {
        return Err((
            "UNEXPECTED_SIDE_EFFECT",
            "批量修改故障类型触发了额外的数据库变更，事务已回滚".into(),
        ));
    }
    let receipt = json!({
        "outcome":"committed","updated":prepared.targets.len(),
        "targets":prepared.targets.iter().map(Target::wire).collect::<Vec<_>>(),
    });
    check_cancelled(&cancelled)?;
    tx.commit().map_err(|error| {
        (
            "ARCHIVE_FAULT_TYPE_COMMIT_UNCERTAIN",
            format!("批量修改故障类型提交结果待核对：{error}"),
        )
    })?;
    Ok(receipt)
}

#[derive(PartialEq, Eq, Serialize)]
struct Target {
    run_id: String,
    config_id: i64,
    state: String,
    causal_revision: i64,
    manual_revision: Option<i64>,
    judgment: Option<String>,
    judgment_source: String,
    fault_type: Option<String>,
    judged_at: Option<String>,
    accepted_at: String,
    terminal_at: String,
    terminal_code: String,
    updated_at: String,
    frozen_config_sha256: String,
    frozen_fault_types: Vec<String>,
    latest_attempt: Option<String>,
    latest_successful_attempt: Option<String>,
    latest_attempt_state: Option<String>,
}

impl Target {
    fn choices(&self) -> Vec<String> {
        let mut choices = vec![GOOD.into()];
        if self.frozen_fault_types.is_empty() {
            choices.push(GENERIC_BAD.into());
        } else {
            choices.extend(
                self.frozen_fault_types
                    .iter()
                    .filter(|name| name.as_str() != GOOD)
                    .cloned(),
            );
        }
        choices
    }

    fn selection<'a>(&self, fault: &'a str) -> (&'static str, Option<&'a str>) {
        if fault == GOOD {
            ("PASS", None)
        } else {
            (
                "FAIL",
                (!self.frozen_fault_types.is_empty()).then_some(fault),
            )
        }
    }

    fn next_revision(&self) -> Result<i64> {
        self.manual_revision
            .unwrap_or_default()
            .max(self.causal_revision)
            .checked_add(1)
            .ok_or_else(|| unavailable(&self.run_id, "人工判定版本已达上限"))
    }

    fn revision(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"develop-archive-fault-type/v1\0");
        serde_json::to_writer(&mut hash, self).expect("fixed serializable archive target");
        format!("{:x}", hash.finalize())
    }

    fn wire(&self) -> Value {
        json!({
            "run_id":self.run_id,"state":self.state,"revision":self.revision(),
            "causal_revision":self.causal_revision.to_string(),
            "manual_judgment_revision":self.manual_revision.map(|value| value.to_string()),
            "judgment":self.judgment,"judgment_source":self.judgment_source,"fault_type":self.fault_type,
            "fault_types":self.choices(),
        })
    }
}

fn read_target(conn: &Connection, run_id: &str) -> Result<Target> {
    let (target, active_analysis) = conn.query_row(
        "SELECT config_id,state,causal_revision,manual_judgment_revision,judgment,
             judgment_source,fault_type,judged_at,accepted_at,terminal_at,terminal_code,updated_at,
             CASE WHEN typeof(config_snapshot_json)='text' AND length(CAST(config_snapshot_json AS BLOB))<=?2
                  THEN config_snapshot_json END,
             (SELECT attempt_id FROM main.analysis_attempt WHERE run_id COLLATE BINARY=?1
              ORDER BY queued_at DESC,attempt_id DESC LIMIT 1),
             (SELECT attempt_id FROM main.analysis_attempt WHERE run_id COLLATE BINARY=?1 AND state='SUCCEEDED'
              ORDER BY terminal_at DESC,attempt_id DESC LIMIT 1),
             (SELECT state FROM main.analysis_attempt WHERE run_id COLLATE BINARY=?1
              ORDER BY queued_at DESC,attempt_id DESC LIMIT 1),
             EXISTS(SELECT 1 FROM main.analysis_attempt WHERE run_id COLLATE BINARY=?1 AND state IN ('QUEUED','RUNNING'))
         FROM main.run WHERE run_id COLLATE BINARY=?1",
        params![run_id, MAX_DB_RESULT_BYTES], |row| {
            let frozen: Option<String> = row.get(12)?;
            Ok((Target {
                run_id:run_id.into(),config_id:row.get(0)?,state:row.get(1)?,causal_revision:row.get(2)?,
                manual_revision:row.get(3)?,judgment:row.get(4)?,judgment_source:row.get(5)?,fault_type:row.get(6)?,
                judged_at:row.get(7)?,accepted_at:row.get(8)?,
                terminal_at:row.get::<_,Option<_>>(9)?.unwrap_or_default(),
                terminal_code:row.get::<_,Option<_>>(10)?.unwrap_or_default(),updated_at:row.get(11)?,
                frozen_config_sha256:frozen.as_deref().map(|raw| format!("{:x}", Sha256::digest(raw.as_bytes()))).unwrap_or_default(),
                frozen_fault_types:frozen.as_deref().map_or_else(Vec::new,frozen_fault_types),
                latest_attempt:row.get(13)?,latest_successful_attempt:row.get(14)?,latest_attempt_state:row.get(15)?,
            }, row.get::<_, bool>(16)?))
        },
    ).optional().map_err(db_error)?.ok_or_else(|| ("NOT_FOUND", format!("运行 {run_id} 不存在或已删除")))?;

    if !matches!(
        target.state.as_str(),
        "SUCCEEDED" | "NO_RESULT" | "FAILED" | "CANCELED" | "INTERRUPTED"
    ) || target.terminal_at.is_empty()
        || target.terminal_code.is_empty()
        || target.causal_revision < 0
        || target.frozen_config_sha256.is_empty()
        || active_analysis
    {
        return Err(unavailable(
            run_id,
            "运行尚未结束、分析仍在进行或无法核对冻结配置",
        ));
    }
    let judged = matches!(target.judgment.as_deref(), Some("PASS" | "FAIL"))
        && target
            .judged_at
            .as_deref()
            .is_some_and(|value| !value.is_empty());
    let valid_judgment = match target.judgment_source.as_str() {
        "NONE" => {
            target.judgment.is_none()
                && target.judged_at.is_none()
                && target.manual_revision.is_none()
                && target.fault_type.is_none()
        }
        "AUTOMATIC" => judged && target.manual_revision.is_none() && target.fault_type.is_none(),
        "MANUAL" => {
            judged
                && target.manual_revision.is_some_and(|value| value > 0)
                && (target.judgment.as_deref() == Some("FAIL") || target.fault_type.is_none())
        }
        _ => false,
    };
    if !valid_judgment {
        return Err(unavailable(run_id, "已登记的判定与人工版本不一致"));
    }
    Ok(target)
}

fn frozen_fault_types(raw: &str) -> Vec<String> {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    // Legacy rows can store their dictionary on the top-level configuration.
    let values = root
        .get("config")
        .and_then(|config| config.get("fault_types"))
        .or_else(|| root.get("fault_types"));
    values
        .and_then(|values| normalize_json_fault_types(values).ok())
        .unwrap_or_default()
}

fn validate_selection<'a>(mut run_ids: impl ExactSizeIterator<Item = &'a str>) -> Result<()> {
    if run_ids.len() == 0 || run_ids.len() > MAX_SELECTION {
        return Err(invalid("请选择 1 至 100 条运行"));
    }
    let mut seen = BTreeSet::new();
    if run_ids.any(|id| !develop_run_id(id) || !seen.insert(id)) {
        return Err(invalid("运行编号无效或重复"));
    }
    Ok(())
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err((
            "ARCHIVE_FAULT_TYPE_CANCELLED",
            "批量故障类型操作已取消".into(),
        ));
    }
    Ok(())
}

fn unavailable(run_id: &str, detail: &str) -> (&'static str, String) {
    (
        "ARCHIVE_FAULT_TYPE_UNAVAILABLE",
        format!("运行 {run_id} 无法修改故障类型：{detail}"),
    )
}

fn stale(run_id: &str) -> (&'static str, String) {
    (
        "ARCHIVE_FAULT_TYPE_STALE",
        format!("运行 {run_id} 已变化，请重新核对故障类型"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const A: &str = "12345678-1234-4321-8234-123456784001";
    const B: &str = "12345678-1234-4321-8234-123456784002";
    const C: &str = "12345678-1234-4321-8234-123456784003";
    const ACCEPTED: &str = "2026-01-02T02:00:00.000000Z";
    const COMPLETED: &str = "2026-01-02T02:00:01.000000Z";

    fn fixture() -> (tempfile::TempDir, PathBuf, Connection) {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("run_v2.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=2;
             CREATE TABLE run(run_id TEXT PRIMARY KEY,config_id INTEGER,state TEXT,causal_revision INTEGER,
               manual_judgment_revision INTEGER,judgment TEXT,judgment_source TEXT,fault_type TEXT,judged_at TEXT,
               accepted_at TEXT, terminal_at TEXT,terminal_code TEXT,updated_at TEXT,config_snapshot_json TEXT);
             CREATE TABLE audio(audio_id TEXT PRIMARY KEY);
             CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY,run_id TEXT,state TEXT,queued_at TEXT,terminal_at TEXT);",
        ).unwrap();
        for (id, state, revision, judgment, source, config) in [
            (
                A,
                "SUCCEEDED",
                7,
                Some("FAIL"),
                "AUTOMATIC",
                json!({"config":{"fault_types":["轴承异响","装配失衡","良品"]}}),
            ),
            (
                B,
                "FAILED",
                0,
                None,
                "NONE",
                json!({"fault_types":["轴承异响","低频噪声"]}),
            ),
            (C, "INTERRUPTED", 3, None, "NONE", json!({})),
        ] {
            conn.execute(
                "INSERT INTO run VALUES (?1,101,?2,?3,NULL,?4,?5,NULL,?6,?7,?8,'END',?8,?9)",
                params![
                    id,
                    state,
                    revision,
                    judgment,
                    source,
                    judgment.map(|_| COMPLETED),
                    ACCEPTED,
                    COMPLETED,
                    config.to_string()
                ],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO analysis_attempt VALUES('previous-failure',?1,'FAILED',?2,?2)",
            params![B, COMPLETED],
        )
        .unwrap();
        (root, db_path, conn)
    }

    fn request(options: &Value, fault_type: &str) -> Value {
        let targets = options["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|target| json!({"run_id":target["run_id"],"revision":target["revision"]}))
            .collect::<Vec<_>>();
        json!({"targets":targets,"fault_type":fault_type})
    }

    fn facts(
        conn: &Connection,
        id: &str,
    ) -> (
        String,
        i64,
        Option<i64>,
        Option<String>,
        String,
        Option<String>,
    ) {
        conn.query_row(
            "SELECT state,causal_revision,manual_judgment_revision,judgment,judgment_source,fault_type FROM run WHERE run_id=?1",
            [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
        ).unwrap()
    }

    #[test]
    fn edits_terminal_success_and_failure_without_audio_or_replacing_production_history() {
        let (_root, db, conn) = fixture();
        let selected = options(&db, &json!({"run_ids":[B,A]}), || false).unwrap();
        assert_eq!(selected["fault_types"], json!([GOOD, "轴承异响"]));
        assert_eq!(
            selected["targets"][1]["fault_types"],
            json!([GOOD, "轴承异响", "装配失衡"])
        );
        let invalid = request(&selected, "装配失衡");
        assert_eq!(
            prepare(&db, &invalid, || false).err().unwrap().0,
            "ARCHIVE_FAULT_TYPE_MISMATCH"
        );

        let prepared = prepare(&db, &request(&selected, "轴承异响"), || false).unwrap();
        assert_eq!(prepared.run_ids().collect::<Vec<_>>(), vec![B, A]);
        let receipt = commit(prepared, || false).unwrap();
        assert_eq!(receipt["updated"], 2);
        for (index, (id, state, causal)) in [(B, "FAILED", 0), (A, "SUCCEEDED", 7)]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                facts(&conn, id),
                (
                    state.into(),
                    causal,
                    Some(causal + 1),
                    Some("FAIL".into()),
                    "MANUAL".into(),
                    Some("轴承异响".into())
                )
            );
            assert_ne!(
                receipt["targets"][index]["revision"],
                selected["targets"][index]["revision"]
            );
        }
        assert_eq!(
            conn.query_row(
                "SELECT state FROM analysis_attempt WHERE attempt_id='previous-failure'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "FAILED"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM audio", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );

        let prepared = prepare(&db, &request(&receipt, GOOD), || false).unwrap();
        let receipt = commit(prepared, || false).unwrap();
        assert_eq!(receipt["targets"][0]["judgment"], "PASS");
        assert_eq!(receipt["targets"][1]["fault_type"], Value::Null);
        assert_eq!(
            facts(&conn, A),
            (
                "SUCCEEDED".into(),
                7,
                Some(9),
                Some("PASS".into()),
                "MANUAL".into(),
                None
            )
        );
    }

    #[test]
    fn legacy_dictionary_fallback_keeps_generic_bad_without_a_named_fault() {
        let (_root, db, conn) = fixture();
        let selected = options(&db, &json!({"run_ids":[C]}), || false).unwrap();
        assert_eq!(selected["fault_types"], json!([GOOD, GENERIC_BAD]));
        let requested = request(&selected, GENERIC_BAD);
        let receipt = commit(prepare(&db, &requested, || false).unwrap(), || false).unwrap();
        assert_eq!(receipt["targets"][0]["fault_type"], Value::Null);
        assert_eq!(
            facts(&conn, C),
            (
                "INTERRUPTED".into(),
                3,
                Some(4),
                Some("FAIL".into()),
                "MANUAL".into(),
                None
            )
        );
        assert_eq!(
            prepare(&db, &requested, || false).err().unwrap().0,
            "ARCHIVE_FAULT_TYPE_STALE"
        );
    }

    #[test]
    fn late_revision_or_sql_failure_rolls_back_every_selected_row() {
        let (_root, db, conn) = fixture();
        let first = facts(&conn, A);
        let second = facts(&conn, B);
        let selection = json!({"run_ids":[A,B]});
        let selected = options(&db, &selection, || false).unwrap();
        let prepared = prepare(&db, &request(&selected, "轴承异响"), || false).unwrap();
        conn.execute(
            "UPDATE run SET config_snapshot_json=?1 WHERE run_id=?2",
            params![
                json!({"old_format":true,"fault_types":["轴承异响","低频噪声"]}).to_string(),
                B,
            ],
        )
        .unwrap();
        assert_eq!(
            commit(prepared, || false).unwrap_err().0,
            "ARCHIVE_FAULT_TYPE_STALE"
        );
        assert_eq!(facts(&conn, A), first);
        assert_eq!(facts(&conn, B), second);

        let selected = options(&db, &selection, || false).unwrap();
        let prepared = prepare(&db, &request(&selected, "轴承异响"), || false).unwrap();
        conn.execute_batch(&format!(
            "CREATE TRIGGER reject_second BEFORE UPDATE OF judgment ON run WHEN NEW.run_id='{B}'
             BEGIN SELECT RAISE(ABORT,'fixture second row failure'); END;"
        ))
        .unwrap();
        assert_eq!(
            commit(prepared, || false).unwrap_err().0,
            "RUN_HISTORY_DATABASE"
        );
        assert_eq!(facts(&conn, A), first);
        assert_eq!(facts(&conn, B), second);
    }

    #[test]
    fn rejects_running_analysis_and_duplicate_selection() {
        let (_root, db, conn) = fixture();
        assert_eq!(
            options(&db, &json!({"run_ids":[A,A]}), || false)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        conn.execute(
            "UPDATE analysis_attempt SET state='RUNNING' WHERE run_id=?1",
            [B],
        )
        .unwrap();
        assert_eq!(
            options(&db, &json!({"run_ids":[B]}), || false)
                .unwrap_err()
                .0,
            "ARCHIVE_FAULT_TYPE_UNAVAILABLE"
        );
    }
}
