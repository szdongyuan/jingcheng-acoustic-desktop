//! Edit the legacy dashboard layout without reading unrelated configuration.

use std::path::Path;
use std::time::{Duration, Instant};

use jingchen_backend::config_id_history::{
    is_generation, ConfigIdHistory, CONFIG_SELECTION_CHANGED,
};
use jingchen_backend::dashboard_layout::{
    default_develop_layout, default_layout, normalize_presentation_layout, MAX_PRESENTATION_BYTES,
};
use jingchen_backend::legacy_config::{
    normalize_config, parse_config_channel_roles, VIBRATION_CHANNEL_INDICES_COLUMN,
};
use rusqlite::{params, types::ValueRef, Connection, Transaction, TransactionBehavior};
use serde_json::{json, Number, Value};
use sha2::{Digest, Sha256};

use crate::{config_input::validate_saved_channel_roles, database};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

const MAX_SELECTED_BYTES: usize = 16 * 1024;
const MAX_CHANNELS: usize = 256;

pub(crate) fn call(method: &str, database_path: &Path, params: &Value) -> Result<Value> {
    let config_id = config_id(&params["config_id"])?;
    match method {
        "config.dashboard_layout_status" => {
            let conn = database::open_device_settings(database_path, true).map_err(db_error)?;
            inspect(&conn, config_id, false)
        }
        "config.update_dashboard_layout" => {
            let revision = params["revision"]
                .as_str()
                .filter(|revision| {
                    revision.len() == 64
                        && revision
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                })
                .ok_or_else(|| invalid("布局版本无效，请重新读取"))?;
            let mut conn =
                database::open_device_settings(database_path, false).map_err(db_error)?;
            update(&mut conn, config_id, revision, &params["layout"])
        }
        _ => Err(("METHOD_NOT_FOUND", "未知的结果布局操作".into())),
    }
}

