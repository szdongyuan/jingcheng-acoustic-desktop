//! Serialize historical report contents to the caller's output stream.

use serde_json::Value;
use std::io::{self, Write};

const CSV_FIELDS: [&str; 14] = [
    "audio_data_id",
    "record_date",
    "product_model",
    "barcode",
    "label",
    "label_source",
    "analyse_config",
    "channel_label",
    "metric_key",
    "metric_label",
    "metric_value",
    "metric_unit",
    "status",
    "error_message",
];

pub(crate) fn write_csv_header(out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"\xef\xbb\xbf")?;
    for (index, name) in CSV_FIELDS.iter().enumerate() {
        if index != 0 {
            out.write_all(b",")?;
        }
        out.write_all(name.as_bytes())?;
    }
    out.write_all(b"\r\n")
}

pub(crate) fn write_csv_row(out: &mut impl Write, row: &Value) -> io::Result<()> {
    for (index, name) in CSV_FIELDS.iter().enumerate() {
        if index != 0 {
            out.write_all(b",")?;
        }
        match (*name, &row[*name]) {
            ("metric_value", Value::Number(number)) => write!(out, "{number}")?,
            (_, value) => csv_text(out, text(value))?,
        }
    }
    out.write_all(b"\r\n")
}

fn csv_text(out: &mut impl Write, value: &str) -> io::Result<()> {
    // Quoting keeps embedded delimiters in the cell. The apostrophe keeps
    // spreadsheet readers from interpreting text as a formula.
    let guard = value.trim_start_matches(|c: char| c.is_whitespace() && !c.is_control())
        .chars().next().is_some_and(|c| {
            c.is_control() || matches!(c, '=' | '+' | '-' | '@' | '＝' | '＋' | '－' | '＠'
                | '\u{feff}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
        });
    if !guard && !value.contains([',', '"', '\r', '\n']) {
        return out.write_all(value.as_bytes());
    }
    out.write_all(if guard { b"\"'" } else { b"\"" })?;
    let bytes = value.as_bytes();
    let mut start = 0;
    for (index, _) in value.match_indices('"') {
        out.write_all(&bytes[start..index])?;
        out.write_all(b"\"\"")?;
        start = index + 1;
    }
    out.write_all(&bytes[start..])?;
    out.write_all(b"\"")
}

const HTML_TITLE: &str = "测量结果正态分布统计报告";
const STATS_FIELDS: [&str; 7] = ["mean", "std", "min", "max", "p5", "p50", "p95"];

pub(crate) fn write_html_header(
    out: &mut impl Write,
    summary: &Value,
    filters: &Value,
) -> io::Result<()> {
    writeln!(
        out,
        "<!doctype html>\n<html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{HTML_TITLE}</title><style>{CSS}</style></head><body><main><h1>{HTML_TITLE}</h1>"
    )?;
    heading(out, "summary-title", "数据覆盖摘要")?;
    out.write_all(b"<table class=\"summary-table\"><tbody>")?;
    summary_cell(out, "生成时间", text(&summary["generated_at"]))?;
    for (key, label) in [
        ("total_records", "匹配记录数"),
        ("valid_record_count", "有效记录数"),
        ("skipped_record_count", "跳过记录数"),
        ("failed_record_count", "失败记录数"),
    ] {
        summary_cell(out, label, &count(&summary[key]))?;
    }
    if let Some(records) = summary["legacy_calibration_records"].as_u64() {
        summary_cell(out, "使用当前声卡校准的旧档案", &records.to_string())?;
    }
    for (key, label) in [
        ("ok", "OK 数量"),
        ("ng", "NG 数量"),
        ("not_labeled", "未标注数量"),
    ] {
        summary_cell(out, label, &count(&summary["label_counts"][key]))?;
    }
    out.write_all(b"</tbody></table></section>\n")?;
    write_filters(out, filters)?;
    let stats = array(&summary["stats"]);
    write_stats(out, stats)?;
    write_charts(out, stats)
}

fn write_filters(out: &mut impl Write, filters: &Value) -> io::Result<()> {
    heading(out, "filters-title", "筛选条件")?;
    table_header(out, &["字段", "值"])?;
    let mut found = false;
    for (key, label) in [
        ("product_model", "型号"),
        ("product_models", "型号"),
        ("start_time", "开始时间"),
        ("end_time", "结束时间"),
        ("barcode", "SN码"),
        ("barcode_regex", "SN码匹配方式"),
        ("labels", "状态标签"),
    ] {
        if let Some(value) = filters.get(key) {
            found = true;
            table_row(out, &[label, &filter_text(key, value)])?;
        }
    }
    if !found {
        table_row(out, &["筛选条件", "全部记录"])?;
    }
    out.write_all(b"</tbody></table></section>\n")
}

fn filter_text(key: &str, value: &Value) -> String {
    if key == "barcode_regex" {
        return if value.as_bool() == Some(true) {
            "正则匹配"
        } else {
            "普通匹配"
        }
        .to_owned();
    }
    let translate = |value: &Value| match (key, text(value)) {
        ("product_model", "ALL") => "全部型号".to_owned(),
        ("labels", "not_labeled") => "未标注".to_owned(),
        (_, value) => value.to_owned(),
    };
    match value {
        Value::Array(values) if values.is_empty() && key == "labels" => "未选择".to_owned(),
        Value::Array(values) if values.is_empty() => "全部".to_owned(),
        Value::Array(values) => values.iter().map(translate).collect::<Vec<_>>().join("，"),
        Value::Null | Value::String(_)
            if text(value).is_empty()
                && matches!(key, "product_model" | "product_models" | "labels") =>
        {
            "全部".to_owned()
        }
        _ => translate(value),
    }
}

fn write_stats(out: &mut impl Write, stats: &[Value]) -> io::Result<()> {
    heading(out, "stats-title", "统计结果")?;
    if stats.is_empty() {
        return out.write_all("<p class=\"empty\">无可用统计结果</p></section>\n".as_bytes());
    }
    table_header(
        out,
        &[
            "结果",
            "样本数",
            "均值",
            "标准差",
            "最小值",
            "最大值",
            "P5",
            "P50",
            "P95",
        ],
    )?;
    for stat in stats {
        let name = metric_name(stat);
        let size = count(&stat["n"]);
        let numbers = STATS_FIELDS.map(|key| number_text(&stat[key]));
        table_row(
            out,
            &[
                &name,
                &size,
                &numbers[0],
                &numbers[1],
                &numbers[2],
                &numbers[3],
                &numbers[4],
                &numbers[5],
                &numbers[6],
            ],
        )?;
    }
    out.write_all(b"</tbody></table></section>\n")
}

#[derive(Clone, Copy)]
pub(crate) enum HtmlDetailKind {
    Failure,
    Outlier,
}

impl HtmlDetailKind {
    fn headers(self) -> &'static [&'static str] {
        match self {
            Self::Failure => &[
                "记录ID", "时间", "型号", "条码", "通道", "指标", "状态", "原因",
            ],
            Self::Outlier => &["记录ID", "时间", "型号", "通道", "指标", "数值", "单位"],
        }
    }
}

