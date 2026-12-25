//! 7z codec backed by pure-Rust `sevenz-rust2` with multi-threaded LZMA2, AES-256
//! encryption, streaming extraction/creation, and typed cancellation/limit reporting.

use super::control::{ByteBudget, JobControl, MeteredReader, MeteredWriter};
use super::paths::{SafeDestRoot, collect_sources, matches_selection, normalize_entry_path};
use super::preview::{ArchivePreview, classify_preview, max_bytes_for};
use super::{
    ArchiveError, ArchiveFormat, ArchiveInfo, ArchiveItem, ArchiveResult, CompressionLevel,
    VerifyResult, build_result,
};
use sevenz_rust2::encoder_options::{AesEncoderOptions, Lzma2Options};
use sevenz_rust2::{
    ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderConfiguration, EncoderMethod,
    Error as SzError, NtTime, Password,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const IO_BUF: usize = 256 * 1024;
const UNIX_EPOCH_100NS: u64 = 134_774 * 86_400 * 10_000_000;

pub fn inspect(path: &Path, password: Option<&str>) -> Result<ArchiveInfo, ArchiveError> {
    let pw = password.map(Password::from).unwrap_or_else(Password::empty);
    let reader =
        ArchiveReader::open(path, pw).map_err(|e| map_sz_err(e, password.is_some()))?;
    let archive = reader.archive();
    let mut items = Vec::with_capacity(archive.files.len());

    for (idx, file) in archive.files.iter().enumerate() {
        if file.name().is_empty() || file.is_anti_item() {
            continue;
        }
        let Ok(norm) = normalize_entry_path(file.name()) else {
            continue;
        };
        if norm.is_empty() {
            continue;
        }
        let modified = if file.has_last_modified_date {
            nt_time_to_unix(file.last_modified_date)
        } else {
            None
        };
        let packed = (!file.is_directory() && file.compressed_size > 0)
            .then_some(file.compressed_size);
        let crc = file.has_crc.then_some(file.crc as u32);
        let method = if archive.is_solid { "7Z (solid)" } else { "7Z" };
        items.push(ArchiveItem::new(
            &norm,
            file.is_directory(),
            file.size,
            packed,
            modified,
            archive.is_file_encrypted(idx),
            Some(method.into()),
            crc,
        )?);
    }

    ArchiveInfo::from_items(path, ArchiveFormat::SevenZ, items)
}

#[allow(clippy::too_many_arguments)]
pub fn extract(
    archive_path: &Path,
    dest_dir: &Path,
    password: Option<&str>,
    selected: &[String],
    overwrite: bool,
    threads: usize,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    control.check()?;
    let safe_root = SafeDestRoot::new(dest_dir)?;

    let pw = password.map(Password::from).unwrap_or_else(Password::empty);
    let mut reader =
        ArchiveReader::open(archive_path, pw).map_err(|e| map_sz_err(e, password.is_some()))?;
    reader.set_thread_count(threads.clamp(1, 256) as u32);

    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    for f in &reader.archive().files {
        if f.is_directory() || f.is_anti_item() {
            continue;
        }
        if let Ok(norm) = normalize_entry_path(f.name())
            && !norm.is_empty()
            && matches_selection(&norm, selected)
        {
            total_files += 1;
            total_bytes = total_bytes.saturating_add(f.size);
        }
    }
    control.set_totals(total_files, total_bytes);

    let mut abort_err: Option<ArchiveError> = None;
    let res = reader.for_each_entries(|entry, r| {
        if let Err(err) = control.check() {
            abort_err = Some(err);
            return Ok(false);
        }
        if entry.is_anti_item() || entry.name().is_empty() {
            return Ok(true);
        }
        let raw_name = entry.name().to_owned();
        let norm = match normalize_entry_path(&raw_name) {
            Ok(n) => n,
            Err(err) => {
                abort_err = Some(err);
                return Ok(false);
            }
        };
        if norm.is_empty() || !matches_selection(&norm, selected) {
            if !entry.is_directory()
                && let Err(e) = drain_cancellable(r, control)
            {
                abort_err = Some(e);
                return Ok(false);
            }
            return Ok(true);
        }

        let target = match safe_root.resolve(&raw_name) {
            Ok(p) => p,
            Err(err) => {
                abort_err = Some(err);
                return Ok(false);
            }
        };
        control.set_current(&norm);

        if entry.is_directory() {
            if let Err(e) = safe_root.ensure_dir(&target) {
                abort_err = Some(e);
                return Ok(false);
            }
            return Ok(true);
        }

        if let Some(parent) = target.parent()
            && let Err(e) = safe_root.ensure_dir(parent)
        {
            abort_err = Some(e);
            return Ok(false);
        }

        let mut opts = OpenOptions::new();
        opts.write(true);
        if overwrite {
            opts.create(true).truncate(true);
        } else {
            opts.create_new(true);
        }
        let file = match opts.open(&target) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                abort_err = Some(ArchiveError::AlreadyExists(target.display().to_string()));
                return Ok(false);
            }
            Err(e) => {
                abort_err = Some(ArchiveError::from(e));
                return Ok(false);
            }
        };

        let mut writer = MeteredWriter::new(
            BufWriter::with_capacity(IO_BUF, file),
            control.clone(),
            Some(budget.clone()),
        );
        if let Err(e) = io::copy(r, &mut writer).and_then(|_| writer.flush()) {
            abort_err = Some(ArchiveError::from(e));
            return Ok(false);
        }
        control.inc_files(1);
        Ok(true)
    });

    if let Some(err) = abort_err {
        return Err(err);
    }
    res.map_err(|e| map_sz_err(e, password.is_some()))?;

    Ok(build_result(
        dest_dir.to_path_buf(),
        ArchiveFormat::SevenZ,
        control,
    ))
}

