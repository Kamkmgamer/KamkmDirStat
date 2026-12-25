//! Built-in file format converter: images (PNG/JPEG/WebP/BMP/ICO), tabular data
//! (CSV/TSV/JSON/Markdown/HTML), text/documents (Markdown to HTML, JSON pretty/minify,
//! LF/CRLF line endings), and archives (ZIP/7Z/TAR.ZST/TAR.GZ).
//!
//! Conversions always write to a new sibling path without overwriting existing files.

use crate::backend::archive::{
    self, ArchiveFormat, CompressionLevel, CreateSpec, ExtractDestination, ExtractSpec, JobControl,
};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Supported conversion targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConvertTarget {
    Png,
    Jpeg,
    Webp,
    Bmp,
    Ico,
    Csv,
    Tsv,
    JsonTable,
    MarkdownTable,
    HtmlTable,
    MarkdownToHtml,
    JsonPretty,
    JsonMinify,
    LineEndingsLf,
    LineEndingsCrlf,
    ArchiveZip,
    ArchiveSevenZ,
    ArchiveTarZst,
    ArchiveTarGz,
}

impl ConvertTarget {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG image (.png)",
            Self::Jpeg => "JPEG image (.jpg)",
            Self::Webp => "WebP lossless (.webp)",
            Self::Bmp => "BMP bitmap (.bmp)",
            Self::Ico => "Windows icon (.ico)",
            Self::Csv => "CSV spreadsheet (.csv)",
            Self::Tsv => "TSV tab-separated (.tsv)",
            Self::JsonTable => "JSON records (.json)",
            Self::MarkdownTable => "Markdown table (.md)",
            Self::HtmlTable => "HTML table (.html)",
            Self::MarkdownToHtml => "Styled HTML document (.html)",
            Self::JsonPretty => "Pretty-printed JSON (.json)",
            Self::JsonMinify => "Minified JSON (.json)",
            Self::LineEndingsLf => "Unix line endings (LF)",
            Self::LineEndingsCrlf => "Windows line endings (CRLF)",
            Self::ArchiveZip => "ZIP archive (.zip)",
            Self::ArchiveSevenZ => "7-Zip archive (.7z)",
            Self::ArchiveTarZst => "TAR.ZST archive (.tar.zst)",
            Self::ArchiveTarGz => "TAR.GZ archive (.tar.gz)",
        }
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::Png | Self::Jpeg | Self::Webp | Self::Bmp | Self::Ico => "Images",
            Self::Csv | Self::Tsv | Self::JsonTable | Self::MarkdownTable | Self::HtmlTable => {
                "Tables & Data"
            }
            Self::MarkdownToHtml
            | Self::JsonPretty
            | Self::JsonMinify
            | Self::LineEndingsLf
            | Self::LineEndingsCrlf => "Text & Documents",
            Self::ArchiveZip | Self::ArchiveSevenZ | Self::ArchiveTarZst | Self::ArchiveTarGz => {
                "Archives"
            }
        }
    }
}