pub(crate) struct HtmlDetailTable<'a, W> {
    out: &'a mut W,
    kind: HtmlDetailKind,
    has_rows: bool,
}

pub(crate) fn write_html_detail_start<W: Write>(
    out: &mut W,
    kind: HtmlDetailKind,
) -> io::Result<HtmlDetailTable<'_, W>> {
    let (id, title) = match kind {
        HtmlDetailKind::Failure => ("failures-title", "失败和跳过记录"),
        HtmlDetailKind::Outlier => ("outliers-title", "离群记录"),
    };
    heading(out, id, title)?;
    Ok(HtmlDetailTable {
        out,
        kind,
        has_rows: false,
    })
}

impl<W: Write> HtmlDetailTable<'_, W> {
    pub(crate) fn write_row(&mut self, row: &Value) -> io::Result<()> {
        if !self.has_rows {
            table_header(self.out, self.kind.headers())?;
            self.has_rows = true;
        }
        let field = |key| text(&row[key]);
        let id = field("audio_data_id");
        let date = field("record_date");
        let model = field("product_model");
        let channel = field("channel_label");
        let metric = field("metric_label");
        match self.kind {
            HtmlDetailKind::Failure => table_row(
                self.out,
                &[
                    id,
                    date,
                    model,
                    field("barcode"),
                    channel,
                    metric,
                    status_name(field("status")),
                    field("error_message"),
                ],
            ),
            HtmlDetailKind::Outlier => table_row(
                self.out,
                &[
                    id,
                    date,
                    model,
                    channel,
                    metric,
                    &number_text(&row["metric_value"]),
                    field("metric_unit"),
                ],
            ),
        }
    }

    pub(crate) fn finish(self) -> io::Result<()> {
        if self.has_rows {
            return self.out.write_all(b"</tbody></table></section>\n");
        }
        let message = match self.kind {
            HtmlDetailKind::Failure => "无失败或跳过记录",
            HtmlDetailKind::Outlier => "无离群记录",
        };
        writeln!(self.out, "<p class=\"empty\">{message}</p></section>")
    }
}

