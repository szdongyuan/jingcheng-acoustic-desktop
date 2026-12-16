//! Project the saved station limits from the caller's SQLite snapshot.

use std::collections::BTreeSet;

use jingchen_backend::{
    legacy_channel::normalize_channel,
    legacy_config::normalize_config,
    loudness_units::LoudnessUnit,
    steady_segment::{self, AggregationMode, SegmentLimitSet, CONFIG_COLUMN},
};
use rusqlite::{types::ValueRef, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Number, Value};

const DISABLED: f32 = -1.0;
const BOUNDS: [(&str, &str, &str); 4] = [
    (
        "res_spl_limit_up_offset",
        "spl_upper_enabled",
        "spl_upper_limit",
    ),
    (
        "res_spl_limit_down_offset",
        "spl_lower_enabled",
        "spl_lower_limit",
    ),
    (
        "res_loudness_limit_up_offset",
        "loudness_upper_enabled",
        "loudness_upper_limit",
    ),
    (
        "res_loudness_limit_down_offset",
        "loudness_lower_enabled",
        "loudness_lower_limit",
    ),
];

#[derive(Debug, PartialEq)]
pub(crate) struct LimitValues {
    pub(crate) plc_id: i64,
    pub(crate) model: String,
    pub(crate) reals: [(&'static str, f32); 7],
}

struct Config {
    plc_id: i64,
    model: String,
    selection: Vec<u16>,
    vibration: Option<u16>,
}

pub(crate) fn load(conn: &Connection, config_id: i64) -> Result<Option<LimitValues>, String> {
    let Some(config) = read_config(conn, config_id)? else {
        return Ok(None);
    };
    let channel = read_acoustic_lane(conn, config_id, config.selection, config.vibration)?;
    let mut reals = [
        (BOUNDS[0].0, DISABLED),
        (BOUNDS[1].0, DISABLED),
        (BOUNDS[2].0, DISABLED),
        (BOUNDS[3].0, DISABLED),
        ("res_vibrate_limit_up_offset", DISABLED),
        ("res_vibrate_limit_down_offset", DISABLED),
        ("res_ai_score_limit_down_offset", DISABLED),
    ];
    if let Some(channel) = channel {
        for (index, &(_, enabled, name)) in BOUNDS.iter().enumerate() {
            if channel[enabled] != true {
                continue;
            }
            let number = channel[name]
                .as_f64()
                .ok_or_else(|| format!("已启用的 PLC 限值 {name} 缺少有效数值"))?;
            let number = if index >= 2 {
                channel["loudness_unit"]
                    .as_str()
                    .and_then(LoudnessUnit::parse)
                    .and_then(|unit| unit.to_sone(number))
                    .ok_or_else(|| format!("PLC 响度限值 {name} 无法转换为 sone"))?
            } else {
                number
            } as f32;
            if !number.is_finite() {
                return Err(format!("PLC 限值 {name} 超出 REAL 的有限数值范围"));
            }
            reals[index].1 = number;
        }
    }
    if let Some(threshold) = read_ai_decision_threshold(conn, config_id)? {
        reals[6].1 = threshold;
    }
    Ok(Some(LimitValues {
        plc_id: config.plc_id,
        model: config.model,
        reals,
    }))
}

fn read_ai_decision_threshold(conn: &Connection, config_id: i64) -> Result<Option<f32>, String> {
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('test_config_ai_binding_table', 'ai_toolchain_table')",
            [],
            |row| row.get(0),
        )
        .map_err(read_error)?;
    if tables < 2 {
        return Ok(None);
    }
    let binding_cols = table_columns(conn, "test_config_ai_binding_table")?;
    let tool_cols = table_columns(conn, "ai_toolchain_table")?;
    let b_params = if binding_cols.contains("params_json") { "b.params_json" } else { "NULL" };
    let t_params = if tool_cols.contains("params_json") { "t.params_json" } else { "NULL" };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {b_params}, {t_params}, t.enabled
             FROM main.test_config_ai_binding_table b
             LEFT JOIN main.ai_toolchain_table t ON t.toolchain_id = b.toolchain_id
             WHERE b.config_id=?1 AND b.enabled=1 LIMIT 2"
        ))
        .map_err(read_error)?;
    let mut rows = stmt.query([config_id]).map_err(read_error)?;
    let Some(row) = rows.next().map_err(read_error)? else {
        return Ok(None);
    };
    let b_raw = row.get::<_, Option<String>>(0).map_err(read_error)?;
    let t_raw = row.get::<_, Option<String>>(1).map_err(read_error)?;
    let t_enabled = row.get::<_, Option<i64>>(2).map_err(read_error)?;
    if rows.next().map_err(read_error)?.is_some() {
        return Err("配置存在多条启用的 AI 绑定".into());
    }
    if t_enabled != Some(1) {
        return Ok(None);
    }
    let mut threshold: Option<f64> = None;
    for raw in [t_raw, b_raw].into_iter().flatten() {
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|err| format!("AI 参数 JSON 无效（{err}）"))?;
        if let Some(val) = parsed.get("decision_threshold").filter(|v| !v.is_null()) {
            let number = val
                .as_f64()
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                .ok_or_else(|| "AI 判定阈值须为 0 到 1 之间的有限数值".to_string())?;
            threshold = Some(number);
        }
    }
    Ok(threshold.map(|v| v as f32))
}