/// Returns conversion targets applicable to `path`.
pub fn available_targets(path: &Path) -> Vec<ConvertTarget> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let mut targets = Vec::new();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "webp" | "gif" | "bmp" | "ico" => {
            for (target, skip_exts) in [
                (ConvertTarget::Png, &["png"][..]),
                (ConvertTarget::Jpeg, &["jpg", "jpeg", "jpe", "jfif"][..]),
                (ConvertTarget::Webp, &["webp"][..]),
                (ConvertTarget::Bmp, &["bmp"][..]),
                (ConvertTarget::Ico, &["ico"][..]),
            ] {
                if !skip_exts.contains(&ext.as_str()) {
                    targets.push(target);
                }
            }
        }
        "csv" => {
            targets.extend([
                ConvertTarget::Tsv,
                ConvertTarget::JsonTable,
                ConvertTarget::MarkdownTable,
                ConvertTarget::HtmlTable,
                ConvertTarget::LineEndingsLf,
                ConvertTarget::LineEndingsCrlf,
            ]);
        }
        "tsv" => {
            targets.extend([
                ConvertTarget::Csv,
                ConvertTarget::JsonTable,
                ConvertTarget::MarkdownTable,
                ConvertTarget::HtmlTable,
                ConvertTarget::LineEndingsLf,
                ConvertTarget::LineEndingsCrlf,
            ]);
        }
        "json" => {
            targets.extend([
                ConvertTarget::JsonPretty,
                ConvertTarget::JsonMinify,
                ConvertTarget::Csv,
                ConvertTarget::Tsv,
                ConvertTarget::MarkdownTable,
                ConvertTarget::HtmlTable,
                ConvertTarget::LineEndingsLf,
                ConvertTarget::LineEndingsCrlf,
            ]);
        }
        "md" | "markdown" => {
            targets.extend([
                ConvertTarget::MarkdownToHtml,
                ConvertTarget::LineEndingsLf,
                ConvertTarget::LineEndingsCrlf,
            ]);
        }
        "txt" | "log" | "toml" | "yaml" | "yml" | "xml" | "ini" | "cfg" | "conf" | "html"
        | "htm" | "css" | "js" | "ts" | "jsx" | "tsx" | "rs" | "py" | "sh" | "ps1" | "bat"
        | "sql" | "c" | "h" | "cpp" | "go" | "java" => {
            targets.extend([ConvertTarget::LineEndingsLf, ConvertTarget::LineEndingsCrlf]);
        }
        _ => {}
    }

    if archive::is_archive_path(path) {
        let src_fmt = archive::detect_by_extension(path).ok();
        for (target, fmt) in [
            (ConvertTarget::ArchiveZip, ArchiveFormat::Zip),
            (ConvertTarget::ArchiveSevenZ, ArchiveFormat::SevenZ),
            (ConvertTarget::ArchiveTarZst, ArchiveFormat::TarZst),
            (ConvertTarget::ArchiveTarGz, ArchiveFormat::TarGz),
        ] {
            if src_fmt != Some(fmt) {
                targets.push(target);
            }
        }
    }

    targets
}

/// Computes the common targets supported across every file in `paths`.
pub fn common_targets(paths: &[PathBuf]) -> Vec<ConvertTarget> {
    let Some((first, rest)) = paths.split_first() else {
        return Vec::new();
    };
    let mut common = available_targets(first);
    for path in rest {
        let allowed = available_targets(path);
        common.retain(|t| allowed.contains(t));
    }
    common
}

/// Generates a sibling output path that never collides with an existing file.
pub fn unique_output_path(
    source: &Path,
    stem_override: Option<&str>,
    suffix: Option<&str>,
    new_ext: &str,
) -> PathBuf {
    let parent = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = stem_override
        .map(str::to_owned)
        .unwrap_or_else(|| {
            source
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "converted".into())
        });
    let suffix = suffix.unwrap_or("");
    let make = |counter: Option<u32>| {
        let count_part = counter.map(|n| format!("-{n}")).unwrap_or_default();
        if new_ext.is_empty() {
            parent.join(format!("{stem}{suffix}{count_part}"))
        } else {
            parent.join(format!("{stem}{suffix}{count_part}.{new_ext}"))
        }
    };
    let first = make(None);
    if !first.exists() {
        return first;
    }
    for n in 1..=999 {
        let candidate = make(Some(n));
        if !candidate.exists() {
            return candidate;
        }
    }
    make(Some(1000))
}