pub(crate) fn write_html_footer(out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"</main></body></html>\n")
}

fn heading(out: &mut impl Write, id: &str, label: &str) -> io::Result<()> {
    write!(out, "<section aria-labelledby=\"{id}\"><h2 id=\"{id}\">")?;
    escaped(out, label)?;
    out.write_all(b"</h2>")
}

fn table_header(out: &mut impl Write, columns: &[&str]) -> io::Result<()> {
    out.write_all(b"<table><thead><tr>")?;
    for title in columns {
        out.write_all(b"<th scope=\"col\">")?;
        escaped(out, title)?;
        out.write_all(b"</th>")?;
    }
    out.write_all(b"</tr></thead><tbody>")
}

fn table_row(out: &mut impl Write, fields: &[&str]) -> io::Result<()> {
    out.write_all(b"<tr>")?;
    for field in fields {
        out.write_all(b"<td>")?;
        escaped(out, field)?;
        out.write_all(b"</td>")?;
    }
    out.write_all(b"</tr>\n")
}

fn summary_cell(out: &mut impl Write, label: &str, value: &str) -> io::Result<()> {
    out.write_all(b"<tr><th scope=\"row\">")?;
    escaped(out, label)?;
    out.write_all(b"</th><td>")?;
    escaped(out, value)?;
    out.write_all(b"</td></tr>\n")
}

