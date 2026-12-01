//! Normalize one legacy SQLite channel row like `ConfigService.load_config`.
//!
//! This only translates stored fields for offline snapshots. It does not
//! validate a complete configuration, resolve a device, inspect golden files,
//! or authorize a test. Unknown SQLite blobs/invalid text are rejected rather
//! than silently converted into a different configuration.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Map, Number, Value};

use crate::steady_segment::{self, CONFIG_COLUMN, CONFIG_KEY};

pub const VALID_STFT_WIN_LENGTHS: [usize; 5] = [256, 512, 1024, 2048, 4096];
pub const DEFAULT_STFT_WIN_LENGTH: usize = 1024;
pub const MIN_STFT_HOP: usize = 64;
pub const DEFAULT_SPL_TIME_CONSTANT: f64 = 0.035;

pub fn derive_stft_win_hop(nfft: Option<u64>, overlap: Option<f64>) -> (usize, usize) {
    let size = legacy_stft_size(nfft);
    (size, hop_from_overlap(size, overlap))
}

fn legacy_stft_size(nfft: Option<u64>) -> usize {
    if nfft == Some(8192) {
        return 4096;
    }
    nfft.and_then(|size| usize::try_from(size).ok())
        .filter(|size| VALID_STFT_WIN_LENGTHS.contains(size))
        .unwrap_or(DEFAULT_STFT_WIN_LENGTH)
}

fn hop_from_overlap(size: usize, overlap: Option<f64>) -> usize {
    let overlap = overlap
        .filter(|value| (0.0..1.0).contains(value))
        .unwrap_or(0.5);
    ((size as f64 * (1.0 - overlap)).round() as usize).clamp(MIN_STFT_HOP, size)
}

/// Resolve the canonical STFT geometry without changing compatibility fields.
pub fn resolve_stft_win_hop(row: &Map<String, Value>) -> (usize, usize) {
    let integer = |key| {
        row.get(key)?
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
    };
    let overlap = row
        .get("stft_overlap")
        .and_then(|value| float_value(value).ok().flatten());
    let size = integer("stft_win_length")
        .filter(|size| VALID_STFT_WIN_LENGTHS.contains(size))
        .unwrap_or_else(|| legacy_stft_size(row.get("stft_nfft").and_then(Value::as_u64)));
    let hop = integer("stft_hop")
        .filter(|hop| (MIN_STFT_HOP..=size).contains(hop))
        .unwrap_or_else(|| hop_from_overlap(size, overlap));
    (size, hop)
}

fn unwrap_sqlite(value: &Value) -> Result<Value, &'static str> {
    if let Some(object) = value.as_object() {
        if object.len() == 1 {
            if let Some(text) = object.get("$sqlite_integer").and_then(Value::as_str) {
                return text
                    .parse::<i64>()
                    .map(Value::from)
                    .map_err(|_| "invalid SQLite integer");
            }
        }
        return Err("unsupported SQLite value in channel configuration");
    }
    Ok(value.clone())
}

pub(crate) fn field(
    row: &Map<String, Value>,
    key: &str,
    default: Value,
) -> Result<Value, &'static str> {
    match row.get(key) {
        Some(value) => unwrap_sqlite(value),
        None => Ok(default),
    }
}

fn decode_json_blob(bytes: &[u8]) -> Result<String, &'static str> {
    // Peewee TextField decodes SQLite BLOB bytes as UTF-8 before json.loads.
    // Do not strip a UTF-8 BOM: Python's string JSON parser rejects that BOM.
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| "invalid UTF-8 JSON blob")
}

/// TextField rows can contain SQLite BLOBs; Peewee decodes them as UTF-8.
/// Other field types still use `field`.
pub(crate) fn json_storage_field(
    row: &Map<String, Value>,
    key: &str,
    default: Value,
) -> Result<Value, &'static str> {
    if let Some(object) = row.get(key).and_then(Value::as_object) {
        if object.len() == 1 {
            if let Some(encoded) = object.get("$sqlite_blob_base64").and_then(Value::as_str) {
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|_| "invalid SQLite JSON blob encoding")?;
                return Ok(Value::String(decode_json_blob(&bytes)?));
            }
        }
    }
    field(row, key, default)
}