fn read_config(conn: &Connection, config_id: i64) -> Result<Option<Config>, String> {
    let columns = table_columns(conn, "test_config_table")?;
    let stored_selection = column_or_null(&columns, "selected_channels");
    let stored_vibration = column_or_null(&columns, "vibration_view_channel_index");
    let stored_model = column_or_null(&columns, "product_model");
    let mut statement = conn
        .prepare(&format!(
            "SELECT plc_id,config_name,{stored_selection},{stored_vibration},{stored_model}
             FROM main.test_config_table WHERE config_id=?1 LIMIT 2"
        ))
        .map_err(read_error)?;
    let mut rows = statement.query([config_id]).map_err(read_error)?;
    let row = rows
        .next()
        .map_err(read_error)?
        .ok_or("配置不存在或已被删除")?;
    let plc_id = row.get::<_, Option<i64>>(0).map_err(read_error)?;
    let target = if let Some(plc_id) = plc_id {
        if plc_id <= 0 {
            return Err("配置的 PLC 绑定编号无效".into());
        }
        let config_name = row.get::<_, Option<String>>(1).map_err(read_error)?;
        let product_model = row.get::<_, Option<String>>(4).map_err(read_error)?;
        let model = product_model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty())
            .or_else(|| config_name.filter(|name| !name.is_empty()))
            .unwrap_or_else(|| "-1.0".into());
        let selection = match row.get_ref(2).map_err(read_error)? {
            ValueRef::Null => Value::Null,
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                json!(std::str::from_utf8(bytes).map_err(read_error)?)
            }
            _ => return Err("配置的选中通道列表无效".into()),
        };
        let normalized = normalize_config(
            &json!({"config":{"selected_channels":selection},"channels":[]}),
            Some(0),
        )
        .map_err(read_error)?;
        let selection = normalized["selected_channels"]
            .as_array()
            .ok_or("配置的选中通道列表无效")?
            .iter()
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|index| u16::try_from(index).ok())
                    .ok_or("配置的选中物理通道编号无效")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let vibration = row.get::<_, Option<u16>>(3).map_err(read_error)?;
        Some(Config {
            plc_id,
            model,
            selection,
            vibration,
        })
    } else {
        None
    };
    if rows.next().map_err(read_error)?.is_some() {
        return Err("旧库存在重复的配置编号".into());
    }
    Ok(target)
}

fn read_acoustic_lane(
    conn: &Connection,
    config_id: i64,
    mut selection: Vec<u16>,
    vibration: Option<u16>,
) -> Result<Option<Value>, String> {
    if selection.is_empty() {
        // Empty legacy selection inherits physical order from the channel rows.
        let first: Option<u16> = conn
            .query_row(
                "SELECT channel_index FROM main.channel_config_table
                 WHERE config_id=?1 AND channel_index IS NOT ?2
                 ORDER BY channel_index LIMIT 1",
                (config_id, vibration),
                |row| row.get(0),
            )
            .optional()
            .map_err(read_error)?;
        selection.extend(first);
    }
    let columns = table_columns(conn, "channel_config_table")?;
    let fields = BOUNDS
        .iter()
        .flat_map(|&(_, enabled, limit)| [enabled, limit])
        .chain(["loudness_unit", CONFIG_COLUMN])
        .map(|field| column_or_null(&columns, field))
        .collect::<Vec<_>>()
        .join(",");
    let mut statement = conn
        .prepare(&format!(
            "SELECT {fields} FROM main.channel_config_table
             WHERE config_id=?1 AND channel_index=?2 LIMIT 2"
        ))
        .map_err(read_error)?;
    for index in selection
        .into_iter()
        .filter(|&index| Some(index) != vibration)
    {
        let mut rows = statement.query((config_id, index)).map_err(read_error)?;
        let Some(row) = rows.next().map_err(read_error)? else {
            continue;
        };
        let channel = normalized_bounds(row)?;
        if rows.next().map_err(read_error)?.is_some() {
            return Err(format!("旧库存在重复的物理通道 {index} 配置"));
        }
        return Ok(Some(channel));
    }
    Ok(None)
}

