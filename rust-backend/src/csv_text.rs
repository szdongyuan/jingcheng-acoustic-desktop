//! Shared spreadsheet formula guard for CSV text cells.

pub(crate) fn needs_formula_guard(value: &str) -> bool {
    // Ignore leading visible whitespace when looking for a formula, but treat
    // leading controls and invisible formatting characters as unsafe directly.
    value
        .trim_start_matches(|c: char| c.is_whitespace() && !c.is_control())
        .chars()
        .next()
        .is_some_and(|c| {
            c.is_control() || matches!(c, '=' | '+' | '-' | '@' | '＝' | '＋' | '－' | '＠'
                | '\u{feff}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
        })
}

/// Dataset CSVs quote every text cell, even when it contains no delimiter.
pub(crate) fn quoted_field(value: &str) -> String {
    let prefix = if needs_formula_guard(value) { "'" } else { "" };
    format!("\"{prefix}{}\"", value.replace('"', "\"\""))
}
