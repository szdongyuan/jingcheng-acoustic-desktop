//! Verify native endpoints off the dispatcher and save only under the
//! existing session and storage admission gates.

use std::path::Path;
use std::sync::Arc;

use jingchen_backend::audio_output::{OutputEndpoint, OutputHost};
use jingchen_backend::playback_output::verify_output;
use serde::Deserialize;
use serde_json::Value;

use crate::runtime_resources::{RuntimeResources, Work};
use crate::{auth, config_output};

type Error = (&'static str, String);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputChoice {
    host: OutputHost,
    device_id: String,
    sample_rate: u32,
}

pub(crate) enum Pending {
    Read(Value),
    Save {
        params: Value,
        endpoint: Option<OutputEndpoint>,
        fingerprint: String,
    },
}

pub(crate) fn prepare(
    method: &str,
    params: Value,
    path: &Path,
    resources: &Arc<RuntimeResources>,
) -> Result<Pending, Error> {
    let fingerprint =
        auth::device_binding_fingerprint().map_err(|detail| ("AUTH_DEVICE_ERROR", detail))?;
    match method {
        "config.output_status" => {
            let _lease = resources.begin(Work::DatabaseRead)?;
            Ok(Pending::Read(config_output::status(
                path,
                &params,
                &fingerprint,
            )?))
        }
        "config.update_output" => {
            params["config_id"]
                .as_str()
                .filter(|text| {
                    text.parse::<i64>()
                        .is_ok_and(|id| id > 0 && id.to_string() == *text)
                })
                .ok_or(("INVALID_ARGUMENT", "配置 ID 无效".into()))?;
            params["revision"]
                .as_str()
                .filter(|text| text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or(("INVALID_ARGUMENT", "音频输出设置版本无效".into()))?;
            let output = params
                .get("output")
                .ok_or(("INVALID_ARGUMENT", "请选择系统默认或指定输出设备".into()))?;
            let endpoint = if output.is_null() {
                None
            } else {
                let choice: OutputChoice = serde_json::from_value(output.clone())
                    .map_err(|_| ("INVALID_ARGUMENT", "指定输出设备或格式无效".into()))?;
                if choice.device_id.trim().is_empty()
                    || choice.device_id.len() > 4096
                    || choice.device_id.contains('\0')
                    || choice.sample_rate == 0
                {
                    return Err(("INVALID_ARGUMENT", "指定输出设备或格式无效".into()));
                }
                let _lease = resources.begin(Work::DeviceScan)?;
                Some(
                    verify_output(choice.host, &choice.device_id, choice.sample_rate)
                        .map_err(|detail| ("OUTPUT_DEVICE_ERROR", detail))?,
                )
            };
            Ok(Pending::Save {
                params,
                endpoint,
                fingerprint,
            })
        }
        _ => Err(("METHOD_NOT_FOUND", "未知的音频输出操作".into())),
    }
}

impl Pending {
    pub(crate) fn finish(
        self,
        path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        match self {
            Self::Read(status) => Ok(status),
            Self::Save {
                params,
                endpoint,
                fingerprint,
            } => {
                let _lease = resources.begin(Work::Storage)?;
                config_output::apply(path, &params, &fingerprint, endpoint)
            }
        }
    }
}
