//! Built-in file format converter: images (PNG/JPEG/WebP/BMP/ICO), tabular data
//! (CSV/TSV/JSON/Markdown/HTML), text/documents (Markdown to HTML, JSON pretty/minify,
//! LF/CRLF line endings), and archives (ZIP/7Z/TAR.ZST/TAR.GZ).
//!
//! Conversions always write to a new sibling path without overwriting existing files.

use crate::backend::archive::{
    self, ArchiveFormat, CompressionLevel, CreateSpec, ExtractDestination, ExtractSpec, JobControl,
};
use image::{DynamicImage, ImageFormat, RgbImage};
use serde::de::{self, DeserializeSeed, Deserializer as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{self, Serialize, SerializeMap, SerializeSeq, Serializer};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

const IO_BUF_SIZE: usize = 128 * 1024;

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
        ConvertTarget::Jpeg => flatten_alpha_white(img),
        ConvertTarget::Ico if img.width() > 256 || img.height() > 256 => img.thumbnail(256, 256),
        _ => img,
    };
    prepared
        .save_with_format(&output, format)
        .map_err(|e| format!("Could not encode {ext}: {e}"))?;
    Ok(output)
}

fn flatten_alpha_white(img: DynamicImage) -> DynamicImage {
    if !img.color().has_alpha() {
        return DynamicImage::ImageRgb8(img.into_rgb8());
    }
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let src = rgba.as_raw();
    let mut dst = vec![0u8; (w as usize) * (h as usize) * 3];
    for (px, out) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
        let a = px[3] as u16;
        let inv = 255 - a;
        out[0] = ((px[0] as u16 * a + 255 * inv) / 255) as u8;
        out[1] = ((px[1] as u16 * a + 255 * inv) / 255) as u8;
        out[2] = ((px[2] as u16 * a + 255 * inv) / 255) as u8;
    }
    let rgb = RgbImage::from_raw(w, h, dst).expect("valid RGB buffer dimensions");
    DynamicImage::ImageRgb8(rgb)
}

fn skip_utf8_bom<R: BufRead>(reader: &mut R) -> io::Result<()> {
    let buf = reader.fill_buf()?;
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        reader.consume(3);
    }
    Ok(())
}

struct DelimitedReader<R: Read> {
    reader: R,
    sep: char,
    buf: Vec<u8>,
    pos: usize,
    valid_end: usize,
    carry_len: usize,
    eof: bool,
    stripped_bom: bool,
    peeked: Option<char>,
}

impl<R: Read> DelimitedReader<R> {
    fn new(reader: R, sep: char) -> Self {
        Self {
            reader,
            sep,
            buf: vec![0u8; IO_BUF_SIZE + 4],
            pos: 0,
            valid_end: 0,
            carry_len: 0,
            eof: false,
            stripped_bom: false,
            peeked: None,
        }
    }

    fn refill(&mut self) -> Result<bool, String> {
        if self.eof {
            return Ok(false);
        }
        loop {
            let n = self
                .reader
                .read(&mut self.buf[self.carry_len..])
                .map_err(|e| format!("Could not read text file: {e}"))?;
            if n == 0 {
                self.eof = true;
                if self.carry_len > 0 {
                    return Err("Could not read text file: stream did not contain valid UTF-8".into());
                }
                self.pos = 0;
                self.valid_end = 0;
                return Ok(false);
            }
            let total = self.carry_len + n;
            match std::str::from_utf8(&self.buf[..total]) {
                Ok(_) => {
                    self.pos = 0;
                    self.valid_end = total;
                    self.carry_len = 0;
                    return Ok(true);
                }
                Err(e) => {
                    if e.error_len().is_some() {
                        return Err(format!("Could not read text file: {e}"));
                    }
                    let valid = e.valid_up_to();
                    let new_carry = total - valid;
                    if valid == 0 {
                        // Only an incomplete multi-byte prefix so far; keep reading.
                        self.carry_len = new_carry;
                        continue;
                    }
                    self.pos = 0;
                    self.valid_end = valid;
                    self.carry_len = new_carry;
                    return Ok(true);
                }
            }
        }
    }

    fn next_raw_char(&mut self) -> Result<Option<char>, String> {
        if self.pos >= self.valid_end {
            if self.carry_len > 0 {
                self.buf
                    .copy_within(self.valid_end..self.valid_end + self.carry_len, 0);
            }
            if !self.refill()? {
                return Ok(None);
            }
        }
        let b = self.buf[self.pos];
        if b < 0x80 {
            self.pos += 1;
            return Ok(Some(b as char));
        }
        let len = if b < 0xE0 {
            2
        } else if b < 0xF0 {
            3
        } else {
            4
        };
        let s = std::str::from_utf8(&self.buf[self.pos..self.pos + len])
            .map_err(|e| format!("Could not read text file: {e}"))?;
        let c = s.chars().next().unwrap();
        self.pos += len;
        Ok(Some(c))
    }

    fn next_char(&mut self) -> Result<Option<char>, String> {
        if let Some(c) = self.peeked.take() {
            return Ok(Some(c));
        }
        let first = self.next_raw_char()?;
        if !self.stripped_bom {
            self.stripped_bom = true;
            if first == Some('\u{feff}') {
                return self.next_raw_char();
            }
        }
        Ok(first)
    }