pub(crate) fn read_presentation(
    database_path: &Path,
    config_id: i64,
    expected_generation: Option<&Value>,
    capture_started: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value> {
    let capture_busy = || ("CAPTURE_BUSY", "请在录音保存后读取结果布局".into());
    if capture_started() {
        return Err(capture_busy());
    }
    let deadline = Instant::now() + Duration::from_millis(75);
    let conn = database::open_device_settings(database_path, true).map_err(db_error)?;
    let should_yield = capture_started.clone();
    conn.progress_handler(
        500,
        Some(move || should_yield() || Instant::now() >= deadline),
    );
    let result = (|| {
        let tx = conn.unchecked_transaction().map_err(db_error)?;
        let generation = ConfigIdHistory::read(&tx)
            .and_then(|history| history.generation(config_id))
            .map_err(db_error)?;
        if let Some(expected) = expected_generation {
            let expected = expected
                .as_str()
                .filter(|value| is_generation(value))
                .ok_or_else(|| invalid("配置代次无效"))?;
            if generation.as_deref() != Some(expected) {
                return Err((CONFIG_SELECTION_CHANGED, "配置已变化，请重新选择".into()));
            }
        }
        let mut saved = Snapshot::read(&tx, config_id, true)?.presentation();
        if let Some(generation) = generation {
            saved["config_generation"] = json!(generation);
        }
        tx.commit().map_err(db_error)?;
        Ok(saved)
    })();
    if capture_started() {
        return Err(capture_busy());
    }
    if result.is_err() && Instant::now() >= deadline {
        return Err(("BACKEND_BUSY", "读取结果布局超时，请稍后重试".into()));
    }
    result
}

fn config_id(value: &Value) -> Result<i64> {
    value
        .as_str()
        .filter(|id| {
            (1..=19).contains(&id.len())
                && !id.starts_with('0')
                && id.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| invalid("配置 ID 无效"))
}

fn normalize_versioned_layout(
    raw: &Value,
    selected_channels: Option<usize>,
    develop: bool,
) -> std::result::Result<Value, &'static str> {
    let layout = normalize_presentation_layout(raw, selected_channels)?;
    let expected_version = if develop { 2 } else { 1 };
    if layout["version"].as_i64() != Some(expected_version) {
        return Err("结果布局版本与当前数据库不匹配");
    }
    Ok(layout)
}

struct Snapshot {
    config_id: i64,
    develop: bool,
    layout: Value,
    selected_channels: Vec<u16>,
    vibration_channel: Option<u16>,
    vibration_channels: Vec<u16>,
    uses_default: bool,
    layout_supported: bool,
    layout_storage: [u8; 32],
    context: [u8; 32],
}

impl Snapshot {
    fn read(tx: &Transaction<'_>, config_id: i64, presentation: bool) -> Result<Self> {
        let develop = database::uses_managed_audio_input(tx).map_err(db_error)?;
        let columns = table_columns(tx, "test_config_table")?;
        if !columns.iter().any(|column| column == "config_id") {
            return Err(("INVALID_SCHEMA", "当前数据库缺少配置表或配置编号".into()));
        }
        let fields = [
            "result_dashboard_layout",
            "config_name",
            "created_time",
            "selected_channels",
            "vibration_view_channel_index",
            VIBRATION_CHANNEL_INDICES_COLUMN,
            "input_hardware_device_id",
        ];
        let present = fields.map(|field| columns.iter().any(|column| column == field));
        // SQLite can reject an oversized legacy value before Rust gets a row.
        // The idle view needs only a valid projection and never a layout revision.
        let bounded_layout = format!(
            "CASE WHEN octet_length(result_dashboard_layout)>{MAX_PRESENTATION_BYTES}
                  THEN 0 ELSE result_dashboard_layout END"
        );
        let projection = fields
            .into_iter()
            .zip(present)
            .map(|(field, exists)| match (exists, presentation, field) {
                (false, _, _) | (true, true, "config_name" | "created_time") => "NULL",
                (true, true, "result_dashboard_layout") => bounded_layout.as_str(),
                (true, _, _) => field,
            })
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = tx
            .prepare(&format!(
                "SELECT {projection} FROM main.test_config_table
             WHERE config_id=?1 AND typeof(config_id)='integer' LIMIT 2"
            ))
            .map_err(db_error)?;
        let mut rows = stmt.query([config_id]).map_err(db_error)?;
        let row = rows
            .next()
            .map_err(|error| row_error(error, presentation))?
            .ok_or_else(|| ("NOT_FOUND", "配置不存在或已被删除".into()))?;

        let layout_ref = row.get_ref(0).map_err(db_error)?;
        let raw_layout = match layout_ref {
            ValueRef::Text(bytes) | ValueRef::Blob(bytes)
                if bytes.len() > MAX_PRESENTATION_BYTES =>
            {
                None
            }
            _ => stored_value(layout_ref),
        };
        let layout_storage = if presentation {
            [0; 32]
        } else {
            fingerprint(layout_ref)
        };
        let mut context = Sha256::new();
        context.update(config_id.to_le_bytes());
        context.update(present.map(u8::from));
        if !presentation {
            for column in 1..fields.len() {
                hash_value(&mut context, row.get_ref(column).map_err(db_error)?);
            }
        }

        let selected = row.get_ref(3).map_err(db_error)?;
        if matches!(selected, ValueRef::Text(bytes) | ValueRef::Blob(bytes) if bytes.len() > MAX_SELECTED_BYTES)
        {
            return Err(invalid_selection());
        }
        let selected = stored_value(selected).ok_or_else(invalid_selection)?;
        let primary =
            stored_value(row.get_ref(4).map_err(db_error)?).ok_or_else(invalid_selection)?;
        let vibration = row.get_ref(5).map_err(db_error)?;
        if matches!(vibration, ValueRef::Text(bytes) | ValueRef::Blob(bytes) if bytes.len() > MAX_SELECTED_BYTES)
        {
            return Err(invalid("振动通道列表过大"));
        }
        let vibration = stored_value(vibration).ok_or_else(invalid_selection)?;
        let roles = parse_config_channel_roles(&json!({
            "vibration_view_channel_index":primary, VIBRATION_CHANNEL_INDICES_COLUMN:vibration,
        }))
        .map_err(invalid)?;
        // Older schemas without a binding column can still use the singleton input.
        let detached = present[6] && matches!(row.get_ref(6).map_err(db_error)?, ValueRef::Null);
        if rows.next().map_err(db_error)?.is_some() {
            return Err(("INVALID_SCHEMA", "存在重复的配置 ID".into()));
        }
        drop(rows);
        drop(stmt);

        if develop && !presentation {
            let generation = ConfigIdHistory::read(tx)
                .and_then(|history| history.generation(config_id))
                .map_err(db_error)?;
            context.update(generation.as_deref().unwrap_or_default().as_bytes());
        }

        // The narrow projection uses the same Peewee conversions as a capture
        // snapshot while remaining independent of hardware and AI settings.
        let explicitly_empty = (develop || roles.explicit_list || detached)
            && (selected.as_array().is_some_and(Vec::is_empty)
                || selected
                    .as_str()
                    .and_then(|text| serde_json::from_str::<Vec<u16>>(text).ok())
                    .is_some_and(|channels| channels.is_empty()));
        let config = json!({"selected_channels":selected});
        let mut projected = normalize_lanes(&config, Vec::new())?;
        if !explicitly_empty
            && projected["selected_channels"]
                .as_array()
                .is_some_and(Vec::is_empty)
        {
            let fallback = fallback_channels(tx, config_id, &mut context)?;
            projected = normalize_lanes(&config, fallback)?;
        }
        let selected_channels = physical_channels(&projected["selected_channels"])?;
        if roles.explicit_list {
            validate_saved_channel_roles(&selected_channels, &roles).map_err(invalid)?;
        }
        // Legacy scalar-only layouts tolerated an obsolete vibration channel
        // after an external selection change, so don't project a missing lane.
        let vibration_channel = roles
            .primary_vibration
            .filter(|channel| selected_channels.contains(channel));
        let vibration_channels = selected_channels
            .iter()
            .copied()
            .filter(|channel| roles.vibration_channels.contains(channel))
            .collect();
        let selected_count = (!presentation).then_some(selected_channels.len());
        let saved_layout = raw_layout
            .as_ref()
            .filter(|raw| {
                !raw.is_null()
                    && !raw.as_str().is_some_and(|value| {
                        value
                            .trim_matches(|ch: char| {
                                ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
                            })
                            .is_empty()
                    })
            })
            .and_then(|raw| normalize_versioned_layout(raw, selected_count, develop).ok());
        let uses_default = saved_layout.is_none();
        let layout = saved_layout.unwrap_or_else(if develop {
            default_develop_layout
        } else {
            default_layout
        });
        Ok(Self {
            config_id,
            develop,
            layout,
            selected_channels,
            vibration_channel,
            vibration_channels,
            uses_default,
            layout_supported: present[0],
            layout_storage,
            context: context.finalize().into(),
        })
    }

    fn require_editable(&self) -> Result<()> {
        if self.layout_supported {
            Ok(())
        } else {
            Err(("FEATURE_UNAVAILABLE", "当前数据库缺少结果布局字段".into()))
        }
    }

    fn revision(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"jingchen-dashboard-layout-v1\0");
        hash.update(self.context);
        hash.update(self.layout_storage);
        format!("{:x}", hash.finalize())
    }

    fn response(&self) -> Value {
        json!({
            "config_id":self.config_id.to_string(), "revision":self.revision(), "layout":self.layout,
            "selected_channels":self.selected_channels, "vibration_channel":self.vibration_channel,
            "vibration_channels":self.vibration_channels, "uses_default":self.uses_default,
        })
    }

    fn presentation(&self) -> Value {
        let channels: Vec<_> = self
            .selected_channels
            .iter()
            .map(|&source_channel| {
                let kind = if self.vibration_channels.contains(&source_channel) {
                    "vibration"
                } else {
                    "acoustic"
                };
                json!({"source_channel":source_channel, "kind":kind,
                    "primary_vibration":Some(source_channel) == self.vibration_channel})
            })
            .collect();
        json!({"config_id":self.config_id.to_string(),"dashboard_layout":self.layout,"dashboard_channels":channels})
    }
}

