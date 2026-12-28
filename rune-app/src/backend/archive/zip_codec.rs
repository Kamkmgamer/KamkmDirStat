//! ZIP codec backed by `zip` with parallel Rayon extraction, bounded-memory parallel
//! compression, AES-256 encryption, and automatic ZIP64 support.

use super::control::{ByteBudget, JobControl, MeteredReader, MeteredWriter};
use super::paths::{SafeDestRoot, collect_sources, matches_selection, normalize_entry_path};
use super::preview::{ArchivePreview, classify_preview, max_bytes_for};
use super::{
    ArchiveError, ArchiveFormat, ArchiveInfo, ArchiveItem, ArchiveResult, CompressionLevel,
    VerifyResult, build_result, copy_buffered, default_threads,
};
use chrono::{Datelike, Timelike};
use rayon::prelude::*;
use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use zip::result::ZipError;
use zip::write::{PreparedZipFile, SimpleFileOptions, ZipFileBuilder};
use zip::{AesMode, CompressionMethod, DateTime, ZipArchive, ZipWriter};

const IO_BUF: usize = 512 * 1024;
const PARALLEL_FILE_CAP: u64 = 8 * 1024 * 1024;
const PARALLEL_BATCH_BYTES: u64 = 48 * 1024 * 1024;

pub fn inspect(path: &Path) -> Result<ArchiveInfo, ArchiveError> {
    let archive = ZipArchive::new(BufReader::with_capacity(IO_BUF, File::open(path)?))
        .map_err(map_zip_err)?;
    let mut items = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index_data(i).map_err(map_zip_err)?;
        if entry.is_symlink() {
            continue;
        }
        let raw_name = entry.name().map_err(map_zip_err)?.into_owned();
        let Ok(norm) = normalize_entry_path(&raw_name) else {
            continue;
        };
        if norm.is_empty() {
            continue;
        }
        items.push(ArchiveItem::new(
            &norm,
            entry.is_dir(),
            entry.size(),
            Some(entry.compressed_size()),
            zip_time_to_unix(entry.last_modified()),
            entry.encrypted(),
            Some(compression_method_label(entry.compression())),
            Some(entry.crc32()),
        )?);
    }
    ArchiveInfo::from_items(path, ArchiveFormat::Zip, items)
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

    let index_archive = ZipArchive::new(BufReader::with_capacity(IO_BUF, File::open(archive_path)?))
        .map_err(map_zip_err)?;
    let mut work_items: Vec<(usize, String, PathBuf)> = Vec::new();
    let mut total_bytes = 0u64;

    for i in 0..index_archive.len() {
        control.check()?;
        let meta = index_archive.by_index_data(i).map_err(map_zip_err)?;
        if meta.is_symlink() {
            continue;
        }
        let raw_name = meta.name().map_err(map_zip_err)?.into_owned();
        let norm = normalize_entry_path(&raw_name)?;
        if norm.is_empty() || !matches_selection(&norm, selected) {
            continue;
        }
        let target = safe_root.resolve(&raw_name)?;
        if meta.is_dir() {
            safe_root.ensure_dir(&target)?;
            continue;
        }
        if meta.encrypted() && password.is_none() {
            return Err(ArchiveError::PasswordRequired);
        }
        if let Some(parent) = target.parent() {
            safe_root.ensure_dir(parent)?;
        }
        if !overwrite && fs::symlink_metadata(&target).is_ok() {
            return Err(ArchiveError::AlreadyExists(target.display().to_string()));
        }
        total_bytes = total_bytes.saturating_add(meta.size());
        work_items.push((i, norm, target));
    }

    control.set_totals(work_items.len() as u64, total_bytes);
    if work_items.is_empty() {
        return Ok(build_result(
            dest_dir.to_path_buf(),
            ArchiveFormat::Zip,
            control,
        ));
    }

    let metadata = index_archive.metadata();
    drop(index_archive);

    let pool = build_pool(threads)?;
    let pw_owned = password.map(str::to_owned);
    let chunk_size = (work_items.len() / (threads.max(1) * 4)).clamp(1, 256);

    pool.install(|| {
        work_items.par_chunks(chunk_size).try_for_each_init(
            || None::<(ZipArchive<BufReader<File>>, Vec<u8>)>,
            |state, chunk| -> Result<(), ArchiveError> {
                let (local, buf) = match state {
                    Some(pair) => pair,
                    None => {
                        let reader = BufReader::with_capacity(IO_BUF, File::open(archive_path)?);
                        // SAFETY: `reader` opens the exact same archive file from which
                        // `metadata` was just parsed.
                        let archive =
                            unsafe { ZipArchive::unsafe_new_with_metadata(reader, metadata.clone()) };
                        state.insert((archive, vec![0u8; IO_BUF]))
                    }
                };

                for (idx, norm, target) in chunk {
                    control.check()?;
                    let is_enc = local.by_index_data(*idx).map_err(map_zip_err)?.encrypted();
                    let mut entry = if is_enc {
                        let pw = pw_owned.as_deref().ok_or(ArchiveError::PasswordRequired)?;
                        local
                            .by_index_decrypt(*idx, pw.as_bytes())
                            .map_err(map_zip_err)?
                    } else {
                        local.by_index(*idx).map_err(map_zip_err)?
                    };

                    control.set_current(norm);
                    let out_file = open_extract_file(target, overwrite)?;
                    let mut writer =
                        MeteredWriter::new(out_file, control.clone(), Some(budget.clone()));
                    copy_buffered(&mut entry, &mut writer, buf)?;
                    writer.flush()?;
                    control.inc_files(1);
                }
                Ok(())
            },
        )
    })?;

    Ok(build_result(
        dest_dir.to_path_buf(),
        ArchiveFormat::Zip,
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
    let mut writer = ZipWriter::new(out_file).set_auto_large_file();

    let base: zip::write::FileOptions<'_, 'static, ()> = if level == CompressionLevel::Store {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    } else {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(level.zip_level()))
    };
    let file_opts = match password {
        Some(pw) => base.with_aes_encryption(AesMode::Aes256, pw),
        None => base,
    };

    let pool = build_pool(threads)?;
    let mut batch: Vec<&super::paths::SourceEntry> = Vec::new();
    let mut batch_bytes = 0u64;
    let mut seq_buf: Vec<u8> = Vec::new();

    let flush_batch = |writer: &mut ZipWriter<BufWriter<File>>,
                       batch: &mut Vec<&super::paths::SourceEntry>,
                       batch_bytes: &mut u64|
     -> Result<(), ArchiveError> {
        if batch.is_empty() {
            return Ok(());
        }
        let prepared: Vec<PreparedZipFile> = pool.install(|| {
            batch
                .par_iter()
                .map_init(
                    || vec![0u8; IO_BUF.min(128 * 1024)],
                    |buf, entry| -> Result<PreparedZipFile, ArchiveError> {
                        control.check()?;
                        control.set_current(&entry.archive_path);
                        let mut opts = file_opts;
                        if let Some(dt) = system_time_to_zip(entry.mtime) {
                            opts = opts.last_modified_time(dt);
                        }
                        let mut builder =
                            ZipFileBuilder::new(&entry.archive_path, opts).map_err(map_zip_err)?;
                        if entry.size > 0 {
                            let mut reader =
                                MeteredReader::new(File::open(&entry.disk_path)?, control.clone());
                            copy_buffered(&mut reader, &mut builder, buf)?;
                        }
                        builder.finish().map_err(map_zip_err)
                    },
                )
                .collect::<Result<Vec<PreparedZipFile>, ArchiveError>>()
        })?;
        for prep in prepared {
            control.check()?;
            writer.add_prepared_file(prep).map_err(map_zip_err)?;
            control.inc_files(1);
        }
        batch.clear();
        *batch_bytes = 0;
        Ok(())
    };

    // Emit directory entries first so directory boundaries do not break parallel file batches.
    for entry in sources.iter().filter(|e| e.dir) {
        control.check()?;
        let mut dir_opts = SimpleFileOptions::default();
        if let Some(dt) = system_time_to_zip(entry.mtime) {
            dir_opts = dir_opts.last_modified_time(dt);
        }
        writer
            .add_directory(&entry.archive_path, dir_opts)
            .map_err(map_zip_err)?;
    }

    for entry in sources.iter().filter(|e| !e.dir) {
        control.check()?;
        if password.is_none() && threads > 1 && entry.size <= PARALLEL_FILE_CAP {
            if !batch.is_empty() && batch_bytes + entry.size > PARALLEL_BATCH_BYTES {
                flush_batch(&mut writer, &mut batch, &mut batch_bytes)?;
            }
            batch.push(entry);
            batch_bytes += entry.size;
            continue;
        }

        flush_batch(&mut writer, &mut batch, &mut batch_bytes)?;
        control.set_current(&entry.archive_path);
        let mut opts = file_opts;
        if let Some(dt) = system_time_to_zip(entry.mtime) {
            opts = opts.last_modified_time(dt);
        }
        writer
            .start_file(&entry.archive_path, opts)
            .map_err(map_zip_err)?;
        if entry.size > 0 {
            if seq_buf.is_empty() {
                seq_buf.resize(IO_BUF, 0);
            }
            let mut reader = MeteredReader::new(File::open(&entry.disk_path)?, control.clone());
            copy_buffered(&mut reader, &mut writer, &mut seq_buf)?;
        }
        control.inc_files(1);
    }

    flush_batch(&mut writer, &mut batch, &mut batch_bytes)?;
    writer.finish().map_err(map_zip_err)?;

    Ok(build_result(
        output.to_path_buf(),
        ArchiveFormat::Zip,
        control,
    ))
}