    fn peek_char(&mut self) -> Result<Option<char>, String> {
        if self.peeked.is_none() {
            self.peeked = self.next_char()?;
        }
        Ok(self.peeked)
    }

    /// Reads the next non-empty delimited row into `row`, reusing its `String` slots.
    /// Returns `Ok(Some(num_cols))` or `Ok(None)` at EOF.
    fn next_row(&mut self, row: &mut Vec<String>) -> Result<Option<usize>, String> {
        if row.is_empty() {
            row.push(String::new());
        } else {
            row[0].clear();
        }
        let mut col = 0usize;
        let mut in_quotes = false;
        while let Some(c) = self.next_char()? {
            if in_quotes {
                if c == '"' {
                    if self.peek_char()? == Some('"') {
                        self.next_char()?;
                        row[col].push('"');
                    } else {
                        in_quotes = false;
                    }
                } else {
                    row[col].push(c);
                }
            } else if c == '"' && row[col].is_empty() {
                in_quotes = true;
            } else if c == self.sep {
                col += 1;
                if col == row.len() {
                    row.push(String::new());
                } else {
                    row[col].clear();
                }
            } else if c == '\r' || c == '\n' {
                if c == '\r' && self.peek_char()? == Some('\n') {
                    self.next_char()?;
                }
                let num_cols = col + 1;
                if num_cols == 1 && row[0].is_empty() {
                    col = 0;
                    row[0].clear();
                } else {
                    return Ok(Some(num_cols));
                }
            } else {
                row[col].push(c);
            }
        }
        if col > 0 || !row[0].is_empty() {
            Ok(Some(col + 1))
        } else {
            Ok(None)
        }
    }
}

fn convert_table(source: &Path, target: ConvertTarget) -> Result<PathBuf, String> {
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let new_ext = match target {
        ConvertTarget::Csv => "csv",
        ConvertTarget::Tsv => "tsv",
        ConvertTarget::JsonTable => "json",
        ConvertTarget::MarkdownTable => "md",
        ConvertTarget::HtmlTable => "html",
        _ => unreachable!(),
    };
    let title = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Table".into());

    match ext.as_str() {
        "csv" => stream_delimited_table(source, ',', target, new_ext, &title),
        "tsv" => stream_delimited_table(source, '\t', target, new_ext, &title),
        "json" => stream_json_table(source, target, new_ext, &title),
        _ => Err("Unsupported source table format.".into()),
    }
}

fn stream_delimited_table(
    source: &Path,
    src_sep: char,
    target: ConvertTarget,
    new_ext: &str,
    title: &str,
) -> Result<PathBuf, String> {
    let src_file = File::open(source).map_err(|e| format!("Could not read text file: {e}"))?;
    let mut reader = DelimitedReader::new(BufReader::with_capacity(IO_BUF_SIZE, src_file), src_sep);
    let mut row_buf: Vec<String> = Vec::new();
    let Some(header_len) = reader.next_row(&mut row_buf)? else {
        return Err("The input table is empty.".into());
    };
    let mut headers: Vec<String> = row_buf[..header_len].to_vec();
    for (i, h) in headers.iter_mut().enumerate() {
        if h.trim().is_empty() {
            *h = format!("column_{}", i + 1);
        }
    }

    let output = unique_output_path(source, None, None, new_ext);
    let write_result = (|| -> Result<(), String> {
        let out_file = File::create(&output).map_err(|e| format!("Could not write output: {e}"))?;
        let mut w = BufWriter::with_capacity(IO_BUF_SIZE, out_file);
        let io_err = |e: io::Error| format!("Could not write output: {e}");

        match target {
            ConvertTarget::Csv | ConvertTarget::Tsv => {
                let dst_sep = if target == ConvertTarget::Csv { ',' } else { '\t' };
                write_delimited_row_to(&mut w, headers.iter().map(String::as_str), dst_sep).map_err(io_err)?;
                while let Some(n) = reader.next_row(&mut row_buf)? {
                    let width = headers.len().max(n);
                    let cells = (0..width).map(|i| if i < n { row_buf[i].as_str() } else { "" });
                    write_delimited_row_to(&mut w, cells, dst_sep).map_err(io_err)?;
                }
            }
            ConvertTarget::JsonTable => {
                let mut had_rows = false;
                while let Some(n) = reader.next_row(&mut row_buf)? {
                    if !had_rows {
                        w.write_all(b"[\n").map_err(io_err)?;
                        had_rows = true;
                    } else {
                        w.write_all(b",\n").map_err(io_err)?;
                    }
                    let cells = (0..headers.len()).map(|i| if i < n { row_buf[i].as_str() } else { "" });
                    write_json_object_row_to(&mut w, &headers, cells)?;
                }
                if had_rows {
                    w.write_all(b"\n]").map_err(io_err)?;
                } else {
                    w.write_all(b"[]").map_err(io_err)?;
                }
            }
            ConvertTarget::MarkdownTable => {
                write_md_header_to(&mut w, headers.iter().map(String::as_str)).map_err(io_err)?;
                while let Some(n) = reader.next_row(&mut row_buf)? {
                    let cells = (0..headers.len()).map(|i| if i < n { row_buf[i].as_str() } else { "" });
                    write_md_row_to(&mut w, cells).map_err(io_err)?;
                }
            }
            ConvertTarget::HtmlTable => {
                write_html_table_head_to(&mut w, title, headers.iter().map(String::as_str)).map_err(io_err)?;
                while let Some(n) = reader.next_row(&mut row_buf)? {
                    let cells = (0..headers.len()).map(|i| if i < n { row_buf[i].as_str() } else { "" });
                    write_html_table_row_to(&mut w, cells).map_err(io_err)?;
                }
                write_html_table_tail_to(&mut w).map_err(io_err)?;
            }
            _ => unreachable!(),
        }
        w.flush().map_err(io_err)?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&output);
        return Err(e);
    }
    Ok(output)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonTableShape {
    NotArray,
    Empty,
    Objects,
    Arrays,
    Mixed,
}

struct JsonCellSeed<'a>(&'a mut String);

