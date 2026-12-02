use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config_input::{self, InputEdit};
use crate::runtime_resources::{RuntimeResources, Work};
use crate::{auth, database};

type Error = (&'static str, String);

pub(crate) enum Pending {
    Read(Value),
    Write {
        config_id: i64,
        revision: String,
        input: InputEdit,
        fingerprint: String,
    },
}

pub(crate) fn prepare(
    method: &str,
    mut params: Value,
    db_path: &Path,
    resources: &Arc<RuntimeResources>,
) -> Result<Pending, Error> {
    let config_id = params["config_id"]
        .as_str()
        .filter(|id| id.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|&id| id > 0)
        .ok_or(("INVALID_ARGUMENT", "配置 ID 无效".into()))?;
    match method {
        "config.input_status" => {
            let _lease = resources.begin(Work::DatabaseRead)?;
            let db = database::open_config_check(db_path).map_err(database_error)?;
            let fingerprint = auth::device_binding_fingerprint().map_err(auth_error)?;
            let status = config_input::inspect(&db, config_id, &fingerprint)?;
            Ok(Pending::Read(json!(status)))
        }
        "config.update_input" => {
            let revision = params["revision"]
                .as_str()
                .filter(|revision| !revision.is_empty())
                .ok_or(("INVALID_ARGUMENT", "录音输入版本无效，请重新读取".into()))?
                .to_owned();
            let input = serde_json::from_value(params["input"].take())
                .map_err(|_| ("INVALID_ARGUMENT", "录音输入设置无效".into()))?;
            let fingerprint = auth::device_binding_fingerprint().map_err(auth_error)?;
            Ok(Pending::Write {
                config_id,
                revision,
                input,
                fingerprint,
            })
        }
        _ => Err(("METHOD_NOT_FOUND", "未知的录音输入操作".into())),
    }
}

impl Pending {
    pub(crate) fn finish(
        self,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        match self {
            Self::Read(data) => Ok(data),
            Self::Write {
                config_id,
                revision,
                input,
                fingerprint,
            } => {
                let _lease = resources.begin(Work::Storage)?;
                let mut db = database::open_writable(db_path).map_err(database_error)?;
                Ok(json!(config_input::update(
                    &mut db,
                    config_id,
                    &fingerprint,
                    &revision,
                    input
                )?))
            }
        }
    }
}

fn database_error(message: String) -> Error {
    ("DATABASE_ERROR", message)
}

fn auth_error(message: String) -> Error {
    ("AUTH_DEVICE_ERROR", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_highpass_rpc_field_defaults_on_and_explicit_off_is_accepted() {
        let mut payload = json!({
            "hardware_id": "1", "selected_channels": [0],
            "vibration_view_channel_index": null, "monitor_channel_index": null,
            "monitor_gain_db": 0, "clear_incompatible_golden": false,
        });
        let omitted: InputEdit = serde_json::from_value(payload.clone()).unwrap();
        assert!(omitted.capture_highpass_20hz_enabled);
        payload["capture_highpass_20hz_enabled"] = json!(false);
        let off: InputEdit = serde_json::from_value(payload.clone()).unwrap();
        assert!(!off.capture_highpass_20hz_enabled);
        payload["capture_highpass_20hz_enabled"] = json!(null);
        assert!(serde_json::from_value::<InputEdit>(payload).is_err());
    }

    #[test]
    fn recording_excludes_input_edits_before_any_database_access() {
        let resources = Arc::new(RuntimeResources::default());
        let _capture = resources.begin(Work::Capture).unwrap();
        let db = Path::new("unused-config-input.db");
        assert!(matches!(
            prepare(
                "config.input_status",
                json!({"config_id": "1"}),
                db,
                &resources
            ),
            Err(("CAPTURE_BUSY", _))
        ));
        let input = serde_json::from_value(json!({
            "hardware_id": "1", "selected_channels": [5, 0],
            "vibration_view_channel_index": null, "monitor_channel_index": 3,
            "monitor_gain_db": 0, "clear_incompatible_golden": false,
        }))
        .unwrap();
        let pending = Pending::Write {
            config_id: 1,
            revision: "known".into(),
            input,
            fingerprint: "fixture".into(),
        };
        assert!(matches!(
            pending.finish(db, &resources),
            Err(("CAPTURE_BUSY", _))
        ));
    }
}