pub fn verify(
    archive_path: &Path,
    password: Option<&str>,
    budget: &ByteBudget,
    control: &JobControl,
) -> Result<VerifyResult, ArchiveError> {
    control.check()?;
    let archive = ZipArchive::new(BufReader::with_capacity(IO_BUF, File::open(archive_path)?))
        .map_err(map_zip_err)?;
    let mut file_indices: Vec<(usize, String, bool)> = Vec::new();
    let mut total_bytes = 0u64;
    for i in 0..archive.len() {
        control.check()?;
        let meta = archive.by_index_data(i).map_err(map_zip_err)?;
        if meta.is_symlink() {
            continue;
        }
        let raw_name = meta.name().map_err(map_zip_err)?.into_owned();
        let norm = normalize_entry_path(&raw_name)?;
        if !meta.is_dir() {
            if meta.encrypted() && password.is_none() {
                return Err(ArchiveError::PasswordRequired);
            }
            total_bytes = total_bytes.saturating_add(meta.size());
            file_indices.push((i, norm, meta.encrypted()));
        }
    }
    control.set_totals(file_indices.len() as u64, total_bytes);
    if file_indices.is_empty() {
        let snap = control.snapshot();
        return Ok(VerifyResult {
            archive: archive_path.to_path_buf(),
            format: ArchiveFormat::Zip,
            files: snap.files_done,
            bytes: snap.bytes_done,
            elapsed_ms: snap.active_elapsed.as_millis() as u64,
        });
    }

    let metadata = archive.metadata();
    drop(archive);

    let threads = default_threads(0);
    let pool = build_pool(threads)?;
    let pw_owned = password.map(str::to_owned);
    let chunk_size = (file_indices.len() / (threads.max(1) * 4)).clamp(1, 256);

    pool.install(|| {
        file_indices.par_chunks(chunk_size).try_for_each_init(
            || None::<(ZipArchive<BufReader<File>>, Vec<u8>)>,
            |state, chunk| -> Result<(), ArchiveError> {
                let (local, buf) = match state {
                    Some(pair) => pair,
                    None => {
                        let reader = BufReader::with_capacity(IO_BUF, File::open(archive_path)?);
                        // SAFETY: `reader` opens the exact same archive file from which
                        // `metadata` was just parsed.
                        let archive =
                            unsafe { ZipArchive::unsafe_new_with_metadata(reader, metadata.clone()) };
                        state.insert((archive, vec![0u8; IO_BUF]))
                    }
                };

                for (idx, norm, is_enc) in chunk {
                    control.check()?;
                    let mut entry = if *is_enc {
                        let pw = pw_owned.as_deref().ok_or(ArchiveError::PasswordRequired)?;
                        local
                            .by_index_decrypt(*idx, pw.as_bytes())
                            .map_err(map_zip_err)?
                    } else {
                        local.by_index(*idx).map_err(map_zip_err)?
                    };
                    control.set_current(norm);
                    let mut sink =
                        MeteredWriter::new(io::sink(), control.clone(), Some(budget.clone()));
                    loop {
                        let n = entry.read(buf)?;
                        if n == 0 {
                            break;
                        }
                        sink.write_all(&buf[..n])?;
                    }
                    control.inc_files(1);
                }
                Ok(())
            },
        )
    })?;

    let snap = control.snapshot();
    Ok(VerifyResult {
        archive: archive_path.to_path_buf(),
        format: ArchiveFormat::Zip,
        files: snap.files_done,
        bytes: snap.bytes_done,
        elapsed_ms: snap.active_elapsed.as_millis() as u64,
    })
}

