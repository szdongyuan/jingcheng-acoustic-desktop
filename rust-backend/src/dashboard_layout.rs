//! Versioned result-dashboard layout normalization for configuration snapshots.
//!
//! Invalid layouts are reported to the caller; this function does not silently
//! replace a saved layout or write it back to the database.

use crate::legacy_config::MAX_SELECTED_CHANNELS;
use serde_json::{json, Value};
use std::collections::HashSet;

const DEFAULT_LAYOUT: &str = r#"{"version":1,"columns":3,"rows":2,"panels":[{"id":"summary","type":"result_summary","row":0,"column":0,"row_span":1,"column_span":1,"channel":"none"},{"id":"stft_acoustic","type":"stft","row":0,"column":1,"row_span":1,"column_span":1,"channel":"primary_acoustic"},{"id":"spectrum_acoustic","type":"spectrum","row":0,"column":2,"row_span":1,"column_span":1,"channel":"primary_acoustic"},{"id":"octave_acoustic","type":"octave","row":1,"column":0,"row_span":1,"column_span":1,"channel":"primary_acoustic"},{"id":"vibration_frequency","type":"vibration_frequency_stability","row":1,"column":1,"row_span":1,"column_span":1,"channel":"vibration"},{"id":"vibration_pulse","type":"vibration_pulse","row":1,"column":2,"row_span":1,"column_span":1,"channel":"vibration"}]}"#;
const DEFAULT_DEVELOP_LAYOUT: &str = r#"{"version":2,"columns":3,"rows":2,"panels":[{"id":"stft_acoustic","type":"stft","row":0,"column":0,"row_span":1,"column_span":1,"channel":"primary_acoustic"},{"id":"spectrum_acoustic","type":"spectrum","row":0,"column":1,"row_span":1,"column_span":1,"channel":"primary_acoustic"},{"id":"octave_acoustic","type":"octave","row":0,"column":2,"row_span":1,"column_span":1,"channel":"primary_acoustic"},{"id":"vibration_frequency","type":"vibration_frequency_stability","row":1,"column":0,"row_span":1,"column_span":1,"channel":"vibration"},{"id":"vibration_pulse","type":"vibration_pulse","row":1,"column":1,"row_span":1,"column_span":1,"channel":"vibration"}]}"#;
pub const MAX_PRESENTATION_ROWS: i64 = 64;
pub const MAX_PRESENTATION_BYTES: usize = 32 * 1024;

pub fn default_layout() -> Value {
    serde_json::from_str(DEFAULT_LAYOUT).expect("the built-in dashboard layout is valid JSON")
}

pub fn default_develop_layout() -> Value {
    serde_json::from_str(DEFAULT_DEVELOP_LAYOUT).expect("the develop dashboard layout is valid JSON")
}

/// Apply the format's own default and reject a layout from the other format.
pub fn normalize_layout_for_version(
    raw: &Value,
    selected_channels: Option<usize>,
    version: i64,
) -> Result<Value, &'static str> {
    if raw.is_null() || raw.as_str().is_some_and(|text| python_trim(text).is_empty()) {
        return match version {
            1 => Ok(default_layout()),
            2 => Ok(default_develop_layout()),
            _ => Err("unsupported layout version"),
        };
    }
    let layout = normalize_layout(raw, selected_channels)?;
    if layout["version"].as_i64() != Some(version) {
        return Err("layout version does not match package");
    }
    Ok(layout)
}

/// Bound the presentation before handing it to the renderer or freezing it
/// into a capture request. The legacy parser also serves compatibility reads.
pub fn normalize_presentation_layout(
    raw: &Value,
    selected_channels: Option<usize>,
) -> Result<Value, &'static str> {
    if raw.as_str().is_some_and(|text| text.len() > MAX_PRESENTATION_BYTES) {
        return Err("布局内容过大");
    }
    let layout = normalize_layout(raw, selected_channels)?;
    if layout["rows"].as_i64().is_none_or(|rows| rows > MAX_PRESENTATION_ROWS) {
        return Err("布局最多支持 64 行");
    }
    if serde_json::to_vec(&layout).map_err(|_| "布局无法编码")?.len() > MAX_PRESENTATION_BYTES {
        return Err("布局内容过大");
    }
    Ok(layout)
}

pub fn layout_for_presentation(raw: &Value) -> Value {
    normalize_presentation_layout(raw, None).unwrap_or_else(|_| default_layout())
}

