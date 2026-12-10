//! Commit the edited portions of the develop global configuration form together.

use std::path::Path;

use jingchen_backend::config_timing::{self, TimingEdit, TimingSnapshot};
use rusqlite::{Connection, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{config_plc, database, develop_config_input, positive_config_id};

type Result<T> = std::result::Result<T, (&'static str, String)>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalEdit {
    config_id: Value,
    timing: Option<GlobalTiming>,
    input: Option<GlobalInput>,
    plc: Option<GlobalPlc>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalTiming {
    config_name: String,
    expected: TimingSnapshot,
    timing: TimingEdit,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalInput {
    revision: String,
    input: develop_config_input::InputEdit,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalPlc {
    revision: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    plc_id: Option<String>,
}

pub(crate) fn update(path: &Path, params: Value) -> Result<Value> {
    let edit: GlobalEdit = serde_json::from_value(params)
        .map_err(|error| ("INVALID_ARGUMENT", format!("全局配置内容无效：{error}")))?;
    if edit.timing.is_none() && edit.input.is_none() && edit.plc.is_none() {
        return Err(("INVALID_ARGUMENT", "缺少要保存的配置内容".into()));
    }
    let mut connection = database::open_configuration(path, false)
        .map_err(|error| ("DATABASE_ERROR", error))?;
    save(&mut connection, edit)
}

fn save(connection: &mut Connection, edit: GlobalEdit) -> Result<Value> {
    let config_id = positive_config_id(&edit.config_id)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| ("DATABASE_ERROR", format!("无法打开配置事务：{error}")))?;
    if let Some(input) = &edit.input {
        develop_config_input::check_revision(&tx, config_id, &input.revision)?;
    }
    if let Some(plc) = &edit.plc {
        config_plc::check_revision(&tx, config_id, &plc.revision)?;
    }
    let mut changed = false;
    let mut warnings = Vec::new();
    if let Some(timing) = edit.timing {
        changed = config_timing::apply_global(
            &tx, config_id, &timing.expected, timing.timing, Some(&timing.config_name),
        )?;
    }
    if let Some(input) = edit.input {
        // Use the new analysis length when checking the input and golden
        // sample geometry. The revision was checked before any own writes.
        let result = develop_config_input::apply(&tx, config_id, input.input)?;
        changed |= result.changed;
        warnings.extend(result.warnings);
    }
    if let Some(plc) = edit.plc {
        let id = plc.plc_id.map(|id| positive_config_id(&Value::String(id))).transpose()?;
        let result = config_plc::apply(&tx, config_id, id)?;
        changed |= result["changed"] == true;
    }
    tx.commit().map_err(|error| {
        ("COMMIT_UNCERTAIN", format!("全局配置保存结果待核对：{error}"))
    })?;
    Ok(json!({"config_id_exact": config_id.to_string(), "changed": changed, "warnings": warnings}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_save_surfaces_layout_repair_and_calibration_warnings() {
        use crate::config_input::tests::{assert_repaired, six_slot_layout, SIX_CHANNELS};
        use develop_config_input::tests::{fixture, multi_edit, seed_eight_inputs};
        let (root, connection) = fixture();
        let path = root.path().join("settings.db");
        seed_eight_inputs(&connection);
        connection
            .execute_batch(
                "CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);",
            )
            .unwrap();
        connection
            .execute(
                "UPDATE test_config_table SET input_hardware_device_id=7,selected_channels=?1,
            vibration_view_channel_index=2,result_dashboard_layout=?2 WHERE config_id=1",
                rusqlite::params![
                    json!(SIX_CHANNELS).to_string(),
                    six_slot_layout(2).to_string()
                ],
            )
            .unwrap();
        let before = serde_json::to_value(
            develop_config_input::inspect(&connection, 1, root.path()).unwrap(),
        )
        .unwrap();
        let result = update(&path, json!({"config_id":"1","input":{
            "revision":before["revision"],"input":multi_edit(json!([7,3,6,2]), json!([3,2]), json!(2))
        }})).unwrap();
        assert_eq!(result["changed"], true);
        let warnings = result["warnings"].as_array().unwrap();
        assert!(warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("图表引用了已取消")));
        assert!(warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("尚无可信校准")));
        let saved: String = connection
            .query_row(
                "SELECT result_dashboard_layout FROM test_config_table WHERE config_id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_repaired(&serde_json::from_str(&saved).unwrap(), 2, 4);
    }

    #[test]
    fn rejects_stale_sections_and_rolls_back_the_whole_edit_when_binding_fails() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE test_config_table(
                    config_id INTEGER PRIMARY KEY, config_name TEXT, updated_time TEXT,
                    record_duration REAL, analysis_duration REAL, analysis_window_offset_ms INTEGER,
                    allow_incomplete_recording_analysis INTEGER, plc_id INTEGER,
                    input_hardware_device_id INTEGER, input_device_name TEXT, input_device_hostapi TEXT,
                    input_device_samplerate REAL, selected_channels TEXT, vibration_view_channel_index INTEGER,
                    monitor_channel_index INTEGER, monitor_gain_db REAL, result_dashboard_layout TEXT);
                 CREATE TABLE channel_config_table(
                    channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER,
                    stft_nfft INTEGER, fft_nfft INTEGER, fft_band_limits TEXT, fft_golden_mode TEXT);
                 CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
                 CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
                 CREATE TABLE managed_audio_input_table(
                    hardware_id INTEGER PRIMARY KEY, hardware_revision INTEGER, alias TEXT,
                    stable_backend_uid TEXT, descriptor_device_name TEXT, descriptor_hostapi_name TEXT,
                    descriptor_sample_rate_hz REAL, descriptor_input_channels INTEGER,
                    calibration_revision INTEGER, calibration_json TEXT);
                 CREATE TABLE plc_table(
                    id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                    plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER,
                    plc_reconnect_interval_ms INTEGER, plc_open_state INTEGER);
                 CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY);
                 INSERT INTO test_config_table VALUES
                    (1,'测试件','old',2.0,1.0,0,0,NULL,NULL,NULL,NULL,NULL,'[]',NULL,NULL,0,NULL);
                 INSERT INTO plc_table VALUES(3,'工位','127.0.0.1',0,1,1,200,3000,0);",
            )
            .unwrap();
        let identity = json!({"config_id":"1"});
        let plc = config_plc::call_develop("config.plc_status", &path, &identity).unwrap();
        let input = serde_json::to_value(
            develop_config_input::inspect(&connection, 1, root.path()).unwrap(),
        )
        .unwrap();
        let mut request = json!({
            "config_id":"1",
            "timing":{"config_name":"并行工位",
                "expected":{"config_name":"测试件","record_duration":2.0,"analysis_duration":1.0,
                    "analysis_window_offset_ms":0,"allow_incomplete_recording_analysis":0,"updated_time":"old"},
                "timing":{"record_seconds":"2.5","analysis_seconds":"1","analysis_window_offset_ms":200,
                    "allow_incomplete_recording_analysis":true}},
            "input":{"revision":input["revision"],"input":{
                "hardware_id":null,"expected_hardware_revision":null,"selected_channels":[],
                "vibration_view_channel_index":null,"monitor_channel_index":null,"monitor_gain_db":3,
                "capture_highpass_20hz_enabled":false}},
            "plc":{"revision":plc["revision"],"plc_id":"9"}
        });
        let read = || {
            connection.query_row(
                "SELECT config_name,record_duration,analysis_window_offset_ms,monitor_gain_db,plc_id
                 FROM test_config_table WHERE config_id=1", [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, i64>(2)?,
                    row.get::<_, f64>(3)?, row.get::<_, Option<i64>>(4)?)),
            ).unwrap()
        };
        let original = read();
        assert_eq!(update(&path, request.clone()).unwrap_err().0, "INVALID_ARGUMENT");
        assert_eq!(read(), original);
        let has_highpass = || {
            connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('test_config_table', 'main')
                WHERE name='capture_highpass_20hz_enabled')",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
        };
        assert!(
            !has_highpass(),
            "a later section failure must roll back the migration"
        );

        request["plc"]["plc_id"] = json!("3");
        assert_eq!(
            update(&path, request.clone()).unwrap(),
            json!({"config_id_exact":"1","changed":true,"warnings":[]})
        );
        assert_eq!(read(), ("并行工位".into(), 2.5, 200, 3.0, Some(3)));
        let key = "capture_highpass_20hz_enabled";
        let inspect = || {
            serde_json::to_value(
                develop_config_input::inspect(&connection, 1, root.path()).unwrap(),
            )
            .unwrap()
        };
        assert!(has_highpass());
        let off = inspect();
        assert_eq!(off["current"][key], false);
        assert_eq!(update(&path, request).unwrap_err().0, "STALE_CONFIG");
        let omitted = json!({"config_id":"1", "input":{"revision":off["revision"],"input":{
            "hardware_id":null,"expected_hardware_revision":null,"selected_channels":[],
            "vibration_view_channel_index":null,"monitor_channel_index":null,"monitor_gain_db":3
        }}});
        assert_eq!(update(&path, omitted).unwrap()["changed"], true);
        assert_eq!(inspect()["current"][key], true);
    }
}