/// Converts `source` into `target`, returning the newly created sibling path.
pub fn convert_file(source: &Path, target: ConvertTarget) -> Result<PathBuf, String> {
    if !fs::metadata(source)
        .map_err(|e| format!("Could not access {}: {e}", source.display()))?
        .is_file()
    {
        return Err("Only regular files can be converted.".into());
    }
    match target {
        ConvertTarget::Png
        | ConvertTarget::Jpeg
        | ConvertTarget::Webp
        | ConvertTarget::Bmp
        | ConvertTarget::Ico => convert_image(source, target),
        ConvertTarget::Csv
        | ConvertTarget::Tsv
        | ConvertTarget::JsonTable
        | ConvertTarget::MarkdownTable
        | ConvertTarget::HtmlTable => convert_table(source, target),
        ConvertTarget::MarkdownToHtml => convert_markdown_html(source),
        ConvertTarget::JsonPretty => convert_json_format(source, true),
        ConvertTarget::JsonMinify => convert_json_format(source, false),
        ConvertTarget::LineEndingsLf => convert_line_endings(source, false),
        ConvertTarget::LineEndingsCrlf => convert_line_endings(source, true),
        ConvertTarget::ArchiveZip => convert_archive(source, ArchiveFormat::Zip),
        ConvertTarget::ArchiveSevenZ => convert_archive(source, ArchiveFormat::SevenZ),
        ConvertTarget::ArchiveTarZst => convert_archive(source, ArchiveFormat::TarZst),
        ConvertTarget::ArchiveTarGz => convert_archive(source, ArchiveFormat::TarGz),
    }
}

fn convert_image(source: &Path, target: ConvertTarget) -> Result<PathBuf, String> {
    let img = image::open(source).map_err(|e| format!("Could not decode image: {e}"))?;
    let (ext, format) = match target {
        ConvertTarget::Png => ("png", ImageFormat::Png),
        ConvertTarget::Jpeg => ("jpg", ImageFormat::Jpeg),
        ConvertTarget::Webp => ("webp", ImageFormat::WebP),
        ConvertTarget::Bmp => ("bmp", ImageFormat::Bmp),
        ConvertTarget::Ico => ("ico", ImageFormat::Ico),
        _ => unreachable!(),
    };
    let output = unique_output_path(source, None, None, ext);
    let prepared = match target {
        ConvertTarget::Jpeg => flatten_alpha_white(&img),
        ConvertTarget::Ico if img.width() > 256 || img.height() > 256 => img.thumbnail(256, 256),
        _ => img,
    };
    prepared
        .save_with_format(&output, format)
        .map_err(|e| format!("Could not encode {ext}: {e}"))?;
    Ok(output)
}

fn flatten_alpha_white(img: &DynamicImage) -> DynamicImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px[3] as u16;
        let inv = 255 - a;
        let r = ((px[0] as u16 * a + 255 * inv) / 255) as u8;
        let g = ((px[1] as u16 * a + 255 * inv) / 255) as u8;
        let b = ((px[2] as u16 * a + 255 * inv) / 255) as u8;
        rgb.put_pixel(x, y, Rgb([r, g, b]));
    }
    DynamicImage::ImageRgb8(rgb)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn convert_table(source: &Path, target: ConvertTarget) -> Result<PathBuf, String> {
    let text = fs::read_to_string(source).map_err(|e| format!("Could not read text file: {e}"))?;
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let table = match ext.as_str() {
        "csv" => parse_delimited(&text, ',')?,
        "tsv" => parse_delimited(&text, '\t')?,
        "json" => parse_json_table(&text)?,
        _ => return Err("Unsupported source table format.".into()),
    };

    let (new_ext, body) = match target {
        ConvertTarget::Csv => ("csv", write_delimited(&table, ',')),
        ConvertTarget::Tsv => ("tsv", write_delimited(&table, '\t')),
        ConvertTarget::JsonTable => ("json", write_json_table(&table)?),
        ConvertTarget::MarkdownTable => ("md", write_markdown_table(&table)),
        ConvertTarget::HtmlTable => {
            let title = source
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Table".into());
            ("html", write_html_table(&title, &table))
        }
        _ => unreachable!(),
    };

    let output = unique_output_path(source, None, None, new_ext);
    fs::write(&output, body).map_err(|e| format!("Could not write output: {e}"))?;
    Ok(output)
}

