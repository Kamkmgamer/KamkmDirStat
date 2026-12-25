//! TAR, TAR.GZ, TAR.ZST, single-file GZ, and single-file ZST codec with multi-threaded
//! Zstandard encoding, symlink/hardlink defense, and decompression-bomb budgeting.

use super::control::{ByteBudget, JobControl, MeteredReader, MeteredWriter};
use super::paths::{SafeDestRoot, collect_sources, matches_selection, normalize_entry_path};
use super::preview::{ArchivePreview, classify_preview, max_bytes_for};
use super::{
    ArchiveError, ArchiveFormat, ArchiveInfo, ArchiveItem, ArchiveResult, CompressionLevel,
    VerifyResult, build_result, clamped_buf_cap, copy_buffered,
};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header};

const IO_BUF: usize = 256 * 1024;

pub fn inspect(path: &Path, format: ArchiveFormat) -> Result<ArchiveInfo, ArchiveError> {
    let items = match format {
        ArchiveFormat::Tar => read_tar_items_seek(BufReader::with_capacity(IO_BUF, File::open(path)?))?,
        ArchiveFormat::TarGz => read_tar_items(GzDecoder::new(BufReader::with_capacity(
            IO_BUF,
            File::open(path)?,
        )))?,
        ArchiveFormat::TarZst => {
            let dec = zstd::stream::read::Decoder::new(BufReader::with_capacity(
                IO_BUF,
                File::open(path)?,
            ))?;
            read_tar_items(dec)?
        }
        ArchiveFormat::Gz | ArchiveFormat::Zst => {
            let meta = fs::metadata(path)?;
            let packed_len = meta.len();
            let unpacked_len =
                probe_single_stream_size(path, format, packed_len).unwrap_or(packed_len);
            let inner_name = single_stream_inner_name(path, format);
            let method = if format == ArchiveFormat::Gz {
                "GZip"
            } else {
                "Zstandard"
            };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            vec![ArchiveItem::new(
                &inner_name,
                false,
                unpacked_len,
                Some(packed_len),
                modified,
                false,
                Some(method.into()),
                None,
            )?]
        }
        _ => return Err(ArchiveError::UnsupportedFormat(path.display().to_string())),
    };

    ArchiveInfo::from_items(path, format, items)
}

fn collect_tar_entry(
    entry: &tar::Entry<'_, impl Read>,
    items: &mut Vec<ArchiveItem>,
) -> Result<(), ArchiveError> {
    let kind = entry.header().entry_type();
    if matches!(kind, EntryType::Symlink | EntryType::Link) {
        return Ok(());
    }
    let raw_path = entry.path()?.to_string_lossy().into_owned();
    if raw_path.is_empty() || raw_path == "." || raw_path == "./" {
        return Ok(());
    }
    let Ok(norm) = normalize_entry_path(&raw_path) else {
        return Ok(());
    };
    if norm.is_empty() {
        return Ok(());
    }
    let size = entry.header().size().unwrap_or(0);
    let modified = entry.header().mtime().ok().map(|t| t as i64);
    items.push(ArchiveItem::new(
        &norm,
        kind.is_dir(),
        size,
        None,
        modified,
        false,
        Some("TAR".into()),
        None,
    )?);
    Ok(())
}

fn read_tar_items<R: Read>(reader: R) -> Result<Vec<ArchiveItem>, ArchiveError> {
    let mut archive = Archive::new(reader);
    let mut items = Vec::new();
    for entry_res in archive.entries()? {
        let entry = entry_res?;
        collect_tar_entry(&entry, &mut items)?;
    }
    Ok(items)
}

/// Seeks past file payloads in uncompressed `.tar` archives instead of reading every byte.
fn read_tar_items_seek<R: Read + Seek>(reader: R) -> Result<Vec<ArchiveItem>, ArchiveError> {
    let mut archive = Archive::new(reader);
    let mut items = Vec::new();
    for entry_res in archive.entries_with_seek()? {
        let entry = entry_res?;
        collect_tar_entry(&entry, &mut items)?;
    }
    Ok(items)
}

