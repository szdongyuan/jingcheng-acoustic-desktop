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

pub const CAPTURE_HIGHPASS_20HZ_COLUMN: &str = "capture_highpass_20hz_enabled";
pub const CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN: &str = "capture_highpass_cutoff_hz";
pub const DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ: f64 = 20.0;
pub const MIN_CAPTURE_HIGHPASS_CUTOFF_HZ: f64 = 5.0;
pub const MAX_CAPTURE_HIGHPASS_CUTOFF_HZ: f64 = 2000.0;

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
    normalize_config_impl(raw, hardware_channel_count, false)
}

pub(crate) fn normalize_runtime_config(
    raw: &Value,
    hardware_channel_count: Option<usize>,
) -> Result<Value, &'static str> {
    normalize_config_impl(raw, hardware_channel_count, true)
}

fn normalize_config_impl(
    raw: &Value,
    hardware_channel_count: Option<usize>,
    presentation: bool,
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
    if selected.as_array().is_some_and(Vec::is_empty) && !channels.is_empty() {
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