fn inspect(conn: &Connection, config_id: i64, presentation: bool) -> Result<Value> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let saved = Snapshot::read(&tx, config_id, presentation)?;
    tx.commit().map_err(db_error)?;
    if presentation {
        Ok(saved.presentation())
    } else {
        saved.require_editable()?;
        Ok(saved.response())
    }
}

fn update(
    conn: &mut Connection,
    config_id: i64,
    revision: &str,
    incoming: &Value,
) -> Result<Value> {
    if !incoming.is_object() {
        return Err(invalid("结果布局必须是对象"));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let before = Snapshot::read(&tx, config_id, false)?;
    before.require_editable()?;
    if before.revision() != revision {
        return Err((
            "STALE_CONFIG",
            "结果布局或通道已变化，请重新读取后保存".into(),
        ));
    }
    let layout = normalize_versioned_layout(
        incoming,
        Some(before.selected_channels.len()),
        before.develop,
    )
    .map_err(|error| ("INVALID_ARGUMENT", format!("结果布局无效（{error}）")))?;
    if &layout != incoming {
        return Err(invalid("结果布局须使用标准字段及数据类型"));
    }
    let changed = before.uses_default || before.layout != layout;
    let saved = if changed {
        let encoded = serde_json::to_string(&layout).map_err(db_error)?;
        let changes_before = tx.total_changes();
        let updated = tx
            .execute(
                "UPDATE OR ABORT main.test_config_table SET result_dashboard_layout=?1
             WHERE config_id=?2 AND typeof(config_id)='integer'",
                params![encoded, config_id],
            )
            .map_err(db_error)?;
        if updated != 1 || tx.total_changes().checked_sub(changes_before) != Some(1) {
            return Err(side_effect());
        }
        let after = Snapshot::read(&tx, config_id, false)?;
        if after.context != before.context
            || after.uses_default
            || after.layout_storage != fingerprint(ValueRef::Text(encoded.as_bytes()))
        {
            return Err(side_effect());
        }
        after
    } else {
        before
    };
    tx.commit().map_err(|error| {
        if changed {
            (
                "COMMIT_UNCERTAIN",
                format!("结果布局提交结果待核对（{error}）"),
            )
        } else {
            db_error(error)
        }
    })?;
    let mut response = saved.response();
    response["changed"] = json!(changed);
    Ok(response)
}

fn table_columns(tx: &Transaction<'_>, name: &str) -> Result<Vec<String>> {
    let mut stmt = tx.prepare(
        "SELECT lower(p.name) FROM pragma_table_info(?1,'main') AS p
         WHERE EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=?1 COLLATE NOCASE)",
    ).map_err(db_error)?;
    let rows = stmt.query_map([name], |row| row.get(0)).map_err(db_error)?;
    rows.collect::<rusqlite::Result<_>>().map_err(db_error)
}

