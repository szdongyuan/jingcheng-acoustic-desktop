//! Bounded in-memory part of the legacy historical report's label summary.
//!
//! This consumes an already-fetched page only; it must never open SQLite,
//! inspect WAV files, or be presented as a report for the full filter range.

use serde_json::{json, Value};

const MAX_ROWS: usize = 500;
const MAX_LABEL_BYTES: usize = 4096;
const MAX_TOTAL_LABEL_BYTES: usize = 64 * 1024;

pub fn count_page(rows: &[Value]) -> Result<Value, &'static str> {
    if rows.len() > MAX_ROWS {
        return Err("本页记录过多，无法统计标签");
    }
    let mut total_bytes = 0usize;
    let (mut ok, mut ng, mut unlabelled) = (0usize, 0usize, 0usize);
    for row in rows {
        let label = row.get("labels").ok_or("本页记录缺少标签字段")?;
        let text = match label {
            Value::String(text) => {
                total_bytes = total_bytes
                    .checked_add(text.len())
                    .ok_or("本页标签过长，无法统计")?;
                if text.len() > MAX_LABEL_BYTES || total_bytes > MAX_TOTAL_LABEL_BYTES {
                    return Err("本页标签过长，无法统计");
                }
                // Python str.strip() additionally treats U+001C..U+001F as
                // whitespace; the original report compares exactly "OK"/"NG".
                text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
            }
            // SQLite's malformed numeric label values are converted by the
            // legacy Python report to strings, none equal to OK or NG.
            Value::Null | Value::Bool(_) | Value::Number(_) => "",
            _ => return Err("本页标签格式无效，无法统计"),
        };
        match text {
            "OK" => ok += 1,
            "NG" => ng += 1,
            _ => unlabelled += 1,
        }
    }
    Ok(json!({"count":rows.len(),"ok":ok,"ng":ng,"not_labeled":unlabelled}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_label_classification_preserves_whitespace_and_unknown_semantics() {
        let rows = [
            json!({"labels":"OK"}),
            json!({"labels":"\u{1c} OK\u{1f}"}),
            json!({"labels":"\u{a0}NG\t"}),
            json!({"labels":null}),
            json!({"labels":"not_labeled"}),
            json!({"labels":"ok"}),
            json!({"labels":"other"}),
            json!({"labels":12}),
        ];
        assert_eq!(
            count_page(&rows).unwrap(),
            json!({"count":8,"ok":2,"ng":1,"not_labeled":5})
        );
        assert_eq!(
            count_page(&[]).unwrap(),
            json!({"count":0,"ok":0,"ng":0,"not_labeled":0})
        );
    }

    #[test]
    fn excessive_or_malformed_data_returns_an_error_not_partial_counts() {
        assert!(count_page(&vec![json!({"labels":null}); MAX_ROWS + 1]).is_err());
        assert!(count_page(&[json!({"labels":" ".repeat(MAX_LABEL_BYTES + 1)})]).is_err());
        assert!(count_page(&vec![
            json!({"labels":" ".repeat(MAX_LABEL_BYTES)});
            MAX_TOTAL_LABEL_BYTES / MAX_LABEL_BYTES + 1
        ])
        .is_err());
        assert!(count_page(&[json!({})]).is_err());
        assert!(count_page(&[json!({"labels":[]})]).is_err());
    }
}
