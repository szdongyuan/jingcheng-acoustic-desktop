//! Atomic JSON sidecar storing per-channel acquisition table preferences and notes.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde_json::{json, Value};

const FILE_NAME: &str = "develop_channel_workbench.json";
const MAX_BYTES: usize = 256 * 1024;
const MAX_IDS: usize = 256;
const MAX_ROWS: usize = 512;

type RpcError = (&'static str, String);

fn default_document() -> Value {
    json!({
        "version": 1,
        "known_hardware_ids": [],
        "rows": []
    })
}

pub(crate) fn load(data_dir: &Path) -> Result<Value, RpcError> {
    let path = data_dir.join(FILE_NAME);
    match fs::read(&path) {
        Ok(bytes) => {
            if bytes.len() > MAX_BYTES {
                return Err(("WORKBENCH_INVALID", "通道工作台配置文件过大".into()));
            }
            let parsed: Value = serde_json::from_slice(&bytes)
                .map_err(|e| ("WORKBENCH_INVALID", format!("读取通道工作台失败：{e}")))?;
            validate(&parsed)?;
            Ok(parsed)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(default_document()),
        Err(err) => Err(("STORAGE_ERROR", format!("无法读取通道工作台：{err}"))),
    }
}

pub(crate) fn save(data_dir: &Path, payload: &Value) -> Result<Value, RpcError> {
    validate(payload)?;
    let encoded = serde_json::to_vec(payload)
        .map_err(|e| ("WORKBENCH_INVALID", format!("序列化通道工作台失败：{e}")))?;
    if encoded.len() > MAX_BYTES {
        return Err(("WORKBENCH_INVALID", "通道工作台数据超出大小限制".into()));
    }
    fs::create_dir_all(data_dir)
        .map_err(|e| ("STORAGE_ERROR", format!("无法创建配置目录：{e}")))?;
    let target = data_dir.join(FILE_NAME);
    let tmp = data_dir.join(format!("{FILE_NAME}.tmp"));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| ("STORAGE_ERROR", format!("无法写入通道工作台：{e}")))?;
        file.write_all(&encoded)
            .and_then(|()| file.sync_all())
            .map_err(|e| ("STORAGE_ERROR", format!("无法写入通道工作台：{e}")))?;
    }
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        ("STORAGE_ERROR", format!("无法保存通道工作台：{e}"))
    })?;
    Ok(payload.clone())
}

fn validate(doc: &Value) -> Result<(), RpcError> {
    let obj = doc
        .as_object()
        .ok_or(("INVALID_ARGUMENT", "通道工作台格式无效".into()))?;
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(("INVALID_ARGUMENT", "不支持的通道工作台版本".into()));
    }
    let known = obj
        .get("known_hardware_ids")
        .and_then(Value::as_array)
        .ok_or(("INVALID_ARGUMENT", "known_hardware_ids 必须为数组".into()))?;
    if known.len() > MAX_IDS || !known.iter().all(|v| v.as_str().is_some_and(|s| s.len() <= 64)) {
        return Err(("INVALID_ARGUMENT", "known_hardware_ids 无效".into()));
    }
    let rows = obj
        .get("rows")
        .and_then(Value::as_array)
        .ok_or(("INVALID_ARGUMENT", "rows 必须为数组".into()))?;
    if rows.len() > MAX_ROWS || !rows.iter().all(Value::is_object) {
        return Err(("INVALID_ARGUMENT", "通道列表数据无效".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_default_when_missing_and_roundtrips_saved_document() {
        let dir = tempfile::tempdir().unwrap();
        let initial = load(dir.path()).unwrap();
        assert_eq!(initial, default_document());

        let doc = json!({
            "version": 1,
            "known_hardware_ids": ["1"],
            "rows": [{ "id": "row-1", "name": "通道 1", "full_scale_v_peak": 2.0, "sensitivity_mv_pa": 1000.0 }]
        });
        let saved = save(dir.path(), &doc).unwrap();
        assert_eq!(saved, doc);
        assert_eq!(load(dir.path()).unwrap(), doc);
        assert!(!dir.path().join(format!("{FILE_NAME}.tmp")).exists());
    }
}
