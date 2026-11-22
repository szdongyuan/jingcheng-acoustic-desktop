//! Small compatibility helpers for JSON read from the legacy Python client.

/// Python `json.loads` represents the integer token `-0` as integer zero.
/// Preserve string contents and the distinct floating tokens `-0.0`/`-0e0`.
pub(crate) fn normalize_integer_negative_zero(text: &str) -> Result<String, &'static str> {
    let bytes = text.as_bytes();
    let mut output = Vec::new();
    output
        .try_reserve_exact(bytes.len())
        .map_err(|_| "cannot inspect legacy JSON")?;
    let (mut index, mut quoted, mut escaped) = (0, false, false);
    while index < bytes.len() {
        let byte = bytes[index];
        if quoted {
            output.push(byte);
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
            output.push(byte);
            index += 1;
            continue;
        }
        let before = index == 0
            || matches!(
                bytes[index - 1],
                b' ' | b'\n' | b'\r' | b'\t' | b'[' | b',' | b':'
            );
        let after = index + 2 == bytes.len()
            || bytes.get(index + 2).is_some_and(|byte| {
                matches!(byte, b' ' | b'\n' | b'\r' | b'\t' | b',' | b']' | b'}')
            });
        if before && after && bytes[index..].starts_with(b"-0") {
            output.push(b'0');
            index += 2;
            continue;
        }
        output.push(byte);
        index += 1;
    }
    String::from_utf8(output).map_err(|_| "invalid legacy JSON text")
}