fn normalized_bounds(row: &Row<'_>) -> Result<Value, String> {
    let mut settings = Map::new();
    let unit_col = 2 * BOUNDS.len();
    // Absent/SQL NULL is the enabled max-of-segments default, which uses
    // the channel's single limit set. Stored JSON null is not a default.
    let text = match row.get_ref(unit_col + 1).map_err(read_error)? {
        ValueRef::Null => None,
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Some(
            std::str::from_utf8(bytes)
                .map_err(|error| read_error(format!("{CONFIG_COLUMN}: {error}")))?,
        ),
        _ => return Err(read_error(format!("{CONFIG_COLUMN} must be JSON text"))),
    };
    if let Some(text) = text {
        let raw_unit = scalar(row, unit_col, "loudness_unit")?;
        let unit = steady_segment::channel_loudness_unit(Some(&raw_unit)).map_err(read_error)?;
        let (_, config) = steady_segment::parse_stored_config(text, unit).map_err(read_error)?;
        if config.enabled && config.aggregation_mode == AggregationMode::SeparateSegments {
            let segment_bounds = |limits: &SegmentLimitSet| {
                [
                    limits.spl_upper_enabled.then_some(limits.spl_upper_limit),
                    limits.spl_lower_enabled.then_some(limits.spl_lower_limit),
                    limits
                        .loudness_upper_enabled
                        .then_some(limits.loudness_upper_limit),
                    limits
                        .loudness_lower_enabled
                        .then_some(limits.loudness_lower_limit),
                ]
            };
            let left = segment_bounds(&config.segment3_limits);
            let right = segment_bounds(&config.segment4_limits);
            settings.insert("loudness_unit".into(), json!(unit.as_str()));
            for (index, &(_, enabled, limit)) in BOUNDS.iter().enumerate() {
                let stricter = if index % 2 == 0 { f64::min } else { f64::max };
                if let Some(bound) = [left[index], right[index]]
                    .into_iter()
                    .flatten()
                    .reduce(stricter)
                {
                    settings.insert(enabled.into(), Value::Bool(true));
                    settings.insert(limit.into(), json!(bound));
                }
            }
            return Ok(Value::Object(settings));
        }
        settings.insert("loudness_unit".into(), raw_unit);
    }
    for (index, &(_, enabled, limit)) in BOUNDS.iter().enumerate() {
        if row.get::<_, Option<bool>>(2 * index).map_err(read_error)? == Some(true) {
            settings.insert(enabled.into(), Value::Bool(true));
            settings.insert(limit.into(), scalar(row, 2 * index + 1, limit)?);
        }
    }
    if !settings.contains_key("loudness_unit")
        && (settings.contains_key("loudness_upper_enabled")
            || settings.contains_key("loudness_lower_enabled"))
    {
        settings.insert(
            "loudness_unit".into(),
            scalar(row, unit_col, "loudness_unit")?,
        );
    }
    normalize_channel(&settings).map_err(read_error)
}

fn scalar(row: &Row<'_>, index: usize, name: &str) -> Result<Value, String> {
    match row.get_ref(index).map_err(read_error)? {
        ValueRef::Null => Ok(Value::Null),
        ValueRef::Integer(value) => Ok(json!(value)),
        ValueRef::Real(value) => Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| format!("PLC 限值 {name} 必须为有限数值")),
        ValueRef::Text(bytes) => Ok(json!(std::str::from_utf8(bytes).map_err(read_error)?)),
        ValueRef::Blob(_) => Err(format!("PLC 限值字段 {name} 的数据无效")),
    }
}

