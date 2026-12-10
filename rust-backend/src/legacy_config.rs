//! Offline normalization of a legacy configuration snapshot.
//!
//! The input must be a consistent database snapshot, for example the result
//! of `config_read::get_config`; this function does not query hardware or
//! validate a configuration for use in production. An invalid saved dashboard
//! layout is reported rather than silently replaced for export or recording.

use crate::legacy_channel::{
    field, float_value, json_storage_field, normalize_channel, parsed_json, peewee_float,
    peewee_integer, python_strip, python_truth,
};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

pub const CAPTURE_HIGHPASS_20HZ_COLUMN: &str = "capture_highpass_20hz_enabled";
pub const CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN: &str = "capture_highpass_cutoff_hz";
pub const DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ: f64 = 20.0;
pub const MIN_CAPTURE_HIGHPASS_CUTOFF_HZ: f64 = 5.0;
pub const MAX_CAPTURE_HIGHPASS_CUTOFF_HZ: f64 = 2000.0;

pub const MAX_SELECTED_CHANNELS: usize = 6;
pub const VIBRATION_CHANNEL_INDICES_COLUMN: &str = "vibration_channel_indices";

const INVALID_SELECTED_CHANNELS: &str = "请选择 1 至 6 个不重复的输入通道";
const INVALID_VIBRATION_CHANNELS: &str = "振动通道必须是不重复的有效通道编号";
const INVALID_PRIMARY_VIBRATION: &str = "主振动通道必须属于振动通道列表，无振动通道时必须为空";
const ACOUSTIC_CHANNEL_REQUIRED: &str = "至少保留 1 路声学通道";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRoles {
    pub vibration_channels: Vec<u16>,
    pub primary_vibration: Option<u16>,
    pub explicit_list: bool,
}

fn channel_index(value: &Value) -> Option<u16> {
    u16::try_from(value.as_u64()?).ok()
}

fn decode_channel_array(raw: &Value, invalid: &'static str) -> Result<Vec<u16>, &'static str> {
    let storage;
    let value = match raw {
        Value::Object(_) => {
            // The raw-selection API takes an individual cell, not a row.
            let row = Map::from_iter([("channels".into(), raw.clone())]);
            storage = json_storage_field(&row, "channels", Value::Null).map_err(|_| invalid)?;
            &storage
        }
        _ => raw,
    };
    let channels: Vec<u16> = match value {
        Value::String(text) => {
            let text = crate::legacy_json::normalize_integer_negative_zero(text).map_err(|_| invalid)?;
            serde_json::from_str(&text).map_err(|_| invalid)?
        }
        Value::Array(array) => array
            .iter()
            .map(|value| channel_index(value).ok_or(invalid))
            .collect::<Result<_, _>>()?,
        _ => return Err(invalid),
    };
    let mut seen = HashSet::new();
    if channels.iter().any(|&channel| !seen.insert(channel)) {
        return Err(invalid);
    }
    Ok(channels)
}

fn validate_primary(vibration: &[u16], primary: Option<u16>) -> Result<(), &'static str> {
    match primary {
        None if vibration.is_empty() => Ok(()),
        Some(index) if vibration.contains(&index) => Ok(()),
        _ => Err(INVALID_PRIMARY_VIBRATION),
    }
}

/// Decode channel roles from a saved row or frozen configuration. Validate the
/// returned roles against the selected channels separately at admission.
pub fn parse_config_channel_roles(config: &Value) -> Result<ChannelRoles, &'static str> {
    let config = config.as_object().ok_or("配置记录无效")?;
    let primary_vibration = config
        .get("vibration_view_channel_index")
        .filter(|value| !value.is_null())
        .map(|value| channel_index(value).ok_or("主振动通道编号无效"))
        .transpose()?;
    let explicit = config
        .get(VIBRATION_CHANNEL_INDICES_COLUMN)
        .filter(|value| !value.is_null());
    let vibration_channels = if let Some(raw) = explicit {
        let vibration = decode_channel_array(raw, INVALID_VIBRATION_CHANNELS)?;
        if vibration.len() >= MAX_SELECTED_CHANNELS {
            return Err(ACOUSTIC_CHANNEL_REQUIRED);
        }
        validate_primary(&vibration, primary_vibration)?;
        vibration
    } else {
        primary_vibration.into_iter().collect()
    };
    Ok(ChannelRoles {
        vibration_channels,
        primary_vibration,
        explicit_list: explicit.is_some(),
    })
}