impl<'de> DeserializeSeed<'de> for JsonCellSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        self.0.clear();
        deserializer.deserialize_any(JsonCellVisitor(self.0))
    }
}

struct JsonCellVisitor<'a>(&'a mut String);

impl<'de> Visitor<'de> for JsonCellVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<(), E> {
        self.0.push_str(if v { "true" } else { "false" });
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<(), E> {
        use std::fmt::Write as _;
        let _ = write!(self.0, "{v}");
        Ok(())
    }

    fn visit_i128<E: de::Error>(self, v: i128) -> Result<(), E> {
        use std::fmt::Write as _;
        let _ = write!(self.0, "{v}");
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<(), E> {
        use std::fmt::Write as _;
        let _ = write!(self.0, "{v}");
        Ok(())
    }

    fn visit_u128<E: de::Error>(self, v: u128) -> Result<(), E> {
        use std::fmt::Write as _;
        let _ = write!(self.0, "{v}");
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<(), E> {
        let mut buf = [0u8; 32];
        let mut cursor = io::Cursor::new(&mut buf[..]);
        serde_json::to_writer(&mut cursor, &v).map_err(de::Error::custom)?;
        let len = cursor.position() as usize;
        let s = std::str::from_utf8(&buf[..len]).map_err(de::Error::custom)?;
        self.0.push_str(s);
        Ok(())
    }

    fn visit_char<E: de::Error>(self, v: char) -> Result<(), E> {
        self.0.push(v);
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        self.0.push_str(v);
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut bytes = Vec::new();
        let mut ser = serde_json::Serializer::new(&mut bytes);
        let mut out = (&mut ser)
            .serialize_seq(seq.size_hint())
            .map_err(de::Error::custom)?;
        while seq.next_element_seed(SeqElem(&mut out))?.is_some() {}
        SerializeSeq::end(out).map_err(de::Error::custom)?;
        let s = String::from_utf8(bytes).map_err(de::Error::custom)?;
        self.0.push_str(&s);
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut bytes = Vec::new();
        let mut ser = serde_json::Serializer::new(&mut bytes);
        let mut out = (&mut ser)
            .serialize_map(map.size_hint())
            .map_err(de::Error::custom)?;
        while map.next_key_seed(MapKey(&mut out))?.is_some() {
            map.next_value_seed(MapVal(&mut out))?;
        }
        SerializeMap::end(out).map_err(de::Error::custom)?;
        let s = String::from_utf8(bytes).map_err(de::Error::custom)?;
        self.0.push_str(&s);
        Ok(())
    }
}

struct JsonTableSchema {
    shape: JsonTableShape,
    headers: Vec<String>,
    col_index: HashMap<String, usize>,
    max_width: usize,
}

struct Pass1KeySeed<'a> {
    headers: &'a mut Vec<String>,
    col_index: &'a mut HashMap<String, usize>,
}

impl<'de> DeserializeSeed<'de> for Pass1KeySeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Pass1KeySeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object key string")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        if !self.col_index.contains_key(v) {
            let idx = self.headers.len();
            self.col_index.insert(v.to_owned(), idx);
            self.headers.push(v.to_owned());
        }
        Ok(())
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<(), E> {
        if !self.col_index.contains_key(&v) {
            let idx = self.headers.len();
            self.col_index.insert(v.clone(), idx);
            self.headers.push(v);
        }
        Ok(())
    }
}

struct Pass1RowSeed<'a>(&'a mut JsonTableSchema);

impl<'de> DeserializeSeed<'de> for Pass1RowSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Pass1RowSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object or array row")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_i128<E: de::Error>(self, _: i128) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_u128<E: de::Error>(self, _: u128) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.0.shape = JsonTableShape::Mixed;
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        match self.0.shape {
            JsonTableShape::Empty | JsonTableShape::Objects => {
                self.0.shape = JsonTableShape::Objects;
                while map
                    .next_key_seed(Pass1KeySeed {
                        headers: &mut self.0.headers,
                        col_index: &mut self.0.col_index,
                    })?
                    .is_some()
                {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            _ => {
                self.0.shape = JsonTableShape::Mixed;
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            }
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        match self.0.shape {
            JsonTableShape::Empty => {
                self.0.shape = JsonTableShape::Arrays;
                let mut cell = String::new();
                while seq.next_element_seed(JsonCellSeed(&mut cell))?.is_some() {
                    self.0.headers.push(std::mem::take(&mut cell));
                }
                self.0.max_width = self.0.headers.len();
            }
            JsonTableShape::Arrays => {
                let mut count = 0usize;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    count += 1;
                }
                self.0.max_width = self.0.max_width.max(count);
            }
            _ => {
                self.0.shape = JsonTableShape::Mixed;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
            }
        }
        Ok(())
    }
}

