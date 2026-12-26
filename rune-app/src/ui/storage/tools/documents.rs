//! Read only text from a bounded set of document parts. Nothing is extracted to disk.
use super::super::duplicates;
use std::{
    io::{self, BufReader, Read},
    path::Path,
};

const LIMIT: u64 = 8 << 20;
const PREVIEW: u64 = 128 << 10;

pub(super) fn read(path: &str, bytes: u64, preview: bool) -> io::Result<String> {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let document = matches!(ext.as_str(), "docx" | "odt" | "pptx" | "odp" | "ods" | "xlsx");
    if (!preview || document) && bytes > LIMIT {
        return Err(io::Error::other("Document exceeds the 8 MiB size limit."));
    }
    let (file, _) = duplicates::open(path, bytes)?;
    if !document {
        let mut data = Vec::new();
        file.take(if preview { PREVIEW } else { LIMIT })
            .read_to_end(&mut data)?;
        if data.contains(&0) {
            return Err(io::Error::other("Binary file. Choose text or a supported document."));
        }
        if preview {
            return Ok(String::from_utf8_lossy(&data).into_owned());
        }
        return String::from_utf8(data).map_err(io::Error::other);
    }
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).map_err(io::Error::other)?;
    if zip.len() > 4096 {
        return Err(io::Error::other("Too many document parts."));
    }
    let mut remaining = LIMIT;
    let mut out = String::new();
    let mut parts = 0;
    for idx in 0..zip.len() {
        let Some(Ok(name)) = zip.name_for_index(idx) else {
            continue;
        };
        let name = name.as_ref();
        let wanted = match ext.as_str() {
            "docx" => name == "word/document.xml",
            "xlsx" => name == "xl/sharedStrings.xml" || numbered(name, "xl/worksheets/sheet"),
            "pptx" => numbered(name, "ppt/slides/slide"),
            _ => name == "content.xml",
        };
        if !wanted {
            continue;
        }
        parts += 1;
        if parts > 256 {
            return Err(io::Error::other("Too many document sections."));
        }
        let paragraph = match ext.as_str() {
            "xlsx" => {
                if name == "xl/sharedStrings.xml" {
                    "si"
                } else {
                    "is"
                }
            }
            _ => "p",
        };
        let entry = zip.by_index(idx).map_err(io::Error::other)?;
        if entry.size() > remaining {
            return Err(io::Error::other("Document text exceeds 8 MiB."));
        }
        let mut xml = String::new();
        let used = entry.take(remaining + 1).read_to_string(&mut xml)?;
        remaining = remaining
            .checked_sub(used as u64)
            .ok_or_else(|| io::Error::other("Document text exceeds 8 MiB."))?;
        let options = roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 200_000,
            ..Default::default()
        };
        let doc = roxmltree::Document::parse_with_options(&xml, options).map_err(io::Error::other)?;
        // Visit every text node once even for malformed nested paragraphs.
        let mut paragraph_end = 0;
        for node in doc.descendants() {
            if node.is_element() && node.tag_name().name() == paragraph {
                if node.range().start >= paragraph_end {
                    paragraph_end = node.range().end;
                    if !out.is_empty() {
                        out.push('\n');
                    }
                }
                continue;
            }
            if !node.is_text() || node.range().end > paragraph_end {
                continue;
            }
            let Some(parent) = node.parent_element() else { continue };
            if matches!(ext.as_str(), "docx" | "pptx" | "xlsx") && parent.tag_name().name() != "t" {
                continue;
            }
            out.push_str(node.text().unwrap_or_default());
            if out.len() > LIMIT as usize {
                return Err(io::Error::other("Too much document text."));
            }
            if preview && out.len() >= PREVIEW as usize {
                out.truncate(out.floor_char_boundary(PREVIEW as usize));
                return Ok(out);
            }
        }
    }
    if out.trim().is_empty() {
        return Err(io::Error::other("No readable document text."));
    }
    Ok(out)
}

fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(".xml"))
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) struct Line {
    pub text: String,
    pub tokens: Vec<(usize, usize, Token)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Token {
    Comment,
    String,
    Keyword,
    Number,
}

/// A small, line-oriented lexer for common programming languages. Byte ranges
/// are computed off the UI thread against exactly the displayed UTF-8 text.
pub(super) fn lines(path: &str, source: &str) -> Vec<Line> {
    use std::sync::LazyLock;
    static LEXER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r##"(?P<comment>//.*|#.*|/\*.*?\*/)|(?P<quoted>"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`[^`]*`)|(?P<number>\b(?:0x[0-9A-Fa-f]+|[0-9]+(?:\.[0-9]+)?)\b)|\b(?:as|async|await|break|case|catch|class|const|continue|def|else|enum|export|false|False|finally|fn|for|from|func|function|if|impl|import|in|interface|let|match|mod|mut|new|none|None|null|package|private|pub|public|raise|return|self|static|struct|switch|throw|trait|true|True|try|type|use|var|void|while|with|yield)\b"##
    ).expect("source token pattern")
    });
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let code = matches!(
        ext.as_str(),
        "rs" | "go"
            | "py"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "mjs"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "cs"
            | "php"
            | "swift"
            | "kt"
            | "java"
            | "rb"
            | "sh"
            | "ps1"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
    );
    source
        .lines()
        .take(1000)
        .map(|line| {
            let text = line.chars().take(1024).collect::<String>();
            let mut tokens = Vec::new();
            if code {
                for capture in LEXER.captures_iter(&text).take(128) {
                    let span = capture.get(0).unwrap();
                    let kind = if capture.name("comment").is_some() {
                        Token::Comment
                    } else if capture.name("quoted").is_some() {
                        Token::String
                    } else if capture.name("number").is_some() {
                        Token::Number
                    } else {
                        Token::Keyword
                    };
                    tokens.push((span.start(), span.end(), kind));
                }
            }
            Line { text, tokens }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn highlights_quoted_code_and_comments_at_utf8_boundaries() {
        let source = r#"let label = "café // 42"; // note"#;
        let rows = lines("main.rs", source);
        let tokens = rows[0]
            .tokens
            .iter()
            .map(|(start, end, kind)| (*kind, &source[*start..*end]))
            .collect::<Vec<_>>();
        assert_eq!(
            tokens,
            [
                (Token::Keyword, "let"),
                (Token::String, "\"café // 42\""),
                (Token::Comment, "// note")
            ]
        );
        assert!(lines("readme.txt", source)[0].tokens.is_empty());
    }

    #[test]
    fn office_text_combines_runs_and_ignores_markup_and_external_entities() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("story.docx");
        let write = |xml: &str| {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&file).unwrap());
            zip.start_file("word/document.xml", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
            zip.finish().unwrap().metadata().unwrap().len()
        };
        let bytes = write(
            r#"<w:document xmlns:w="word"><w:p><w:r><w:t>Hel</w:t></w:r><w:r><w:t>lo &amp; goodbye</w:t></w:r></w:p></w:document>"#,
        );
        assert_eq!(read(file.to_str().unwrap(), bytes, false).unwrap(), "Hello & goodbye");
        let bytes = write(r#"<!DOCTYPE p [<!ENTITY test "blocked">]><p><t>&test;</t></p>"#);
        assert!(read(file.to_str().unwrap(), bytes, true).is_err());
        assert!(read(file.to_str().unwrap(), LIMIT + 1, false).is_err());
    }
}