/// Decode the raw selection before legacy normalization can infer dormant rows.
/// An explicitly stored empty array is different from SQL NULL or a missing column.
pub fn parse_raw_selected_channels(raw: Option<&Value>) -> Result<Option<Vec<u16>>, &'static str> {
    raw.filter(|value| !value.is_null())
        .map(|value| decode_channel_array(value, INVALID_SELECTED_CHANNELS))
        .transpose()
}

/// Validate roles for a new save, import, or capture. An unbound empty
/// selection is allowed here; bound callers must require a nonempty selection.
pub fn validate_channel_roles(
    selected: &[u16],
    vibration_channels: &[u16],
    primary_vibration: Option<u16>,
    max_hardware_channels: Option<u16>,
) -> Result<(), &'static str> {
    if selected.len() > MAX_SELECTED_CHANNELS {
        return Err(INVALID_SELECTED_CHANNELS);
    }
    if max_hardware_channels.is_some_and(|count| selected.iter().any(|&index| index >= count)) {
        return Err("选定的输入通道超出硬件通道范围");
    }
    validate_role_membership(
        selected,
        vibration_channels,
        primary_vibration,
        !selected.is_empty(),
    )
}

/// Validate a frozen selection without rejecting historical mono-vibration runs.
pub fn validate_frozen_channel_roles(
    selected: &[u16],
    roles: &ChannelRoles,
) -> Result<(), &'static str> {
    validate_role_membership(
        selected,
        &roles.vibration_channels,
        roles.primary_vibration,
        roles.explicit_list,
    )
}

fn validate_role_membership(
    selected: &[u16],
    vibration: &[u16],
    primary: Option<u16>,
    require_acoustic: bool,
) -> Result<(), &'static str> {
    let mut acoustic: HashSet<_> = selected.iter().copied().collect();
    if acoustic.len() != selected.len() {
        return Err(INVALID_SELECTED_CHANNELS);
    }
    // Removing each member checks both membership and uniqueness.
    if vibration.iter().any(|channel| !acoustic.remove(channel)) {
        return Err("振动通道必须是不重复的已选输入通道");
    }
    validate_primary(vibration, primary)?;
    if require_acoustic && acoustic.is_empty() {
        return Err(ACOUSTIC_CHANNEL_REQUIRED);
    }
    Ok(())
}

/// Project roles from an already-validated config. At admission, frozen-data,
/// and RPC boundaries call the fallible [`parse_config_channel_roles`] first.
pub fn effective_vibration_channels(config: &Value) -> Vec<u16> {
    parse_config_channel_roles(config)
        .expect("validated channel roles")
        .vibration_channels
}

/// Project the designated primary from an already-validated config. At
/// boundaries use the fallible [`parse_config_channel_roles`] instead.
pub fn primary_vibration_channel(config: &Value) -> Option<u16> {
    parse_config_channel_roles(config)
        .expect("validated channel roles")
        .primary_vibration
}

/// Read the capture toggle from a saved row or normalized configuration.
pub fn capture_highpass_20hz_enabled(config: &Value) -> bool {
    config
        .get(CAPTURE_HIGHPASS_20HZ_COLUMN)
        .is_none_or(capture_highpass_value)
}

/// Read the capture high-pass cutoff (Hz) from a saved row or normalized configuration.
pub fn capture_highpass_cutoff_hz(config: &Value) -> f64 {
    config
        .get(CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN)
        .and_then(|value| float_value(value).ok().flatten())
        .filter(|value| {
            value.is_finite()
                && (MIN_CAPTURE_HIGHPASS_CUTOFF_HZ..=MAX_CAPTURE_HIGHPASS_CUTOFF_HZ)
                    .contains(value)
        })
        .unwrap_or(DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ)
}

pub fn valid_capture_highpass_cutoff_hz(value: f64) -> bool {
    value.is_finite()
        && (MIN_CAPTURE_HIGHPASS_CUTOFF_HZ..=MAX_CAPTURE_HIGHPASS_CUTOFF_HZ).contains(&value)
}

fn capture_highpass_value(value: &Value) -> bool {
    value.is_null() || python_truth(value)
}