fn fallback_channels(
    tx: &Transaction<'_>,
    config_id: i64,
    context: &mut Sha256,
) -> Result<Vec<Value>> {
    let columns = table_columns(tx, "channel_config_table")?;
    context.update([u8::from(!columns.is_empty())]);
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = tx
        .prepare(
            "SELECT channel_index FROM main.channel_config_table
         WHERE config_id=?1 ORDER BY channel_index LIMIT ?2",
        )
        .map_err(db_error)?;
    let mut rows = stmt
        .query(params![config_id, (MAX_CHANNELS + 1) as i64])
        .map_err(db_error)?;
    let mut fallback = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        if fallback.len() == MAX_CHANNELS {
            return Err(invalid_selection());
        }
        let index = row.get_ref(0).map_err(db_error)?;
        hash_value(context, index);
        fallback.push(json!({"channel_index":stored_value(index).ok_or_else(invalid_selection)?}));
    }
    Ok(fallback)
}

fn normalize_lanes(config: &Value, channels: Vec<Value>) -> Result<Value> {
    normalize_config(&json!({"config":config,"channels":channels}), Some(0))
        .map_err(|_| invalid_selection())
}

fn physical_channels(value: &Value) -> Result<Vec<u16>> {
    let raw = value
        .as_array()
        .filter(|raw| raw.len() <= MAX_CHANNELS)
        .ok_or_else(invalid_selection)?;
    let mut selected = Vec::with_capacity(raw.len());
    for value in raw {
        let channel = physical_index(value).ok_or_else(invalid_selection)?;
        if selected.contains(&channel) {
            return Err(invalid_selection());
        }
        selected.push(channel);
    }
    Ok(selected)
}

fn physical_index(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|index| u16::try_from(index).ok())
}

fn stored_value(value: ValueRef<'_>) -> Option<Value> {
    match value {
        ValueRef::Null => Some(Value::Null),
        ValueRef::Integer(value) => Some(Value::from(value)),
        ValueRef::Real(value) => Number::from_f64(value).map(Value::Number),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => std::str::from_utf8(bytes)
            .ok()
            .map(|text| Value::String(text.to_owned())),
    }
}

fn fingerprint(value: ValueRef<'_>) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash_value(&mut hash, value);
    hash.finalize().into()
}

fn hash_value(hash: &mut Sha256, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => hash.update([0]),
        ValueRef::Integer(value) => {
            hash.update([1]);
            hash.update(value.to_le_bytes());
        }
        ValueRef::Real(value) => {
            hash.update([2]);
            hash.update(value.to_bits().to_le_bytes());
        }
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            hash.update([if matches!(value, ValueRef::Text(_)) {
                3
            } else {
                4
            }]);
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
    }
}

fn invalid(message: &str) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn invalid_selection() -> Error {
    (
        "INVALID_CONFIG",
        "配置中的录音通道无法核对，请检查录音输入设置".into(),
    )
}

