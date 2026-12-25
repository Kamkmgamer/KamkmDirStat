//! Bounded in-memory preview classification for archive entries.

use std::path::Path;

pub const MAX_TEXT_BYTES: usize = 512 * 1024;
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// Native preview payload produced without extracting an entry to disk.
#[derive(Debug, Clone)]
pub enum ArchivePreview {
    Text {
        content: String,
        truncated: bool,
        total_size: u64,
    },
    Image {
        bytes: Vec<u8>,
        #[allow(dead_code)]
        extension: String,
        total_size: u64,
    },
    Binary {
        hex: String,
        total_size: u64,
        note: String,
    },
}

pub fn is_preview_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "gif" | "webp" | "bmp" | "ico" | "svg"
    )
}

pub fn max_bytes_for(entry_path: &str) -> usize {
    let ext = extension_lower(entry_path);
    if is_preview_image_ext(&ext) {
        MAX_IMAGE_BYTES
    } else {
        MAX_TEXT_BYTES
    }
}

pub fn classify_preview(entry_path: &str, data: &[u8], total_size: u64) -> ArchivePreview {
    let ext = extension_lower(entry_path);
    if is_preview_image_ext(&ext) {
        if data.len() <= MAX_IMAGE_BYTES && total_size <= MAX_IMAGE_BYTES as u64 {
            return ArchivePreview::Image {
                bytes: data.to_vec(),
                extension: ext,
                total_size,
            };
        }
        return ArchivePreview::Binary {
            hex: hex_dump(&data[..data.len().min(256)]),
            total_size,
            note: "Image exceeds the 10 MiB inline preview limit. Extract to open externally."
                .into(),
        };
    }

    let probe = &data[..data.len().min(8192)];
    let has_nul = probe.contains(&0);
    if !has_nul {
        let cap = data.len().min(MAX_TEXT_BYTES);
        let slice = &data[..cap];
        let truncated = total_size > cap as u64 || data.len() > cap;
        if let Ok(utf8) = std::str::from_utf8(slice) {
            return ArchivePreview::Text {
                content: utf8.to_owned(),
                truncated,
                total_size,
            };
        }
        let non_text = slice
            .iter()
            .filter(|&&b| b < 0x09 || (b > 0x0D && b < 0x20 && b != 0x1B))
            .count();
        if non_text * 20 <= slice.len().max(1) {
            return ArchivePreview::Text {
                content: String::from_utf8_lossy(slice).into_owned(),
                truncated,
                total_size,
            };
        }
    }

    ArchivePreview::Binary {
        hex: hex_dump(&data[..data.len().min(256)]),
        total_size,
        note: "Binary entry — showing the first 256 bytes.".into(),
    }
}

fn extension_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

fn hex_dump(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (row, chunk) in bytes.chunks(16).enumerate() {
        if row > 0 {
            out.push('\n');
        }
        let offset = row * 16;
        out.push_str(&format!("{offset:08X}  "));
        for i in 0..16 {
            if let Some(b) = chunk.get(i) {
                out.push_str(&format!("{b:02X} "));
            } else {
                out.push_str("   ");
            }
        }
        out.push_str(" |");
        for &b in chunk {
            out.push(if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            });
        }
        out.push('|');
    }
    out
}