pub fn preview(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<ArchivePreview, ArchiveError> {
    let wanted = normalize_entry_path(entry_path)?;
    let cap = max_bytes_for(&wanted);
    let mut archive = ZipArchive::new(BufReader::with_capacity(IO_BUF, File::open(archive_path)?))
        .map_err(map_zip_err)?;

    let idx = if let Some(i) = archive.index_for_name(&wanted) {
        Some(i)
    } else {
        let mut found = None;
        for i in 0..archive.len() {
            let meta = archive.by_index_data(i).map_err(map_zip_err)?;
            let raw = meta.name().map_err(map_zip_err)?;
            if normalize_entry_path(raw.as_ref()).is_ok_and(|n| n == wanted) {
                found = Some(i);
                break;
            }
        }
        found
    };
    let Some(i) = idx else {
        return Err(ArchiveError::EntryNotFound(entry_path.to_owned()));
    };

    let (is_dir, is_enc, total) = {
        let meta = archive.by_index_data(i).map_err(map_zip_err)?;
        (meta.is_dir(), meta.encrypted(), meta.size())
    };
    if is_dir {
        return Err(ArchiveError::InvalidInput(
            "Directories cannot be previewed.".into(),
        ));
    }
    let entry = if is_enc {
        let pw = password.ok_or(ArchiveError::PasswordRequired)?;
        archive
            .by_index_decrypt(i, pw.as_bytes())
            .map_err(map_zip_err)?
    } else {
        archive.by_index(i).map_err(map_zip_err)?
    };
    let mut buf = Vec::new();
    entry.take((cap + 1) as u64).read_to_end(&mut buf)?;
    Ok(classify_preview(&wanted, buf, total))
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

fn map_zip_err(err: ZipError) -> ArchiveError {
    match err {
        ZipError::InvalidPassword => ArchiveError::WrongPassword,
        ZipError::UnsupportedArchive(msg) if msg == ZipError::PASSWORD_REQUIRED => {
            ArchiveError::PasswordRequired
        }
        ZipError::UnsupportedArchive(msg) if msg.to_ascii_lowercase().contains("password") => {
            ArchiveError::PasswordRequired
        }
        ZipError::Io(io_err) => ArchiveError::from(io_err),
        ZipError::DecompressedSizeLimitExceeded { limit, .. } => {
            ArchiveError::SizeLimitExceeded { limit }
        }
        other => ArchiveError::Format(other.to_string()),
    }
}

fn zip_time_to_unix(dt: Option<DateTime>) -> Option<i64> {
    let dt = dt?;
    chrono::NaiveDate::from_ymd_opt(i32::from(dt.year()), u32::from(dt.month()), u32::from(dt.day()))?
        .and_hms_opt(u32::from(dt.hour()), u32::from(dt.minute()), u32::from(dt.second()))
        .map(|ndt| ndt.and_utc().timestamp())
}

fn compression_method_label(method: CompressionMethod) -> Cow<'static, str> {
    match method {
        CompressionMethod::Stored => Cow::Borrowed("Stored"),
        CompressionMethod::Deflated => Cow::Borrowed("Deflated"),
        CompressionMethod::Bzip2 => Cow::Borrowed("Bzip2"),
        CompressionMethod::Zstd => Cow::Borrowed("Zstd"),
        CompressionMethod::Lzma => Cow::Borrowed("Lzma"),
        CompressionMethod::Aes => Cow::Borrowed("Aes"),
        other => Cow::Owned(format!("{other:?}")),
    }
}

fn system_time_to_zip(mtime: Option<SystemTime>) -> Option<DateTime> {
    let dt: chrono::DateTime<chrono::Utc> = mtime?.into();
    DateTime::from_date_and_time(
        u16::try_from(dt.year()).ok()?,
        dt.month() as u8,
        dt.day() as u8,
        dt.hour() as u8,
        dt.minute() as u8,
        dt.second() as u8,
    )
    .ok()
}

fn build_pool(threads: usize) -> Result<rayon::ThreadPool, ArchiveError> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build()
        .map_err(|e| ArchiveError::Format(format!("Could not start archive worker pool: {e}")))
}