struct Pass1TopVisitor<'a>(&'a mut JsonTableSchema);

impl<'de> Visitor<'de> for Pass1TopVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a top-level JSON array")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_i128<E: de::Error>(self, _: i128) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u128<E: de::Error>(self, _: u128) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.0.shape = JsonTableShape::Empty;
        while seq.next_element_seed(Pass1RowSeed(self.0))?.is_some() {}
        Ok(())
    }
}

struct Pass2KeyLookupSeed<'a>(&'a HashMap<String, usize>);

impl<'de> DeserializeSeed<'de> for Pass2KeyLookupSeed<'_> {
    type Value = Option<usize>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Option<usize>, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Pass2KeyLookupSeed<'_> {
    type Value = Option<usize>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object key string")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Option<usize>, E> {
        Ok(self.0.get(v).copied())
    }
}

struct Pass2ObjectRowSeed<'a> {
    col_index: &'a HashMap<String, usize>,
    row_buf: &'a mut [String],
}

impl<'de> DeserializeSeed<'de> for Pass2ObjectRowSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Pass2ObjectRowSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object row")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(idx_opt) = map.next_key_seed(Pass2KeyLookupSeed(self.col_index))? {
            if let Some(idx) = idx_opt {
                map.next_value_seed(JsonCellSeed(&mut self.row_buf[idx]))?;
            } else {
                let _ = map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

struct Pass2ArrayRowSeed<'a>(&'a mut [String]);

impl<'de> DeserializeSeed<'de> for Pass2ArrayRowSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Pass2ArrayRowSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON array row")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut col = 0usize;
        while col < self.0.len() {
            if seq
                .next_element_seed(JsonCellSeed(&mut self.0[col]))?
                .is_none()
            {
                return Ok(());
            }
            col += 1;
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct Pass2Emitter<'a, W: Write> {
    writer: &'a mut W,
    target: ConvertTarget,
    is_objects: bool,
    headers: &'a [String],
    col_index: &'a HashMap<String, usize>,
    row_buf: &'a mut [String],
    had_rows: &'a mut bool,
    write_err: &'a mut Option<String>,
}

impl<'de, W: Write> Visitor<'de> for Pass2Emitter<'_, W> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a top-level JSON array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let io_err = |e: io::Error| format!("Could not write output: {e}");
        let mut row_idx = 0usize;
        loop {
            if !self.is_objects && row_idx == 0 {
                if seq.next_element::<IgnoredAny>()?.is_none() {
                    break;
                }
                row_idx += 1;
                continue;
            }
            for slot in self.row_buf.iter_mut() {
                slot.clear();
            }
            let has_row = if self.is_objects {
                seq.next_element_seed(Pass2ObjectRowSeed {
                    col_index: self.col_index,
                    row_buf: self.row_buf,
                })?
                .is_some()
            } else {
                seq.next_element_seed(Pass2ArrayRowSeed(self.row_buf))?
                    .is_some()
            };
            if !has_row {
                break;
            }

            let cells = self.row_buf.iter().map(String::as_str);
            let res: Result<(), String> = match self.target {
                ConvertTarget::Csv | ConvertTarget::Tsv => {
                    let sep = if self.target == ConvertTarget::Csv {
                        ','
                    } else {
                        '\t'
                    };
                    write_delimited_row_to(&mut *self.writer, cells, sep).map_err(io_err)
                }
                ConvertTarget::JsonTable => {
                    let prefix = if !*self.had_rows {
                        *self.had_rows = true;
                        &b"[\n"[..]
                    } else {
                        &b",\n"[..]
                    };
                    self.writer
                        .write_all(prefix)
                        .map_err(io_err)
                        .and_then(|()| write_json_object_row_to(&mut *self.writer, self.headers, cells))
                }
                ConvertTarget::MarkdownTable => {
                    write_md_row_to(&mut *self.writer, cells).map_err(io_err)
                }
                ConvertTarget::HtmlTable => {
                    write_html_table_row_to(&mut *self.writer, cells).map_err(io_err)
                }
                _ => unreachable!(),
            };
            if let Err(err) = res {
                *self.write_err = Some(err);
                return Err(de::Error::custom("output write failed"));
            }
            row_idx += 1;
        }
        Ok(())
    }
}

