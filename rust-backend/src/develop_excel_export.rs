//! Streaming-friendly OOXML (.xlsx) workbook generator for develop run exports.
//!
//! Produces a single-sheet workbook matching the original `openpyxl` schema
//! (`检测记录`, 10 columns A..J, frozen header row, auto-filter, Asia/Shanghai
//! date serials, semantic result fills, and readback structural validation)
//! without adding external crates.

use std::fmt::Write as _;
use std::io::{Cursor, Read, Write};

use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

type Result<T> = std::result::Result<T, (&'static str, String)>;

pub(crate) const EXCEL_SHEET_NAME: &str = "检测记录";
pub(crate) const EXCEL_HEADERS: [&str; 10] = [
    "序号",
    "检测时间",
    "SN",
    "产品型号",
    "最终结果",
    "判定来源",
    "故障类型",
    "AI评分",
    "AI标签",
    "音频相对路径",
];
const COLUMN_WIDTHS: [u8; 10] = [8, 20, 16, 18, 12, 12, 18, 12, 18, 60];

const CONTENT_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#;

const ROOT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

const WORKBOOK_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="检测记录" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>"#;

const WORKBOOK_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="1">
    <numFmt numFmtId="164" formatCode="yyyy-mm-dd hh:mm:ss"/>
  </numFmts>
  <fonts count="2">
    <font><sz val="11"/><name val="Calibri"/></font>
    <font><b/><sz val="11"/><name val="Calibri"/></font>
  </fonts>
  <fills count="5">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFC6EFCE"/><bgColor indexed="64"/></patternFill></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFFFC7CE"/><bgColor indexed="64"/></patternFill></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFFFEB9C"/><bgColor indexed="64"/></patternFill></fill>
  </fills>
  <borders count="1">
    <border><left/><right/><top/><bottom/><diagonal/></border>
  </borders>
  <cellStyleXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
  </cellStyleXfs>
  <cellXfs count="8">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1" applyAlignment="1"><alignment horizontal="center" vertical="center"/></xf>
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="1"><alignment vertical="center"/></xf>
    <xf numFmtId="164" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1" applyAlignment="1"><alignment vertical="center"/></xf>
    <xf numFmtId="0" fontId="0" fillId="2" borderId="0" xfId="0" applyFill="1" applyAlignment="1"><alignment vertical="center"/></xf>
    <xf numFmtId="0" fontId="0" fillId="3" borderId="0" xfId="0" applyFill="1" applyAlignment="1"><alignment vertical="center"/></xf>
    <xf numFmtId="0" fontId="0" fillId="4" borderId="0" xfId="0" applyFill="1" applyAlignment="1"><alignment vertical="center"/></xf>
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="1"><alignment vertical="top" wrapText="1"/></xf>
  </cellXfs>
  <cellStyles count="1">
    <cellStyle name="Normal" xfId="0" builtinId="0"/>
  </cellStyles>
</styleSheet>"#;

#[derive(Debug, Clone)]
pub(crate) struct ExcelRecordRow<'a> {
    pub(crate) sequence: usize,
    pub(crate) accepted_at_utc: &'a str,
    pub(crate) sn: &'a str,
    pub(crate) model: &'a str,
    pub(crate) result_display: &'a str,
    pub(crate) judgment_source_display: &'a str,
    pub(crate) fault_type: Option<&'a str>,
    pub(crate) ai_score: Option<f64>,
    pub(crate) ai_label: Option<&'a str>,
    pub(crate) audio_paths: &'a [String],
}

pub(crate) fn build_excel_workbook(
    rows: &[ExcelRecordRow<'_>],
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<u8>> {
    if cancelled() {
        return Err(("RUN_DATA_EXPORT_CANCELLED", "数据导出已取消".into()));
    }
    let sheet_xml = build_sheet_xml(rows, cancelled)?;
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buffer);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, body) in [
            ("[Content_Types].xml", CONTENT_TYPES_XML.as_bytes()),
            ("_rels/.rels", ROOT_RELS_XML.as_bytes()),
            ("xl/workbook.xml", WORKBOOK_XML.as_bytes()),
            ("xl/_rels/workbook.xml.rels", WORKBOOK_RELS_XML.as_bytes()),
            ("xl/styles.xml", STYLES_XML.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet_xml.as_bytes()),
        ] {
            if cancelled() {
                return Err(("RUN_DATA_EXPORT_CANCELLED", "数据导出已取消".into()));
            }
            zip.start_file(name, options).map_err(failed)?;
            zip.write_all(body).map_err(failed)?;
        }
        zip.finish().map_err(failed)?;
    }
    let bytes = buffer.into_inner();
    validate_xlsx_bytes(&bytes, rows.len() + 1)?;
    Ok(bytes)
}

