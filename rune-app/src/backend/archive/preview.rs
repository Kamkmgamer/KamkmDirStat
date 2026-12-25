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

pub fn classify_preview(entry_path: &str, data: Vec<u8>, total_size: u64) -> ArchivePreview {
    let ext = extension_lower(entry_path);
    if is_preview_image_ext(&ext) {
        if data.len() <= MAX_IMAGE_BYTES && total_size <= MAX_IMAGE_BYTES as u64 {
            return ArchivePreview::Image {
                bytes: data,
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
        let truncated = total_size > cap as u64 || data.len() > cap;
        if std::str::from_utf8(&data[..cap]).is_ok() {
            let mut bytes = data;
            bytes.truncate(cap);
            let content = String::from_utf8(bytes).expect("validated UTF-8 slice");
            return ArchivePreview::Text {
                content,
                truncated,
                total_size,
            };
        }
        let slice = &data[..cap];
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_image_buffer_without_cloning_and_caps_oversized_images() {
        let payload = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let ptr = payload.as_ptr();
        match classify_preview("dir/pic.PNG", payload, 8) {
            ArchivePreview::Image {
                bytes,
                extension,
                total_size,
            } => {
                assert_eq!(bytes.as_ptr(), ptr);
                assert_eq!(extension, "png");
                assert_eq!(total_size, 8);
            }
            other => panic!("expected image preview, got {other:?}"),
        }

        let oversized = classify_preview("dir/big.jpg", vec![0xFF; 32], (MAX_IMAGE_BYTES + 1) as u64);
        assert!(matches!(oversized, ArchivePreview::Binary { .. }));
    }

    #[test]
    fn moves_utf8_text_and_detects_binary() {
        let text_buf = b"hello archive".to_vec();
        let ptr = text_buf.as_ptr();
        match classify_preview("notes.txt", text_buf, 13) {
            ArchivePreview::Text {
                content,
                truncated,
                total_size,
            } => {
                assert_eq!(content.as_ptr(), ptr);
                assert_eq!(content, "hello archive");
                assert!(!truncated);
                assert_eq!(total_size, 13);
            }
            other => panic!("expected text preview, got {other:?}"),
        }

        let bin = classify_preview("data.bin", vec![0, 1, 2, 3], 4);
        assert!(matches!(bin, ArchivePreview::Binary { .. }));
    }
}
