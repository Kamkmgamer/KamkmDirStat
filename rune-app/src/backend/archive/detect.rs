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

#[inline]
fn ends_with_ignore_ascii_case(haystack: &str, suffix: &str) -> bool {
    let h = haystack.as_bytes();
    let s = suffix.as_bytes();
    h.len() >= s.len() && h[h.len() - s.len()..].eq_ignore_ascii_case(s)
}

pub fn detect_by_extension(path: &Path) -> Result<ArchiveFormat, ArchiveError> {
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        if ends_with_ignore_ascii_case(name, ".tar.gz")
            || ends_with_ignore_ascii_case(name, ".tgz")
        {
            return Ok(ArchiveFormat::TarGz);
        }
        if ends_with_ignore_ascii_case(name, ".tar.zst")
            || ends_with_ignore_ascii_case(name, ".tzst")
            || ends_with_ignore_ascii_case(name, ".tar.zstd")
        {
            return Ok(ArchiveFormat::TarZst);
        }
    }
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        if ext.eq_ignore_ascii_case("zip") {
            return Ok(ArchiveFormat::Zip);
        }
        if ext.eq_ignore_ascii_case("7z") {
            return Ok(ArchiveFormat::SevenZ);
        }
        if ext.eq_ignore_ascii_case("rar") {
            return Ok(ArchiveFormat::Rar);
        }
        if ext.eq_ignore_ascii_case("tar") {
            return Ok(ArchiveFormat::Tar);
        }
        if ext.eq_ignore_ascii_case("gz") {
            return Ok(ArchiveFormat::Gz);
        }
        if ext.eq_ignore_ascii_case("zst") || ext.eq_ignore_ascii_case("zstd") {
            return Ok(ArchiveFormat::Zst);
        }
    }
    Err(ArchiveError::UnsupportedFormat(path.display().to_string()))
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
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if ends_with_ignore_ascii_case(name, ".tar.gz")
            || ends_with_ignore_ascii_case(name, ".tgz")
            || (file.seek(SeekFrom::Start(0)).is_ok()
                && stream_has_tar_header(&mut flate2::read::GzDecoder::new(&mut file)))
        {
            return Ok(Some(ArchiveFormat::TarGz));
        }
        return Ok(Some(ArchiveFormat::Gz));
    }

    // Zstandard frame: distinguish .tar.zst from single-file .zst without reopening the file
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if ends_with_ignore_ascii_case(name, ".tar.zst")
            || ends_with_ignore_ascii_case(name, ".tzst")
            || ends_with_ignore_ascii_case(name, ".tar.zstd")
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
        if ends_with_ignore_ascii_case(name, suffix) && name.len() > suffix.len() {
            return name[..name.len() - suffix.len()].to_owned();
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_extensions_case_insensitively() {
        assert_eq!(detect_by_extension(Path::new("a.ZIP")).unwrap(), ArchiveFormat::Zip);
        assert_eq!(detect_by_extension(Path::new("a.7Z")).unwrap(), ArchiveFormat::SevenZ);
        assert_eq!(detect_by_extension(Path::new("a.Rar")).unwrap(), ArchiveFormat::Rar);
        assert_eq!(detect_by_extension(Path::new("a.TAR")).unwrap(), ArchiveFormat::Tar);
        assert_eq!(detect_by_extension(Path::new("a.tar.GZ")).unwrap(), ArchiveFormat::TarGz);
        assert_eq!(detect_by_extension(Path::new("a.TGZ")).unwrap(), ArchiveFormat::TarGz);
        assert_eq!(detect_by_extension(Path::new("a.tar.ZST")).unwrap(), ArchiveFormat::TarZst);
        assert_eq!(detect_by_extension(Path::new("a.TAR.ZSTD")).unwrap(), ArchiveFormat::TarZst);
        assert_eq!(detect_by_extension(Path::new("a.TZST")).unwrap(), ArchiveFormat::TarZst);
        assert_eq!(detect_by_extension(Path::new("a.gz")).unwrap(), ArchiveFormat::Gz);
        assert_eq!(detect_by_extension(Path::new("a.ZST")).unwrap(), ArchiveFormat::Zst);
        assert_eq!(detect_by_extension(Path::new("a.zstd")).unwrap(), ArchiveFormat::Zst);
        assert!(detect_by_extension(Path::new("plain.txt")).is_err());
        assert!(detect_by_extension(Path::new(".zip")).is_err());
        assert_eq!(archive_stem(Path::new("backup.TAR.ZST")), "backup");
        assert_eq!(archive_stem(Path::new("архив.TAR.GZ")), "архив");
    }
}