/// Read the optional steady config without the legacy JSON fallback rules.
pub fn steady_segment_config_from_row(
    row: &Map<String, Value>,
    loudness_unit: Option<&Value>,
) -> Result<Option<Value>, String> {
    let cell = json_storage_field(row, CONFIG_COLUMN, Value::Null)
        .map_err(|error| format!("{CONFIG_COLUMN}: {error}"))?;
    if cell.is_null() {
        return Ok(None);
    }
    let text = cell
        .as_str()
        .ok_or("steady_segment_config_json must be JSON text")?;
    let unit = steady_segment::channel_loudness_unit(loudness_unit)?;
    steady_segment::parse_stored_config(text, unit).map(|(raw, _)| Some(raw))
}

pub(crate) fn python_truth(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

pub(crate) fn python_strip(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
}

// Peewee's FloatField converts valid numeric values before ConfigService sees
// them. SQLite numeric affinity normally already provides a number, while a
// nonnumeric legacy TEXT value is kept as text by Peewee.
fn python_numeric_text(text: &str) -> Result<Option<String>, &'static str> {
    let text = text.trim();
    if text.chars().any(|ch| !ch.is_ascii() && ch.is_numeric()) {
        return Err("unsupported non-ASCII numeric text");
    }
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'_'
            && (index == 0
                || index + 1 == bytes.len()
                || !bytes[index - 1].is_ascii_digit()
                || !bytes[index + 1].is_ascii_digit())
        {
            return Ok(None);
        }
    }
    Ok(Some(text.replace('_', "")))
}

/// Parse a stored numeric value using the legacy Peewee conversion rules.
pub fn float_value(value: &Value) -> Result<Option<f64>, &'static str> {
    match value {
        Value::Number(value) => Ok(value.as_f64()),
        Value::String(text) => {
            Ok(python_numeric_text(text)?.and_then(|text| text.parse::<f64>().ok()))
        }
        _ => Ok(None),
    }
}

pub(crate) fn peewee_float(value: Value) -> Result<Value, &'static str> {
    match float_value(&value)? {
        Some(number) => Number::from_f64(number)
            .map(Value::Number)
            .ok_or("non-finite channel value cannot be serialized"),
        None => Ok(value),
    }
}

fn finite_float(value: Value, default: f64) -> Result<Value, &'static str> {
    Ok(float_value(&value)?
        .and_then(Number::from_f64)
        .map(Value::Number)
        .unwrap_or_else(|| json!(default)))
}

pub(crate) fn peewee_integer(value: Value) -> Result<Value, &'static str> {
    match &value {
        Value::Number(number) if number.as_i64().is_some() => Ok(value),
        Value::Number(number) => {
            let number = number.as_f64().ok_or("invalid integer field")?;
            if !number.is_finite() || number < i64::MIN as f64 || number >= -(i64::MIN as f64) {
                return Err("integer field exceeds supported range");
            }
            Ok(Value::from(number.trunc() as i64))
        }
        Value::String(text) => {
            let Some(cleaned) = python_numeric_text(text)? else {
                return Ok(value);
            };
            let digits = cleaned
                .strip_prefix('+')
                .or_else(|| cleaned.strip_prefix('-'))
                .unwrap_or(&cleaned);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Ok(value);
            }
            cleaned
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| "integer field exceeds supported range")
        }
        _ => Ok(value),
    }
}

// Python's JSON decoder accepts unpaired Unicode surrogate escapes and nesting
// beyond serde_json's recursion limit. Neither can be represented safely by
// serde_json::Value. When serde rejects input, distinguish these valid inputs
// from malformed JSON before deciding whether the legacy default applies.
// This syntax check is iterative so deeply nested, untrusted saved data cannot
// consume the native call stack. It does not allocate decoded strings or values.
#[derive(Clone, Copy)]
enum JsonSyntaxState {
    RootValue,
    RootEnd,
    ArrayFirst,
    ArrayValue,
    ArrayEnd,
    ObjectFirst,
    ObjectKey,
    ObjectColon,
    ObjectValue,
    ObjectEnd,
}