fn parse_delimited(input: &str, sep: char) -> Result<Table, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cell.push(c);
            }
        } else if c == '"' && cell.is_empty() {
            in_quotes = true;
        } else if c == sep {
            row.push(std::mem::take(&mut cell));
        } else if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut cell));
            if !(row.len() == 1 && row[0].is_empty()) {
                records.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else if c == '\n' {
            row.push(std::mem::take(&mut cell));
            if !(row.len() == 1 && row[0].is_empty()) {
                records.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else {
            cell.push(c);
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        records.push(row);
    }

    if records.is_empty() {
        return Err("The input table is empty.".into());
    }
    let width = records.iter().map(Vec::len).max().unwrap_or(0);
    let mut headers = records.remove(0);
    headers.resize(width, String::new());
    for (i, h) in headers.iter_mut().enumerate() {
        if h.trim().is_empty() {
            *h = format!("column_{}", i + 1);
        }
    }
    for r in &mut records {
        r.resize(width, String::new());
    }
    Ok(Table { headers, rows: records })
}

fn parse_json_table(input: &str) -> Result<Table, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let val: Value = serde_json::from_str(input).map_err(|e| format!("Invalid JSON: {e}"))?;
    let arr = val
        .as_array()
        .ok_or("JSON table conversion expects a top-level JSON array of objects or arrays.")?;
    if arr.is_empty() {
        return Err("JSON array is empty.".into());
    }
    if arr.iter().all(Value::is_object) {
        let mut headers = Vec::new();
        let mut seen = BTreeSet::new();
        for item in arr {
            if let Some(obj) = item.as_object() {
                for key in obj.keys() {
                    if seen.insert(key.clone()) {
                        headers.push(key.clone());
                    }
                }
            }
        }
        let rows = arr
            .iter()
            .map(|item| {
                let obj = item.as_object().unwrap();
                headers
                    .iter()
                    .map(|h| obj.get(h).map(json_cell).unwrap_or_default())
                    .collect()
            })
            .collect();
        return Ok(Table { headers, rows });
    }
    if arr.iter().all(Value::is_array) {
        let mut records: Vec<Vec<String>> = arr
            .iter()
            .map(|row| {
                row.as_array()
                    .unwrap()
                    .iter()
                    .map(json_cell)
                    .collect()
            })
            .collect();
        let width = records.iter().map(Vec::len).max().unwrap_or(0);
        let mut headers = records.remove(0);
        headers.resize(width, String::new());
        for r in &mut records {
            r.resize(width, String::new());
        }
        return Ok(Table { headers, rows: records });
    }
    Err("JSON array must contain either all objects or all arrays to convert to a table.".into())
}

fn json_cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn write_delimited(table: &Table, sep: char) -> String {
    let mut out = String::new();
    write_delimited_row(&mut out, &table.headers, sep);
    for row in &table.rows {
        write_delimited_row(&mut out, row, sep);
    }
    out
}

fn write_delimited_row(out: &mut String, cells: &[String], sep: char) {
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(sep);
        }
        let needs_quote = cell.contains(sep) || cell.contains('"') || cell.contains('\n') || cell.contains('\r');
        if needs_quote {
            out.push('"');
            for c in cell.chars() {
                if c == '"' {
                    out.push('"');
                }
                out.push(c);
            }
            out.push('"');
        } else {
            out.push_str(cell);
        }
    }
    out.push('\n');
}

fn write_json_table(table: &Table) -> Result<String, String> {
    let mut out = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let mut obj = Map::new();
        for (i, header) in table.headers.iter().enumerate() {
            let val = row.get(i).cloned().unwrap_or_default();
            obj.insert(header.clone(), Value::String(val));
        }
        out.push(Value::Object(obj));
    }
    serde_json::to_string_pretty(&out).map_err(|e| format!("Could not serialize JSON: {e}"))
}