fn build_sheet_xml(rows: &[ExcelRecordRow<'_>], cancelled: &impl Fn() -> bool) -> Result<String> {
    let total_rows = rows.len() + 1;
    let mut xml = String::with_capacity(2048 + rows.len() * 384);
    xml.push_str(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#);
    xml.push_str(
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
    );
    let _ = write!(xml, r#"<dimension ref="A1:J{total_rows}"/>"#);
    xml.push_str(
        r#"<sheetViews><sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews>"#,
    );
    xml.push_str(r#"<sheetFormatPr defaultRowHeight="15"/>"#);
    xml.push_str("<cols>");
    for (idx, width) in COLUMN_WIDTHS.iter().enumerate() {
        let col = idx + 1;
        let _ = write!(
            xml,
            r#"<col min="{col}" max="{col}" width="{width}" customWidth="1"/>"#
        );
    }
    xml.push_str("</cols><sheetData>");

    xml.push_str(r#"<row r="1" ht="24" customHeight="1">"#);
    for (idx, header) in EXCEL_HEADERS.iter().enumerate() {
        let col = (b'A' + idx as u8) as char;
        write_inline_str_cell(&mut xml, col, 1, 1, header);
    }
    xml.push_str("</row>");

    for (index, row) in rows.iter().enumerate() {
        if cancelled() {
            return Err(("RUN_DATA_EXPORT_CANCELLED", "数据导出已取消".into()));
        }
        let row_num = index + 2;
        let line_count = row.audio_paths.len().max(1);
        let height = (15 * line_count).clamp(20, 60);
        let _ = write!(xml, r#"<row r="{row_num}" ht="{height}" customHeight="1">"#);

        // Col A: sequence
        let _ = write!(xml, r#"<c r="A{row_num}" s="2"><v>{}</v></c>"#, row.sequence);

        // Col B: accepted_at in Asia/Shanghai Excel serial
        let serial = utc_to_shanghai_excel_serial(row.accepted_at_utc)?;
        let _ = write!(xml, r#"<c r="B{row_num}" s="3"><v>{serial:.12}</v></c>"#);

        // Col C: SN
        write_inline_str_cell(&mut xml, 'C', row_num, 2, row.sn);

        // Col D: model
        write_inline_str_cell(&mut xml, 'D', row_num, 2, row.model);

        // Col E: final result with fill style
        let result_style = match row.result_display {
            "OK" => 4,
            "NG" => 5,
            "无结果" | "错误" => 6,
            _ => return Err(("RUN_DATA_EXPORT_INVALID", "导出 Excel 结果文本无效".into())),
        };
        write_inline_str_cell(&mut xml, 'E', row_num, result_style, row.result_display);

        // Col F: judgment source
        if row.judgment_source_display.is_empty() {
            let _ = write!(xml, r#"<c r="F{row_num}" s="2"/>"#);
        } else {
            write_inline_str_cell(&mut xml, 'F', row_num, 2, row.judgment_source_display);
        }

        // Col G: fault type
        match row.fault_type {
            Some(fault) if !fault.is_empty() => write_inline_str_cell(&mut xml, 'G', row_num, 2, fault),
            _ => {
                let _ = write!(xml, r#"<c r="G{row_num}" s="2"/>"#);
            }
        }

        // Col H: AI score
        match row.ai_score {
            Some(score) if score.is_finite() => {
                let _ = write!(xml, r#"<c r="H{row_num}" s="2"><v>{score}</v></c>"#);
            }
            _ => {
                let _ = write!(xml, r#"<c r="H{row_num}" s="2"/>"#);
            }
        }

        // Col I: AI label
        match row.ai_label {
            Some(label) if !label.trim().is_empty() => {
                write_inline_str_cell(&mut xml, 'I', row_num, 2, label)
            }
            _ => {
                let _ = write!(xml, r#"<c r="I{row_num}" s="2"/>"#);
            }
        }

        // Col J: audio relative paths
        if row.audio_paths.is_empty() {
            let _ = write!(xml, r#"<c r="J{row_num}" s="7"/>"#);
        } else {
            let joined = row.audio_paths.join("\n");
            write_inline_str_cell(&mut xml, 'J', row_num, 7, &joined);
        }

        xml.push_str("</row>");
    }

    let _ = write!(xml, r#"</sheetData><autoFilter ref="A1:J{total_rows}"/></worksheet>"#);
    Ok(xml)
}

fn write_inline_str_cell(out: &mut String, col: char, row: usize, style: u8, raw: &str) {
    let sanitized = sanitize_ooxml_text(raw);
    let _ = write!(out, r#"<c r="{col}{row}" t="inlineStr" s="{style}"><is><t"#);
    if sanitized.starts_with(char::is_whitespace)
        || sanitized.ends_with(char::is_whitespace)
        || sanitized.contains(['\n', '\r', '\t'])
    {
        out.push_str(r#" xml:space="preserve""#);
    }
    out.push('>');
    push_xml_escaped(out, &sanitized);
    out.push_str("</t></is></c>");
}

pub(crate) fn sanitize_ooxml_text(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            let code = ch as u32;
            if matches!(code, 0x00..=0x08 | 0x0b..=0x0c | 0x0e..=0x1f) {
                '\u{FFFD}'
            } else {
                ch
            }
        })
        .collect()
}

fn push_xml_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

pub(crate) fn utc_to_shanghai_excel_serial(timestamp: &str) -> Result<f64> {
    let (year, month, day, hour, minute, second, micros) = parse_utc_timestamp(timestamp)?;
    let days_since_1970 = days_from_civil(year, month, day);
    let utc_seconds = days_since_1970 * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second);
    let shanghai_seconds = utc_seconds + 8 * 3_600;
    let local_day = shanghai_seconds.div_euclid(86_400);
    let rem_secs = shanghai_seconds.rem_euclid(86_400);
    // Excel 1900 date system: 1970-01-01 is serial 25569 (including the 1900-02-29 leap bug).
    let mut excel_day = local_day + 25_569;
    if excel_day < 61 {
        excel_day -= 1;
    }
    Ok(excel_day as f64 + (rem_secs as f64 + f64::from(micros) / 1_000_000.0) / 86_400.0)
}

pub(crate) fn parse_utc_timestamp(value: &str) -> Result<(i64, u32, u32, u32, u32, u32, u32)> {
    let body = value
        .strip_suffix('Z')
        .or_else(|| value.strip_suffix("+00:00"))
        .ok_or_else(|| ("RUN_DATA_EXPORT_INVALID", format!("无效的 UTC 时间戳：{value}")))?;
    let (date_part, time_part) = body
        .split_once('T')
        .ok_or_else(|| ("RUN_DATA_EXPORT_INVALID", format!("无效的 UTC 时间戳：{value}")))?;
    let date_parts: Vec<&str> = date_part.split('-').collect();
    if date_parts.len() != 3 {
        return Err(("RUN_DATA_EXPORT_INVALID", format!("无效的日期：{value}")));
    }
    let year: i64 = date_parts[0].parse().map_err(|_| invalid_ts(value))?;
    let month: u32 = date_parts[1].parse().map_err(|_| invalid_ts(value))?;
    let day: u32 = date_parts[2].parse().map_err(|_| invalid_ts(value))?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(invalid_ts(value));
    }
    let (hms, frac) = match time_part.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time_part, None),
    };
    let time_parts: Vec<&str> = hms.split(':').collect();
    if time_parts.len() != 3 {
        return Err(invalid_ts(value));
    }
    let hour: u32 = time_parts[0].parse().map_err(|_| invalid_ts(value))?;
    let minute: u32 = time_parts[1].parse().map_err(|_| invalid_ts(value))?;
    let second: u32 = time_parts[2].parse().map_err(|_| invalid_ts(value))?;
    if hour >= 24 || minute >= 60 || second >= 60 {
        return Err(invalid_ts(value));
    }
    let micros = match frac {
        Some(text) if !text.is_empty() && text.len() <= 6 && text.bytes().all(|b| b.is_ascii_digit()) => {
            let mut padded = text.to_owned();
            while padded.len() < 6 {
                padded.push('0');
            }
            padded.parse::<u32>().map_err(|_| invalid_ts(value))?
        }
        Some(_) => return Err(invalid_ts(value)),
        None => 0,
    };
    Ok((year, month, day, hour, minute, second, micros))
}

fn days_in_month(year: i64, month: u32) -> u32 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if leap { 29 } else { 28 },
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u32;
    let m = month;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + i64::from(doe) - 719_468
}

pub(crate) fn validate_xlsx_bytes(payload: &[u8], expected_rows: usize) -> Result<()> {
    if payload.is_empty() {
        return Err(("RUN_DATA_EXPORT_FAILED", "生成的 Excel 文件为空".into()));
    }
    let mut zip = ZipArchive::new(Cursor::new(payload)).map_err(failed)?;
    for required in [
        "[Content_Types].xml",
        "_rels/.rels",
        "xl/workbook.xml",
        "xl/_rels/workbook.xml.rels",
        "xl/styles.xml",
        "xl/worksheets/sheet1.xml",
    ] {
        let mut entry = zip.by_name(required).map_err(failed)?;
        let mut discard = Vec::new();
        entry.read_to_end(&mut discard).map_err(failed)?;
    }
    let mut workbook_xml = String::new();
    zip.by_name("xl/workbook.xml")
        .map_err(failed)?
        .read_to_string(&mut workbook_xml)
        .map_err(failed)?;
    if !workbook_xml.contains(&format!(r#"name="{EXCEL_SHEET_NAME}""#)) {
        return Err(("RUN_DATA_EXPORT_FAILED", "Excel 工作簿缺少「检测记录」工作表".into()));
    }
    let mut sheet_xml = String::new();
    zip.by_name("xl/worksheets/sheet1.xml")
        .map_err(failed)?
        .read_to_string(&mut sheet_xml)
        .map_err(failed)?;
    let mut cursor = 0usize;
    for header in EXCEL_HEADERS {
        let needle = format!("<t>{header}</t>");
        let found = sheet_xml[cursor..]
            .find(&needle)
            .ok_or_else(|| ("RUN_DATA_EXPORT_FAILED", "Excel 表头校验失败".to_string()))?;
        cursor += found + needle.len();
    }
    let row_count = sheet_xml.matches("<row ").count();
    if row_count != expected_rows {
        return Err((
            "RUN_DATA_EXPORT_FAILED",
            format!("Excel 行数校验不符（期望 {expected_rows}，实际 {row_count}）"),
        ));
    }
    Ok(())
}

fn invalid_ts(value: &str) -> (&'static str, String) {
    ("RUN_DATA_EXPORT_INVALID", format!("无效的 UTC 时间戳：{value}"))
}

fn failed(error: impl std::fmt::Display) -> (&'static str, String) {
    ("RUN_DATA_EXPORT_FAILED", format!("Excel 导出失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_excel_workbook_with_all_columns_and_sanitization() {
        let paths = vec![
            "records/000001_SN1/audio/CH1.wav".to_owned(),
            "records/000001_SN1/audio/CH2.wav".to_owned(),
        ];
        let rows = [
            ExcelRecordRow {
                sequence: 1,
                accepted_at_utc: "2026-11-22T01:02:03.500000Z",
                sn: "SN\x01-1",
                model: "M&<1>",
                result_display: "NG",
                judgment_source_display: "人工",
                fault_type: Some("轴承异响"),
                ai_score: Some(0.125),
                ai_label: Some("NG_AI"),
                audio_paths: &paths,
            },
            ExcelRecordRow {
                sequence: 2,
                accepted_at_utc: "2026-11-22T00:00:00.000000Z",
                sn: "",
                model: "",
                result_display: "无结果",
                judgment_source_display: "",
                fault_type: None,
                ai_score: None,
                ai_label: None,
                audio_paths: &[],
            },
        ];
        let bytes = build_excel_workbook(&rows, &|| false).unwrap();
        validate_xlsx_bytes(&bytes, 3).unwrap();

        let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut sheet = String::new();
        zip.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut sheet)
            .unwrap();
        assert!(sheet.contains("SN\u{FFFD}-1"));
        assert!(sheet.contains("M&amp;&lt;1&gt;"));
        assert!(sheet.contains(r#"<autoFilter ref="A1:J3"/>"#));
        assert!(sheet.contains(r#"state="frozen""#));
    }

    #[test]
    fn shanghai_serial_date_matches_known_epoch() {
        // 2026-01-01T00:00:00Z -> 2026-01-01 08:00:00 Asia/Shanghai
        let serial = utc_to_shanghai_excel_serial("2026-01-01T00:00:00.000000Z").unwrap();
        // 2026-01-01 is 20454 days after 1970-01-01 -> 20454 + 25569 = 46023, + 8/24 = 46023.333333...
        assert!((serial - (46023.0 + 1.0 / 3.0)).abs() < 1e-9);
    }
}