fn consume_json_string(bytes: &[u8], index: &mut usize) -> bool {
    if bytes.get(*index) != Some(&b'"') {
        return false;
    }
    *index += 1;
    while let Some(&byte) = bytes.get(*index) {
        *index += 1;
        match byte {
            b'"' => return true,
            b'\\' => {
                let Some(&escape) = bytes.get(*index) else {
                    return false;
                };
                *index += 1;
                match escape {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                    b'u' => {
                        let Some(digits) = bytes.get(*index..index.saturating_add(4)) else {
                            return false;
                        };
                        if !digits.iter().all(u8::is_ascii_hexdigit) {
                            return false;
                        }
                        *index += 4;
                    }
                    _ => return false,
                }
            }
            0..=0x1f => return false,
            _ => {}
        }
    }
    false
}

fn consume_json_number(bytes: &[u8], index: &mut usize) -> bool {
    if bytes.get(*index) == Some(&b'-') {
        *index += 1;
    }
    match bytes.get(*index) {
        Some(b'0') => *index += 1,
        Some(b'1'..=b'9') => {
            *index += 1;
            while bytes.get(*index).is_some_and(u8::is_ascii_digit) {
                *index += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(*index) == Some(&b'.') {
        *index += 1;
        let start = *index;
        while bytes.get(*index).is_some_and(u8::is_ascii_digit) {
            *index += 1;
        }
        if *index == start {
            return false;
        }
    }
    if matches!(bytes.get(*index), Some(b'e' | b'E')) {
        *index += 1;
        if matches!(bytes.get(*index), Some(b'+' | b'-')) {
            *index += 1;
        }
        let start = *index;
        while bytes.get(*index).is_some_and(u8::is_ascii_digit) {
            *index += 1;
        }
        if *index == start {
            return false;
        }
    }
    true
}

fn python_json_has_expected_shape(text: &str, default: &Value) -> Result<bool, &'static str> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while bytes
        .get(index)
        .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
    {
        index += 1;
    }
    if !matches!(
        (bytes.get(index), default),
        (Some(b'['), Value::Array(_)) | (Some(b'{'), Value::Object(_))
    ) {
        return Ok(false);
    }
    let mut stack = Vec::new();
    stack
        .try_reserve(1)
        .map_err(|_| "cannot inspect legacy JSON nesting")?;
    stack.push(JsonSyntaxState::RootValue);
    while let Some(state) = stack.last().copied() {
        while bytes
            .get(index)
            .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
        {
            index += 1;
        }
        match state {
            JsonSyntaxState::RootEnd => return Ok(index == bytes.len()),
            JsonSyntaxState::ArrayFirst if bytes.get(index) == Some(&b']') => {
                index += 1;
                stack.pop();
            }
            JsonSyntaxState::ObjectFirst if bytes.get(index) == Some(&b'}') => {
                index += 1;
                stack.pop();
            }
            JsonSyntaxState::ObjectFirst | JsonSyntaxState::ObjectKey => {
                if !consume_json_string(bytes, &mut index) {
                    return Ok(false);
                }
                *stack.last_mut().unwrap() = JsonSyntaxState::ObjectColon;
            }
            JsonSyntaxState::ObjectColon => {
                if bytes.get(index) != Some(&b':') {
                    return Ok(false);
                }
                index += 1;
                *stack.last_mut().unwrap() = JsonSyntaxState::ObjectValue;
            }
            JsonSyntaxState::ArrayEnd | JsonSyntaxState::ObjectEnd => {
                let (end, next) = match state {
                    JsonSyntaxState::ArrayEnd => (b']', JsonSyntaxState::ArrayValue),
                    _ => (b'}', JsonSyntaxState::ObjectKey),
                };
                match bytes.get(index) {
                    Some(&byte) if byte == end => {
                        index += 1;
                        stack.pop();
                    }
                    Some(b',') => {
                        index += 1;
                        *stack.last_mut().unwrap() = next;
                    }
                    _ => return Ok(false),
                }
            }
            JsonSyntaxState::RootValue
            | JsonSyntaxState::ArrayFirst
            | JsonSyntaxState::ArrayValue
            | JsonSyntaxState::ObjectValue => {
                *stack.last_mut().unwrap() = match state {
                    JsonSyntaxState::RootValue => JsonSyntaxState::RootEnd,
                    JsonSyntaxState::ObjectValue => JsonSyntaxState::ObjectEnd,
                    _ => JsonSyntaxState::ArrayEnd,
                };
                match bytes.get(index) {
                    Some(b'[' | b'{') => {
                        let next = if bytes[index] == b'[' {
                            JsonSyntaxState::ArrayFirst
                        } else {
                            JsonSyntaxState::ObjectFirst
                        };
                        index += 1;
                        stack
                            .try_reserve(1)
                            .map_err(|_| "cannot inspect legacy JSON nesting")?;
                        stack.push(next);
                    }
                    Some(b'"') => {
                        if !consume_json_string(bytes, &mut index) {
                            return Ok(false);
                        }
                    }
                    Some(_) => {
                        let constant = [
                            b"true".as_slice(),
                            b"false".as_slice(),
                            b"null".as_slice(),
                            b"NaN".as_slice(),
                            b"Infinity".as_slice(),
                            b"-Infinity".as_slice(),
                        ]
                        .into_iter()
                        .find(|constant| bytes[index..].starts_with(constant));
                        if let Some(constant) = constant {
                            index += constant.len();
                        } else if !consume_json_number(bytes, &mut index) {
                            return Ok(false);
                        }
                    }
                    None => return Ok(false),
                }
            }
        }
    }
    Ok(false)
}

// Python json.loads accepts non-finite constants and arbitrary integers.
// serde_json cannot represent some of them without changing their value. Scan
// outside strings, substitute only potentially lossy numbers for a syntax
// check, and reject valid expected-shape JSON instead of silently emptying or
// rounding analysis/AI configuration. Malformed JSON still gets the legacy
// empty default.
pub(crate) fn parsed_json(value: Value, default: Value) -> Result<Value, &'static str> {
    let Some(text) = value.as_str() else {
        return Ok(default);
    };
    let text = crate::legacy_json::normalize_integer_negative_zero(text)?;
    let bytes = text.as_bytes();
    let mut normalized = Vec::new();
    normalized
        .try_reserve_exact(bytes.len())
        .map_err(|_| "cannot inspect channel JSON")?;
    let (mut index, mut quoted, mut escaped, mut lossy) = (0, false, false, false);
    while index < bytes.len() {
        let byte = bytes[index];
        if quoted {
            normalized.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            quoted = true;
            normalized.push(byte);
            index += 1;
            continue;
        }
        let constant = [
            b"-Infinity".as_slice(),
            b"Infinity".as_slice(),
            b"NaN".as_slice(),
        ]
        .into_iter()
        .find(|candidate| bytes[index..].starts_with(candidate));
        if let Some(constant) = constant {
            normalized.push(b'0');
            index += constant.len();
            lossy = true;
            continue;
        }
        if byte == b'-' || byte.is_ascii_digit() {
            let start = index;
            if byte == b'-' {
                index += 1;
            }
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if index < bytes.len() && bytes[index] == b'.' {
                index += 1;
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
            }
            if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
                index += 1;
                if index < bytes.len() && matches!(bytes[index], b'+' | b'-') {
                    index += 1;
                }
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
            }
            if index == start {
                index += 1;
            }
            let token =
                std::str::from_utf8(&bytes[start..index]).map_err(|_| "invalid JSON text")?;
            let floating = token.contains(['.', 'e', 'E']);
            let too_large = if floating {
                token.parse::<f64>().is_ok_and(|number| !number.is_finite())
            } else if token.starts_with('-') {
                token.parse::<i64>().is_err()
                    && token.len() > 1
                    && token[1..].bytes().all(|byte| byte.is_ascii_digit())
            } else {
                token.parse::<u64>().is_err() && token.bytes().all(|byte| byte.is_ascii_digit())
            };
            if too_large {
                normalized.push(b'0');
                lossy = true;
            } else {
                normalized.extend_from_slice(token.as_bytes());
            }
            continue;
        }
        normalized.push(byte);
        index += 1;
    }
    let parsed = match serde_json::from_slice::<Value>(&normalized) {
        Ok(value) => Some(value),
        Err(_) if python_json_has_expected_shape(&text, &default)? => {
            return Err("channel JSON contains an unsupported value or nesting");
        }
        Err(_) => None,
    };
    match (parsed, &default) {
        (Some(Value::Array(value)), Value::Array(_)) if !lossy => Ok(Value::Array(value)),
        (Some(Value::Object(value)), Value::Object(_)) if !lossy => Ok(Value::Object(value)),
        (Some(Value::Array(_)), Value::Array(_)) | (Some(Value::Object(_)), Value::Object(_)) => {
            Err("channel JSON contains an unrepresentable number")
        }
        _ => Ok(default),
    }
}
fn optional_text(value: Value) -> Value {
    let Some(text) = value.as_str() else {
        return Value::Null;
    };
    let text = python_strip(text);
    if text.is_empty() {
        Value::Null
    } else {
        Value::String(text.to_owned())
    }
}