#[allow(clippy::too_many_arguments)]
pub fn extract(
    archive_path: &Path,
    dest_dir: &Path,
    format: ArchiveFormat,
    selected: &[String],
    overwrite: bool,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    control.check()?;
    let safe_root = SafeDestRoot::new(dest_dir)?;

    match format {
        ArchiveFormat::Gz | ArchiveFormat::Zst => {
            let out_name = single_stream_inner_name(archive_path, format);
            let target = safe_root.resolve(&out_name)?;
            if let Some(parent) = target.parent() {
                safe_root.ensure_dir(parent)?;
            }
            let out_file = open_extract_file(&target, overwrite)?;
            let packed_len = fs::metadata(archive_path)?.len();
            let total = probe_single_stream_size(archive_path, format, packed_len)
                .unwrap_or(packed_len);
            control.set_totals(1, total);
            control.set_current(&out_name);
            let mut writer = MeteredWriter::new(
                BufWriter::with_capacity(IO_BUF, out_file),
                control.clone(),
                Some(budget.clone()),
            );
            let input = BufReader::with_capacity(IO_BUF, File::open(archive_path)?);
            if format == ArchiveFormat::Gz {
                let mut dec = GzDecoder::new(input);
                io::copy(&mut dec, &mut writer)?;
            } else {
                let mut dec = zstd::stream::read::Decoder::new(input)?;
                io::copy(&mut dec, &mut writer)?;
            }
            writer.flush()?;
            control.inc_files(1);
            Ok(build_result(dest_dir.to_path_buf(), format, control))
        }
        ArchiveFormat::Tar => extract_tar_seek(
            BufReader::with_capacity(IO_BUF, File::open(archive_path)?),
            dest_dir,
            &safe_root,
            format,
            selected,
            overwrite,
            budget,
            control,
        ),
        ArchiveFormat::TarGz => extract_tar_stream(
            GzDecoder::new(BufReader::with_capacity(IO_BUF, File::open(archive_path)?)),
            dest_dir,
            &safe_root,
            format,
            selected,
            overwrite,
            budget,
            control,
        ),
        ArchiveFormat::TarZst => {
            let dec = zstd::stream::read::Decoder::new(BufReader::with_capacity(
                IO_BUF,
                File::open(archive_path)?,
            ))?;
            extract_tar_stream(
                dec,
                dest_dir,
                &safe_root,
                format,
                selected,
                overwrite,
                budget,
                control,
            )
        }
        _ => Err(ArchiveError::UnsupportedFormat(
            archive_path.display().to_string(),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_one_tar_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    safe_root: &SafeDestRoot,
    selected: &[String],
    overwrite: bool,
    budget: &ByteBudget,
    control: &JobControl,
    buf: &mut [u8],
) -> Result<(), ArchiveError> {
    let raw_path = entry.path()?.to_string_lossy().into_owned();
    if raw_path.is_empty() || raw_path == "." || raw_path == "./" {
        return Ok(());
    }
    let kind = entry.header().entry_type();
    if matches!(kind, EntryType::Symlink | EntryType::Link) {
        if let Ok(Some(link_target)) = entry.link_name() {
            let target_str = link_target.to_string_lossy();
            safe_root.validate_link_target(&raw_path, &target_str, kind == EntryType::Link)?;
        }
        return Ok(());
    }

    let norm = normalize_entry_path(&raw_path)?;
    if norm.is_empty() || !matches_selection(&norm, selected) {
        return Ok(());
    }
    let target = safe_root.resolve(&raw_path)?;
    control.set_current(&norm);

    if kind.is_dir() {
        safe_root.ensure_dir(&target)?;
        return Ok(());
    }
    if !kind.is_file() {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        safe_root.ensure_dir(parent)?;
    }
    let out_file = open_extract_file(&target, overwrite)?;
    let mut writer = MeteredWriter::new(out_file, control.clone(), Some(budget.clone()));
    copy_buffered(entry, &mut writer, buf)?;
    writer.flush()?;
    control.inc_files(1);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn extract_tar_stream<R: Read>(
    reader: R,
    dest_dir: &Path,
    safe_root: &SafeDestRoot,
    format: ArchiveFormat,
    selected: &[String],
    overwrite: bool,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    let mut archive = Archive::new(reader);
    let mut buf = vec![0u8; IO_BUF];
    for entry_res in archive.entries()? {
        control.check()?;
        let mut entry = entry_res?;
        extract_one_tar_entry(
            &mut entry,
            safe_root,
            selected,
            overwrite,
            budget,
            control,
            &mut buf,
        )?;
    }

    Ok(build_result(dest_dir.to_path_buf(), format, control))
}

#[allow(clippy::too_many_arguments)]
fn extract_tar_seek<R: Read + Seek>(
    reader: R,
    dest_dir: &Path,
    safe_root: &SafeDestRoot,
    format: ArchiveFormat,
    selected: &[String],
    overwrite: bool,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    let mut archive = Archive::new(reader);
    let mut buf = vec![0u8; IO_BUF];
    for entry_res in archive.entries_with_seek()? {
        control.check()?;
        let mut entry = entry_res?;
        extract_one_tar_entry(
            &mut entry,
            safe_root,
            selected,
            overwrite,
            budget,
            control,
            &mut buf,
        )?;
    }

    Ok(build_result(dest_dir.to_path_buf(), format, control))
}

pub fn create(
    inputs: &[PathBuf],
    output: &Path,
    format: ArchiveFormat,
    level: CompressionLevel,
    threads: usize,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    control.check()?;
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    let result = create_inner(inputs, output, format, level, threads, control);
    if result.is_err() {
        let _ = fs::remove_file(output);
    }
    result
}

fn create_inner(
    inputs: &[PathBuf],
    output: &Path,
    format: ArchiveFormat,
    level: CompressionLevel,
    threads: usize,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    match format {
        ArchiveFormat::Gz | ArchiveFormat::Zst => {
            if inputs.len() != 1 || !inputs[0].is_file() {
                let hint = if format == ArchiveFormat::Gz {
                    ".tar.gz"
                } else {
                    ".tar.zst"
                };
                return Err(ArchiveError::InvalidInput(format!(
                    "{} holds a single file. Choose {hint} for folders or multiple items.",
                    format.label()
                )));
            }
            let src = &inputs[0];
            let total = fs::metadata(src)?.len();
            control.set_totals(1, total);
            control.set_current(src.file_name().unwrap_or_default().to_string_lossy());

            let out_file = BufWriter::with_capacity(IO_BUF, File::create(output)?);
            let mut reader = MeteredReader::new(
                BufReader::with_capacity(clamped_buf_cap(total, IO_BUF), File::open(src)?),
                control.clone(),
            );
            if format == ArchiveFormat::Gz {
                let mut encoder = GzEncoder::new(out_file, Compression::new(level.deflate_level()));
                io::copy(&mut reader, &mut encoder)?;
                encoder.finish()?;
            } else {
                let mut encoder = zstd::stream::write::Encoder::new(out_file, level.zstd_level())?;
                let _ = encoder.multithread(threads.clamp(1, 64) as u32);
                io::copy(&mut reader, &mut encoder)?;
                encoder.finish()?;
            }
            control.inc_files(1);
            Ok(build_result(output.to_path_buf(), format, control))
        }
        ArchiveFormat::Tar | ArchiveFormat::TarGz | ArchiveFormat::TarZst => {
            let (sources, total_bytes) = collect_sources(inputs, Some(output), control)?;
            let file_count = sources.iter().filter(|s| !s.dir).count() as u64;
            control.set_totals(file_count, total_bytes);

            let out_file = BufWriter::with_capacity(IO_BUF, File::create(output)?);
            match format {
                ArchiveFormat::Tar => {
                    let mut builder = Builder::new(out_file);
                    write_tar_sources(&mut builder, &sources, control)?;
                    builder.finish()?;
                }
                ArchiveFormat::TarGz => {
                    let encoder = GzEncoder::new(out_file, Compression::new(level.deflate_level()));
                    let mut builder = Builder::new(encoder);
                    write_tar_sources(&mut builder, &sources, control)?;
                    let encoder = builder.into_inner()?;
                    encoder.finish()?;
                }
                ArchiveFormat::TarZst => {
                    let mut encoder =
                        zstd::stream::write::Encoder::new(out_file, level.zstd_level())?;
                    let _ = encoder.multithread(threads.clamp(1, 64) as u32);
                    let mut builder = Builder::new(encoder);
                    write_tar_sources(&mut builder, &sources, control)?;
                    let encoder = builder.into_inner()?;
                    encoder.finish()?;
                }
                _ => unreachable!(),
            }
            Ok(build_result(output.to_path_buf(), format, control))
        }
        _ => Err(ArchiveError::UnsupportedFormat(output.display().to_string())),
    }
}

fn write_tar_sources<W: Write>(
    builder: &mut Builder<W>,
    sources: &[super::paths::SourceEntry],
    control: &JobControl,
) -> Result<(), ArchiveError> {
    for item in sources {
        control.check()?;
        control.set_current(&item.archive_path);
        if item.dir {
            builder.append_dir(&item.archive_path, &item.disk_path)?;
        } else {
            let file = File::open(&item.disk_path)?;
            let meta = file.metadata()?;
            let size = meta.len();
            let mut header = Header::new_gnu();
            header.set_metadata(&meta);
            header.set_size(size);
            header.set_cksum();
            if size == 0 {
                builder.append_data(&mut header, &item.archive_path, io::empty())?;
            } else {
                let cap = clamped_buf_cap(size, IO_BUF);
                let mut reader = MeteredReader::new(
                    BufReader::with_capacity(cap, file).take(size),
                    control.clone(),
                );
                builder.append_data(&mut header, &item.archive_path, &mut reader)?;
            }
            control.inc_files(1);
        }
    }
    Ok(())
}

pub fn verify(
    archive_path: &Path,
    format: ArchiveFormat,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<VerifyResult, ArchiveError> {
    control.check()?;
    match format {
        ArchiveFormat::Gz | ArchiveFormat::Zst => {
            control.set_totals(1, fs::metadata(archive_path)?.len());
            control.set_current(single_stream_inner_name(archive_path, format));
            let mut sink = MeteredWriter::new(io::sink(), control.clone(), Some(budget.clone()));
            let input = BufReader::with_capacity(IO_BUF, File::open(archive_path)?);
            let bytes = if format == ArchiveFormat::Gz {
                let mut dec = GzDecoder::new(input);
                io::copy(&mut dec, &mut sink)?
            } else {
                let mut dec = zstd::stream::read::Decoder::new(input)?;
                io::copy(&mut dec, &mut sink)?
            };
            control.inc_files(1);
            Ok(VerifyResult {
                archive: archive_path.to_path_buf(),
                format,
                files: 1,
                bytes,
                elapsed_ms: control.snapshot().active_elapsed.as_millis() as u64,
            })
        }
        ArchiveFormat::Tar => verify_tar_stream(
            BufReader::with_capacity(IO_BUF, File::open(archive_path)?),
            archive_path,
            format,
            budget,
            control,
        ),
        ArchiveFormat::TarGz => verify_tar_stream(
            GzDecoder::new(BufReader::with_capacity(IO_BUF, File::open(archive_path)?)),
            archive_path,
            format,
            budget,
            control,
        ),
        ArchiveFormat::TarZst => {
            let dec = zstd::stream::read::Decoder::new(BufReader::with_capacity(
                IO_BUF,
                File::open(archive_path)?,
            ))?;
            verify_tar_stream(dec, archive_path, format, budget, control)
        }
        _ => Err(ArchiveError::UnsupportedFormat(
            archive_path.display().to_string(),
        )),
    }
}

fn verify_tar_stream<R: Read>(
    reader: R,
    archive_path: &Path,
    format: ArchiveFormat,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<VerifyResult, ArchiveError> {
    let mut archive = Archive::new(reader);
    let mut files = 0u64;
    let mut bytes = 0u64;
    for entry_res in archive.entries()? {
        control.check()?;
        let mut entry = entry_res?;
        let raw_path = entry.path()?.to_string_lossy().into_owned();
        if raw_path.is_empty() || raw_path == "." || raw_path == "./" {
            continue;
        }
        let kind = entry.header().entry_type();
        if matches!(kind, EntryType::Symlink | EntryType::Link) {
            continue;
        }
        let _ = normalize_entry_path(&raw_path)?;
        control.set_current(&raw_path);
        if kind.is_file() {
            let mut sink = MeteredWriter::new(io::sink(), control.clone(), Some(budget.clone()));
            bytes = bytes.saturating_add(io::copy(&mut entry, &mut sink)?);
            files += 1;
            control.inc_files(1);
        }
    }
    Ok(VerifyResult {
        archive: archive_path.to_path_buf(),
        format,
        files,
        bytes,
        elapsed_ms: control.snapshot().active_elapsed.as_millis() as u64,
    })
}

pub fn preview(
    archive_path: &Path,
    format: ArchiveFormat,
    entry_path: &str,
) -> Result<ArchivePreview, ArchiveError> {
    let cap = max_bytes_for(entry_path);
    match format {
        ArchiveFormat::Gz => {
            let dec = GzDecoder::new(BufReader::with_capacity(IO_BUF, File::open(archive_path)?));
            let mut buf = Vec::new();
            dec.take((cap + 1) as u64).read_to_end(&mut buf)?;
            let total = buf.len() as u64;
            Ok(classify_preview(entry_path, buf, total))
        }
        ArchiveFormat::Zst => {
            let dec = zstd::stream::read::Decoder::new(BufReader::with_capacity(
                IO_BUF,
                File::open(archive_path)?,
            ))?;
            let mut buf = Vec::new();
            dec.take((cap + 1) as u64).read_to_end(&mut buf)?;
            let total = buf.len() as u64;
            Ok(classify_preview(entry_path, buf, total))
        }
        ArchiveFormat::Tar => preview_tar_seek(
            BufReader::with_capacity(IO_BUF, File::open(archive_path)?),
            entry_path,
            cap,
        ),
        ArchiveFormat::TarGz => preview_tar_stream(
            GzDecoder::new(BufReader::with_capacity(IO_BUF, File::open(archive_path)?)),
            entry_path,
            cap,
        ),
        ArchiveFormat::TarZst => {
            let dec = zstd::stream::read::Decoder::new(BufReader::with_capacity(
                IO_BUF,
                File::open(archive_path)?,
            ))?;
            preview_tar_stream(dec, entry_path, cap)
        }
        _ => Err(ArchiveError::UnsupportedFormat(
            archive_path.display().to_string(),
        )),
    }
}

fn preview_tar_stream<R: Read>(
    reader: R,
    entry_path: &str,
    cap: usize,
) -> Result<ArchivePreview, ArchiveError> {
    let wanted = normalize_entry_path(entry_path)?;
    let mut archive = Archive::new(reader);
    for entry_res in archive.entries()? {
        let entry = entry_res?;
        let raw_path = entry.path()?.to_string_lossy().into_owned();
        if let Ok(norm) = normalize_entry_path(&raw_path)
            && norm == wanted
        {
            if entry.header().entry_type().is_dir() {
                return Err(ArchiveError::InvalidInput(
                    "Directories cannot be previewed.".into(),
                ));
            }
            let total = entry.header().size().unwrap_or(0);
            let mut buf = Vec::new();
            entry.take((cap + 1) as u64).read_to_end(&mut buf)?;
            return Ok(classify_preview(&norm, buf, total));
        }
    }
    Err(ArchiveError::EntryNotFound(entry_path.to_owned()))
}

fn preview_tar_seek<R: Read + Seek>(
    reader: R,
    entry_path: &str,
    cap: usize,
) -> Result<ArchivePreview, ArchiveError> {
    let wanted = normalize_entry_path(entry_path)?;
    let mut archive = Archive::new(reader);
    for entry_res in archive.entries_with_seek()? {
        let entry = entry_res?;
        let raw_path = entry.path()?.to_string_lossy().into_owned();
        if let Ok(norm) = normalize_entry_path(&raw_path)
            && norm == wanted
        {
            if entry.header().entry_type().is_dir() {
                return Err(ArchiveError::InvalidInput(
                    "Directories cannot be previewed.".into(),
                ));
            }
            let total = entry.header().size().unwrap_or(0);
            let mut buf = Vec::new();
            entry.take((cap + 1) as u64).read_to_end(&mut buf)?;
            return Ok(classify_preview(&norm, buf, total));
        }
    }
    Err(ArchiveError::EntryNotFound(entry_path.to_owned()))
}

fn open_extract_file(target: &Path, overwrite: bool) -> Result<File, ArchiveError> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    if overwrite {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    opts.open(target).map_err(|err| {
        if err.kind() == io::ErrorKind::AlreadyExists {
            ArchiveError::AlreadyExists(target.display().to_string())
        } else {
            ArchiveError::from(err)
        }
    })
}

/// Reads the declared uncompressed size from a GZIP trailer (ISIZE, mod 2^32) or a
/// Zstandard frame header (`Frame_Content_Size`), returning `None` when absent or unknown.
fn probe_single_stream_size(path: &Path, format: ArchiveFormat, packed_len: u64) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    match format {
        ArchiveFormat::Gz => {
            if packed_len < 18 {
                return None;
            }
            file.seek(SeekFrom::End(-4)).ok()?;
            let mut tail = [0u8; 4];
            file.read_exact(&mut tail).ok()?;
            let isize_val = u64::from(u32::from_le_bytes(tail));
            (isize_val > 0 || packed_len <= 32).then_some(isize_val)
        }
        ArchiveFormat::Zst => {
            let mut head = [0u8; 18];
            let n = file.read(&mut head).ok()?;
            parse_zstd_frame_content_size(&head[..n])
        }
        _ => None,
    }
}

/// Pure-Rust Zstandard frame header parser extracting `Frame_Content_Size` (RFC 8878 §3.1.1.1).
fn parse_zstd_frame_content_size(head: &[u8]) -> Option<u64> {
    if head.len() < 6 || head[0..4] != [0x28, 0xB5, 0x2F, 0xFD] {
        return None;
    }
    let fhd = head[4];
    let fcs_flag = (fhd >> 6) & 0x03;
    let single_segment = (fhd & 0x20) != 0;
    let dict_id_flag = fhd & 0x03;
    let window_bytes: usize = if single_segment { 0 } else { 1 };
    let dict_bytes: usize = match dict_id_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let offset = 5 + window_bytes + dict_bytes;
    match (fcs_flag, single_segment) {
        (0, false) => None,
        (0, true) => head.get(offset).copied().map(u64::from),
        (1, _) => {
            let b: [u8; 2] = head.get(offset..offset + 2)?.try_into().ok()?;
            Some(u64::from(u16::from_le_bytes(b)) + 256)
        }
        (2, _) => {
            let b: [u8; 4] = head.get(offset..offset + 4)?.try_into().ok()?;
            Some(u64::from(u32::from_le_bytes(b)))
        }
        (3, _) => {
            let b: [u8; 8] = head.get(offset..offset + 8)?.try_into().ok()?;
            Some(u64::from_le_bytes(b))
        }
        _ => None,
    }
}

fn single_stream_inner_name(path: &Path, format: ArchiveFormat) -> String {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let lower = name.to_ascii_lowercase();
    let suffixes: &[&str] = match format {
        ArchiveFormat::Gz => &[".gz"],
        ArchiveFormat::Zst => &[".zstd", ".zst"],
        _ => &[],
    };
    for suffix in suffixes {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            return name[..name.len() - suffix.len()].to_owned();
        }
    }
    format!("{name}.out")
}
