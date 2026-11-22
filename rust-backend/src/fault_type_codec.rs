//! Develop fault-name normalization and canonical SQLite JSON.
//!
//! Configuration packages and the fault editor must share these rules.

use std::collections::BTreeSet;

const MAX_FAULT_TYPES: usize = 32;
const MAX_NAME_BYTES: usize = 128;
const MAX_CONFIG_BYTES: usize = 4096;

pub fn normalize_name(value: &str) -> Result<&str, String> {
    if value
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        return Err("故障名称包含控制字符或分行符".into());
    }
    let value = value.trim();
    if value.is_empty() || value.contains(',') || value.len() > MAX_NAME_BYTES {
        return Err("故障名称须为 1 至 128 个 UTF-8 字节，且不能含半角逗号".into());
    }
    Ok(value)
}

pub fn encode_names(names: &[String]) -> Result<String, String> {
    serde_json::to_string(names).map_err(|error| error.to_string())
}

pub fn normalize_fault_types(names: &[String]) -> Result<Vec<String>, String> {
    if names.len() > MAX_FAULT_TYPES {
        return Err("每个配置最多选择 32 个故障类型".into());
    }
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    normalized
        .try_reserve_exact(names.len())
        .map_err(|_| "无法分配故障类型列表".to_owned())?;
    for name in names {
        let name = normalize_name(name)?;
        if !seen.insert(name) {
            return Err(format!("故障类型重复：{name}"));
        }
        normalized.push(name.to_owned());
    }
    if encode_names(&normalized)?.len() > MAX_CONFIG_BYTES {
        return Err("故障类型列表超过 4096 字节".into());
    }
    Ok(normalized)
}

pub fn normalize_json_fault_types(value: &serde_json::Value) -> Result<Vec<String>, String> {
    let entries = value
        .as_array()
        .filter(|entries| entries.len() <= MAX_FAULT_TYPES)
        .ok_or_else(|| "故障类型必须是最多 32 个名称的数组".to_owned())?;
    let mut names = Vec::new();
    names.try_reserve_exact(entries.len())
        .map_err(|_| "无法分配故障类型列表".to_owned())?;
    for entry in entries {
        let name = entry.as_str().ok_or("故障类型必须是文本")?;
        names.push(normalize_name(name)?.to_owned());
    }
    normalize_fault_types(&names)
}

pub fn decode_fault_types_json(raw: &str) -> Result<Vec<String>, String> {
    if raw.len() > MAX_CONFIG_BYTES {
        return Err("故障类型列表超过 4096 字节".into());
    }
    let names: Vec<String> = serde_json::from_str(raw)
        .map_err(|error| format!("故障类型列表不是有效 JSON：{error}"))?;
    let normalized = normalize_fault_types(&names)?;
    if encode_names(&normalized)? != raw {
        return Err("故障类型列表不是规范 JSON".into());
    }
    Ok(normalized)
}