fn escaped(out: &mut impl Write, value: &str) -> io::Result<()> {
    let bytes = value.as_bytes();
    let mut start = 0;
    for (index, &value) in bytes.iter().enumerate() {
        let entity: &[u8] = match value {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' => b"&quot;",
            b'\'' => b"&#39;",
            0 => b"&#xfffd;",
            _ => continue,
        };
        out.write_all(&bytes[start..index])?;
        out.write_all(entity)?;
        start = index + 1;
    }
    out.write_all(&bytes[start..])
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn count(value: &Value) -> String {
    value.as_u64().unwrap_or(0).to_string()
}

fn finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

fn number_text(value: &Value) -> String {
    finite(value).map_or_else(String::new, format_number)
}

fn format_number(number: f64) -> String {
    let scientific = format!("{number:.5e}");
    let (digits, exponent) = scientific
        .split_once('e')
        .expect("finite scientific notation");
    let exponent = exponent.parse::<i32>().expect("scientific exponent");
    if !(-4..6).contains(&exponent) {
        return format!("{}e{exponent:+03}", trim_decimal(digits));
    }
    let precision = (5 - exponent) as usize;
    trim_decimal(&format!("{number:.precision$}")).to_owned()
}

fn trim_decimal(number: &str) -> &str {
    if number.contains('.') {
        number.trim_end_matches('0').trim_end_matches('.')
    } else {
        number
    }
}

fn metric_name(stat: &Value) -> String {
    let name = text(&stat["metric_label"]);
    let unit = text(&stat["metric_unit"]);
    if unit.is_empty() {
        name.to_owned()
    } else {
        format!("{name}（{unit}）")
    }
}

fn status_name(status: &str) -> &str {
    match status {
        "ok" => "正常",
        "skipped" => "跳过",
        "failed" => "失败",
        _ => status,
    }
}

fn write_charts(out: &mut impl Write, stats: &[Value]) -> io::Result<()> {
    heading(out, "charts-title", "直方图与正态拟合")?;
    if stats.is_empty() {
        out.write_all("<p class=\"empty\">无可用图表</p>".as_bytes())?;
    }
    for (index, stat) in stats.iter().enumerate() {
        write_chart(out, index, stat)?;
    }
    out.write_all(b"</section>\n")
}

const LEFT: f64 = 58.0;
const RIGHT: f64 = 696.0;
const TOP: f64 = 26.0;
const BOTTOM: f64 = 225.0;

fn write_chart(out: &mut impl Write, index: usize, stat: &Value) -> io::Result<()> {
    let name = metric_name(stat);
    let histogram: Vec<_> = array(&stat["histogram_bins"])
        .windows(2)
        .zip(array(&stat["histogram_counts"]))
        .filter_map(|(edges, count)| {
            let (left, right) = (finite(&edges[0])?, finite(&edges[1])?);
            (left < right).then_some((left, right, finite(count)?.max(0.0)))
        })
        .collect();
    let mut normal: Vec<_> = array(&stat["normal_x"])
        .iter()
        .zip(array(&stat["normal_y"]))
        .filter_map(|(x, y)| Some((finite(x)?, finite(y)?.max(0.0))))
        .collect();
    if normal.len() < 2 || stat["normal_available"].as_bool() == Some(false) {
        normal.clear();
    }
    let markers = sigma_markers(stat);
    let xs = histogram
        .iter()
        .flat_map(|&(left, right, _)| [left, right])
        .chain(normal.iter().map(|&(x, _)| x))
        .chain(markers.iter().map(|&(x, _, _)| x));
    let (min, max) = xs.fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), x| {
        (min.min(x), max.max(x))
    });

    out.write_all(b"<figure class=\"chart-block\"><figcaption>")?;
    escaped(out, &name)?;
    write!(
        out,
        "</figcaption><svg class=\"chart\" viewBox=\"0 0 720 278\" width=\"720\" height=\"278\" role=\"img\" aria-labelledby=\"chart-title-{index}\" aria-describedby=\"chart-desc-{index}\"><title id=\"chart-title-{index}\">"
    )?;
    escaped(out, &name)?;
    write!(out, " 直方图</title><desc id=\"chart-desc-{index}\">")?;
    if (histogram.is_empty() && normal.is_empty()) || min >= max {
        return out.write_all("无可用直方图数据</desc><text class=\"note\" x=\"24\" y=\"139\">无可用直方图数据</text></svg></figure>\n".as_bytes());
    }
    write!(
        out,
        "共 {} 个样本，{} 个区间。",
        count(&stat["n"]),
        histogram.len()
    )?;
    if !normal.is_empty() {
        out.write_all("曲线显示按区间宽度缩放的正态拟合。".as_bytes())?;
    }
    out.write_all(b"</desc>")?;

    let y_max = histogram
        .iter()
        .map(|&(_, _, y)| y)
        .chain(normal.iter().map(|&(_, y)| y))
        .fold(0.0, f64::max);
    let x_ticks = axis_ticks(min, max, 6);
    let y_ticks = axis_ticks(0.0, if y_max > 0.0 { y_max } else { 1.0 }, 5);
    let low = min.min(x_ticks[0]);
    let high = max.max(*x_ticks.last().unwrap());
    let y_max = y_max.max(*y_ticks.last().unwrap());
    let scale_x = |value| LEFT + axis_fraction(value, low, high) * (RIGHT - LEFT);
    let scale_y = |value| BOTTOM - (value / y_max) * (BOTTOM - TOP);

    for tick in x_ticks {
        let x = scale_x(tick);
        writeln!(
            out,
            r#"<line class="grid-line vertical-grid" x1="{x:.3}" y1="{TOP}" x2="{x:.3}" y2="{BOTTOM}"/><line class="tick-mark" x1="{x:.3}" y1="{BOTTOM}" x2="{x:.3}" y2="229"/><text class="x-tick-label" x="{x:.3}" y="245" text-anchor="middle">{}</text>"#,
            format_number(tick)
        )?;
    }
    for tick in y_ticks {
        let y = scale_y(tick);
        let label_y = y + 4.0;
        writeln!(
            out,
            r#"<line class="grid-line horizontal-grid" x1="{LEFT}" y1="{y:.3}" x2="{RIGHT}" y2="{y:.3}"/><line class="tick-mark" x1="54" y1="{y:.3}" x2="{LEFT}" y2="{y:.3}"/><text class="y-tick-label" x="50" y="{label_y:.3}" text-anchor="end">{}</text>"#,
            format_number(tick)
        )?;
    }
    writeln!(
        out,
        r#"<path class="axis" d="M{LEFT} {TOP} V{BOTTOM} H{RIGHT}"/><text class="axis-label" x="{LEFT}" y="17">样本数</text>"#
    )?;
    for (left, right, samples) in histogram {
        let x = scale_x(left);
        let span = scale_x(right) - x;
        let inset = (span * 0.1).min(1.0);
        let x = x + inset;
        let width = span - 2.0 * inset;
        let y = scale_y(samples);
        let height = BOTTOM - y;
        writeln!(
            out,
            r#"<rect class="histogram-bar" x="{x:.3}" y="{y:.3}" width="{width:.3}" height="{height:.3}"/>"#
        )?;
    }
    if normal.is_empty() {
        writeln!(
            out,
            r#"<text class="note" x="{LEFT}" y="268">样本不足或方差为零，未显示正态曲线</text>"#
        )?;
    } else {
        out.write_all(b"<polyline class=\"normal-line\" points=\"")?;
        for (x, y) in normal {
            write!(out, "{:.3},{:.3} ", scale_x(x), scale_y(y))?;
        }
        out.write_all(b"\"/>\n")?;
    }
    for (value, label, class) in markers {
        let x = scale_x(value);
        writeln!(
            out,
            r#"<line class="sigma-line {class}" x1="{x:.3}" y1="{TOP}" x2="{x:.3}" y2="{BOTTOM}"/><text class="sigma-label {class}" x="{x:.3}" y="40" text-anchor="middle">{label}</text>"#
        )?;
    }
    out.write_all(b"</svg></figure>\n")
}