fn stream_json_table(
    source: &Path,
    target: ConvertTarget,
    new_ext: &str,
    title: &str,
) -> Result<PathBuf, String> {
    let src_file = File::open(source).map_err(|e| format!("Could not read text file: {e}"))?;
    let mut reader = BufReader::with_capacity(IO_BUF_SIZE, src_file);
    skip_utf8_bom(&mut reader).map_err(|e| format!("Could not read text file: {e}"))?;

    // Pass 1 (O(columns) RAM): validate top-level array structure and collect column headers.
    let mut schema = JsonTableSchema {
        shape: JsonTableShape::NotArray,
        headers: Vec::new(),
        col_index: HashMap::new(),
        max_width: 0,
    };
    {
        let mut de = serde_json::Deserializer::from_reader(&mut reader);
        (&mut de)
            .deserialize_any(Pass1TopVisitor(&mut schema))
            .map_err(|e| format!("Invalid JSON: {e}"))?;
        de.end().map_err(|e| format!("Invalid JSON: {e}"))?;
    }

    let is_objects = match schema.shape {
        JsonTableShape::NotArray => {
            return Err(
                "JSON table conversion expects a top-level JSON array of objects or arrays.".into(),
            );
        }
        JsonTableShape::Empty => {
            return Err("JSON array is empty.".into());
        }
        JsonTableShape::Mixed => {
            return Err(
                "JSON array must contain either all objects or all arrays to convert to a table."
                    .into(),
            );
        }
        JsonTableShape::Objects => true,
        JsonTableShape::Arrays => {
            schema.headers.resize(schema.max_width, String::new());
            false
        }
    };

    // Pass 2 (O(1 row) RAM): rewind and stream one row at a time directly to the output writer.
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("Could not read text file: {e}"))?;
    skip_utf8_bom(&mut reader).map_err(|e| format!("Could not read text file: {e}"))?;

    let output = unique_output_path(source, None, None, new_ext);
    let write_result = (|| -> Result<(), String> {
        let out_file = File::create(&output).map_err(|e| format!("Could not write output: {e}"))?;
        let mut w = BufWriter::with_capacity(IO_BUF_SIZE, out_file);
        let io_err = |e: io::Error| format!("Could not write output: {e}");

        match target {
            ConvertTarget::Csv | ConvertTarget::Tsv => {
                let sep = if target == ConvertTarget::Csv { ',' } else { '\t' };
                write_delimited_row_to(&mut w, schema.headers.iter().map(String::as_str), sep)
                    .map_err(io_err)?;
            }
            ConvertTarget::JsonTable => {}
            ConvertTarget::MarkdownTable => {
                write_md_header_to(&mut w, schema.headers.iter().map(String::as_str))
                    .map_err(io_err)?;
            }
            ConvertTarget::HtmlTable => {
                write_html_table_head_to(&mut w, title, schema.headers.iter().map(String::as_str))
                    .map_err(io_err)?;
            }
            _ => unreachable!(),
        }

        let mut row_buf = vec![String::new(); schema.headers.len()];
        let mut had_rows = false;
        let mut write_err: Option<String> = None;
        {
            let mut de = serde_json::Deserializer::from_reader(&mut reader);
            let res = (&mut de).deserialize_seq(Pass2Emitter {
                writer: &mut w,
                target,
                is_objects,
                headers: &schema.headers,
                col_index: &schema.col_index,
                row_buf: &mut row_buf,
                had_rows: &mut had_rows,
                write_err: &mut write_err,
            });
            if let Some(err) = write_err {
                return Err(err);
            }
            res.map_err(|e| format!("Invalid JSON: {e}"))?;
            de.end().map_err(|e| format!("Invalid JSON: {e}"))?;
        }

        match target {
            ConvertTarget::JsonTable => {
                if had_rows {
                    w.write_all(b"\n]").map_err(io_err)?;
                } else {
                    w.write_all(b"[]").map_err(io_err)?;
                }
            }
            ConvertTarget::HtmlTable => {
                write_html_table_tail_to(&mut w).map_err(io_err)?;
            }
            _ => {}
        }

        w.flush().map_err(io_err)?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&output);
        return Err(e);
    }
    Ok(output)
}

fn write_delimited_cell_to(out: &mut impl Write, cell: &str, sep: char) -> io::Result<()> {
    let needs_quote = cell.contains(sep) || cell.contains('"') || cell.contains('\n') || cell.contains('\r');
    if needs_quote {
        out.write_all(b"\"")?;
        let bytes = cell.as_bytes();
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'"' {
                if start < i {
                    out.write_all(&bytes[start..i])?;
                }
                out.write_all(b"\"\"")?;
                start = i + 1;
            }
        }
        if start < bytes.len() {
            out.write_all(&bytes[start..])?;
        }
        out.write_all(b"\"")
    } else {
        out.write_all(cell.as_bytes())
    }
}

fn write_delimited_row_to<'a>(
    out: &mut impl Write,
    cells: impl Iterator<Item = &'a str>,
    sep: char,
) -> io::Result<()> {
    let sep_byte = [sep as u8];
    for (i, cell) in cells.enumerate() {
        if i > 0 {
            out.write_all(&sep_byte)?;
        }
        write_delimited_cell_to(out, cell, sep)?;
    }
    out.write_all(b"\n")
}

fn write_json_object_row_to<'a>(
    out: &mut impl Write,
    headers: &[String],
    cells: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let io_err = |e: io::Error| format!("Could not write output: {e}");
    let ser_err = |e: serde_json::Error| format!("Could not serialize JSON: {e}");
    out.write_all(b"  {\n").map_err(io_err)?;
    for (i, (header, cell)) in headers.iter().zip(cells).enumerate() {
        if i > 0 {
            out.write_all(b",\n").map_err(io_err)?;
        }
        out.write_all(b"    ").map_err(io_err)?;
        serde_json::to_writer(&mut *out, header).map_err(ser_err)?;
        out.write_all(b": ").map_err(io_err)?;
        serde_json::to_writer(&mut *out, cell).map_err(ser_err)?;
    }
    out.write_all(b"\n  }").map_err(io_err)
}