pub fn create(
    inputs: &[PathBuf],
    output: &Path,
    level: CompressionLevel,
    password: Option<&str>,
    threads: usize,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    control.check()?;
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    let (sources, total_bytes) = collect_sources(inputs, Some(output), control)?;
    let file_count = sources.iter().filter(|s| !s.dir).count() as u64;
    control.set_totals(file_count, total_bytes);

    let result = create_inner(&sources, output, level, password, threads, control);
    if result.is_err() {
        let _ = fs::remove_file(output);
    }
    result
}

fn create_inner(
    sources: &[super::paths::SourceEntry],
    output: &Path,
    level: CompressionLevel,
    password: Option<&str>,
    threads: usize,
    control: &JobControl,
) -> Result<ArchiveResult, ArchiveError> {
    let out_file = BufWriter::with_capacity(IO_BUF, File::create(output)?);
    let mut writer = ArchiveWriter::new(out_file).map_err(|e| map_sz_err(e, false))?;
    let codec_cfg: EncoderConfiguration = match level {
        CompressionLevel::Store => EncoderConfiguration::new(EncoderMethod::COPY),
        _ => {
            let chunk_size = match level {
                CompressionLevel::Fast => 16 * 1024 * 1024,
                CompressionLevel::Normal => 32 * 1024 * 1024,
                CompressionLevel::Maximum => 64 * 1024 * 1024,
                CompressionLevel::Store => 0,
            };
            let mut lzma2 = if threads > 1 {
                Lzma2Options::from_level_mt(
                    level.lzma2_level(),
                    threads.min(64) as u32,
                    chunk_size,
                )
            } else {
                Lzma2Options::from_level(level.lzma2_level())
            };
            lzma2.set_cancellation(control.cancel_flag());
            lzma2.into()
        }
    };

    if let Some(pw) = password {
        writer.set_content_methods(vec![
            AesEncoderOptions::new(Password::from(pw)).into(),
            codec_cfg,
        ]);
        writer.set_encrypt_header(true);
    } else {
        writer.set_content_methods(vec![codec_cfg]);
    }

    for item in sources {
        control.check()?;
        control.set_current(&item.archive_path);
        let entry = ArchiveEntry::from_path(&item.disk_path, item.archive_path.clone());
        if item.dir {
            writer
                .push_archive_entry::<File>(entry, None)
                .map_err(|e| map_sz_err(e, false))?;
        } else {
            let file = BufReader::with_capacity(IO_BUF, File::open(&item.disk_path)?);
            let reader = MeteredReader::new(file, control.clone());
            writer
                .push_archive_entry(entry, Some(reader))
                .map_err(|e| {
                    if control.is_cancelled() {
                        ArchiveError::Cancelled
                    } else {
                        map_sz_err(e, false)
                    }
                })?;
            control.inc_files(1);
        }
    }

    let mut out = writer.finish()?;
    out.flush()?;
    Ok(build_result(
        output.to_path_buf(),
        ArchiveFormat::SevenZ,
        control,
    ))
}

