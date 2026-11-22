use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config_channel_metrics::{self, MetricsPatch};
use crate::database;
use crate::runtime_resources::{RuntimeResources, Work};

type Error = (&'static str, String);

pub(crate) enum Pending {
    Read(Value),
    Write {
        config_id: i64,
        channel_index: u16,
        revision: String,
        patch: MetricsPatch,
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
        .filter(|id| !id.starts_with('0') && id.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|&id| id > 0)
        .ok_or(("INVALID_ARGUMENT", "配置 ID 无效".into()))?;
    match method {
        "config.channel_metrics_status" => {
            let snapshot = {
                let _lease = resources.begin(Work::DatabaseRead)?;
                let db = database::open_device_settings(db_path, true).map_err(database_error)?;
                config_channel_metrics::load_snapshot(&db, config_id)?
            };
            // Snapshot projection can yield to recording after the SQLite
            // data and its revision have been captured.
            let status = config_channel_metrics::project_status(snapshot, config_id, || {
                ensure_capture_idle(resources)
            })?;
            ensure_capture_idle(resources)?;
            Ok(Pending::Read(json!(status)))
        }
        "config.update_channel_metrics" => {
            ensure_capture_idle(resources)?;
            let channel_index = params["channel_index"]
                .as_u64()
                .and_then(|index| u16::try_from(index).ok())
                .ok_or(("INVALID_ARGUMENT", "物理通道无效".into()))?;
            let revision = params["revision"]
                .as_str()
                .filter(|revision| !revision.is_empty())
                .ok_or(("INVALID_ARGUMENT", "声学参数版本无效，请重新读取".into()))?
                .to_owned();
            let patch = config_channel_metrics::prepare_patch(params["settings"].take())?;
            Ok(Pending::Write {
                config_id,
                channel_index,
                revision,
                patch,
            })
        }
        _ => Err(("METHOD_NOT_FOUND", "未知的声学参数操作".into())),
    }
}

impl Pending {
    pub(crate) fn finish(
        self,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        match self {
            Self::Read(value) => {
                ensure_capture_idle(resources)?;
                Ok(value)
            }
            Self::Write {
                config_id,
                channel_index,
                revision,
                patch,
            } => {
                let _lease = resources.begin(Work::Storage)?;
                let mut db =
                    database::open_device_settings(db_path, false).map_err(database_error)?;
                Ok(json!(config_channel_metrics::update(
                    &mut db,
                    config_id,
                    channel_index,
                    &revision,
                    patch
                )?))
            }
        }
    }
}

fn database_error(message: String) -> Error {
    ("DATABASE_ERROR", message)
}

fn ensure_capture_idle(resources: &RuntimeResources) -> Result<(), Error> {
    if resources.capture_active() {
        return Err((
            "CAPTURE_BUSY",
            "录音正在占用设备和存储，请在录音保存后重试".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_edits_do_not_access_database_while_recording_owns_resources() {
        let resources = Arc::new(RuntimeResources::default());
        let db = Path::new("unused-config-channel-metrics.db");
        let request = json!({
            "config_id":"1", "channel_index":3, "revision":"observed", "settings":{"fft_nfft":4096},
        });
        let pending = prepare(
            "config.update_channel_metrics",
            request.clone(),
            db,
            &resources,
        )
        .unwrap();
        let _record = resources.begin(Work::Capture).unwrap();
        assert!(matches!(
            prepare(
                "config.channel_metrics_status",
                json!({"config_id":"1"}),
                db,
                &resources
            ),
            Err(("CAPTURE_BUSY", _))
        ));
        assert!(matches!(
            prepare("config.update_channel_metrics", request, db, &resources),
            Err(("CAPTURE_BUSY", _))
        ));
        assert!(matches!(
            pending.finish(db, &resources),
            Err(("CAPTURE_BUSY", _))
        ));
    }
}