fn row_error(error: rusqlite::Error, presentation: bool) -> Error {
    if !presentation && error.sqlite_error_code() == Some(rusqlite::ErrorCode::TooBig) {
        return (
            "DATABASE_ERROR",
            "旧配置超过读取上限，无法核对原始布局版本".into(),
        );
    }
    db_error(error)
}

fn db_error(error: impl std::fmt::Display) -> Error {
    (
        "DATABASE_ERROR",
        format!("无法读取或保存结果布局（{error}）"),
    )
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "结果布局写入产生了意外变化，已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::limits::Limit;

    const CONFIG: i64 = 9_007_199_254_740_993;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT,
                 created_time TEXT, selected_channels TEXT, vibration_view_channel_index INTEGER,
                 result_dashboard_layout TEXT, updated_time TEXT, description TEXT);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,
                 config_id INTEGER, channel_index INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO test_config_table VALUES(?1,'工位','created','[5,1]',1,X'FFFE','old time','keep')",
            [CONFIG],
        ).unwrap();
        conn
    }

    fn summary_layout() -> Value {
        json!({"version":1,"columns":1,"rows":1,"panels":[{
            "id":"summary","type":"result_summary","row":0,"column":0,
            "row_span":1,"column_span":1,"channel":"none"
        }]})
    }

    fn revision(status: &Value) -> &str {
        status["revision"].as_str().unwrap()
    }

    #[test]
    fn layout_rpcs_expose_six_ordered_slots_and_the_designated_primary_in_both_versions() {
        use crate::config_input::tests::{six_slot_layout, SIX_CHANNELS};
        for version in [1, 2] {
            let mut conn = fixture();
            if version == 2 {
                conn.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER)")
                    .unwrap();
            }
            conn.execute_batch(
                "ALTER TABLE test_config_table ADD vibration_channel_indices TEXT;
                UPDATE test_config_table SET vibration_channel_indices='[2,3]',
                vibration_view_channel_index=2,selected_channels='[7,3,6,2,1,0]'",
            )
            .unwrap();
            let status = inspect(&conn, CONFIG, false).unwrap();
            let layout = six_slot_layout(version);
            let saved = update(&mut conn, CONFIG, revision(&status), &layout).unwrap();
            assert_eq!(saved["layout"], layout);
            for response in [&status, &saved] {
                assert_eq!(response["selected_channels"], json!(SIX_CHANNELS));
                assert_eq!(response["vibration_channels"], json!([3, 2]));
                assert_eq!(response["vibration_channel"], 2);
            }
            let idle = inspect(&conn, CONFIG, true).unwrap();
            assert_eq!(
                idle["dashboard_channels"],
                json!([
                    {"source_channel":7,"kind":"acoustic","primary_vibration":false},
                    {"source_channel":3,"kind":"vibration","primary_vibration":false},
                    {"source_channel":6,"kind":"acoustic","primary_vibration":false},
                    {"source_channel":2,"kind":"vibration","primary_vibration":true},
                    {"source_channel":1,"kind":"acoustic","primary_vibration":false},
                    {"source_channel":0,"kind":"acoustic","primary_vibration":false}
                ])
            );
            conn.execute_batch("UPDATE test_config_table SET vibration_channel_indices='[2,6]'")
                .unwrap();
            assert_eq!(
                update(&mut conn, CONFIG, revision(&saved), &layout)
                    .unwrap_err()
                    .0,
                "STALE_CONFIG"
            );
            conn.execute_batch("UPDATE test_config_table SET selected_channels='[7,3,6,2]'")
                .unwrap();
            let status = inspect(&conn, CONFIG, false).unwrap();
            assert_eq!(
                update(&mut conn, CONFIG, revision(&status), &layout)
                    .unwrap_err()
                    .0,
                "INVALID_ARGUMENT"
            );
        }
    }

    #[test]
    fn layout_reads_and_writes_reject_corrupt_roles() {
        let mut conn = fixture();
        conn.execute_batch("ALTER TABLE test_config_table ADD vibration_channel_indices TEXT")
            .unwrap();
        let before = inspect(&conn, CONFIG, false).unwrap();
        for corrupt in ["bad", "[]", "[1,1]", "[1,7]", "[1,5]"] {
            conn.execute(
                "UPDATE test_config_table SET vibration_channel_indices=?1",
                [corrupt],
            )
            .unwrap();
            for presentation in [false, true] {
                assert_eq!(
                    inspect(&conn, CONFIG, presentation).unwrap_err().0,
                    "INVALID_ARGUMENT",
                    "{corrupt}"
                );
            }
            let changes = conn.total_changes();
            assert_eq!(
                update(&mut conn, CONFIG, revision(&before), &summary_layout())
                    .unwrap_err()
                    .0,
                "INVALID_ARGUMENT",
                "{corrupt}"
            );
            assert_eq!(conn.total_changes(), changes);
        }
    }

    #[test]
    fn repairs_invalid_layout_bytes_only_on_explicit_save_for_an_exact_config_id() {
        let mut conn = fixture();
        assert_eq!(config_id(&json!(CONFIG.to_string())).unwrap(), CONFIG);
        assert!(config_id(&json!(CONFIG)).is_err());
        assert!(config_id(&json!(format!("0{CONFIG}"))).is_err());
        let status = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(status["config_id"], CONFIG.to_string());
        assert_eq!(status["selected_channels"], json!([5, 1]));
        assert_eq!(status["vibration_channel"], 1);
        assert_eq!(status["uses_default"], true);
        assert_eq!(status["layout"]["panels"][0]["type"], "result_summary");
        assert_eq!(
            conn.query_row(
                "SELECT hex(result_dashboard_layout) FROM test_config_table",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "FFFE"
        );

        let saved = update(&mut conn, CONFIG, revision(&status), &status["layout"]).unwrap();
        assert_eq!(saved["uses_default"], false);
        assert_eq!(saved["changed"], true);
        assert_ne!(revision(&saved), revision(&status));
        assert_eq!(
            update(&mut conn, CONFIG, revision(&saved), &saved["layout"]).unwrap()["changed"],
            false
        );
        let untouched: (String, String) = conn
            .query_row(
                "SELECT updated_time,description FROM test_config_table",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(untouched, ("old time".into(), "keep".into()));
    }

    #[test]
    fn detects_legacy_changes_to_raw_layout_selection_role_and_configuration_identity() {
        let mut conn = fixture();
        for sql in [
            "UPDATE test_config_table SET result_dashboard_layout='bad json'",
            "UPDATE test_config_table SET selected_channels='[1,5]'",
            "UPDATE test_config_table SET vibration_view_channel_index=5",
            "UPDATE test_config_table SET config_name='另一配置'",
            "UPDATE test_config_table SET created_time='replaced'",
        ] {
            let before = inspect(&conn, CONFIG, false).unwrap();
            conn.execute_batch(sql).unwrap();
            assert_eq!(
                update(&mut conn, CONFIG, revision(&before), &summary_layout())
                    .unwrap_err()
                    .0,
                "STALE_CONFIG"
            );
        }

        conn.execute("UPDATE test_config_table SET selected_channels='[]'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO channel_config_table VALUES(1,?1,5),(2,?1,1)",
            [CONFIG],
        )
        .unwrap();
        let before = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(before["selected_channels"], json!([1, 5]));
        conn.execute(
            "UPDATE channel_config_table SET channel_index=6 WHERE channel_config_id=1",
            [],
        )
        .unwrap();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&before), &summary_layout())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        assert_eq!(
            inspect(&conn, CONFIG, false).unwrap()["selected_channels"],
            json!([1, 6])
        );
    }

    fn legacy_fixture_with_channel_rows() -> Connection {
        let conn = fixture();
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN input_hardware_device_id INTEGER")
            .unwrap();
        conn.execute("INSERT INTO channel_config_table VALUES(1,?1,0),(2,?1,1)", [CONFIG])
            .unwrap();
        conn
    }

    #[test]
    fn detached_legacy_config_does_not_expose_dormant_slots() {
        let mut conn = legacy_fixture_with_channel_rows();
        let mut slotted = default_layout();
        slotted["panels"][1]["channel"] = json!("selected_1");
        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=NULL, selected_channels='[]',
             vibration_view_channel_index=NULL, result_dashboard_layout=?1",
            [slotted.to_string()],
        )
        .unwrap();

        let status = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(status["selected_channels"], json!([]));
        assert_eq!(
            inspect(&conn, CONFIG, true).unwrap()["dashboard_channels"],
            json!([])
        );
        let changes = conn.total_changes();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&status), &slotted)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(conn.total_changes(), changes);
    }

    #[test]
    fn bound_legacy_config_infers_implicit_slots_and_revision_includes_binding() {
        let mut conn = legacy_fixture_with_channel_rows();
        conn.execute_batch("UPDATE test_config_table SET selected_channels=NULL, input_hardware_device_id=7")
            .unwrap();
        let before = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(before["selected_channels"], json!([0, 1]));
        conn.execute_batch("UPDATE test_config_table SET input_hardware_device_id=8")
            .unwrap();
        let after = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(after["selected_channels"], before["selected_channels"]);
        assert_eq!(
            update(&mut conn, CONFIG, revision(&before), &summary_layout())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let mut slotted = default_layout();
        slotted["panels"][1]["channel"] = json!("selected_1");
        assert_eq!(
            update(&mut conn, CONFIG, revision(&after), &slotted).unwrap()["layout"],
            slotted
        );
    }

    #[test]
    fn validates_the_editor_grid_and_keeps_missing_lane_placeholders_for_idle_display() {
        let mut conn = fixture();
        let mut layout = summary_layout();
        layout["columns"] = json!(2);
        layout["panels"].as_array_mut().unwrap().push(json!({
            "id":"lane2","type":"stft","row":0,"column":1,"row_span":1,"column_span":1,"channel":"selected_2"
        }));
        let before = inspect(&conn, CONFIG, false).unwrap();
        let saved = update(&mut conn, CONFIG, revision(&before), &layout).unwrap();
        assert_eq!(saved["layout"], layout);
        conn.execute("UPDATE test_config_table SET selected_channels='[5]'", [])
            .unwrap();
        let idle = inspect(&conn, CONFIG, true).unwrap();
        assert_eq!(idle["dashboard_layout"], layout);
        assert_eq!(
            idle["dashboard_channels"],
            json!([{"source_channel":5,"kind":"acoustic","primary_vibration":false}])
        );
        let editing = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(editing["uses_default"], true);
        assert_eq!(
            update(&mut conn, CONFIG, revision(&editing), &layout)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        let mut oversized = summary_layout();
        oversized["rows"] = json!(65);
        assert_eq!(
            update(&mut conn, CONFIG, revision(&editing), &oversized)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );

        let mut wrong_shape = summary_layout();
        wrong_shape["rows"] = json!("1");
        assert_eq!(
            update(&mut conn, CONFIG, revision(&editing), &wrong_shape)
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(inspect(&conn, CONFIG, true).unwrap(), idle);
    }

    #[test]
    fn idle_layout_projects_values_above_the_sqlite_length_limit_to_defaults() {
        const SQLITE_LIMIT: i32 = 8 * 1024 * 1024;
        for expression in ["zeroblob(?1)", "CAST(zeroblob(?1) AS TEXT)"] {
            let conn = fixture();
            conn.execute(
                &format!("UPDATE test_config_table SET result_dashboard_layout={expression}"),
                [SQLITE_LIMIT + 1],
            )
            .unwrap();
            conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, SQLITE_LIMIT);

            let idle = inspect(&conn, CONFIG, true).unwrap();
            assert_eq!(idle["dashboard_layout"], default_layout());
            assert_eq!(
                idle["dashboard_channels"],
                json!([
                    {"source_channel":5,"kind":"acoustic","primary_vibration":false},
                    {"source_channel":1,"kind":"vibration","primary_vibration":true}
                ])
            );
            let error = inspect(&conn, CONFIG, false).unwrap_err();
            assert_eq!(error.0, "DATABASE_ERROR");
            assert!(error.1.contains("无法核对原始布局版本"));
        }
    }

    #[test]
    fn editor_repair_checks_all_bytes_of_a_layout_above_the_presentation_budget() {
        let mut conn = fixture();
        let mut bytes = vec![0; MAX_PRESENTATION_BYTES + 1];
        conn.execute(
            "UPDATE test_config_table SET result_dashboard_layout=?1",
            [&bytes],
        )
        .unwrap();
        let original = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(original["uses_default"], true);

        bytes[MAX_PRESENTATION_BYTES] = 1;
        conn.execute(
            "UPDATE test_config_table SET result_dashboard_layout=?1",
            [&bytes],
        )
        .unwrap();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&original), &summary_layout())
                .unwrap_err()
                .0,
            "STALE_CONFIG"
        );
        let latest = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&latest), &summary_layout()).unwrap()["changed"],
            true
        );
    }

    #[test]
    fn rolled_back_triggers_and_missing_layout_columns_leave_the_database_unchanged() {
        let mut conn = fixture();
        let status = inspect(&conn, CONFIG, false).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER extra AFTER UPDATE OF result_dashboard_layout ON test_config_table
             BEGIN UPDATE test_config_table SET description='extra'; END;",
        )
        .unwrap();
        assert_eq!(
            update(&mut conn, CONFIG, revision(&status), &summary_layout())
                .unwrap_err()
                .0,
            "UNEXPECTED_SIDE_EFFECT"
        );
        assert_eq!(inspect(&conn, CONFIG, false).unwrap(), status);
        assert_eq!(
            conn.query_row("SELECT description FROM test_config_table", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "keep"
        );

        let mut older = Connection::open_in_memory().unwrap();
        older
            .execute_batch(
                "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT);",
            )
            .unwrap();
        older
            .execute(
                "INSERT INTO test_config_table VALUES(?1,'旧配置')",
                [CONFIG],
            )
            .unwrap();
        let idle = inspect(&older, CONFIG, true).unwrap();
        assert_eq!(idle["dashboard_channels"], json!([]));
        assert!(idle["dashboard_layout"].is_object());
        assert_eq!(
            inspect(&older, CONFIG, false).unwrap_err().0,
            "FEATURE_UNAVAILABLE"
        );
        assert_eq!(
            update(&mut older, CONFIG, &"0".repeat(64), &summary_layout())
                .unwrap_err()
                .0,
            "FEATURE_UNAVAILABLE"
        );
        assert_eq!(
            older
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('test_config_table')",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            2
        );
    }

    #[test]
    fn develop_enforces_v2_supports_multi_row_layouts_and_falls_back_cleanly() {
        let mut conn = fixture();
        conn.execute_batch(
            "CREATE TABLE managed_audio_input_table(input_id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        // Seed a legacy v1 layout on a develop DB; inspect should fall back safely instead of failing.
        let legacy_json = serde_json::to_string(&default_layout()).unwrap();
        conn.execute(
            "UPDATE test_config_table SET result_dashboard_layout=?1",
            [legacy_json],
        )
        .unwrap();

        let status = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(status["uses_default"], true);
        assert_eq!(status["layout"], default_develop_layout());

        // Cross-version rejection: develop rejects v1 on save.
        assert_eq!(
            update(&mut conn, CONFIG, revision(&status), &summary_layout())
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );

        // Build a 3-row 2-column v2 multi-channel layout:
        // Row 0: Ch1 STFT + Ch2 STFT
        // Row 1: Ch1 SPL + Ch2 Loudness
        // Row 2: Ch1 Octave + Ch2 Octave
        let three_row_v2 = json!({
            "version": 2,
            "columns": 2,
            "rows": 3,
            "panels": [
                {"id":"r0_c0","type":"stft","row":0,"column":0,"row_span":1,"column_span":1,"channel":"selected_1"},
                {"id":"r0_c1","type":"stft","row":0,"column":1,"row_span":1,"column_span":1,"channel":"selected_2"},
                {"id":"r1_c0","type":"spl","row":1,"column":0,"row_span":1,"column_span":1,"channel":"selected_1"},
                {"id":"r1_c1","type":"loudness","row":1,"column":1,"row_span":1,"column_span":1,"channel":"selected_2"},
                {"id":"r2_c0","type":"octave","row":2,"column":0,"row_span":1,"column_span":1,"channel":"selected_1"},
                {"id":"r2_c1","type":"octave","row":2,"column":1,"row_span":1,"column_span":1,"channel":"selected_2"}
            ]
        });
        let saved = update(&mut conn, CONFIG, revision(&status), &three_row_v2).unwrap();
        assert_eq!(saved["changed"], true);
        assert_eq!(saved["uses_default"], false);
        assert_eq!(saved["layout"], three_row_v2);

        // Shrink selected channels to 1 -> editor falls back to default v2 instead of crashing,
        // while idle presentation keeps placeholders for the saved layout.
        conn.execute("UPDATE test_config_table SET selected_channels='[5]'", [])
            .unwrap();
        let idle = inspect(&conn, CONFIG, true).unwrap();
        assert_eq!(idle["dashboard_layout"], three_row_v2);
        let editor = inspect(&conn, CONFIG, false).unwrap();
        assert_eq!(editor["uses_default"], true);
        assert_eq!(editor["layout"], default_develop_layout());

        // Legacy rejects v2 on save.
        let mut legacy_conn = fixture();
        let legacy_status = inspect(&legacy_conn, CONFIG, false).unwrap();
        assert_eq!(
            update(
                &mut legacy_conn,
                CONFIG,
                revision(&legacy_status),
                &three_row_v2
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
    }
}
