//! Magic-byte and extension archive format detection.

use super::{ArchiveError, ArchiveFormat};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Fast extension check for UI icons and context menus without opening the file.
pub fn is_archive_path(path: &Path) -> bool {
    detect_by_extension(path).is_ok()
}

/// Detect format from file magic bytes first, falling back to extension when the file
/// does not exist yet (e.g., an output path for creation) or has no matching header.
pub fn detect_format(path: &Path) -> Result<ArchiveFormat, ArchiveError> {
    if path.is_file()
        && let Ok(Some(fmt)) = detect_by_magic(path)
    {
        return Ok(fmt);
    }
    detect_by_extension(path)
}

pub fn detect_by_extension(path: &Path) -> Result<ArchiveFormat, ArchiveError> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        return Ok(ArchiveFormat::TarGz);
    }
    if name.ends_with(".tar.zst") || name.ends_with(".tzst") || name.ends_with(".tar.zstd") {
        return Ok(ArchiveFormat::TarZst);
    }
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("zip") => Ok(ArchiveFormat::Zip),
        Some("7z") => Ok(ArchiveFormat::SevenZ),
        Some("rar") => Ok(ArchiveFormat::Rar),
        Some("tar") => Ok(ArchiveFormat::Tar),
        Some("gz") => Ok(ArchiveFormat::Gz),
        Some("zst") | Some("zstd") => Ok(ArchiveFormat::Zst),
        _ => Err(ArchiveError::UnsupportedFormat(path.display().to_string())),
    }
}

fn detect_by_magic(path: &Path) -> Result<Option<ArchiveFormat>, ArchiveError> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 512];
    let mut read = 0usize;
    while read < head.len() {
        match file.read(&mut head[read..])? {
            0 => break,
            n => read += n,
        }
    }
    let bytes = &head[..read];

    // ZIP local file header, empty EOCD, or spanned marker
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return Ok(Some(ArchiveFormat::Zip));
    }

    // 7-Zip signature
    if bytes.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Ok(Some(ArchiveFormat::SevenZ));
    }

    // RAR 1.5-4.x, RAR 5.0+, or legacy RAR 1.3 (RE~^)
    if bytes.starts_with(b"Rar!\x1A\x07\x00")
        || bytes.starts_with(b"Rar!\x1A\x07\x01\x00")
        || bytes.starts_with(b"RE~^")
    {
        return Ok(Some(ArchiveFormat::Rar));
    }

    // GZIP stream: distinguish .tar.gz from single-file .gz without reopening the file
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let lower = file_name_lower(path);
        if lower.ends_with(".tar.gz")
            || lower.ends_with(".tgz")
            || (file.seek(SeekFrom::Start(0)).is_ok()
                && stream_has_tar_header(&mut flate2::read::GzDecoder::new(&mut file)))
        {
            return Ok(Some(ArchiveFormat::TarGz));
        }
        return Ok(Some(ArchiveFormat::Gz));
    }

    // Zstandard frame: distinguish .tar.zst from single-file .zst without reopening the file
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        let lower = file_name_lower(path);
        if lower.ends_with(".tar.zst")
            || lower.ends_with(".tzst")
            || lower.ends_with(".tar.zstd")
            || (file.seek(SeekFrom::Start(0)).is_ok()
                && zstd::stream::read::Decoder::new(&mut file)
                    .ok()
                    .is_some_and(|mut dec| stream_has_tar_header(&mut dec)))
        {
            return Ok(Some(ArchiveFormat::TarZst));
        }
        return Ok(Some(ArchiveFormat::Zst));
    }

    // POSIX ustar or legacy V7 TAR header
    if looks_like_tar_header(bytes) {
        return Ok(Some(ArchiveFormat::Tar));
    }

    Ok(None)
}

fn file_name_lower(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn stream_has_tar_header<R: Read>(reader: &mut R) -> bool {
    let mut buf = [0u8; 512];
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return false,
        }
    }
    looks_like_tar_header(&buf[..filled])
}

/// Checks POSIX `ustar` magic at offset 257, falling back to a full 512-byte V7 tar
/// header checksum validation so legacy tarballs are detected too.
fn looks_like_tar_header(block: &[u8]) -> bool {
    if block.len() >= 262 && &block[257..262] == b"ustar" {
        return true;
    }
    if block.len() < 512 || block[0] == 0 {
        return false;
    }
    let stored_raw = &block[148..156];
    let Ok(stored_str) = std::str::from_utf8(stored_raw) else {
        return false;
    };
    let trimmed = stored_str.trim_matches(|c: char| c == '\0' || c == ' ');
    if trimmed.is_empty() {
        return false;
    }
    let Ok(stored) = u32::from_str_radix(trimmed, 8) else {
        return false;
    };
    let mut unsigned_sum = 0u32;
    let mut signed_sum = 0i32;
    for (idx, &b) in block[..512].iter().enumerate() {
        let byte = if (148..156).contains(&idx) { b' ' } else { b };
        unsigned_sum += u32::from(byte);
        signed_sum += i32::from(byte as i8);
    }
    stored == unsigned_sum || (signed_sum >= 0 && stored == signed_sum as u32)
}

/// Strip single or compound archive extensions to derive a clean folder name.
pub fn archive_stem(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive");
    let lower = name.to_ascii_lowercase();
    for suffix in [
        ".tar.zstd",
        ".tar.zst",
        ".tar.gz",
        ".tzst",
        ".tgz",
        ".zstd",
        ".zip",
        ".7z",
        ".rar",
        ".tar",
        ".zst",
        ".gz",
    ] {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            return name[..name.len() - suffix.len()].to_owned();
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_owned()
}