fn sigma_markers(stat: &Value) -> Vec<(f64, &'static str, &'static str)> {
    let Some((mean, std)) = finite(&stat["mean"])
        .zip(finite(&stat["std"]))
        .filter(|&(_, std)| std > 0.0)
    else {
        return Vec::new();
    };
    [
        (-3.0_f64, "-3σ", "sigma-3"),
        (-2.0, "-2σ", "sigma-2"),
        (-1.0, "-1σ", "sigma-1"),
        (0.0, "均值", "sigma-mean"),
        (1.0, "+1σ", "sigma-1"),
        (2.0, "+2σ", "sigma-2"),
        (3.0, "+3σ", "sigma-3"),
    ]
    .into_iter()
    .filter_map(|(multiple, label, class)| {
        let value = multiple.mul_add(std, mean);
        value.is_finite().then_some((value, label, class))
    })
    .collect()
}

fn axis_fraction(value: f64, min: f64, max: f64) -> f64 {
    let span = max - min;
    if span.is_finite() {
        (value - min) / span
    } else {
        (value * 0.5 - min * 0.5) / (max * 0.5 - min * 0.5)
    }
}

fn axis_ticks(min: f64, max: f64, target: usize) -> Vec<f64> {
    let raw = (max - min) / (target - 1) as f64;
    let magnitude = 10.0_f64.powf(raw.log10().floor());
    if !magnitude.is_finite() || magnitude <= 0.0 {
        return vec![min, max];
    }
    let fraction = raw / magnitude;
    let step = magnitude
        * [1.0, 2.0, 2.5, 5.0, 10.0]
            .into_iter()
            .find(|&multiplier| multiplier >= fraction)
            .unwrap_or(10.0);
    let first = (min / step).floor() * step;
    let last = (max / step).ceil() * step;
    let intervals = ((last - first) / step).round() as usize;
    if !(1..=64).contains(&intervals) || !first.is_finite() || !last.is_finite() {
        return vec![min, max];
    }
    let ticks: Vec<_> = (0..=intervals)
        .map(|index| {
            let tick = first + index as f64 * step;
            if tick.abs() < step * 1e-9 {
                0.0
            } else {
                tick
            }
        })
        .collect();
    if ticks.windows(2).all(|edge| edge[0] < edge[1]) && ticks.iter().all(|tick| tick.is_finite()) {
        ticks
    } else {
        vec![min, max]
    }
}