fn write_md_cell_to(out: &mut impl Write, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let repl: &[u8] = match b {
            b'|' => b"\\|",
            b'\n' => b"<br>",
            b'\r' => b"",
            _ => continue,
        };
        if start < i {
            out.write_all(&bytes[start..i])?;
        }
        if !repl.is_empty() {
            out.write_all(repl)?;
        }
        start = i + 1;
    }
    if start < bytes.len() {
        out.write_all(&bytes[start..])?;
    }
    Ok(())
}

fn write_md_row_to<'a>(out: &mut impl Write, cells: impl Iterator<Item = &'a str>) -> io::Result<()> {
    out.write_all(b"| ")?;
    for (i, cell) in cells.enumerate() {
        if i > 0 {
            out.write_all(b" | ")?;
        }
        write_md_cell_to(out, cell)?;
    }
    out.write_all(b" |\n")
}

fn write_md_header_to<'a>(out: &mut impl Write, headers: impl Iterator<Item = &'a str> + Clone) -> io::Result<()> {
    write_md_row_to(out, headers.clone())?;
    out.write_all(b"| ")?;
    for (i, _) in headers.enumerate() {
        if i > 0 {
            out.write_all(b" | ")?;
        }
        out.write_all(b"---")?;
    }
    out.write_all(b" |\n")
}

fn write_html_table_head_to<'a>(
    out: &mut impl Write,
    title: &str,
    headers: impl Iterator<Item = &'a str>,
) -> io::Result<()> {
    write_html_doc_head_to(out, title)?;
    out.write_all(b"<table>\n<thead><tr>")?;
    for h in headers {
        out.write_all(b"<th>")?;
        escape_html_to(out, h)?;
        out.write_all(b"</th>")?;
    }
    out.write_all(b"</tr></thead>\n<tbody>\n")
}

fn write_html_table_row_to<'a>(out: &mut impl Write, cells: impl Iterator<Item = &'a str>) -> io::Result<()> {
    out.write_all(b"<tr>")?;
    for cell in cells {
        out.write_all(b"<td>")?;
        escape_html_to(out, cell)?;
        out.write_all(b"</td>")?;
    }
    out.write_all(b"</tr>\n")
}

fn write_html_table_tail_to(out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"</tbody>\n</table>\n")?;
    write_html_doc_tail_to(out)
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

fn escape_html_to(out: &mut impl Write, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' => b"&quot;",
            b'\'' => b"&#39;",
            _ => continue,
        };
        if start < i {
            out.write_all(&bytes[start..i])?;
        }
        out.write_all(esc)?;
        start = i + 1;
    }
    if start < bytes.len() {
        out.write_all(&bytes[start..])?;
    }
    Ok(())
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

fn write_html_doc_head_to(out: &mut impl Write, title: &str) -> io::Result<()> {
    out.write_all(b"<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>")?;
    escape_html_to(out, title)?;
    out.write_all(
        b"</title>\n\
<style>\n\
body { font-family: system-ui, -apple-system, sans-serif; max-width: 900px; margin: 2rem auto; padding: 0 1.25rem; line-height: 1.6; color: #1d2026; background: #fafbfc; }\n\
pre { background: #eff2f6; padding: 0.9rem 1rem; border-radius: 8px; overflow-x: auto; }\n\
code { font-family: ui-monospace, SFMono-Regular, Consolas, monospace; background: #eff2f6; padding: 0.1rem 0.35rem; border-radius: 4px; }\n\
pre code { background: none; padding: 0; }\n\
blockquote { border-left: 3px solid #9aa4b2; margin: 1rem 0; padding: 0.25rem 1rem; color: #4e5664; }\n\
table { border-collapse: collapse; width: 100%; font-size: 0.92rem; }\n\
th, td { border: 1px solid #d4dae3; padding: 0.45rem 0.7rem; text-align: left; }\n\
th { background: #eef1f6; font-weight: 600; }\n\
</style>\n</head>\n<body>\n",
    )
}

fn write_html_doc_tail_to(out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"</body>\n</html>\n")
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

struct TranscodeVisitor<S>(S);

struct SerializeDe<'de, D>(Cell<Option<D>>, PhantomData<fn(&'de ())>);

impl<'de, D: serde::Deserializer<'de>> Serialize for SerializeDe<'de, D> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(d) = self.0.take() else {
            return Err(ser::Error::custom("transcoder deserializer already consumed"));
        };
        d.deserialize_any(TranscodeVisitor(serializer))
            .map_err(ser::Error::custom)
    }
}

struct SeqElem<'a, T>(&'a mut T);

impl<'de, T: SerializeSeq> DeserializeSeed<'de> for SeqElem<'_, T> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        self.0
            .serialize_element(&SerializeDe(Cell::new(Some(deserializer)), PhantomData))
            .map_err(de::Error::custom)
    }
}

struct MapKey<'a, T>(&'a mut T);

impl<'de, T: SerializeMap> DeserializeSeed<'de> for MapKey<'_, T> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        self.0
            .serialize_key(&SerializeDe(Cell::new(Some(deserializer)), PhantomData))
            .map_err(de::Error::custom)
    }
}

struct MapVal<'a, T>(&'a mut T);

impl<'de, T: SerializeMap> DeserializeSeed<'de> for MapVal<'_, T> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        self.0
            .serialize_value(&SerializeDe(Cell::new(Some(deserializer)), PhantomData))
            .map_err(de::Error::custom)
    }
}