fn python_trim(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
}

fn integer(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(value) => value.as_i64(),
        Value::String(value) => {
            // Python int() does not accept U+001C–U+001F even though
            // str.strip() removes them; Rust's whitespace trim matches that.
            let value = value.trim();
            let (negative, digits) = match value.as_bytes().first() {
                Some(b'-') => (true, &value[1..]),
                Some(b'+') => (false, &value[1..]),
                _ => (false, value),
            };
            let mut magnitude = 0u128;
            let mut previous_digit = false;
            for byte in digits.bytes() {
                if byte.is_ascii_digit() {
                    magnitude = magnitude
                        .checked_mul(10)?
                        .checked_add(u128::from(byte - b'0'))?;
                    previous_digit = true;
                } else if byte == b'_' && previous_digit {
                    previous_digit = false;
                } else {
                    return None;
                }
            }
            if !previous_digit {
                return None;
            }
            if negative {
                if magnitude == (i64::MAX as u128) + 1 {
                    Some(i64::MIN)
                } else {
                    i64::try_from(magnitude).ok()?.checked_neg()
                }
            } else {
                i64::try_from(magnitude).ok()
            }
        }
        _ => None,
    }
}
fn nonempty(value: Option<&Value>) -> Option<&str> {
    value?
        .as_str()
        .filter(|value| !python_trim(value).is_empty())
}

/// Return the one-based slot number for a canonical `selected_k` channel.
pub fn selected_slot_index(channel: &str) -> Option<usize> {
    const SLOTS: [&str; MAX_SELECTED_CHANNELS] = [
        "selected_1", "selected_2", "selected_3", "selected_4", "selected_5", "selected_6",
    ];
    SLOTS
        .iter()
        .position(|&slot| slot == channel)
        .map(|index| index + 1)
}

/// Return a repaired layout only if a valid saved layout references removed
/// slots. Keep the panel order and geometry, changing just those channels.
pub fn repair_layout_for_channel_count(layout: &Value, selected_count: usize) -> Option<Value> {
    let mut layout = normalize_layout(layout, None).ok()?;
    let mut changed = false;
    let panels = layout["panels"].as_array_mut().expect("normalized layout panels");
    for panel in panels {
        let channel = panel["channel"].as_str().expect("normalized panel channel");
        if selected_slot_index(channel).is_some_and(|slot| slot > selected_count) {
            let kind = panel["type"].as_str().expect("normalized panel type");
            panel["channel"] = json!(if kind.starts_with("vibration_") {
                "vibration"
            } else {
                "primary_acoustic"
            });
            changed = true;
        }
    }
    changed.then_some(layout)
}