/// Convert one row returned by `config_read::get_config`. The output is a
/// legacy channel payload, not a validated or hardware-bound channel.
pub fn normalize_channel(row: &Map<String, Value>) -> Result<Value, &'static str> {
    let mut output = Map::new();
    for (key, default) in [
        ("channel_index", Value::Null),
        ("stft_nfft", json!(DEFAULT_STFT_WIN_LENGTH)),
        ("stft_overlap", json!(0.5)),
        ("spl_weighting", json!("A")),
        ("spl_time_constant", json!(DEFAULT_SPL_TIME_CONSTANT)),
        ("spl_upper_limit", json!(85.0)),
        ("spl_lower_limit", json!(40.0)),
        ("oct_weighting", json!("A")),
    ] {
        let mut value = field(row, key, default)?;
        if matches!(
            key,
            "stft_overlap" | "spl_time_constant" | "spl_upper_limit" | "spl_lower_limit"
        ) {
            value = peewee_float(value)?;
        } else if matches!(key, "channel_index" | "stft_nfft") {
            value = peewee_integer(value)?;
        }
        output.insert(key.into(), value);
    }
    let (win_length, hop) = resolve_stft_win_hop(row);
    output.insert("stft_win_length".into(), json!(win_length));
    output.insert("stft_hop".into(), json!(hop));
    let fft_nfft = peewee_integer(field(row, "fft_nfft", json!(4096))?)?;
    output.insert(
        "fft_nfft".into(),
        if fft_nfft.is_null() {
            json!(4096)
        } else {
            fft_nfft
        },
    );
    for (key, default) in [
        ("stft_color_scale_enabled", false),
        ("stft_score_enabled", true),
        ("spl_lower_enabled", false),
        ("spl_upper_enabled", false),
        ("spl_average_lower_enabled", false),
        ("spl_average_upper_enabled", false),
        ("loudness_lower_enabled", false),
        ("loudness_upper_enabled", false),
        ("loudness_average_lower_enabled", false),
        ("loudness_average_upper_enabled", false),
        ("fft_show_golden_overlay", false),
        ("oct_show_golden_overlay", false),
    ] {
        output.insert(
            key.into(),
            Value::Bool(python_truth(&field(row, key, json!(default))?)),
        );
    }
    for (key, default) in [
        ("stft_color_scale_min_db", -120.0),
        ("stft_color_scale_max_db", 0.0),
        ("stft_score_percentile", 10.0),
        ("stft_score_loudness_reference_sone", 10.0),
        ("stft_score_modulation_reference", 0.20),
        ("stft_score_harmonic_ratio_reference", 0.25),
        ("stft_score_frequency_instability_reference", 0.05),
    ] {
        output.insert(
            key.into(),
            finite_float(field(row, key, Value::Null)?, default)?,
        );
    }
    for (key, default) in [
        ("stft_score_harmonic_start_order", 2),
        ("stft_score_harmonic_end_order", 100),
    ] {
        let value = peewee_integer(field(row, key, Value::Null)?)?;
        output.insert(
            key.into(),
            value
                .as_i64()
                .map(Value::from)
                .unwrap_or_else(|| json!(default)),
        );
    }
    let summary = field(row, "stft_score_summary_mode", json!("percentile"))?;
    output.insert(
        "stft_score_summary_mode".into(),
        if summary
            .as_str()
            .is_some_and(|value| ["percentile", "mean", "min"].contains(&value))
        {
            summary
        } else {
            json!("percentile")
        },
    );
    for (key, default) in [
        ("spl_average_lower_limit", 40.0),
        ("spl_average_upper_limit", 85.0),
        ("loudness_average_lower_limit", 0.0),
        ("loudness_average_upper_limit", 60.0),
    ] {
        output.insert(key.into(), peewee_float(field(row, key, json!(default))?)?);
    }
    for (key, default) in [
        ("loudness_lower_limit", 0.0),
        ("loudness_upper_limit", 60.0),
    ] {
        let value = field(row, key, json!(default))?;
        output.insert(
            key.into(),
            if value.is_null() {
                json!(default)
            } else {
                peewee_float(value)?
            },
        );
    }
    for (key, default) in [
        ("loudness_unit", "sone"),
        ("fft_golden_mode", "off"),
        ("oct_golden_mode", "off"),
    ] {
        let value = field(row, key, json!(default))?;
        output.insert(
            key.into(),
            if python_truth(&value) {
                value
            } else {
                json!(default)
            },
        );
    }
    let axis = field(row, "fft_x_axis_scale", json!("linear"))?;
    let axis = python_strip(axis.as_str().unwrap_or("")).to_ascii_lowercase();
    output.insert(
        "fft_x_axis_scale".into(),
        json!(if ["linear", "log"].contains(&axis.as_str()) {
            axis.as_str()
        } else {
            "linear"
        }),
    );
    let weighting = field(row, "fft_weighting", json!("Z"))?;
    let weighting = python_strip(weighting.as_str().unwrap_or("")).to_ascii_uppercase();
    output.insert(
        "fft_weighting".into(),
        json!(if ["A", "C", "Z"].contains(&weighting.as_str()) {
            weighting.as_str()
        } else {
            "Z"
        }),
    );
    for (key, default) in [
        ("fft_band_limits", json!([])),
        ("oct_band_limits", json!([])),
        ("ai_config", json!({})),
    ] {
        output.insert(
            key.into(),
            parsed_json(json_storage_field(row, key, Value::Null)?, default)?,
        );
    }
    for key in ["golden_sample_path", "golden_sample_label"] {
        output.insert(key.into(), optional_text(field(row, key, Value::Null)?));
    }
    for key in [
        "golden_sample_source_channel",
        "golden_sample_start_sample",
        "golden_sample_num_samples",
        "golden_sample_start_ms",
        "golden_sample_duration_ms",
        "golden_sample_sample_rate",
    ] {
        let value = field(row, key, Value::Null)?;
        output.insert(
            key.into(),
            if key == "golden_sample_sample_rate" {
                peewee_float(value)?
            } else {
                peewee_integer(value)?
            },
        );
    }
    if let Some(config) = steady_segment_config_from_row(row, output.get("loudness_unit"))
        .map_err(|_| "invalid steady_segment_config_json")?
    {
        output.insert(CONFIG_KEY.into(), config);
    }
    Ok(Value::Object(output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_channel_omits_sql_null_but_accepts_valid_text_and_utf8_blobs() {
        let row = json!({"steady_segment_config_json":null});
        let mut normalized = normalize_channel(row.as_object().unwrap()).unwrap();
        assert!(normalized.get("steady_segment_config").is_none());
        crate::steady_segment::materialize_channel_config(&mut normalized).unwrap();
        assert_eq!(normalized["steady_segment_config"]["enabled"], true);
        let config = json!({"enabled":false,"duration_sec":1.7});
        let text = config.to_string();
        for cell in [
            json!(text),
            json!({"$sqlite_blob_base64":STANDARD.encode(text.as_bytes())}),
        ] {
            let row = json!({"steady_segment_config_json":cell});
            assert_eq!(
                normalize_channel(row.as_object().unwrap()).unwrap()["steady_segment_config"],
                config
            );
        }
    }

    #[test]
    fn legacy_channel_rejects_stored_json_null_and_invalid_steady_configs() {
        for cell in [
            json!("null"),
            json!("{"),
            json!("[]"),
            json!("{\"duration_sec\":0}"),
            json!("{\"segment4_limits\":{\"unexpected\":true}}"),
            json!({"$sqlite_blob_base64":STANDARD.encode(b"null")}),
            json!({"$sqlite_blob_base64":STANDARD.encode([0xff])}),
            json!(4),
        ] {
            let row = json!({"steady_segment_config_json":cell});
            assert!(
                normalize_channel(row.as_object().unwrap()).is_err(),
                "{row}"
            );
        }
    }

    #[test]
    fn resolves_stft_and_preserves_explicit_spl_settings() {
        for (row, win_length, hop, spl) in [
            (json!({}), 1024, 512, json!(0.035)),
            (
                json!({"stft_nfft":2048,"stft_overlap":0.75,"spl_time_constant":null}),
                2048,
                512,
                Value::Null,
            ),
            (
                json!({"stft_nfft":8192,"stft_overlap":0.999,"spl_time_constant":0.125}),
                4096,
                64,
                json!(0.125),
            ),
            (
                json!({"stft_win_length":512,"stft_hop":511,"stft_nfft":8192}),
                512,
                511,
                json!(0.035),
            ),
            (
                json!({"stft_win_length":512.0,"stft_hop":128.5,"stft_nfft":513,"stft_overlap":1.0}),
                1024,
                512,
                json!(0.035),
            ),
        ] {
            let normalized = normalize_channel(row.as_object().unwrap()).unwrap();
            assert_eq!(normalized["stft_win_length"], win_length, "{row}");
            assert_eq!(normalized["stft_hop"], hop, "{row}");
            assert_eq!(normalized["spl_time_constant"], spl, "{row}");
        }
    }

    #[test]
    fn channel_fields_match_real_legacy_peewee_loader() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/legacy_channel_reference.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let actual = normalize_channel(case["row"].as_object().unwrap()).unwrap();
            // Peewee is still the oracle for all pre-existing fields. These
            // two derived fields are additions to the Rust snapshot format.
            let mut expected = case["expected"].clone();
            expected["stft_win_length"] = json!(if case["name"] == "custom" { 2048 } else { 1024 });
            expected["stft_hop"] = json!(512);
            assert_eq!(actual, expected, "legacy case {}", case["name"]);
        }
    }

    #[test]
    fn missing_optional_fields_use_legacy_defaults_and_unknown_blobs_fail() {
        let row = json!({"channel_index":0});
        let value = normalize_channel(row.as_object().unwrap()).unwrap();
        assert_eq!(value["fft_nfft"], 4096);
        assert_eq!(value["stft_score_enabled"], true);
        assert_eq!(value["fft_band_limits"], json!([]));
        assert_eq!(value["golden_sample_path"], Value::Null);
        let row = json!({"channel_index":0,"fft_band_limits":{"$sqlite_blob_base64":"!!!"}});
        assert!(normalize_channel(row.as_object().unwrap()).is_err());
    }

    #[test]
    fn sqlite_blob_json_is_decoded_as_peewee_utf8_text() {
        let row = json!({"fft_band_limits":{"$sqlite_blob_base64":STANDARD.encode(b"[0]")}});
        assert_eq!(
            normalize_channel(row.as_object().unwrap()).unwrap()["fft_band_limits"],
            json!([0])
        );
        let row =
            json!({"fft_band_limits":{"$sqlite_blob_base64":STANDARD.encode([0xff,0xfe,b'[',0])}});
        assert!(normalize_channel(row.as_object().unwrap()).is_err());
        let row = json!({"fft_band_limits":{"$sqlite_blob_base64":STANDARD.encode([0xef,0xbb,0xbf,b'[',b'0',b']'])}});
        assert_eq!(
            normalize_channel(row.as_object().unwrap()).unwrap()["fft_band_limits"],
            json!([])
        );
    }

    #[test]
    fn json_numbers_are_never_silently_rounded_or_discarded() {
        for text in [
            "[NaN]",
            "[Infinity]",
            "[-Infinity]",
            "[1e999]",
            "[18446744073709551616]",
        ] {
            assert!(
                parsed_json(Value::String(text.into()), json!([])).is_err(),
                "{text}"
            );
        }
        assert_eq!(
            parsed_json(Value::String("[NaN,]".into()), json!([])).unwrap(),
            json!([])
        );
        assert_eq!(
            parsed_json(
                Value::String("[\"NaN\", 18446744073709551615]".into()),
                json!([])
            )
            .unwrap(),
            json!(["NaN", u64::MAX])
        );
        assert_eq!(
            parsed_json(Value::String("{\"x\":NaN}".into()), json!([])).unwrap(),
            json!([])
        );
        assert!(parsed_json(
            Value::String("{\"x\":18446744073709551617}".into()),
            json!({})
        )
        .is_err());
        let value = parsed_json(
            Value::String(r#"{"int":-0,"float":-0.0,"exp":-0e0,"text":"-0"}"#.into()),
            json!({}),
        )
        .unwrap();
        assert_eq!(value["int"].as_i64(), Some(0));
        assert_eq!(
            value["float"].as_f64().unwrap().to_bits(),
            (-0.0_f64).to_bits()
        );
        assert_eq!(
            value["exp"].as_f64().unwrap().to_bits(),
            (-0.0_f64).to_bits()
        );
        assert_eq!(value["text"], "-0");
        assert_eq!(
            parsed_json(Value::String("[1-0]".into()), json!([])).unwrap(),
            json!([])
        );
    }

    #[test]
    fn python_json_values_unsupported_by_serde_do_not_fall_back() {
        // Python json.loads accepts each of these, including lone surrogates.
        // They must not be mistaken for malformed saved JSON and discarded.
        for text in [
            r#"["\ud800"]"#,
            r#"["\udc00"]"#,
            r#"["prefix\ud800suffix", 0]"#,
            r#"["\ud800", NaN]"#,
        ] {
            assert!(
                parsed_json(Value::String(text.into()), json!([])).is_err(),
                "{text}"
            );
        }
        assert!(parsed_json(Value::String(r#"{"key":"\ud800"}"#.into()), json!({})).is_err());
        let deep = format!("{}0{}", "[".repeat(128), "]".repeat(128));
        assert!(parsed_json(Value::String(deep.clone()), json!([])).is_err());

        // A valid but wrong-shaped JSON value still gets the legacy default.
        let wrong_shape = format!(r#"{{"key":{deep}}}"#);
        assert_eq!(
            parsed_json(Value::String(wrong_shape), json!([])).unwrap(),
            json!([])
        );
        assert_eq!(
            parsed_json(Value::String(r#"{"key":"\ud800"}"#.into()), json!([])).unwrap(),
            json!([])
        );

        // A paired surrogate and a literal backslash remain representable.
        assert_eq!(
            parsed_json(Value::String(r#"["\ud800\udc00"]"#.into()), json!([])).unwrap(),
            json!(["𐀀"])
        );
        assert_eq!(
            parsed_json(Value::String(r#"["\\ud800"]"#.into()), json!([])).unwrap(),
            json!([r"\ud800"])
        );

        // Python rejects malformed JSON even if it also contains a surrogate
        // or exceeds serde's depth limit, so these keep the old fallback.
        for text in [
            r#"["\ud800",]"#.to_owned(),
            r#"["\ud800" 0]"#.to_owned(),
            r#"["\ud800", "\uZZZZ"]"#.to_owned(),
            r#"["\ud800", NaN,]"#.to_owned(),
            format!("{deep},"),
            format!("{}0{}", "[".repeat(128), "]".repeat(127)),
        ] {
            assert_eq!(
                parsed_json(Value::String(text.clone()), json!([])).unwrap(),
                json!([]),
                "{text}"
            );
        }
    }
}