impl<'de, S: Serializer> Visitor<'de> for TranscodeVisitor<S> {
    type Value = S::Ok;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        self.0.serialize_bool(v).map_err(de::Error::custom)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        self.0.serialize_i64(v).map_err(de::Error::custom)
    }

    fn visit_i128<E: de::Error>(self, v: i128) -> Result<Self::Value, E> {
        self.0.serialize_i128(v).map_err(de::Error::custom)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        self.0.serialize_u64(v).map_err(de::Error::custom)
    }

    fn visit_u128<E: de::Error>(self, v: u128) -> Result<Self::Value, E> {
        self.0.serialize_u128(v).map_err(de::Error::custom)
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        self.0.serialize_f64(v).map_err(de::Error::custom)
    }

    fn visit_char<E: de::Error>(self, v: char) -> Result<Self::Value, E> {
        self.0.serialize_char(v).map_err(de::Error::custom)
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.0.serialize_str(v).map_err(de::Error::custom)
    }

    fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
        self.0.serialize_bytes(v).map_err(de::Error::custom)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.0.serialize_none().map_err(de::Error::custom)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        self.0.serialize_unit().map_err(de::Error::custom)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = self.0.serialize_seq(seq.size_hint()).map_err(de::Error::custom)?;
        while seq.next_element_seed(SeqElem(&mut out))?.is_some() {}
        out.end().map_err(de::Error::custom)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = self.0.serialize_map(map.size_hint()).map_err(de::Error::custom)?;
        while map.next_key_seed(MapKey(&mut out))?.is_some() {
            map.next_value_seed(MapVal(&mut out))?;
        }
        out.end().map_err(de::Error::custom)
    }
}

fn convert_json_format(source: &Path, pretty: bool) -> Result<PathBuf, String> {
    let src_file = File::open(source).map_err(|e| format!("Could not read JSON: {e}"))?;
    let mut reader = BufReader::with_capacity(IO_BUF_SIZE, src_file);
    skip_utf8_bom(&mut reader).map_err(|e| format!("Could not read JSON: {e}"))?;

    let suffix = if pretty { ".pretty" } else { ".min" };
    let output = unique_output_path(source, None, Some(suffix), "json");

    let res = (|| -> Result<(), String> {
        let out_file = File::create(&output).map_err(|e| format!("Could not write JSON: {e}"))?;
        let mut writer = BufWriter::with_capacity(IO_BUF_SIZE, out_file);
        let mut de = serde_json::Deserializer::from_reader(reader);
        if pretty {
            let mut ser = serde_json::Serializer::pretty(&mut writer);
            (&mut de)
                .deserialize_any(TranscodeVisitor(&mut ser))
                .map_err(|e| format!("Invalid JSON: {e}"))?;
        } else {
            let mut ser = serde_json::Serializer::new(&mut writer);
            (&mut de)
                .deserialize_any(TranscodeVisitor(&mut ser))
                .map_err(|e| format!("Invalid JSON: {e}"))?;
        }
        de.end().map_err(|e| format!("Invalid JSON: {e}"))?;
        writer.flush().map_err(|e| format!("Could not write JSON: {e}"))?;
        Ok(())
    })();

    if let Err(e) = res {
        let _ = fs::remove_file(&output);
        return Err(e);
    }
    Ok(output)
}

