//! Project the saved station limits from the caller's SQLite snapshot.

use std::collections::BTreeSet;

use jingchen_backend::{
    legacy_channel::normalize_channel, legacy_config::normalize_config,
    loudness_units::LoudnessUnit,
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
    Ok(Some(LimitValues {
        plc_id: config.plc_id,
        // The legacy configuration has no separate model field.
        model: config.model,
        reals,
    }))
}

fn read_config(conn: &Connection, config_id: i64) -> Result<Option<Config>, String> {
    let columns = table_columns(conn, "test_config_table")?;
    let stored_selection = column_or_null(&columns, "selected_channels");
    let stored_vibration = column_or_null(&columns, "vibration_view_channel_index");
    let mut statement = conn
        .prepare(&format!(
            "SELECT plc_id,config_name,{stored_selection},{stored_vibration}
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
        let model = row
            .get::<_, Option<String>>(1)
            .map_err(read_error)?
            .filter(|name| !name.is_empty())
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
        .chain(["loudness_unit"])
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
    for (index, &(_, enabled, limit)) in BOUNDS.iter().enumerate() {
        if row.get::<_, Option<bool>>(2 * index).map_err(read_error)? == Some(true) {
            settings.insert(enabled.into(), Value::Bool(true));
            settings.insert(limit.into(), scalar(row, 2 * index + 1, limit)?);
        }
    }
    if settings.contains_key("loudness_upper_enabled")
        || settings.contains_key("loudness_lower_enabled")
    {
        settings.insert(
            "loudness_unit".into(),
            scalar(row, 2 * BOUNDS.len(), "loudness_unit")?,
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
}