fn int_with_bounds(
    row: &Map<String, Value>,
    key: &str,
    default: i64,
    min: i64,
    max: i64,
) -> Result<i64, &'static str> {
    let raw = field(row, key, Value::Null)?;
    if raw.is_boolean() {
        return Ok(default);
    }
    let value = match peewee_integer(raw.clone()) {
        Ok(value) => value.as_i64().unwrap_or(default),
        // Peewee converts an out-of-i64 integral REAL/text to Python's
        // arbitrary-sized int; the legacy meter normalizer then clamps it.
        Err(_) => match float_value(&raw)? {
            Some(value) if value > max as f64 => max,
            Some(value) if value < min as f64 => min,
            _ => return Err("unsupported current-meter integer"),
        },
    };
    Ok(value.clamp(min, max))
}

fn choice(
    row: &Map<String, Value>,
    key: &str,
    default: &str,
    allowed: &[&str],
) -> Result<String, &'static str> {
    let raw = field(row, key, Value::Null)?;
    let value = python_strip(raw.as_str().unwrap_or("")).to_lowercase();
    Ok(if allowed.contains(&value.as_str()) {
        value
    } else {
        default.to_owned()
    })
}

/// Project the saved meter fields without interpreting unrelated audio or AI settings.
pub fn normalize_current_meter(row: &Map<String, Value>) -> Result<Value, &'static str> {
    let enabled = python_truth(&field(row, "current_meter_enabled", json!(false))?);
    let host = field(row, "current_meter_host", Value::Null)?;
    let host = match host {
        Value::String(text) => python_strip(&text).to_owned(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let scale = float_value(&field(row, "current_meter_scale", Value::Null)?)?
        .filter(|value| value.is_finite())
        .unwrap_or(0.001);
    let offset = float_value(&field(row, "current_meter_offset", Value::Null)?)?
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    Ok(json!({"enabled":enabled,
        "source":choice(row,"current_meter_source","modbus_tcp",&["modbus_tcp","plc"])?,
        "host":host, "port":int_with_bounds(row,"current_meter_port",502,1,65535)?,
        "unit_id":int_with_bounds(row,"current_meter_unit_id",1,0,247)?,
        "register_type":choice(row,"current_meter_register_type","input",&["holding","input"])?,
        "register_address":int_with_bounds(row,"current_meter_register_address",0,0,65535)?,
        "register_count":int_with_bounds(row,"current_meter_register_count",1,1,4)?,
        "data_type":choice(row,"current_meter_data_type","uint16",&["uint16","int16","uint32","int32","float32"])?,
        "byte_order":choice(row,"current_meter_byte_order","big",&["big","little"])?,
        "word_order":choice(row,"current_meter_word_order","big",&["big","little"])?,
        "scale":scale,"offset":offset,
        "poll_interval_ms":int_with_bounds(row,"current_meter_poll_interval_ms",200,20,60000)?,
        "timeout_ms":int_with_bounds(row,"current_meter_timeout_ms",1000,50,60000)? }))
}

/// Build the legacy `load_config` payload from one consistent snapshot.
/// `hardware_channel_count` is only needed if the old monitor-channel fallback
/// cannot be resolved from saved fields; it must come from the same trusted
/// hardware snapshot used by the caller, never an implicit device scan here.
pub fn normalize_config(
    raw: &Value,
    hardware_channel_count: Option<usize>,
) -> Result<Value, &'static str> {
    normalize_config_impl(raw, hardware_channel_count, false, true)
}

/// Export dormant channel settings without promoting them into an explicit empty selection.
pub(crate) fn normalize_package_config(
    raw: &Value,
    hardware_channel_count: Option<usize>,
) -> Result<Value, &'static str> {
    normalize_config_impl(raw, hardware_channel_count, false, false)
}

pub(crate) fn normalize_runtime_config(
    raw: &Value,
    hardware_channel_count: Option<usize>,
) -> Result<Value, &'static str> {
    normalize_config_impl(raw, hardware_channel_count, true, true)
}