/// Normalize the saved layout with the selected channel count. Layouts whose
/// integer fields do not fit SQLite/Rust i64 are reported as unsupported.
pub fn normalize_layout(
    raw: &Value,
    selected_channels: Option<usize>,
) -> Result<Value, &'static str> {
    if raw.is_null()
        || raw
            .as_str()
            .is_some_and(|text| python_trim(text).is_empty())
    {
        return Ok(default_layout());
    }
    let decoded;
    let parsed = match raw {
        Value::String(text) => {
            let text = crate::legacy_json::normalize_integer_negative_zero(text)?;
            decoded = serde_json::from_str::<Value>(&text).map_err(|_| "invalid layout JSON")?;
            &decoded
        }
        Value::Object(_) => raw,
        _ => return Err("layout must be an object"),
    };
    let root = parsed.as_object().ok_or("layout must be an object")?;
    let version = integer(root.get("version")).ok_or("invalid layout version")?;
    let columns = integer(root.get("columns")).ok_or("invalid layout columns")?;
    let rows = integer(root.get("rows")).ok_or("invalid layout rows")?;
    if !matches!(version, 1 | 2) || !(1..=3).contains(&columns) || rows < 1 {
        return Err("invalid layout grid");
    }
    let panels = root
        .get("panels")
        .and_then(Value::as_array)
        .ok_or("layout panels must be an array")?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(panels.len())
        .map_err(|_| "cannot allocate layout panels")?;
    let mut ids = HashSet::new();
    ids.try_reserve(panels.len())
        .map_err(|_| "cannot allocate layout identifiers")?;
    let mut occupied: [Vec<(i64, i64)>; 3] = std::array::from_fn(|_| Vec::new());
    let mut summaries = 0usize;
    for panel in panels {
        let panel = panel.as_object().ok_or("layout panel must be an object")?;
        let id = nonempty(panel.get("id")).ok_or("layout panel ID is empty")?;
        let kind = nonempty(panel.get("type")).ok_or("layout panel type is empty")?;
        let channel = nonempty(panel.get("channel")).ok_or("layout panel channel is empty")?;
        if !ids.insert(id) {
            return Err("duplicate layout panel ID");
        }
        let row = integer(panel.get("row")).ok_or("invalid panel row")?;
        let column = integer(panel.get("column")).ok_or("invalid panel column")?;
        let row_span = integer(panel.get("row_span")).ok_or("invalid panel row span")?;
        let column_span = integer(panel.get("column_span")).ok_or("invalid panel column span")?;
        let row_end = row.checked_add(row_span).ok_or("panel row overflow")?;
        let column_end = column
            .checked_add(column_span)
            .ok_or("panel column overflow")?;
        if row < 0
            || column < 0
            || row_span < 1
            || column_span < 1
            || row_end > rows
            || column_end > columns
        {
            return Err("layout panel out of bounds");
        }
        let selected_slot = selected_slot_index(channel);
        let allowed = match kind {
            "result_summary" if version == 1 => {
                summaries += 1;
                channel == "none"
            }
            "stft" | "spectrum" | "octave" | "spl" | "loudness" => {
                channel == "primary_acoustic" || selected_slot.is_some()
            }
            "vibration_stft"
            | "vibration_spectrum"
            | "vibration_octave"
            | "vibration_frequency_stability"
            | "vibration_pulse" => channel == "vibration" || selected_slot.is_some(),
            _ => return Err("unknown layout panel type"),
        };
        if !allowed
            || selected_slot.is_some_and(|slot| selected_channels.is_some_and(|count| count < slot))
        {
            return Err("invalid layout panel channel");
        }
        for index in column..column_end {
            let intervals = &mut occupied[index as usize];
            intervals
                .try_reserve(1)
                .map_err(|_| "cannot allocate layout occupancy")?;
            intervals.push((row, row_end));
        }
        output.push(json!({"id":id,"type":kind,"row":row,"column":column,
            "row_span":row_span,"column_span":column_span,"channel":channel}));
    }
    if version == 1 && summaries != 1 {
        return Err("layout requires exactly one summary");
    }
    for intervals in &mut occupied {
        intervals.sort_unstable();
        if intervals.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err("layout panels overlap");
        }
    }
    Ok(json!({"version":version,"columns":columns,"rows":rows,"panels":output}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn six_slot_layout(version: i64) -> Value {
        let mut panels = Vec::new();
        if version == 1 {
            panels.push(json!({"id":"summary","type":"result_summary","channel":"none",
                "row":0,"column":0,"row_span":1,"column_span":3}));
        }
        for slot in 1..=6 {
            for (kind, column, column_span) in [("stft", 0, 2), ("vibration_stft", 2, 1)] {
                panels.push(json!({"id":format!("{kind}-{slot}"),"type":kind,"channel":format!("selected_{slot}"),
                    "row":slot * 2,"column":column,"row_span":2,"column_span":column_span}));
            }
        }
        json!({"version":version,"columns":3,"rows":14,"panels":panels})
    }

    #[test]
    fn selected_slots_are_one_based_and_require_canonical_names() {
        for slot in 1..=6 {
            assert_eq!(selected_slot_index(&format!("selected_{slot}")), Some(slot));
        }
        for channel in [
            "primary_acoustic", "vibration", "none", "selected_0", "selected_7",
            "selected_01", "selected_+1", "selected_6 ", "selected_", "selected_１２",
        ] {
            assert_eq!(selected_slot_index(channel), None, "{channel}");
        }
    }

    #[test]
    fn both_layout_versions_validate_all_six_slots_for_acoustic_and_vibration_panels() {
        for version in [1, 2] {
            let layout = six_slot_layout(version);
            for count in [Some(6), None] {
                assert_eq!(normalize_layout_for_version(&layout, count, version), Ok(layout.clone()));
            }
            let panels = layout["panels"].as_array().unwrap();
            for panel in panels.iter().filter(|p| p["channel"] != "none") {
                let channel = panel["channel"].as_str().unwrap();
                let slot = channel.strip_prefix("selected_").unwrap().parse::<usize>().unwrap();
                let mut isolated = layout.clone();
                isolated["panels"] = json!(panels.iter()
                    .filter(|p| *p == panel || p["type"] == "result_summary")
                    .collect::<Vec<_>>());
                assert!(normalize_layout_for_version(&isolated, Some(slot), version).is_ok(), "{isolated}");
                assert_eq!(
                    normalize_layout_for_version(&isolated, Some(slot - 1), version),
                    Err("invalid layout panel channel")
                );
                if slot > 4 {
                    assert!(normalize_layout_for_version(&isolated, Some(4), version).is_err());
                }
            }
            let mut invalid = layout.clone();
            invalid["panels"][1]["channel"] = json!("selected_7");
            assert!(normalize_layout_for_version(&invalid, None, version).is_err());
        }
    }

    #[test]
    fn shrinking_and_unbinding_repair_only_missing_slots_and_keep_panel_geometry() {
        for version in [1, 2] {
            let layout = six_slot_layout(version);
            assert_eq!(repair_layout_for_channel_count(&layout, 6), None);
            for count in [4, 0] {
                let mut expected = layout.clone();
                for panel in expected["panels"].as_array_mut().unwrap() {
                    let channel = panel["channel"].as_str().unwrap();
                    let slot = channel.strip_prefix("selected_").map(|slot| slot.parse::<usize>().unwrap());
                    if slot.is_some_and(|slot| slot > count) {
                        panel["channel"] = if panel["type"] == "vibration_stft" {
                            json!("vibration")
                        } else {
                            json!("primary_acoustic")
                        };
                    }
                }
                let repaired = repair_layout_for_channel_count(&layout, count).unwrap();
                assert_eq!(repaired, expected);
                assert_eq!(
                    normalize_layout_for_version(&repaired, Some(count), version),
                    Ok(expected)
                );
                assert_eq!(repair_layout_for_channel_count(&repaired, count), None);
            }
            assert_eq!(
                repair_layout_for_channel_count(&json!(layout.to_string()), 4),
                repair_layout_for_channel_count(&layout, 4)
            );
        }
        assert_eq!(repair_layout_for_channel_count(&json!("not a layout"), 0), None);
    }

    #[test]
    fn layouts_match_legacy_normalization_and_rejections() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/dashboard_layout_reference.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let count = case["selected_count"].as_u64().unwrap() as usize;
            let result = normalize_layout(&case["raw"], Some(count));
            if case.get("error").is_some() {
                assert!(result.is_err(), "{}", case["name"]);
            } else {
                assert_eq!(result.unwrap(), case["expected"], "{}", case["name"]);
            }
        }
    }

    #[test]
    fn develop_layout_matches_original_defaults_custom_panels_and_rejections() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/develop_dashboard_layout_reference.json"
        )).unwrap();
        for case in cases.as_array().unwrap() {
            let count = case["selected_count"].as_u64().unwrap() as usize;
            let result = normalize_layout_for_version(&case["raw"], Some(count), 2);
            if case.get("error").is_some() {
                assert!(result.is_err(), "{}", case["name"]);
            } else {
                assert_eq!(result.unwrap(), case["expected"], "{}", case["name"]);
            }
        }
    }

    #[test]
    fn legacy_default_and_summary_rules_remain_version_one() {
        let legacy = default_layout();
        assert_eq!(normalize_layout(&Value::Null, Some(0)).unwrap(), legacy);
        assert_eq!(normalize_layout_for_version(&Value::Null, Some(0), 1).unwrap(), legacy);
        assert!(normalize_layout_for_version(&default_develop_layout(), None, 1).is_err());
        let mut no_summary = legacy.clone();
        no_summary["panels"].as_array_mut().unwrap().remove(0);
        assert!(normalize_layout(&no_summary, None).is_err());
        assert!(normalize_layout_for_version(&legacy, None, 2).is_err());
    }

    #[test]
    fn legacy_json_integer_negative_zero_is_an_integer_not_a_float() {
        let raw = r#"{"version":1,"columns":1,"rows":1,"panels":[{"id":"s","type":"result_summary","row":-0,"column":0,"row_span":1,"column_span":1,"channel":"none"}]}"#;
        assert_eq!(
            normalize_layout(&Value::String(raw.into()), Some(0)).unwrap()["panels"][0]["row"],
            0
        );
        let float = raw.replace("\"row\":-0", "\"row\":-0.0");
        assert!(normalize_layout(&Value::String(float), Some(0)).is_err());
    }
}