fn write_markdown_table(table: &Table) -> String {
    let esc = |s: &str| s.replace('|', "\\|").replace('\n', "<br>").replace('\r', "");
    let mut out = String::new();
    out.push_str("| ");
    out.push_str(&table.headers.iter().map(|s| esc(s)).collect::<Vec<_>>().join(" | "));
    out.push_str(" |\n| ");
    out.push_str(
        &table
            .headers
            .iter()
            .map(|_| "---")
            .collect::<Vec<_>>()
            .join(" | "),
    );
    out.push_str(" |\n");
    for row in &table.rows {
        out.push_str("| ");
        out.push_str(&row.iter().map(|s| esc(s)).collect::<Vec<_>>().join(" | "));
        out.push_str(" |\n");
    }
    out
}

fn write_html_table(title: &str, table: &Table) -> String {
    let mut body = String::from("<table>\n<thead><tr>");
    for h in &table.headers {
        body.push_str(&format!("<th>{}</th>", escape_html(h)));
    }
    body.push_str("</tr></thead>\n<tbody>\n");
    for row in &table.rows {
        body.push_str("<tr>");
        for cell in row {
            body.push_str(&format!("<td>{}</td>", escape_html(cell)));
        }
        body.push_str("</tr>\n");
    }
    body.push_str("</tbody>\n</table>\n");
    wrap_html_doc(title, &body)
}

fn convert_markdown_html(source: &Path) -> Result<PathBuf, String> {
    let md = fs::read_to_string(source).map_err(|e| format!("Could not read Markdown: {e}"))?;
    let title = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Document".into());
    let html_body = render_markdown(&md);
    let html = wrap_html_doc(&title, &html_body);
    let output = unique_output_path(source, None, None, "html");
    fs::write(&output, html).map_err(|e| format!("Could not write HTML: {e}"))?;
    Ok(output)
}

fn render_markdown(input: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    let mut in_list = false;
    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            if in_list {
                out.push_str("</ul>\n");
                in_list = false;
            }
            if in_code {
                out.push_str("</code></pre>\n");
                in_code = false;
            } else {
                out.push_str("<pre><code>");
                in_code = true;
            }
            continue;
        }
        if in_code {
            out.push_str(&escape_html(raw_line));
            out.push('\n');
            continue;
        }
        if trimmed.is_empty() {
            if in_list {
                out.push_str("</ul>\n");
                in_list = false;
            }
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            if !in_list {
                out.push_str("<ul>\n");
                in_list = true;
            }
            out.push_str(&format!("<li>{}</li>\n", render_inline_md(item)));
            continue;
        }
        if in_list {
            out.push_str("</ul>\n");
            in_list = false;
        }
        if trimmed == "---" || trimmed == "***" {
            out.push_str("<hr>\n");
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let heading = &trimmed[hashes + 1..];
            out.push_str(&format!("<h{hashes}>{}</h{hashes}>\n", render_inline_md(heading)));
            continue;
        }
        if let Some(quote) = trimmed.strip_prefix("> ") {
            out.push_str(&format!("<blockquote>{}</blockquote>\n", render_inline_md(quote)));
            continue;
        }
        out.push_str(&format!("<p>{}</p>\n", render_inline_md(trimmed)));
    }
    if in_code {
        out.push_str("</code></pre>\n");
    }
    if in_list {
        out.push_str("</ul>\n");
    }
    out
}