fn table_columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>, String> {
    let statement = conn
        .prepare(&format!("SELECT * FROM main.{table} LIMIT 0"))
        .map_err(read_error)?;
    Ok(statement
        .column_names()
        .into_iter()
        .map(str::to_ascii_lowercase)
        .collect())
}

fn column_or_null<'a>(columns: &BTreeSet<String>, name: &'a str) -> &'a str {
    if columns.contains(name) {
        name
    } else {
        "NULL"
    }
}

fn read_error(error: impl std::fmt::Display) -> String {
    format!("无法读取配置的 PLC 限值（{error}）")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG_ID: i64 = 9_007_199_254_740_993;

    fn config_fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table (
                config_id INTEGER PRIMARY KEY, config_name TEXT, plc_id INTEGER,
                selected_channels TEXT, vibration_view_channel_index INTEGER
             );
             CREATE TABLE channel_config_table (
                config_id INTEGER, channel_index INTEGER,
                spl_upper_enabled INTEGER, spl_upper_limit REAL,
                spl_lower_enabled INTEGER, spl_lower_limit REAL,
                loudness_upper_enabled INTEGER, loudness_upper_limit REAL,
                loudness_lower_enabled INTEGER, loudness_lower_limit REAL, loudness_unit TEXT,
                spl_average_upper_enabled INTEGER, spl_average_upper_limit REAL
             );
             INSERT INTO test_config_table VALUES
                (9007199254740993,'Model-A',31,'[5,8,3,0]',5),
                (9007199254740992,'Neighbor',32,'[3]',NULL),
                (1,'Unbound',NULL,'[\"invalid index\"]',NULL);
             INSERT INTO channel_config_table VALUES
                (9007199254740993,0,1,70,0,40,1,80,0,0,'sone',0,0),
                (9007199254740993,3,1,'9_1.25',1,-12.5,1,60,0,'invalid dormant limit','phon',1,95),
                (9007199254740993,5,1,99,0,40,1,100,0,0,'sone',0,0),
                (9007199254740992,3,1,120,1,75,1,60,0,0,'sone',0,0);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn plc_limit_values_sql_null_defaults_but_invalid_stored_steady_configs_fail() {
        let db = config_fixture();
        let prior = load(&db, CONFIG_ID).unwrap().unwrap();
        db.execute_batch(
            "ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT",
        )
        .unwrap();
        assert_eq!(load(&db, CONFIG_ID).unwrap().unwrap(), prior);
        for cell in [
            "null",
            "{",
            "[]",
            r#"{"segment4_limits":{"typo":2}}"#,
            r#"{"duration_sec":0.1}"#,
        ] {
            db.execute("UPDATE channel_config_table SET steady_segment_config_json=?1 WHERE config_id=?2 AND channel_index=3", (cell, CONFIG_ID)).unwrap();
            assert!(
                load(&db, CONFIG_ID)
                    .unwrap_err()
                    .contains("steady_segment_config"),
                "{cell}"
            );
        }
    }

    #[test]
    fn plc_limit_values_ignore_dormant_blob_loudness_unit_after_schema_migration() {
        let db = config_fixture();
        db.execute(
            "UPDATE channel_config_table SET loudness_unit=X'70686f6e',
                 loudness_upper_enabled=0, loudness_lower_enabled=0
             WHERE config_id=?1 AND channel_index=3",
            [CONFIG_ID],
        )
        .unwrap();
        let legacy = load(&db, CONFIG_ID).unwrap().unwrap();
        assert_eq!(
            legacy.reals.map(|(_, number)| number),
            [91.25, -12.5, -1.0, -1.0, -1.0, -1.0, -1.0]
        );
        db.execute_batch(
            "ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT",
        )
        .unwrap();
        assert_eq!(load(&db, CONFIG_ID).unwrap().unwrap(), legacy);
    }

    #[test]
    fn plc_limit_values_use_stricter_separate_bounds_and_convert_segment_only_phons() {
        let db = config_fixture();
        db.execute_batch("ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT;
            UPDATE channel_config_table SET loudness_upper_enabled=0, spl_upper_limit='unused' WHERE channel_index=3;").unwrap();
        let mut config = json!({"aggregation_mode":"separate_segments",
            "segment3_limits":{"spl_lower_enabled":true,"spl_lower_limit":50,"loudness_upper_enabled":true,"loudness_upper_limit":45},
            "segment4_limits":{"spl_lower_enabled":true,"spl_lower_limit":55,"spl_upper_enabled":true,"spl_upper_limit":82,"loudness_upper_enabled":true,"loudness_upper_limit":43}
        });
        let save = |config: &Value| {
            db.execute("UPDATE channel_config_table SET steady_segment_config_json=?1 WHERE config_id=?2 AND channel_index=3", (config.to_string(), CONFIG_ID)).unwrap()
        };
        save(&config);
        let values = load(&db, CONFIG_ID)
            .unwrap()
            .unwrap()
            .reals
            .map(|(_, number)| number);
        assert_eq!(values, [82.0, 55.0, 0.3_f32.exp2(), -1.0, -1.0, -1.0, -1.0]);
        db.execute(
            "UPDATE channel_config_table SET spl_upper_limit=91.25 WHERE channel_index=3",
            [],
        )
        .unwrap();
        config["enabled"] = json!(false);
        save(&config);
        let values = load(&db, CONFIG_ID)
            .unwrap()
            .unwrap()
            .reals
            .map(|(_, number)| number);
        assert_eq!(values, [91.25, -12.5, -1.0, -1.0, -1.0, -1.0, -1.0]);
    }

    #[test]
    fn plc_limit_values_follow_saved_physical_order_and_convert_phons() {
        let conn = config_fixture();
        let tx = conn.unchecked_transaction().unwrap();
        let values = load(&tx, CONFIG_ID).unwrap().unwrap();
        assert_eq!(values.plc_id, 31);
        assert_eq!(values.model, "Model-A");
        assert_eq!(
            values.reals,
            [
                ("res_spl_limit_up_offset", 91.25),
                ("res_spl_limit_down_offset", -12.5),
                ("res_loudness_limit_up_offset", 4.0),
                ("res_loudness_limit_down_offset", -1.0),
                ("res_vibrate_limit_up_offset", -1.0),
                ("res_vibrate_limit_down_offset", -1.0),
                ("res_ai_score_limit_down_offset", -1.0),
            ]
        );
        assert!(load(&tx, 1).unwrap().is_none());
        assert!(load(&tx, CONFIG_ID + 1).is_err());
        tx.commit().unwrap();
    }

    #[test]
    fn plc_limit_values_support_missing_legacy_columns_and_no_acoustic_row() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table (
                config_id INTEGER PRIMARY KEY, config_name TEXT, plc_id INTEGER
             );
             CREATE TABLE channel_config_table (
                config_id INTEGER, channel_index INTEGER, spl_lower_enabled INTEGER, spl_lower_limit REAL
             );
             INSERT INTO test_config_table VALUES (1,'',2),(2,'No acoustic row',3);
             INSERT INTO channel_config_table VALUES (1,7,1,40),(1,2,1,0);",
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let values = load(&tx, 1).unwrap().unwrap();
        assert_eq!(values.model, "-1.0");
        assert_eq!(
            values.reals.map(|(_, number)| number),
            [-1.0, 0.0, -1.0, -1.0, -1.0, -1.0, -1.0]
        );
        assert_eq!(
            load(&tx, 2)
                .unwrap()
                .unwrap()
                .reals
                .map(|(_, number)| number),
            [-1.0; 7]
        );
    }

    #[test]
    fn plc_limit_values_reject_unsafe_enabled_values_and_ambiguous_lanes() {
        let conn = config_fixture();
        conn.execute(
            "UPDATE channel_config_table SET spl_upper_limit=4e38 WHERE config_id=?1 AND channel_index=3",
            [CONFIG_ID],
        )
        .unwrap();
        assert!(load(&conn, CONFIG_ID).unwrap_err().contains("REAL"));
        conn.execute(
            "UPDATE channel_config_table
             SET spl_upper_limit=91, loudness_unit='invalid' WHERE config_id=?1 AND channel_index=3",
            [CONFIG_ID],
        )
        .unwrap();
        assert!(load(&conn, CONFIG_ID).unwrap_err().contains("sone"));
        conn.execute(
            "UPDATE channel_config_table SET loudness_upper_enabled=0 WHERE config_id=?1 AND channel_index=3",
            [CONFIG_ID],
        )
        .unwrap();
        assert_eq!(load(&conn, CONFIG_ID).unwrap().unwrap().reals[2].1, -1.0);
        conn.execute(
            "INSERT INTO channel_config_table
             SELECT * FROM channel_config_table WHERE config_id=?1 AND channel_index=3",
            [CONFIG_ID],
        )
        .unwrap();
        assert!(load(&conn, CONFIG_ID).unwrap_err().contains("物理通道 3"));
    }

    #[test]
    fn multi_ai_limit_uses_mirrored_decider_override_then_its_toolchain_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("limits.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY);
             INSERT INTO test_config_table VALUES (10);
             CREATE TABLE test_config_ai_binding_table(
                binding_id INTEGER PRIMARY KEY, config_id INTEGER UNIQUE, enabled INTEGER,
                toolchain_id TEXT REFERENCES ai_toolchain_table, timeout_ms INTEGER, params_json TEXT);
             CREATE TABLE ai_toolchain_table(
                toolchain_id TEXT PRIMARY KEY, display_name TEXT, version TEXT, entrypoint TEXT,
                package_dir TEXT, protocol_version INTEGER, execution_mode TEXT,
                default_timeout_ms INTEGER, params_json TEXT, enabled INTEGER);",
        ).unwrap();
        for (id, threshold) in [("advisor", 0.1), ("primary", 0.55)] {
            conn.execute(
                "INSERT INTO ai_toolchain_table VALUES
                    (?1,?1,'1','test.exe',?2,1,'oneshot_process',5000,?3,1)",
                (
                    id,
                    directory.path().to_str().unwrap(),
                    json!({"decision_threshold":threshold}).to_string(),
                ),
            )
            .unwrap();
        }
        for (threshold, expected) in [(Some(0.75), 0.75), (None, 0.55)] {
            let status =
                crate::ai_settings::call("config.ai_status", &path, &json!({"config_id":"10"}))
                    .unwrap();
            crate::ai_settings::call(
                "config.update_ai",
                &path,
                &json!({
                    "config_id":"10", "revision":status["revision"], "enabled":true,
                    "strategy":"all_pass", "min_pass_count":null, "models":[
                        {"toolchain_id":"advisor", "enabled":true, "is_deciding":false,
                         "decision_threshold":0.9, "timeout_ms":null},
                        {"toolchain_id":"primary", "enabled":true, "is_deciding":true,
                         "decision_threshold":threshold, "timeout_ms":null},
                    ]
                }),
            )
            .unwrap();
            assert_eq!(
                read_ai_decision_threshold(&conn, 10).unwrap(),
                Some(expected)
            );
        }
    }

    #[test]
    fn plc_limit_values_prefer_product_model_and_load_ai_decision_threshold() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table (
                config_id INTEGER PRIMARY KEY, config_name TEXT, product_model TEXT, plc_id INTEGER,
                selected_channels TEXT, vibration_view_channel_index INTEGER
             );
             CREATE TABLE channel_config_table (
                config_id INTEGER, channel_index INTEGER, spl_upper_enabled INTEGER, spl_upper_limit REAL
             );
             CREATE TABLE ai_toolchain_table (
                toolchain_id TEXT PRIMARY KEY, enabled INTEGER, params_json TEXT
             );
             CREATE TABLE test_config_ai_binding_table (
                binding_id INTEGER PRIMARY KEY, config_id INTEGER, enabled INTEGER, toolchain_id TEXT, params_json TEXT
             );
             INSERT INTO test_config_table VALUES (10,'显示名称','MOTOR-X1',31,'[0]',NULL);
             INSERT INTO channel_config_table VALUES (10,0,1,85.0);
             INSERT INTO ai_toolchain_table VALUES ('tool-1',1,'{\"decision_threshold\":0.4}');
             INSERT INTO test_config_ai_binding_table VALUES (1,10,1,'tool-1','{\"decision_threshold\":0.75}');",
        )
        .unwrap();
        let values = load(&conn, 10).unwrap().unwrap();
        assert_eq!(values.model, "MOTOR-X1");
        assert_eq!(values.reals[0], ("res_spl_limit_up_offset", 85.0));
        assert_eq!(values.reals[6], ("res_ai_score_limit_down_offset", 0.75));
        conn.execute("UPDATE test_config_ai_binding_table SET enabled=0", []).unwrap();
        assert_eq!(load(&conn, 10).unwrap().unwrap().reals[6].1, -1.0);
    }
}