pub fn verify(
    archive_path: &Path,
    password: Option<&str>,
    threads: usize,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<VerifyResult, ArchiveError> {
    control.check()?;
    let pw = password.map(Password::from).unwrap_or_else(Password::empty);
    let mut reader =
        ArchiveReader::open(archive_path, pw).map_err(|e| map_sz_err(e, password.is_some()))?;
    reader.set_thread_count(threads.clamp(1, 256) as u32);

    let total_files = reader
        .archive()
        .files
        .iter()
        .filter(|f| !f.is_directory() && !f.is_anti_item())
        .count() as u64;
    let total_bytes: u64 = reader.archive().files.iter().map(|f| f.size).sum();
    control.set_totals(total_files, total_bytes);

    let mut tested = 0u64;
    let mut bytes = 0u64;
    let mut abort_err: Option<ArchiveError> = None;

    let res = reader.for_each_entries(|entry, r| {
        if let Err(err) = control.check() {
            abort_err = Some(err);
            return Ok(false);
        }
        if entry.is_anti_item() || entry.name().is_empty() {
            return Ok(true);
        }
        if let Err(err) = normalize_entry_path(entry.name()) {
            abort_err = Some(err);
            return Ok(false);
        }
        control.set_current(entry.name());
        if !entry.is_directory() {
            let mut sink = MeteredWriter::new(io::sink(), control.clone(), Some(budget.clone()));
            match io::copy(r, &mut sink) {
                Ok(n) => {
                    bytes = bytes.saturating_add(n);
                    tested += 1;
                    control.inc_files(1);
                }
                Err(e) => {
                    abort_err = Some(ArchiveError::from(e));
                    return Ok(false);
                }
            }
        }
        Ok(true)
    });

    if let Some(err) = abort_err {
        return Err(err);
    }
    res.map_err(|e| map_sz_err(e, password.is_some()))?;

    Ok(VerifyResult {
        archive: archive_path.to_path_buf(),
        format: ArchiveFormat::SevenZ,
        files: tested,
        bytes,
        elapsed_ms: control.snapshot().active_elapsed.as_millis() as u64,
    })
}

pub fn preview(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<ArchivePreview, ArchiveError> {
    let wanted = normalize_entry_path(entry_path)?;
    let cap = max_bytes_for(&wanted);
    let pw = password.map(Password::from).unwrap_or_else(Password::empty);
    let mut reader =
        ArchiveReader::open(archive_path, pw).map_err(|e| map_sz_err(e, password.is_some()))?;
    let mut found: Option<ArchivePreview> = None;

    reader
        .for_each_entries(|entry, r| {
            if let Ok(norm) = normalize_entry_path(entry.name())
                && norm == wanted
            {
                if entry.is_directory() {
                    return Ok(false);
                }
                let mut buf = Vec::new();
                r.take((cap + 1) as u64).read_to_end(&mut buf)?;
                found = Some(classify_preview(&norm, &buf, entry.size));
                return Ok(false);
            }
            if !entry.is_directory() {
                io::copy(r, &mut io::sink())?;
            }
            Ok(true)
        })
        .map_err(|e| map_sz_err(e, password.is_some()))?;

    found.ok_or_else(|| ArchiveError::EntryNotFound(entry_path.to_owned()))
}

fn drain_cancellable(reader: &mut dyn Read, control: &JobControl) -> Result<(), ArchiveError> {
    let mut buf = [0u8; 64 * 1024];
    loop {
        control.check()?;
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
    }
}

fn nt_time_to_unix(nt: NtTime) -> Option<i64> {
    let raw = u64::from(nt);
    (raw >= UNIX_EPOCH_100NS).then(|| ((raw - UNIX_EPOCH_100NS) / 10_000_000) as i64)
}

fn map_sz_err(err: SzError, has_password: bool) -> ArchiveError {
    match err {
        SzError::PasswordRequired => ArchiveError::PasswordRequired,
        SzError::MaybeBadPassword(_) => {
            if has_password {
                ArchiveError::WrongPassword
            } else {
                ArchiveError::PasswordRequired
            }
        }
        SzError::TotalSizeLimitExceeded { max, .. } => ArchiveError::SizeLimitExceeded { limit: max },
        SzError::Io(io_err, _) => ArchiveError::from(io_err),
        SzError::FileOpen(io_err, _) => ArchiveError::from(io_err),
        other => ArchiveError::Format(other.to_string()),
    }
}