fn render_inline_md(input: &str) -> String {
    let escaped = escape_html(input);
    let mut out = String::with_capacity(escaped.len());
    let chars: Vec<char> = escaped.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == '`') {
                let code: String = chars[i + 1..i + 1 + end].iter().collect();
                out.push_str("<code>");
                out.push_str(&code);
                out.push_str("</code>");
                i += end + 2;
                continue;
            }
        }
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end) = (i + 2..chars.len().saturating_sub(1))
                .find(|&k| chars[k] == '*' && chars[k + 1] == '*')
            {
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str("<strong>");
                out.push_str(&inner);
                out.push_str("</strong>");
                i = end + 2;
                continue;
            }
        }
        if chars[i] == '*' {
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == '*') {
                let inner: String = chars[i + 1..i + 1 + end].iter().collect();
                out.push_str("<em>");
                out.push_str(&inner);
                out.push_str("</em>");
                i += end + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn wrap_html_doc(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
<style>\n\
body {{ font-family: system-ui, -apple-system, sans-serif; max-width: 900px; margin: 2rem auto; padding: 0 1.25rem; line-height: 1.6; color: #1d2026; background: #fafbfc; }}\n\
pre {{ background: #eff2f6; padding: 0.9rem 1rem; border-radius: 8px; overflow-x: auto; }}\n\
code {{ font-family: ui-monospace, SFMono-Regular, Consolas, monospace; background: #eff2f6; padding: 0.1rem 0.35rem; border-radius: 4px; }}\n\
pre code {{ background: none; padding: 0; }}\n\
blockquote {{ border-left: 3px solid #9aa4b2; margin: 1rem 0; padding: 0.25rem 1rem; color: #4e5664; }}\n\
table {{ border-collapse: collapse; width: 100%; font-size: 0.92rem; }}\n\
th, td {{ border: 1px solid #d4dae3; padding: 0.45rem 0.7rem; text-align: left; }}\n\
th {{ background: #eef1f6; font-weight: 600; }}\n\
</style>\n</head>\n<body>\n{body}</body>\n</html>\n",
        escape_html(title)
    )
}

fn convert_json_format(source: &Path, pretty: bool) -> Result<PathBuf, String> {
    let raw = fs::read_to_string(source).map_err(|e| format!("Could not read JSON: {e}"))?;
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let val: Value = serde_json::from_str(text).map_err(|e| format!("Invalid JSON: {e}"))?;
    let formatted = if pretty {
        serde_json::to_string_pretty(&val)
    } else {
        serde_json::to_string(&val)
    }
    .map_err(|e| format!("Could not format JSON: {e}"))?;
    let suffix = if pretty { ".pretty" } else { ".min" };
    let output = unique_output_path(source, None, Some(suffix), "json");
    fs::write(&output, formatted).map_err(|e| format!("Could not write JSON: {e}"))?;
    Ok(output)
}

fn convert_line_endings(source: &Path, crlf: bool) -> Result<PathBuf, String> {
    let text = fs::read_to_string(source).map_err(|e| format!("Could not read text file: {e}"))?;
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let converted = if crlf {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    };
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let suffix = if crlf { "-crlf" } else { "-lf" };
    let output = unique_output_path(source, None, Some(suffix), ext);
    fs::write(&output, converted).map_err(|e| format!("Could not write text file: {e}"))?;
    Ok(output)
}

fn convert_archive(source: &Path, target_format: ArchiveFormat) -> Result<PathBuf, String> {
    let stage = tempfile::tempdir().map_err(|e| format!("Could not create temp workspace: {e}"))?;
    let extract_ctl = JobControl::new();
    archive::extract(
        &ExtractSpec {
            archive: source.to_path_buf(),
            destination: ExtractDestination::Directory(stage.path().to_path_buf()),
            password: None,
            entries: Vec::new(),
            overwrite: true,
            threads: 0,
            max_output_bytes: None,
        },
        &extract_ctl,
    )
    .map_err(|e| e.to_string())?;

    let mut inputs = Vec::new();
    for entry in fs::read_dir(stage.path()).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        inputs.push(entry.path());
    }
    if inputs.is_empty() {
        return Err("Source archive is empty; nothing to convert.".into());
    }

    let stem = archive::archive_stem(source);
    let output = unique_output_path(source, Some(&stem), None, target_format.extension());
    let create_ctl = JobControl::new();
    if let Err(e) = archive::create(
        &CreateSpec {
            inputs,
            output: output.clone(),
            format: target_format,
            level: CompressionLevel::Normal,
            password: None,
            threads: 0,
        },
        &create_ctl,
    ) {
        let _ = fs::remove_file(&output);
        return Err(e.to_string());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_csv_tsv_json_markdown_and_html_tables() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("sales.csv");
        fs::write(&csv_path, "name,note\n\"Alice, A\",10\nBob,\"hi \"\"there\"\"\"\n").unwrap();

        let tsv_path = convert_file(&csv_path, ConvertTarget::Tsv).unwrap();
        assert_eq!(tsv_path.extension().and_then(|s| s.to_str()), Some("tsv"));
        let json_path = convert_file(&tsv_path, ConvertTarget::JsonTable).unwrap();
        let md_path = convert_file(&json_path, ConvertTarget::MarkdownTable).unwrap();
        let html_path = convert_file(&json_path, ConvertTarget::HtmlTable).unwrap();

        let json_val: Value = serde_json::from_str(&fs::read_to_string(&json_path).unwrap()).unwrap();
        assert_eq!(json_val[0]["name"], "Alice, A");
        assert_eq!(json_val[1]["note"], "hi \"there\"");
        assert!(fs::read_to_string(&md_path).unwrap().contains("| name | note |"));
        assert!(fs::read_to_string(&html_path).unwrap().contains("<td>Alice, A</td>"));
    }

    #[test]
    fn converts_images_and_auto_scales_ico() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("sample.png");
        let img = image::RgbaImage::from_pixel(300, 150, image::Rgba([20, 120, 220, 128]));
        DynamicImage::ImageRgba8(img)
            .save_with_format(&src, ImageFormat::Png)
            .unwrap();

        for target in [
            ConvertTarget::Jpeg,
            ConvertTarget::Webp,
            ConvertTarget::Bmp,
            ConvertTarget::Ico,
        ] {
            let out = convert_file(&src, target).unwrap();
            assert!(out.exists(), "missing output for {target:?}");
            assert_ne!(out, src);
        }
        // Converting a second time must not overwrite the first output.
        let second = convert_file(&src, ConvertTarget::Jpeg).unwrap();
        assert!(second.file_name().unwrap().to_string_lossy().contains("-1.jpg"));
    }

    #[test]
    fn converts_markdown_json_and_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        let md = dir.path().join("readme.md");
        fs::write(&md, "# Title\n\n- **Bold** and `code`\n").unwrap();
        let html = convert_file(&md, ConvertTarget::MarkdownToHtml).unwrap();
        let rendered = fs::read_to_string(&html).unwrap();
        assert!(rendered.contains("<h1>Title</h1>"));
        assert!(rendered.contains("<strong>Bold</strong>"));
        assert!(rendered.contains("<code>code</code>"));

        let js = dir.path().join("data.json");
        fs::write(&js, "{\"a\":1,\"b\":[2,3]}").unwrap();
        let pretty = convert_file(&js, ConvertTarget::JsonPretty).unwrap();
        assert!(fs::read_to_string(&pretty).unwrap().contains('\n'));
        let mini = convert_file(&pretty, ConvertTarget::JsonMinify).unwrap();
        assert!(!fs::read_to_string(&mini).unwrap().contains('\n'));

        let crlf = convert_file(&md, ConvertTarget::LineEndingsCrlf).unwrap();
        assert!(fs::read_to_string(&crlf).unwrap().contains("\r\n"));
        let lf = convert_file(&crlf, ConvertTarget::LineEndingsLf).unwrap();
        assert!(!fs::read_to_string(&lf).unwrap().contains('\r'));
    }

    #[test]
    fn converts_zip_archive_to_tar_zst() {
        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("hello.txt");
        fs::write(&payload, b"archive convert payload").unwrap();
        let zip_path = dir.path().join("bundle.zip");
        archive::create(
            &CreateSpec {
                inputs: vec![payload],
                output: zip_path.clone(),
                format: ArchiveFormat::Zip,
                level: CompressionLevel::Fast,
                password: None,
                threads: 1,
            },
            &JobControl::new(),
        )
        .unwrap();

        let tzst = convert_file(&zip_path, ConvertTarget::ArchiveTarZst).unwrap();
        assert!(tzst.to_string_lossy().ends_with(".tar.zst"));
        let info = archive::inspect(&tzst, None).unwrap();
        assert_eq!(info.files, 1);
    }
}