const CSS: &str = r#"
body{margin:0;color:#19232e;background:#f6f8fa;font:14px/1.5 'Microsoft YaHei','PingFang SC',sans-serif}
main{max-width:1180px;margin:0 auto;padding:24px}h1{font-size:1.8rem;margin:0 0 16px}h2{font-size:1.2rem;margin:0 0 12px}
section{border:1px solid #d9e0e8;background:#fff;padding:16px;margin:0 0 16px}
table{border-collapse:collapse;width:100%;font-size:.9rem}th,td{border:1px solid #d9e0e8;padding:6px 8px;text-align:left;vertical-align:top;overflow-wrap:anywhere}
th{background:#edf1f5}.summary-table th{width:160px}td{white-space:pre-wrap}.empty,.note{color:#46556a}
.chart-block{margin:0 0 16px;break-inside:avoid}figcaption{font-weight:650;margin-bottom:6px}
.chart{display:block;width:100%;height:auto;max-width:720px;border:1px solid #d9e0e8}
.axis,.tick-mark{stroke:#58687c;fill:none}.grid-line{stroke:#e0e6ec}
.x-tick-label,.y-tick-label,.axis-label,.note{font-size:12px;fill:#46556a}
.histogram-bar{fill:#466fa6;fill-opacity:.8}.normal-line{stroke:#a22b3e;stroke-width:2;fill:none}
.sigma-line{stroke-width:1;stroke-dasharray:5 4}.sigma-label{font-size:11px;font-weight:650}
.sigma-mean{stroke:#17212f;fill:#17212f}.sigma-1{stroke:#176943;fill:#176943}.sigma-2{stroke:#83600d;fill:#83600d}.sigma-3{stroke:#5c368e;fill:#5c368e}
.sigma-label{stroke:none}
@page{margin:13mm}@media print{body,section{background:#fff}main{max-width:none;padding:0}section{border:0;padding:0}h2,figcaption{break-after:avoid}thead{display:table-header-group}tr{break-inside:avoid}}
@media(max-width:620px){main{padding:10px}section{padding:9px}.summary-table th{width:auto}th,td{padding:4px}}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn csv_preserves_legacy_header_quoting_and_numeric_values() {
        let mut out = Vec::new();
        write_csv_header(&mut out).unwrap();
        write_csv_row(
            &mut out,
            &json!({
                "audio_data_id": "sample-01",
                "record_date": "2026-06-18T09:00:00+08:00",
                "product_model": "机型,\"A\"",
                "barcode": "+00042",
                "label": "OK",
                "label_source": "manual",
                "analyse_config": null,
                "channel_label": "CH1",
                "metric_key": "spl_peak_db",
                "metric_label": "声压级峰值",
                "metric_value": -12.25,
                "metric_unit": "dB",
                "status": "ok",
                "error_message": "第一行\n第二行",
            }),
        )
        .unwrap();
        assert!(out.starts_with(&[0xef, 0xbb, 0xbf]));
        let text = std::str::from_utf8(&out[3..]).unwrap();
        assert_eq!(
            text,
            concat!(
                "audio_data_id,record_date,product_model,barcode,label,label_source,analyse_config,channel_label,metric_key,metric_label,metric_value,metric_unit,status,error_message\r\n",
                "sample-01,2026-06-18T09:00:00+08:00,\"机型,\"\"A\"\"\",\"'+00042\",OK,manual,,CH1,spl_peak_db,声压级峰值,-12.25,dB,ok,\"第一行\n第二行\"\r\n",
            )
        );
    }

    #[test]
    fn csv_quotes_formula_prefixes_and_leading_controls_as_text() {
        for input in [
            "=12",
            "  +7",
            "-0002",
            "@file",
            "＝1",
            "\nentry",
            "  \tentry",
            "\u{feff}entry",
            "\u{200b}=12",
            "\u{0}entry",
        ] {
            let mut out = Vec::new();
            csv_text(&mut out, input).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), format!("\"'{input}\""));
        }
        let mut out = Vec::new();
        write_csv_row(&mut out, &json!({"metric_value": "+7", "status":"failed"})).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            ",,,,,,,,,,\"'+7\",,failed,\r\n"
        );
    }

    #[test]
    fn html_streams_escaped_filters_and_details_with_accessible_print_charts() {
        let summary = json!({
            "generated_at": "2026-06-18T10:00:00+08:00",
            "total_records": 6, "valid_record_count": 5, "skipped_record_count": 0,
            "failed_record_count": 1, "label_counts": {"ok": 3, "ng": 2, "not_labeled": 1},
            "stats": [{
                "metric_label": "峰值 <b>", "metric_unit": "dB", "n": 5,
                "mean": 10.0, "std": 1.0, "min": 8.0, "max": 12.0, "p5": 8.5, "p50": 10.0, "p95": 11.5,
                "histogram_bins": [8,9,10,11,12], "histogram_counts": [1,1,1,2],
                "normal_x": [7,10,13], "normal_y": [0,1.8,0],
            }],
        });
        let filters = json!({
            "product_models": ["M&A", "<测试>"] , "start_time": "2026-06-18 09:00:00",
            "end_time": "2026-06-19 18:00:00", "barcode": "ALL", "barcode_regex": true,
            "labels": ["OK", "not_labeled"],
        });
        let mut out = Vec::new();
        write_html_header(&mut out, &summary, &filters).unwrap();
        let mut failures = write_html_detail_start(&mut out, HtmlDetailKind::Failure).unwrap();
        failures
            .write_row(&json!({
                "audio_data_id": "rec-01", "product_model": "<script>alert(1)</script>",
                "barcode": "SN&<1>", "channel_label": "CH6", "metric_label": "峰值", "status": "failed",
                "error_message": "坏文件 & \"路径\" '<WAV>'",
            }))
            .unwrap();
        failures.finish().unwrap();
        let mut outliers = write_html_detail_start(&mut out, HtmlDetailKind::Outlier).unwrap();
        outliers
            .write_row(&json!({
                "audio_data_id": "rec-02", "product_model": "M1", "channel_label": "CH2",
                "metric_label": "峰值", "metric_value": -15.25, "metric_unit": "dB",
            }))
            .unwrap();
        outliers.finish().unwrap();
        write_html_footer(&mut out).unwrap();
        let html = String::from_utf8(out).unwrap();
        for value in [
            "<html lang=\"zh-CN\">",
            "@media print",
            "2026-06-18T10:00:00+08:00",
            "数据覆盖摘要",
            "<th scope=\"row\">OK 数量</th><td>3</td>",
            "<td>型号</td><td>M&amp;A，&lt;测试&gt;</td>",
            "<td>SN码</td><td>ALL</td>",
            "正则匹配",
            "OK，未标注",
            "统计结果",
            "峰值 &lt;b&gt;（dB）",
            "<svg",
            "role=\"img\" aria-labelledby=\"chart-title-0\"",
            "<desc id=\"chart-desc-0\">",
            "class=\"histogram-bar\"",
            "class=\"normal-line\"",
            "class=\"sigma-line sigma-mean\"",
            "+1σ",
            "-3σ",
            "&lt;script&gt;alert(1)&lt;/script&gt;",
            "SN&amp;&lt;1&gt;",
            "<td>CH6</td><td>峰值</td>",
            "坏文件 &amp; &quot;路径&quot; &#39;&lt;WAV&gt;&#39;",
            "<td>失败</td>",
            "离群记录",
            "<td>CH2</td>",
            "<td>-15.25</td>",
        ] {
            assert!(html.contains(value), "missing {value}");
        }
        assert!(html.matches("class=\"x-tick-label\"").count() >= 5);
        assert!(html.matches("class=\"y-tick-label\"").count() >= 4);
        assert!(!html.contains("<script") && !html.contains("https://"));
        assert_eq!(
            html.matches("<section ").count(),
            html.matches("</section>").count()
        );
        assert!(html.ends_with("</main></body></html>\n"));
    }

    #[test]
    fn empty_sections_publish_useful_messages_and_no_empty_details_table() {
        let mut out = Vec::new();
        write_html_header(&mut out, &json!({}), &json!({"labels":[]})).unwrap();
        write_html_detail_start(&mut out, HtmlDetailKind::Failure)
            .unwrap()
            .finish()
            .unwrap();
        write_html_detail_start(&mut out, HtmlDetailKind::Outlier)
            .unwrap()
            .finish()
            .unwrap();
        write_html_footer(&mut out).unwrap();
        let html = String::from_utf8(out).unwrap();
        for value in [
            "<td>状态标签</td><td>未选择</td>",
            "无可用统计结果",
            "无可用图表",
            "无失败或跳过记录",
            "无离群记录",
        ] {
            assert!(html.contains(value));
        }
        assert_eq!(html.matches("<table").count(), 2);
    }

    #[test]
    fn printable_chart_keeps_finite_coordinates_for_extreme_valid_values() {
        let value = json!({
            "metric_label": "振动", "n": 3, "mean": 0.0, "std": f64::MAX,
            "histogram_bins": [f64::MIN, 0.0, f64::MAX], "histogram_counts": [1, 2],
        });
        let mut out = Vec::new();
        write_chart(&mut out, 0, &value).unwrap();
        let svg = String::from_utf8(out).unwrap();
        assert_eq!(svg.matches("<rect").count(), 2);
        assert!(!svg.contains("NaN") && !svg.contains("inf"));
    }
}