fn normalize_config_impl(
    raw: &Value,
    hardware_channel_count: Option<usize>,
    presentation: bool,
    infer_explicit_empty: bool,
) -> Result<Value, &'static str> {
    let root = raw
        .as_object()
        .ok_or("configuration snapshot must be an object")?;
    let row = root
        .get("config")
        .and_then(Value::as_object)
        .ok_or("configuration row missing")?;
    let raw_channels = root
        .get("channels")
        .and_then(Value::as_array)
        .ok_or("channel rows missing")?;
    let mut channels = Vec::new();
    channels
        .try_reserve_exact(raw_channels.len())
        .map_err(|_| "cannot allocate channel snapshot")?;
    for channel in raw_channels {
        channels.push(normalize_channel(
            channel.as_object().ok_or("channel row must be an object")?,
        )?);
    }
    let mut selected = parsed_json(
        json_storage_field(row, "selected_channels", Value::Null)?,
        json!([]),
    )?;
    let preserve_explicit_selection = !infer_explicit_empty
        && row.get("selected_channels").is_some_and(|saved| !saved.is_null());
    if !preserve_explicit_selection
        && selected.as_array().is_some_and(Vec::is_empty)
        && !channels.is_empty()
    {
        let mut inferred = Vec::new();
        inferred
            .try_reserve_exact(channels.len())
            .map_err(|_| "cannot allocate selected channels")?;
        inferred.extend(
            channels
                .iter()
                .map(|channel| channel["channel_index"].clone()),
        );
        selected = Value::Array(inferred);
    }
    let selected_values = selected
        .as_array()
        .ok_or("selected channels must be an array")?;
    if selected_values
        .iter()
        .any(|value| value.as_u64().is_some_and(|value| value > i64::MAX as u64))
    {
        return Err("selected channel index exceeds supported range");
    }
    let develop = row.contains_key("fault_types_json")
        || row.contains_key("manual_judgment_buttons_visible");
    let raw_layout = if presentation {
        json_storage_field(row, "result_dashboard_layout", Value::Null).unwrap_or(Value::Null)
    } else {
        field(row, "result_dashboard_layout", Value::Null)?
    };
    let blank = raw_layout.is_null()
        || raw_layout.as_str().is_some_and(|text| python_strip(text).is_empty());
    let layout = if blank && develop {
        crate::dashboard_layout::default_develop_layout()
    } else if presentation {
        crate::dashboard_layout::normalize_presentation_layout(&raw_layout, None)
            .unwrap_or_else(|_| if develop {
                crate::dashboard_layout::default_develop_layout()
            } else {
                crate::dashboard_layout::default_layout()
            })
    } else if preserve_explicit_selection && selected_values.is_empty() {
        // Old detaches left layout slots behind. Validate the whole layout
        // before repairing references, so a malformed layout still fails export.
        let layout = crate::dashboard_layout::normalize_layout(&raw_layout, None)?;
        crate::dashboard_layout::repair_layout_for_channel_count(&layout, 0).unwrap_or(layout)
    } else {
        crate::dashboard_layout::normalize_layout(&raw_layout, Some(selected_values.len()))?
    };
    let raw_monitor = peewee_integer(field(row, "monitor_channel_index", Value::Null)?)?;
    let monitor = raw_monitor
        .as_i64()
        .filter(|value| *value >= 0)
        .or_else(|| {
            selected_values
                .iter()
                .find_map(|value| value.as_i64().filter(|value| *value >= 0))
        });
    let monitor = match monitor {
        Some(value) => Some(value),
        None => {
            if hardware_channel_count.ok_or("monitor fallback requires hardware channel count")? > 0
            {
                Some(0)
            } else {
                None
            }
        }
    };
    let gain = float_value(&field(row, "monitor_gain_db", Value::Null)?)?
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    let mut output = Map::new();
    for (key, default) in [
        ("config_id", Value::Null),
        ("config_name", Value::Null),
        ("record_duration", json!(5.0)),
        ("analysis_duration", json!(3.0)),
        ("analysis_window_offset_ms", json!(0)),
        ("plc_id", Value::Null),
        ("input_device_name", Value::Null),
        ("input_device_hostapi", Value::Null),
        ("input_device_samplerate", Value::Null),
        ("output_device_name", Value::Null),
        ("output_device_hostapi", Value::Null),
        ("output_device_samplerate", Value::Null),
        ("vibration_view_channel_index", Value::Null),
    ] {
        let value = field(row, key, default)?;
        let value = if matches!(
            key,
            "record_duration"
                | "analysis_duration"
                | "input_device_samplerate"
                | "output_device_samplerate"
        ) {
            peewee_float(value)?
        } else if matches!(
            key,
            "config_id" | "analysis_window_offset_ms" | "plc_id" | "vibration_view_channel_index"
        ) {
            peewee_integer(value)?
        } else {
            value
        };
        output.insert(key.into(), value);
    }
    for key in ["allow_incomplete_recording_analysis", "scan_triggers_test"] {
        output.insert(
            key.into(),
            Value::Bool(python_truth(&field(row, key, json!(false))?)),
        );
    }
    if let Some(value) = row.get(CAPTURE_HIGHPASS_20HZ_COLUMN) {
        output.insert(
            CAPTURE_HIGHPASS_20HZ_COLUMN.into(),
            json!(capture_highpass_value(value)),
        );
    }
    if let Some(value) = row.get(CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN) {
        if !value.is_null() {
            let cutoff = float_value(value)?
                .filter(|v| valid_capture_highpass_cutoff_hz(*v))
                .ok_or("invalid capture high-pass cutoff")?;
            output.insert(CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN.into(), json!(cutoff));
        }
    }
    if row
        .get(VIBRATION_CHANNEL_INDICES_COLUMN)
        .is_some_and(|value| !value.is_null())
    {
        let roles = parse_config_channel_roles(&root["config"])?;
        output.insert(
            VIBRATION_CHANNEL_INDICES_COLUMN.into(),
            json!(roles.vibration_channels),
        );
    }
    // Older databases have neither column. Preserve their v1 projection;
    // develop rows carry canonical JSON and a separately stored visibility
    // flag, both of which must survive package import and export.
    if row.contains_key("fault_types_json")
        || row.contains_key("manual_judgment_buttons_visible")
    {
        let names = match row.get("fault_types_json") {
            None => Vec::new(),
            Some(Value::String(raw)) => crate::fault_type_codec::decode_fault_types_json(raw)
                .map_err(|_| "invalid saved fault types")?,
            _ => return Err("saved fault types must be JSON text"),
        };
        let visible = match row.get("manual_judgment_buttons_visible") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(Value::Number(value)) if value.as_i64() == Some(0) => false,
            Some(Value::Number(value)) if value.as_i64() == Some(1) => true,
            _ => return Err("saved manual judgment visibility must be boolean"),
        };
        output.insert("fault_types".into(), json!(names));
        output.insert("manual_judgment_buttons_visible".into(), json!(visible));
    }
    let hardware = peewee_integer(field(row, "input_hardware_device_id", Value::Null)?)?;
    if !hardware.is_null() {
        output.insert("input_hardware_device_id".into(), hardware);
    }
    output.insert("selected_channels".into(), selected);
    output.insert(
        "vibration_view_channel_index".into(),
        peewee_integer(field(row, "vibration_view_channel_index", Value::Null)?)?,
    );
    output.insert("monitor_channel_index".into(), json!(monitor));
    output.insert("monitor_gain_db".into(), json!(gain));
    output.insert("current_meter".into(), normalize_current_meter(row)?);
    output.insert("result_dashboard_layout".into(), layout);
    output.insert("channels".into(), Value::Array(channels));
    Ok(Value::Object(output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_package_layout_repair_does_not_hide_invalid_layouts_or_change_other_projections() {
        let mut layout = crate::dashboard_layout::default_layout();
        layout["panels"][1]["channel"] = json!("selected_2");
        let mut raw = json!({"config":{
            "selected_channels":"[]","result_dashboard_layout":layout.to_string()
        },"channels":[{"channel_index":0},{"channel_index":1}]});
        for normalized in [
            normalize_config(&raw, Some(0)),
            normalize_runtime_config(&raw, Some(0)),
        ] {
            let normalized = normalized.unwrap();
            assert_eq!(normalized["selected_channels"], json!([0, 1]));
            assert_eq!(normalized["result_dashboard_layout"], layout);
        }
        raw["config"]["selected_channels"] = json!("[0]");
        assert_eq!(
            normalize_package_config(&raw, Some(0)),
            Err("invalid layout panel channel")
        );

        raw["config"]["selected_channels"] = json!("[]");
        let mut unknown = layout.clone();
        unknown["panels"][2]["type"] = json!("unknown");
        let mut overlapping = layout;
        overlapping["panels"][2]["column"] = overlapping["panels"][1]["column"].clone();
        for (saved_layout, error) in [
            ("{bad json".to_owned(), "invalid layout JSON"),
            (unknown.to_string(), "unknown layout panel type"),
            (overlapping.to_string(), "layout panels overlap"),
        ] {
            raw["config"]["result_dashboard_layout"] = json!(saved_layout);
            assert_eq!(normalize_package_config(&raw, Some(0)), Err(error));
        }
    }

    #[test]
    fn vibration_roles_fall_back_without_changing_legacy_snapshot_bytes() {
        let mut raw = json!({
            "config":{"selected_channels":"[7,3]","vibration_view_channel_index":3},
            "channels":[]
        });
        let legacy = ChannelRoles {
            vibration_channels: vec![3],
            primary_vibration: Some(3),
            explicit_list: false,
        };
        assert_eq!(parse_config_channel_roles(&raw["config"]), Ok(legacy.clone()));
        let normalized = normalize_config(&raw, None).unwrap();
        assert!(normalized.get(VIBRATION_CHANNEL_INDICES_COLUMN).is_none());
        assert_eq!(parse_config_channel_roles(&normalized), Ok(legacy.clone()));
        raw["config"][VIBRATION_CHANNEL_INDICES_COLUMN] = Value::Null;
        assert_eq!(parse_config_channel_roles(&raw["config"]), Ok(legacy));
        assert_eq!(
            normalize_config(&raw, None).unwrap().to_string(),
            normalized.to_string()
        );
        assert_eq!(
            parse_config_channel_roles(&json!({})),
            Ok(ChannelRoles {
                vibration_channels: vec![],
                primary_vibration: None,
                explicit_list: false,
            })
        );
    }

    #[test]
    fn explicit_vibration_roles_accept_array_text_and_blob_and_preserve_order() {
        for list in [
            json!([3, 2]),
            json!("[3,2]"),
            json!({"$sqlite_blob_base64":"WzMsMl0="}),
        ] {
            let raw = json!({"config":{
                "selected_channels":"[7,3,6,2,1,0]",
                "vibration_channel_indices":list,
                "vibration_view_channel_index":2
            },"channels":[]});
            let roles = ChannelRoles {
                vibration_channels: vec![3, 2],
                primary_vibration: Some(2),
                explicit_list: true,
            };
            assert_eq!(parse_config_channel_roles(&raw["config"]), Ok(roles.clone()));
            let normalized = normalize_config(&raw, None).unwrap();
            assert_eq!(normalized[VIBRATION_CHANNEL_INDICES_COLUMN], json!([3, 2]));
            assert_eq!(parse_config_channel_roles(&normalized), Ok(roles));
            assert_eq!(effective_vibration_channels(&normalized), vec![3, 2]);
            assert_eq!(primary_vibration_channel(&normalized), Some(2));
        }
        let raw = json!({
            "config":{"vibration_channel_indices":"[]","vibration_view_channel_index":null},
            "channels":[]
        });
        let normalized = normalize_config(&raw, Some(0)).unwrap();
        assert_eq!(normalized[VIBRATION_CHANNEL_INDICES_COLUMN], json!([]));
        assert_eq!(
            parse_config_channel_roles(&normalized),
            Ok(ChannelRoles {
                vibration_channels: vec![],
                primary_vibration: None,
                explicit_list: true,
            })
        );
    }

    #[test]
    fn explicit_vibration_roles_reject_six_or_seven_distinct_channels() {
        for vibration in [json!([0, 1, 2, 3, 4, 5]), json!([0, 1, 2, 3, 4, 5, 6])] {
            let config = json!({
                "vibration_channel_indices": vibration,
                "vibration_view_channel_index": 0,
            });
            assert_eq!(
                parse_config_channel_roles(&config),
                Err("至少保留 1 路声学通道"),
                "{config}"
            );
        }
    }

    #[test]
    fn explicit_vibration_roles_reject_bad_storage_and_inconsistent_primary() {
        for (list, primary) in [
            (json!([]), json!(0)),
            (json!([0]), Value::Null),
            (json!([0]), json!(1)),
            (json!([0]), json!("0")),
            (json!("[0,"), json!(0)),
            (json!("null"), Value::Null),
            (json!(0), json!(0)),
            (json!([0, 0]), json!(0)),
            (json!([0, 1.0]), json!(0)),
            (json!([0, "1"]), json!(0)),
            (json!([0, -1]), json!(0)),
            (json!([0, 65_536]), json!(0)),
            (json!({"$sqlite_blob_base64":"/w=="}), json!(0)),
        ] {
            let raw = json!({"config":{
                "vibration_channel_indices":list,
                "vibration_view_channel_index":primary
            },"channels":[]});
            assert!(parse_config_channel_roles(&raw["config"]).is_err(), "{raw}");
            assert!(normalize_config(&raw, Some(0)).is_err(), "{raw}");
        }
        for primary in [json!(true), json!("1"), json!(1.0), json!(-1), json!(65_536)] {
            let config = json!({"vibration_view_channel_index":primary});
            assert!(parse_config_channel_roles(&config).is_err(), "{config}");
        }
        assert_eq!(
            primary_vibration_channel(&json!({"vibration_view_channel_index":65_535})),
            Some(u16::MAX)
        );
    }

    #[test]
    fn raw_selection_distinguishes_unset_and_explicit_empty_before_inference() {
        assert_eq!(parse_raw_selected_channels(None), Ok(None));
        assert_eq!(parse_raw_selected_channels(Some(&Value::Null)), Ok(None));
        for cell in [json!([]), json!("[]"), json!({"$sqlite_blob_base64":"W10="})] {
            assert_eq!(parse_raw_selected_channels(Some(&cell)), Ok(Some(vec![])));
        }
        for cell in [
            json!([7, 3, 65_535]),
            json!("[7,3,65535]"),
            json!({"$sqlite_blob_base64":"WzcsMyw2NTUzNV0="}),
        ] {
            assert_eq!(
                parse_raw_selected_channels(Some(&cell)),
                Ok(Some(vec![7, 3, u16::MAX]))
            );
        }
        let raw = json!({"config":{"selected_channels":"[]"},"channels":[{"channel_index":3}]});
        assert_eq!(
            parse_raw_selected_channels(raw["config"].get("selected_channels")),
            Ok(Some(vec![]))
        );
        assert_eq!(normalize_config(&raw, None).unwrap()["selected_channels"], json!([3]));
    }

    #[test]
    fn raw_selection_rejects_invalid_values_instead_of_falling_back() {
        for cell in [
            json!(""), json!("[1,"), json!("null"), json!({}), json!(true), json!(0),
            json!("[1,1]"), json!([1, 1]), json!([1.0]), json!(["1"]), json!([null]),
            json!([-1]), json!([65_536]), json!({"$sqlite_blob_base64":"!"}),
            json!({"$sqlite_blob_base64":"/w=="}), json!({"$sqlite_blob_base64":"Ww=="}),
        ] {
            assert!(parse_raw_selected_channels(Some(&cell)).is_err(), "{cell}");
        }
    }

    #[test]
    fn strict_roles_validate_ordered_selection_hardware_bounds_and_acoustic_channel() {
        let selected = [7, 3, 6, 2, 1, 0];
        let vibration = [3, 6, 2, 1, 0];
        assert_eq!(
            validate_channel_roles(&selected, &vibration, Some(2), Some(8)),
            Ok(())
        );
        assert_eq!(validate_channel_roles(&selected, &[], None, None), Ok(()));
        assert_eq!(validate_channel_roles(&[], &[], None, Some(0)), Ok(()));
        assert_eq!(validate_channel_roles(&[u16::MAX], &[], None, None), Ok(()));
        assert!(validate_channel_roles(&selected, &vibration, Some(2), Some(7)).is_err());
        assert!(validate_channel_roles(&[7, 3, 6, 2, 1, 0, 4], &[], None, None).is_err());
        for all_vibration in [&selected[..], &[0][..]] {
            assert_eq!(
                validate_channel_roles(all_vibration, all_vibration, Some(0), None),
                Err("至少保留 1 路声学通道")
            );
        }
        for (selection, vibration, primary) in [
            (&[0, 0][..], &[][..], None),
            (&selected[..], &[3, 3][..], Some(3)),
            (&selected[..], &[3, 4][..], Some(3)),
            (&selected[..], &[3][..], Some(7)),
            (&selected[..], &[3][..], None),
            (&selected[..], &[][..], Some(7)),
            (&[][..], &[0][..], Some(0)),
            (&[][..], &[][..], Some(0)),
        ] {
            assert!(
                validate_channel_roles(selection, vibration, primary, None).is_err(),
                "{selection:?}, {vibration:?}, {primary:?}"
            );
        }
    }

    #[test]
    fn frozen_explicit_roles_require_an_acoustic_lane_even_with_no_selection() {
        let roles = parse_config_channel_roles(&json!({"vibration_channel_indices":[]})).unwrap();
        assert_eq!(
            validate_frozen_channel_roles(&[], &roles),
            Err("至少保留 1 路声学通道")
        );
    }

    #[test]
    fn frozen_roles_keep_legacy_mono_vibration_but_reject_corruption() {
        let legacy = parse_config_channel_roles(&json!({"vibration_view_channel_index":0})).unwrap();
        let explicit = parse_config_channel_roles(&json!({
            "vibration_channel_indices":[0], "vibration_view_channel_index":0
        }))
        .unwrap();
        assert_eq!(validate_frozen_channel_roles(&[0], &legacy), Ok(()));
        assert_eq!(validate_frozen_channel_roles(&[0, 1], &explicit), Ok(()));
        assert_eq!(
            validate_frozen_channel_roles(&[0], &explicit),
            Err("至少保留 1 路声学通道")
        );
        assert!(validate_frozen_channel_roles(&[1], &legacy).is_err());
        assert!(validate_frozen_channel_roles(&[0, 0, 1], &legacy).is_err());
        let duplicate = ChannelRoles { vibration_channels: vec![0, 0], ..explicit.clone() };
        let wrong_primary = ChannelRoles { primary_vibration: Some(1), ..explicit };
        assert!(validate_frozen_channel_roles(&[0, 1], &duplicate).is_err());
        assert!(validate_frozen_channel_roles(&[0, 1], &wrong_primary).is_err());
    }

    #[test]
    fn highpass_defaults_on_but_normalization_only_emits_present_columns() {
        let key = CAPTURE_HIGHPASS_20HZ_COLUMN;
        let mut raw = json!({"config": {}, "channels":[]});
        assert!(capture_highpass_20hz_enabled(&raw["config"]));
        assert!(normalize_config(&raw, Some(0)).unwrap().get(key).is_none());
        for (cell, enabled) in [
            (Value::Null, true),
            (json!(0), false),
            (json!(false), false),
            (json!(1), true),
            (json!(true), true),
            (json!(""), false),
            (json!("false"), true),
        ] {
            raw["config"][key] = cell.clone();
            assert_eq!(
                capture_highpass_20hz_enabled(&raw["config"]),
                enabled,
                "{cell}"
            );
            assert_eq!(
                normalize_config(&raw, Some(0)).unwrap()[key],
                enabled,
                "{cell}"
            );
        }
    }

    #[test]
    fn develop_rows_without_layout_get_the_develop_default_but_legacy_rows_do_not() {
        let old = json!({"config": {}, "channels":[]});
        let new = json!({"config": {
            "fault_types_json":"[]", "manual_judgment_buttons_visible":0
        }, "channels":[]});
        assert_eq!(normalize_config(&old, Some(0)).unwrap()["result_dashboard_layout"],
            crate::dashboard_layout::default_layout());
        assert_eq!(normalize_config(&new, Some(0)).unwrap()["result_dashboard_layout"],
            crate::dashboard_layout::default_develop_layout());
        let mut explicit_old = new.clone();
        // The SQLite TextField stores JSON text; raw objects are reserved for
        // tagged SQLite values and are not real database rows.
        explicit_old["config"]["result_dashboard_layout"] =
            json!(crate::dashboard_layout::default_layout().to_string());
        assert_eq!(normalize_config(&explicit_old, Some(0)).unwrap()["result_dashboard_layout"],
            crate::dashboard_layout::default_layout());
    }

    #[test]
    fn snapshots_match_real_legacy_loader_for_default_and_custom_channels() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/legacy_channel_reference.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let actual = normalize_config(&case["snapshot"], Some(0)).unwrap();
            let mut expected = case["expected_config"].clone();
            // Peewee remains the oracle for all pre-existing fields.
            let win_length = if case["name"] == "custom" { 2048 } else { 1024 };
            for channel in expected["channels"].as_array_mut().unwrap() {
                channel["stft_win_length"] = json!(win_length);
                channel["stft_hop"] = json!(512);
            }
            assert_eq!(actual, expected, "legacy case {}", case["name"]);
        }
    }

    #[test]
    fn monitor_fallback_and_current_meter_match_legacy_loader() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/legacy_config_reference.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let count = case["hardware_count"].as_u64().unwrap() as usize;
            assert_eq!(
                normalize_config(&case["snapshot"], Some(count)).unwrap(),
                case["expected"],
                "{}",
                case["name"]
            );
        }
        let first = &cases[0];
        assert!(normalize_config(&first["snapshot"], None).is_err());
    }
}