fn convert_line_endings(source: &Path, crlf: bool) -> Result<PathBuf, String> {
    let src_file = File::open(source).map_err(|e| format!("Could not read text file: {e}"))?;
    let mut reader = BufReader::with_capacity(IO_BUF_SIZE, src_file);
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let suffix = if crlf { "-crlf" } else { "-lf" };
    let output = unique_output_path(source, None, Some(suffix), ext);

    let res = (|| -> Result<(), String> {
        let out_file = File::create(&output).map_err(|e| format!("Could not write text file: {e}"))?;
        let mut writer = BufWriter::with_capacity(IO_BUF_SIZE, out_file);
        let mut buf = vec![0u8; IO_BUF_SIZE + 4];
        let mut carry_len = 0usize;
        let mut prev_cr = false;
        let nl: &[u8] = if crlf { b"\r\n" } else { b"\n" };

        loop {
            let n = reader
                .read(&mut buf[carry_len..])
                .map_err(|e| format!("Could not read text file: {e}"))?;
            if n == 0 {
                if carry_len > 0 {
                    return Err("Could not read text file: stream did not contain valid UTF-8".into());
                }
                break;
            }
            let total = carry_len + n;
            let (valid_len, new_carry) = match std::str::from_utf8(&buf[..total]) {
                Ok(_) => (total, 0),
                Err(e) => {
                    if e.error_len().is_some() {
                        return Err(format!("Could not read text file: {e}"));
                    }
                    let valid = e.valid_up_to();
                    (valid, total - valid)
                }
            };

            let chunk = &buf[..valid_len];
            let mut seg_start = 0usize;
            for (i, &b) in chunk.iter().enumerate() {
                if b == b'\r' {
                    if seg_start < i {
                        writer
                            .write_all(&chunk[seg_start..i])
                            .map_err(|e| format!("Could not write text file: {e}"))?;
                    }
                    writer
                        .write_all(nl)
                        .map_err(|e| format!("Could not write text file: {e}"))?;
                    prev_cr = true;
                    seg_start = i + 1;
                } else if b == b'\n' {
                    if prev_cr {
                        prev_cr = false;
                        seg_start = i + 1;
                    } else if crlf {
                        if seg_start < i {
                            writer
                                .write_all(&chunk[seg_start..i])
                                .map_err(|e| format!("Could not write text file: {e}"))?;
                        }
                        writer
                            .write_all(nl)
                            .map_err(|e| format!("Could not write text file: {e}"))?;
                        seg_start = i + 1;
                    }
                } else {
                    prev_cr = false;
                }
            }
            if seg_start < valid_len {
                writer
                    .write_all(&chunk[seg_start..valid_len])
                    .map_err(|e| format!("Could not write text file: {e}"))?;
            }

            if new_carry > 0 {
                buf.copy_within(valid_len..total, 0);
            }
            carry_len = new_carry;
        }
        writer.flush().map_err(|e| format!("Could not write text file: {e}"))?;
        Ok(())
    })();

    if let Err(e) = res {
        let _ = fs::remove_file(&output);
        return Err(e);
    }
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
    use serde_json::Value;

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

    #[test]
    fn streams_json_objects_and_arrays_without_dom() {
        let dir = tempfile::tempdir().unwrap();

        // Array of objects with UTF-8 BOM, mismatched keys, primitives, and nested values.
        let obj_path = dir.path().join("records.json");
        let obj_json = "\u{feff}[\
            {\"name\":\"Alice, A\",\"active\":true,\"score\":1.5,\"meta\":{\"role\":\"admin\"}},\
            {\"name\":\"Bob\",\"extra\":[1,2],\"score\":null,\"active\":false}\
        ]";
        fs::write(&obj_path, obj_json).unwrap();

        let csv_path = convert_file(&obj_path, ConvertTarget::Csv).unwrap();
        let csv_text = fs::read_to_string(&csv_path).unwrap();
        assert_eq!(
            csv_text,
            "name,active,score,meta,extra\n\
             \"Alice, A\",true,1.5,\"{\"\"role\"\":\"\"admin\"\"}\",\n\
             Bob,false,,,\"[1,2]\"\n"
        );

        let md_path = convert_file(&obj_path, ConvertTarget::MarkdownTable).unwrap();
        let md_text = fs::read_to_string(&md_path).unwrap();
        assert!(md_text.contains("| name | active | score | meta | extra |"));
        assert!(md_text.contains("| Bob | false |  |  | [1,2] |"));

        let html_path = convert_file(&obj_path, ConvertTarget::HtmlTable).unwrap();
        let html_text = fs::read_to_string(&html_path).unwrap();
        assert!(html_text.contains("<td>{&quot;role&quot;:&quot;admin&quot;}</td>"));

        // Array of arrays with ragged widths and nested values.
        let arr_path = dir.path().join("matrix.json");
        fs::write(
            &arr_path,
            "[[\"col1\",\"col2\"],[1,\"two\",{\"k\":3}],[\"only\"]]",
        )
        .unwrap();

        let arr_csv = convert_file(&arr_path, ConvertTarget::Csv).unwrap();
        assert_eq!(
            fs::read_to_string(&arr_csv).unwrap(),
            "col1,col2,\n1,two,\"{\"\"k\"\":3}\"\nonly,,\n"
        );

        let arr_json = convert_file(&arr_path, ConvertTarget::JsonTable).unwrap();
        let arr_val: Value = serde_json::from_str(&fs::read_to_string(&arr_json).unwrap()).unwrap();
        assert_eq!(arr_val[0]["col1"], "1");
        assert_eq!(arr_val[0]["col2"], "two");
        assert_eq!(arr_val[0][""], "{\"k\":3}");
        assert_eq!(arr_val[1]["col1"], "only");
        assert_eq!(arr_val[1]["col2"], "");

        // Single header-only array produces empty JSON table.
        let header_only = dir.path().join("header_only.json");
        fs::write(&header_only, "[[\"a\",\"b\"]]").unwrap();
        let header_only_json = convert_file(&header_only, ConvertTarget::JsonTable).unwrap();
        assert_eq!(fs::read_to_string(&header_only_json).unwrap(), "[]");

        // Error cases: non-array, empty array, mixed array, invalid JSON.
        let non_arr = dir.path().join("obj.json");
        fs::write(&non_arr, "{\"a\":1}").unwrap();
        assert!(
            convert_file(&non_arr, ConvertTarget::Csv)
                .unwrap_err()
                .contains("top-level JSON array")
        );

        let empty_arr = dir.path().join("empty.json");
        fs::write(&empty_arr, "[]").unwrap();
        assert!(
            convert_file(&empty_arr, ConvertTarget::Csv)
                .unwrap_err()
                .contains("empty")
        );

        let mixed_arr = dir.path().join("mixed.json");
        fs::write(&mixed_arr, "[{\"a\":1},[2]]").unwrap();
        assert!(
            convert_file(&mixed_arr, ConvertTarget::Csv)
                .unwrap_err()
                .contains("all objects or all arrays")
        );

        let bad_json = dir.path().join("bad.json");
        fs::write(&bad_json, "[{\"a\":1").unwrap();
        assert!(
            convert_file(&bad_json, ConvertTarget::Csv)
                .unwrap_err()
                .contains("Invalid JSON")
        );
    }
}
