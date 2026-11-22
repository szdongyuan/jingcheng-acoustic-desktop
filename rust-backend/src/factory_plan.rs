//! Freeze production routes in the user's configuration order.

use std::collections::BTreeSet;

use jingchen_backend::config_id_history::SelectionGenerations;
use rusqlite::{types::ValueRef, Connection, OptionalExtension, Transaction};
use serde_json::Value;

use crate::plc_profile::Profile;
use crate::test_run_plan::{self, PlanError, TestRunPlan};

const MAX_SELECTED_CONFIGS: usize = 100;
type RpcError = (&'static str, String);

pub(crate) fn parse_ids(params: &Value) -> Result<Vec<i64>, RpcError> {
    let ids = match (params.get("config_id"), params.get("config_ids")) {
        (Some(id), None) => vec![parse_id(id)?],
        (None, Some(Value::Array(ids))) if (1..=MAX_SELECTED_CONFIGS).contains(&ids.len()) => {
            ids.iter().map(parse_id).collect::<Result<Vec<_>, _>>()?
        }
        _ => return Err(invalid_selection()),
    };
    validate_ids(&ids)?;
    Ok(ids)
}

fn parse_id(value: &Value) -> Result<i64, RpcError> {
    value
        .as_str()
        .filter(|id| {
            (1..=19).contains(&id.len())
                && !id.starts_with('0')
                && id.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|id| id.parse().ok())
        .ok_or_else(invalid_selection)
}

fn validate_ids(ids: &[i64]) -> Result<(), RpcError> {
    let mut seen = BTreeSet::new();
    if !(1..=MAX_SELECTED_CONFIGS).contains(&ids.len())
        || ids.iter().any(|&id| id <= 0 || !seen.insert(id))
    {
        return Err(invalid_selection());
    }
    Ok(())
}

fn invalid_selection() -> RpcError {
    (
        "INVALID_ARGUMENT",
        "请选择 1 至 100 个不同的有效配置 ID".into(),
    )
}

pub(crate) struct FrozenArm {
    pub(crate) routes: Vec<(TestRunPlan, Profile)>,
    pub(crate) generations: SelectionGenerations,
}

/// Read all selected identities and bindings and each winning route from one transaction.
/// Building the plans then uses only the frozen rows.
pub(crate) fn load_arm(
    conn: &Connection,
    selected: &[i64],
    machine_fingerprint: &str,
    expected: Option<&SelectionGenerations>,
) -> Result<FrozenArm, RpcError> {
    validate_ids(selected)?;
    let tx = conn.unchecked_transaction().map_err(snapshot_error)?;
    let generations = SelectionGenerations::read(&tx, selected)?;
    if let Some(expected) = expected {
        expected.verify_matches(&generations)?;
    }
    let winners = select_winners(&tx, selected)?;
    let mut snapshots = Vec::with_capacity(winners.len());
    for config_id in winners {
        let route = test_run_plan::read_snapshot(&tx, config_id, machine_fingerprint, |conn| {
            Profile::load(conn, config_id)
                .map_err(|message| PlanError::new("PLC_CONFIG_INVALID", message))
        })
        .map_err(|error| config_error(config_id, error))?;
        snapshots.push((config_id, route));
    }
    tx.commit().map_err(snapshot_error)?;

    for (index, (_, (_, profile))) in snapshots.iter().enumerate() {
        for (_, (_, peer)) in &snapshots[..index] {
            profile.validate_static_peer(peer).map_err(plc_error)?;
        }
    }
    let routes = snapshots
        .into_iter()
        .map(|(config_id, (snapshot, profile))| {
            let plan = snapshot
                .into_plan()
                .map_err(|error| config_error(config_id, error))?;
            Ok((plan, profile))
        })
        .collect::<Result<_, RpcError>>()?;
    Ok(FrozenArm {
        routes,
        generations,
    })
}

/// Freeze the first selected configuration that explicitly enables barcode
/// recording. The winner and all of its dependencies share one read snapshot.
pub(crate) fn load_scan(
    conn: &Connection,
    selected: &[i64],
    machine_fingerprint: &str,
    generations: Option<&SelectionGenerations>,
    confirm_receipt: impl FnOnce(&Transaction<'_>) -> Result<(), RpcError>,
) -> Result<TestRunPlan, RpcError> {
    validate_ids(selected)?;
    let tx = conn.unchecked_transaction().map_err(snapshot_error)?;
    confirm_receipt(&tx)?;
    if let Some(generations) = generations {
        generations.verify(&tx)?;
    }
    let config_id = select_scan_winner(&tx, selected)?;
    let (snapshot, ()) =
        test_run_plan::read_snapshot(&tx, config_id, machine_fingerprint, |_| Ok(()))
            .map_err(|error| config_error(config_id, error))?;
    tx.commit().map_err(snapshot_error)?;
    snapshot
        .into_plan()
        .map_err(|error| config_error(config_id, error))
}

fn select_scan_winner(tx: &Transaction<'_>, selected: &[i64]) -> Result<i64, RpcError> {
    let supports_scan: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('test_config_table', 'main') \
             WHERE name='scan_triggers_test' COLLATE NOCASE)",
            [],
            |row| row.get(0),
        )
        .map_err(snapshot_error)?;
    let sql = if supports_scan {
        "SELECT scan_triggers_test FROM main.test_config_table WHERE config_id=?1"
    } else {
        "SELECT NULL FROM main.test_config_table WHERE config_id=?1"
    };
    let mut flag = tx.prepare(sql).map_err(snapshot_error)?;
    let mut winner = None;
    for &config_id in selected {
        let enabled = flag
            .query_row([config_id], |row| {
                Ok(matches!(row.get_ref(0)?, ValueRef::Integer(1)))
            })
            .optional()
            .map_err(snapshot_error)?
            .ok_or_else(|| missing_config(config_id))?;
        if enabled {
            winner.get_or_insert(config_id);
        }
    }
    winner.ok_or_else(|| ("SCAN_NOT_ENABLED", "所选配置均未启用扫码触发".into()))
}

fn select_winners(tx: &Transaction<'_>, selected: &[i64]) -> Result<Vec<i64>, RpcError> {
    let mut binding = tx
        .prepare("SELECT plc_id FROM main.test_config_table WHERE config_id=?1")
        .map_err(snapshot_error)?;
    let mut winners = Vec::new();
    let mut seen = BTreeSet::new();
    for &config_id in selected {
        let plc_id: Option<i64> = binding
            .query_row([config_id], |row| row.get(0))
            .optional()
            .map_err(snapshot_error)?
            .ok_or_else(|| missing_config(config_id))?;
        if let Some(plc_id) = plc_id {
            if plc_id <= 0 {
                return Err(plc_error(format!("配置 {config_id} 的 PLC 绑定无效")));
            }
            if seen.insert(plc_id) {
                winners.push(config_id);
            }
        }
    }
    if winners.is_empty() {
        return Err(plc_error("所选配置均未绑定本机 PLC".into()));
    }
    Ok(winners)
}

fn missing_config(config_id: i64) -> RpcError {
    (
        "CONFIG_NOT_FOUND",
        format!("配置 {config_id} 不存在或已被删除"),
    )
}

fn config_error(config_id: i64, error: PlanError) -> RpcError {
    let (code, message) = error.into();
    (code, format!("配置 {config_id}：{message}"))
}

fn plc_error(message: String) -> RpcError {
    ("PLC_CONFIG_INVALID", message)
}

fn snapshot_error(error: rusqlite::Error) -> RpcError {
    (
        "CONFIG_SNAPSHOT_ERROR",
        format!("无法读取所选配置的快照：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const FIRST: i64 = 9_007_199_254_740_993;
    const SECOND: i64 = 9_007_199_254_740_992;
    const PLC: i64 = 9_007_199_254_740_995;

    fn load(
        conn: &Connection,
        selected: &[i64],
        machine_fingerprint: &str,
    ) -> Result<Vec<(TestRunPlan, Profile)>, RpcError> {
        load_arm(conn, selected, machine_fingerprint, None).map(|arm| arm.routes)
    }

    fn load_scan(
        conn: &Connection,
        selected: &[i64],
        machine_fingerprint: &str,
    ) -> Result<TestRunPlan, RpcError> {
        super::load_scan(conn, selected, machine_fingerprint, None, |_| Ok(()))
    }

    fn fixture() -> Connection {
        let conn = test_run_plan::tests::fixture();
        conn.execute_batch(
            "
            ALTER TABLE test_config_table ADD COLUMN plc_id INTEGER;
            CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER,
                plc_reconnect_interval_ms INTEGER);
            CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, start_signal_offset TEXT);
            INSERT INTO plc_table VALUES (9007199254740995,'一线','192.0.2.1',0,1,1,50,200);
            INSERT INTO plc_table VALUES (9007199254740996,'二线','192.0.2.2',0,1,1,50,200);
            INSERT INTO plc_field_offset_table VALUES (9007199254740995,'0.0'), (9007199254740996,'0.0');
            UPDATE test_config_table SET plc_id=9007199254740995 WHERE config_id=9007199254740993;
            INSERT INTO test_config_table (config_id,config_name,plc_id) VALUES
                (10,'未绑定',NULL), (12,'同一 PLC 的无效配置',9007199254740995), (13,'已失效绑定',999);
            INSERT INTO test_config_table SELECT 11,'第二配置',record_duration,analysis_duration,
                analysis_window_offset_ms,input_hardware_device_id,input_device_name,input_device_hostapi,
                input_device_samplerate,selected_channels,vibration_view_channel_index,
                monitor_channel_index,monitor_gain_db,result_dashboard_layout,9007199254740996
                FROM test_config_table WHERE config_id=9007199254740993;
            INSERT INTO channel_config_table VALUES (3,11,0), (4,11,3);
            ",
        )
        .unwrap();
        conn
    }

    fn scan_fixture() -> Connection {
        let conn = fixture();
        // Leave this column without affinity so the malformed SQL values are
        // distinguishable by their storage types in the selector tests.
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN scan_triggers_test;
             UPDATE test_config_table SET scan_triggers_test=1 WHERE config_id=9007199254740993;
             UPDATE test_config_table SET config_id=9007199254740992, plc_id=NULL,
                 selected_channels='[0,3]', scan_triggers_test=1 WHERE config_id=11;
             UPDATE channel_config_table SET config_id=9007199254740992 WHERE config_id=11;",
        )
        .unwrap();
        conn
    }

    #[test]
    fn exact_positive_ids_keep_selection_order_and_validate_both_request_forms() {
        assert_eq!(
            parse_ids(&json!({"config_id":FIRST.to_string()})).unwrap(),
            [FIRST]
        );
        assert_eq!(
            parse_ids(&json!({"config_ids":[i64::MAX.to_string(),FIRST.to_string(),"2"]})).unwrap(),
            [i64::MAX, FIRST, 2]
        );
        let limit: Vec<_> = (1..=MAX_SELECTED_CONFIGS)
            .map(|id| id.to_string())
            .collect();
        assert_eq!(
            parse_ids(&json!({"config_ids":limit})).unwrap().len(),
            MAX_SELECTED_CONFIGS
        );
        let over_limit: Vec<_> = (1..=MAX_SELECTED_CONFIGS + 1)
            .map(|id| id.to_string())
            .collect();
        for bad in [
            json!({}),
            json!({"config_id":"1","config_ids":["2"]}),
            json!({"config_ids":[]}),
            json!({"config_ids":["2","2"]}),
            json!({"config_ids":over_limit}),
            json!({"config_ids":["9223372036854775808"]}),
            json!({"config_id":FIRST}),
            json!({"config_id":""}),
            json!({"config_id":"0"}),
            json!({"config_id":"+2"}),
            json!({"config_id":"02"}),
            json!({"config_id":"2 "}),
        ] {
            assert_eq!(parse_ids(&bad).unwrap_err().0, "INVALID_ARGUMENT", "{bad}");
        }
    }

    #[test]
    fn first_attached_config_wins_each_exact_plc_id_and_only_winners_are_validated() {
        let conn = fixture();
        let routes = load(&conn, &[10, 11, FIRST, 12], "this-machine").unwrap();
        let identities: Vec<_> = routes
            .iter()
            .map(|(plan, profile)| (plan.config_id(), profile.plc_id))
            .collect();
        assert_eq!(identities, [(11, PLC + 1), (FIRST, PLC)]);
        assert_eq!(routes[0].0.normalized_config["config_name"], "第二配置");
        assert!(conn.is_autocommit());
        for (ids, code) in [
            (&[FIRST, 99][..], "CONFIG_NOT_FOUND"),
            (&[10][..], "PLC_CONFIG_INVALID"),
            (&[12, FIRST][..], "HARDWARE_REBIND_REQUIRED"),
        ] {
            assert_eq!(load(&conn, ids, "this-machine").err().unwrap().0, code);
            assert!(conn.is_autocommit());
        }
        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=1 WHERE config_id=13",
            [],
        )
        .unwrap();
        assert_eq!(
            load(&conn, &[FIRST, 13], "this-machine").err().unwrap().0,
            "PLC_CONFIG_INVALID"
        );
    }

    #[test]
    fn startup_checks_retired_nonwinning_configs_and_retains_scan_receipt_precedence() {
        use jingchen_backend::config_id_history::{record_deletion, CONFIG_SELECTION_CHANGED};

        let mut conn = scan_fixture();
        let selected = [FIRST, SECOND];
        let prior = SelectionGenerations::read(&conn, &selected).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            "CREATE TEMP TABLE old_config AS SELECT * FROM main.test_config_table
                WHERE config_id=9007199254740992;
             DELETE FROM main.test_config_table WHERE config_id=9007199254740992;",
        )
        .unwrap();
        record_deletion(&tx, SECOND).unwrap();
        tx.commit().unwrap();
        conn.execute(
            "INSERT INTO main.test_config_table SELECT * FROM temp.old_config",
            [],
        )
        .unwrap();

        let arm = load_arm(&conn, &selected, "this-machine", Some(&prior));
        assert_eq!(arm.err().unwrap().0, CONFIG_SELECTION_CHANGED);
        let scan = super::load_scan(&conn, &selected, "this-machine", Some(&prior), |tx| {
            assert!(!tx.is_autocommit());
            Ok(())
        });
        assert_eq!(scan.unwrap_err().0, CONFIG_SELECTION_CHANGED);
        let duplicate = super::load_scan(&conn, &selected, "this-machine", Some(&prior), |_| {
            Err(("SCAN_ALREADY_ACCEPTED", "existing receipt".into()))
        });
        assert_eq!(duplicate.unwrap_err().0, "SCAN_ALREADY_ACCEPTED");

        let latest = SelectionGenerations::read(&conn, &selected).unwrap();
        let arm = load_arm(&conn, &selected, "this-machine", Some(&latest)).unwrap();
        assert_eq!(arm.routes.len(), 1);
        let scan =
            super::load_scan(&conn, &selected, "this-machine", Some(&latest), |_| Ok(())).unwrap();
        assert_eq!(scan.config_id(), FIRST);
    }

    #[test]
    fn scan_keeps_exact_user_order_and_checks_the_whole_selection() {
        let conn = scan_fixture();
        let plan = load_scan(&conn, &[10, FIRST, SECOND], "this-machine").unwrap();
        assert_eq!(plan.config_id(), FIRST);
        assert_eq!(plan.normalized_config["selected_channels"], json!([3, 0]));
        let plan = load_scan(&conn, &[SECOND, FIRST], "this-machine").unwrap();
        assert_eq!(plan.config_id(), SECOND);
        assert_eq!(plan.normalized_config["selected_channels"], json!([0, 3]));
        assert!(plan.normalized_config["plc_id"].is_null());
        assert_eq!(
            load_scan(&conn, &[FIRST, 99], "this-machine")
                .unwrap_err()
                .0,
            "CONFIG_NOT_FOUND"
        );
        for ids in [&[][..], &[FIRST, FIRST], &[0], &[-1]] {
            assert_eq!(
                load_scan(&conn, ids, "this-machine").unwrap_err().0,
                "INVALID_ARGUMENT"
            );
        }
        assert!(conn.is_autocommit());
    }

    #[test]
    fn scan_requires_a_stored_integer_one_and_handles_missing_legacy_column() {
        use rusqlite::{params, types::Value as SqlValue};

        let legacy = fixture();
        assert_eq!(
            load_scan(&legacy, &[FIRST], "this-machine").unwrap_err().0,
            "SCAN_NOT_ENABLED"
        );
        assert_eq!(
            load_scan(&legacy, &[FIRST, 99], "this-machine")
                .unwrap_err()
                .0,
            "CONFIG_NOT_FOUND"
        );
        let conn = scan_fixture();
        for value in [
            SqlValue::Null,
            SqlValue::Integer(0),
            SqlValue::Integer(2),
            SqlValue::Integer(-1),
            SqlValue::Real(1.0),
            SqlValue::Text("1".into()),
            SqlValue::Text("true".into()),
            SqlValue::Blob(vec![b'1']),
        ] {
            conn.execute(
                "UPDATE test_config_table SET scan_triggers_test=?1 WHERE config_id=?2",
                params![value, FIRST],
            )
            .unwrap();
            assert_eq!(
                load_scan(&conn, &[FIRST, SECOND], "this-machine")
                    .unwrap()
                    .config_id(),
                SECOND
            );
            assert_eq!(
                load_scan(&conn, &[FIRST], "this-machine").unwrap_err().0,
                "SCAN_NOT_ENABLED"
            );
        }
    }

    #[test]
    fn scan_reports_a_broken_winner_without_switching_products() {
        let conn = scan_fixture();
        conn.execute(
            "UPDATE test_config_table SET scan_triggers_test=1 WHERE config_id=12",
            [],
        )
        .unwrap();
        let (code, message) = load_scan(&conn, &[12, FIRST], "this-machine").unwrap_err();
        assert_eq!(code, "HARDWARE_REBIND_REQUIRED");
        assert!(message.contains("12"));
        assert!(conn.is_autocommit());
        assert_eq!(
            load_scan(&conn, &[FIRST, 12], "this-machine")
                .unwrap()
                .config_id(),
            FIRST
        );
    }

    #[test]
    fn scan_winner_and_plan_share_the_snapshot_when_a_writer_changes_both() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan-snapshot.db");
        scan_fixture()
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        let writer = Connection::open(&path).unwrap();
        let mut updated = false;
        reader.authorizer(Some(move |event: AuthContext<'_>| {
            // The route query only selects the flag. Freeze a competing
            // commit when the reader first prepares the full config row.
            if !updated
                && matches!(
                    event.action,
                    AuthAction::Read {
                        table_name: "test_config_table",
                        column_name: "selected_channels",
                    }
                )
            {
                writer
                    .execute_batch(
                        "BEGIN IMMEDIATE;
                     UPDATE test_config_table SET scan_triggers_test=0, selected_channels='[0]',
                         vibration_view_channel_index=0 WHERE config_id=9007199254740993;
                     COMMIT;",
                    )
                    .unwrap();
                updated = true;
            }
            Authorization::Allow
        }));
        let plan = load_scan(&reader, &[FIRST, SECOND], "this-machine").unwrap();
        assert_eq!(plan.config_id(), FIRST);
        assert_eq!(plan.normalized_config["selected_channels"], json!([3, 0]));
        reader.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let latest = load_scan(&reader, &[FIRST, SECOND], "this-machine").unwrap();
        assert_eq!(latest.config_id(), SECOND);
    }

    #[test]
    fn shared_database_addresses_are_validated_during_freeze() {
        let conn = fixture();
        conn.execute(
            "UPDATE plc_table SET plc_ip='192.0.2.1:102' WHERE id=?1",
            [PLC + 1],
        )
        .unwrap();
        let (code, message) = load(&conn, &[FIRST, 11], "this-machine").err().unwrap();
        assert_eq!(code, "PLC_CONFIG_INVALID");
        assert!(message.contains(&PLC.to_string()));
        assert!(message.contains("start_signal_offset"));
        conn.execute(
            "UPDATE plc_table SET plc_db_number=2 WHERE id=?1",
            [PLC + 1],
        )
        .unwrap();
        assert_eq!(load(&conn, &[FIRST, 11], "this-machine").unwrap().len(), 2);
    }
}
