//! 7z codec backed by pure-Rust `sevenz-rust2` with multi-threaded solid-block LZMA2,
//! AES-256 encryption, targeted block decoding for preview/selective extraction, and
//! typed cancellation/limit reporting.

use super::control::{ByteBudget, JobControl, MeteredWriter};
use super::paths::{SafeDestRoot, collect_sources, matches_selection, normalize_entry_path};
use super::preview::{ArchivePreview, classify_preview, max_bytes_for};
use super::{
    ArchiveError, ArchiveFormat, ArchiveInfo, ArchiveItem, ArchiveResult, CompressionLevel,
    VerifyResult, build_result, clamped_buf_cap, copy_buffered, default_threads,
};
use rayon::prelude::*;
use sevenz_rust2::encoder_options::{AesEncoderOptions, Lzma2Options};
use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveReader, ArchiveWriter, BlockDecoder, EncoderConfiguration,
    EncoderMethod, EntryDecision, Error as SzError, NtTime, Password, SourceReader,
};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const IO_BUF: usize = 256 * 1024;
const SOLID_BLOCK_MAX_FILES: usize = 4096;
const SOLID_BLOCK_MAX_BYTES: u64 = 64 * 1024 * 1024;
const MT_MIN_BLOCK_BYTES: u64 = 2 * 1024 * 1024;
const UNIX_EPOCH_100NS: u64 = 134_774 * 86_400 * 10_000_000;

/// Lazy-opening, metered file reader for solid 7z blocks so a block of thousands of files
/// holds at most one OS file descriptor at a time while reporting live progress and cancel.
struct LazyMeteredFile {
    path: PathBuf,
    archive_path: String,
    size: u64,
    control: JobControl,
    reader: Option<BufReader<File>>,
    opened: bool,
    finished: bool,
}

impl LazyMeteredFile {
    fn new(path: PathBuf, archive_path: String, size: u64, control: JobControl) -> Self {
        Self {
            path,
            archive_path,
            size,
            control,
            reader: None,
            opened: false,
            finished: false,
        }
    }
}

impl Read for LazyMeteredFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.finished {
            return Ok(0);
        }
        self.control
            .check()
            .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "Operation cancelled"))?;
        if !self.opened {
            self.opened = true;
            self.control.set_current(&self.archive_path);
            let file = File::open(&self.path)?;
            let cap = clamped_buf_cap(self.size, IO_BUF.min(128 * 1024));
            self.reader = Some(BufReader::with_capacity(cap, file));
        }
        let n = match self.reader.as_mut() {
            Some(r) => r.read(buf)?,
            None => 0,
        };
        if n == 0 {
            self.reader = None; // Release OS handle immediately.
            self.finished = true;
            self.control.inc_files(1);
        } else {
            self.control.inc_bytes(n as u64);
        }
        Ok(n)
    }
}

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
    let mut file = BufReader::with_capacity(IO_BUF, File::open(archive_path)?);
    let archive =
        Archive::read(&mut file, &pw).map_err(|e| map_sz_err(e, password.is_some()))?;
    let thread_count = threads.clamp(1, 256) as u32;

    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut needed_blocks: BTreeMap<usize, usize> = BTreeMap::new();
    let mut empty_selected: Vec<usize> = Vec::new();
    for (idx, f) in archive.files.iter().enumerate() {
        if f.is_anti_item() || f.name().is_empty() {
            continue;
        }
        if let Ok(norm) = normalize_entry_path(f.name())
            && !norm.is_empty()
            && matches_selection(&norm, selected)
        {
            if !f.is_directory() {
                total_files += 1;
                total_bytes = total_bytes.saturating_add(f.size);
            }
            if !selected.is_empty() {
                match archive.stream_map.file_block_index[idx] {
                    Some(bi) => *needed_blocks.entry(bi).or_insert(0) += 1,
                    None => empty_selected.push(idx),
                }
            }
        }
    }
    control.set_totals(total_files, total_bytes);

    let failed = AtomicBool::new(false);
    let extract_one = |entry: &ArchiveEntry,
                       r: &mut dyn Read,
                       buf: &mut [u8],
                       remaining_in_block: Option<&mut usize>,
                       abort_err: &mut Option<ArchiveError>|
     -> Result<EntryDecision, SzError> {
        if failed.load(Ordering::Relaxed) {
            return Ok(EntryDecision::Stop);
        }
        if let Err(err) = control.check() {
            *abort_err = Some(err);
            return Ok(EntryDecision::Stop);
        }
        if entry.is_anti_item() || entry.name().is_empty() {
            return Ok(EntryDecision::Continue);
        }
        let raw_name = entry.name().to_owned();
        let norm = match normalize_entry_path(&raw_name) {
            Ok(n) => n,
            Err(err) => {
                *abort_err = Some(err);
                return Ok(EntryDecision::Stop);
            }
        };
        if norm.is_empty() || !matches_selection(&norm, selected) {
            if !entry.is_directory()
                && let Err(e) = drain_cancellable(r, buf, control)
            {
                *abort_err = Some(e);
                return Ok(EntryDecision::Stop);
            }
            return Ok(EntryDecision::Continue);
        }

        let target = match safe_root.resolve(&raw_name) {
            Ok(p) => p,
            Err(err) => {
                *abort_err = Some(err);
                return Ok(EntryDecision::Stop);
            }
        };
        control.set_current(&norm);

        if entry.is_directory() {
            if let Err(e) = safe_root.ensure_dir(&target) {
                *abort_err = Some(e);
                return Ok(EntryDecision::Stop);
            }
        } else {
            if let Some(parent) = target.parent()
                && let Err(e) = safe_root.ensure_dir(parent)
            {
                *abort_err = Some(e);
                return Ok(EntryDecision::Stop);
            }
            let mut opts = OpenOptions::new();
            opts.write(true);
            if overwrite {
                opts.create(true).truncate(true);
            } else {
                opts.create_new(true);
            }
            let out_file = match opts.open(&target) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    *abort_err = Some(ArchiveError::AlreadyExists(target.display().to_string()));
                    return Ok(EntryDecision::Stop);
                }
                Err(e) => {
                    *abort_err = Some(ArchiveError::from(e));
                    return Ok(EntryDecision::Stop);
                }
            };
            let mut writer = MeteredWriter::new(out_file, control.clone(), Some(budget.clone()));
            if let Err(e) = copy_buffered(r, &mut writer, buf).and_then(|_| writer.flush()) {
                *abort_err = Some(ArchiveError::from(e));
                return Ok(EntryDecision::Stop);
            }
            control.inc_files(1);
        }

        if let Some(rem) = remaining_in_block {
            *rem = rem.saturating_sub(1);
            if *rem == 0 {
                // Every selected entry in this block has been extracted: skip trailing data.
                return Ok(EntryDecision::SkipBlock);
            }
        }
        Ok(EntryDecision::Continue)
    };

    let mut abort_err: Option<ArchiveError> = None;
    if !selected.is_empty() {
        let mut buf = vec![0u8; IO_BUF];
        // Selective extraction: decode ONLY blocks that actually contain a selected entry,
        // and abandon each block as soon as its last selected entry is written.
        for (block_index, mut remaining) in needed_blocks {
            if abort_err.is_some() {
                break;
            }
            let decoder = BlockDecoder::new(thread_count, block_index, &archive, &pw, &mut file);
            let res = decoder.for_each_entries(&mut |entry, r| {
                match extract_one(entry, r, &mut buf, Some(&mut remaining), &mut abort_err)? {
                    EntryDecision::Continue => Ok(true),
                    EntryDecision::SkipBlock | EntryDecision::Stop => Ok(false),
                }
            });
            if let Some(err) = abort_err.take() {
                return Err(err);
            }
            res.map_err(|e| map_sz_err(e, password.is_some()))?;
        }
        for idx in empty_selected {
            let entry = &archive.files[idx];
            let mut empty: &[u8] = &[];
            let _ = extract_one(entry, &mut empty, &mut buf, None, &mut abort_err)
                .map_err(|e| map_sz_err(e, password.is_some()))?;
            if let Some(err) = abort_err.take() {
                return Err(err);
            }
        }
    } else if archive.blocks.len() > 1 && threads > 1 {
        // Extract streamless/empty entries and directories that do not belong to any block first.
        let mut empty_buf = [0u8; 64];
        for (idx, entry) in archive.files.iter().enumerate() {
            if archive.stream_map.file_block_index[idx].is_some() {
                continue;
            }
            let mut empty: &[u8] = &[];
            let _ = extract_one(entry, &mut empty, &mut empty_buf, None, &mut abort_err)
                .map_err(|e| map_sz_err(e, password.is_some()))?;
            if let Some(err) = abort_err.take() {
                return Err(err);
            }
        }
        drop(file);

        let block_count = archive.blocks.len();
        let pool = build_pool(threads.min(block_count))?;
        let has_pw = password.is_some();
        pool.install(|| {
            (0..block_count).into_par_iter().try_for_each_init(
                || None::<(BufReader<File>, Vec<u8>)>,
                |state, block_idx| -> Result<(), ArchiveError> {
                    if failed.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    control.check()?;
                    let (reader, buf) = match state {
                        Some(pair) => pair,
                        None => state.insert((
                            BufReader::with_capacity(IO_BUF, File::open(archive_path)?),
                            vec![0u8; IO_BUF],
                        )),
                    };
                    let mut local_abort: Option<ArchiveError> = None;
                    let decoder = BlockDecoder::new(1, block_idx, &archive, &pw, reader);
                    let res = decoder.for_each_entries(&mut |entry, r| {
                        match extract_one(entry, r, buf, None, &mut local_abort)? {
                            EntryDecision::Continue => Ok(true),
                            EntryDecision::SkipBlock | EntryDecision::Stop => Ok(false),
                        }
                    });
                    if let Some(err) = local_abort {
                        failed.store(true, Ordering::Relaxed);
                        return Err(err);
                    }
                    if let Err(err) = res {
                        failed.store(true, Ordering::Relaxed);
                        return Err(map_sz_err(err, has_pw));
                    }
                    Ok(())
                },
            )
        })?;
    } else {
        let mut buf = vec![0u8; IO_BUF];
        let mut reader = ArchiveReader::from_archive(archive, file, pw);
        reader.set_thread_count(thread_count);
        let res = reader.for_each_entries_with_decision(|entry, r| {
            extract_one(entry, r, &mut buf, None, &mut abort_err)
        });
        if let Some(err) = abort_err {
            return Err(err);
        }
        res.map_err(|e| map_sz_err(e, password.is_some()))?;
    }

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

fn configure_methods(
    writer: &mut ArchiveWriter<BufWriter<File>>,
    level: CompressionLevel,
    password: Option<&str>,
    threads: usize,
    block_bytes: u64,
    control: &JobControl,
) {
    let codec_cfg: EncoderConfiguration = match level {
        CompressionLevel::Store => EncoderConfiguration::new(EncoderMethod::COPY),
        _ => {
            let max_chunk = match level {
                CompressionLevel::Fast => 16 * 1024 * 1024,
                CompressionLevel::Normal => 32 * 1024 * 1024,
                CompressionLevel::Maximum => 64 * 1024 * 1024,
                CompressionLevel::Store => 0,
            };
            let mut lzma2 = if threads > 1 && block_bytes >= MT_MIN_BLOCK_BYTES {
                let effective_threads = (threads.min(64) as u64)
                    .min((block_bytes / (1024 * 1024)).max(1)) as u32;
                let chunk_size = (block_bytes / u64::from(effective_threads.max(1)))
                    .clamp(4 * 1024 * 1024, max_chunk);
                Lzma2Options::from_level_mt(level.lzma2_level(), effective_threads, chunk_size)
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
    // Set initial methods so headers are encrypted even when the archive has only empty entries.
    configure_methods(&mut writer, level, password, threads, 0, control);

    let mut block_entries: Vec<ArchiveEntry> = Vec::new();
    let mut block_readers: Vec<SourceReader<LazyMeteredFile>> = Vec::new();
    let mut block_bytes: u64 = 0;

    let flush_solid_block = |writer: &mut ArchiveWriter<BufWriter<File>>,
                             entries: &mut Vec<ArchiveEntry>,
                             readers: &mut Vec<SourceReader<LazyMeteredFile>>,
                             bytes: &mut u64|
     -> Result<(), ArchiveError> {
        if entries.is_empty() {
            return Ok(());
        }
        control.check()?;
        configure_methods(writer, level, password, threads, *bytes, control);
        let batch_entries = std::mem::take(entries);
        let batch_readers = std::mem::take(readers);
        *bytes = 0;
        writer
            .push_archive_entries(batch_entries, batch_readers)
            .map_err(|e| {
                if control.is_cancelled() {
                    ArchiveError::Cancelled
                } else {
                    map_sz_err(e, false)
                }
            })?;
        Ok(())
    };

    for item in sources {
        control.check()?;
        let entry = archive_entry_from_source(item);
        if item.dir || item.size == 0 {
            control.set_current(&item.archive_path);
            writer
                .push_archive_entry::<File>(entry, None)
                .map_err(|e| map_sz_err(e, false))?;
            if !item.dir {
                control.inc_files(1);
            }
            continue;
        }

        if !block_entries.is_empty()
            && (block_entries.len() >= SOLID_BLOCK_MAX_FILES
                || block_bytes.saturating_add(item.size) > SOLID_BLOCK_MAX_BYTES)
        {
            flush_solid_block(
                &mut writer,
                &mut block_entries,
                &mut block_readers,
                &mut block_bytes,
            )?;
        }

        block_entries.push(entry);
        block_readers.push(SourceReader::new(LazyMeteredFile::new(
            item.disk_path.clone(),
            item.archive_path.clone(),
            item.size,
            control.clone(),
        )));
        block_bytes = block_bytes.saturating_add(item.size);
    }

    flush_solid_block(
        &mut writer,
        &mut block_entries,
        &mut block_readers,
        &mut block_bytes,
    )?;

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
    let mut file = BufReader::with_capacity(IO_BUF, File::open(archive_path)?);
    let archive =
        Archive::read(&mut file, &pw).map_err(|e| map_sz_err(e, password.is_some()))?;

    let total_files = archive
        .files
        .iter()
        .filter(|f| !f.is_directory() && !f.is_anti_item())
        .count() as u64;
    let total_bytes: u64 = archive.files.iter().map(|f| f.size).sum();
    control.set_totals(total_files, total_bytes);

    let tested = AtomicU64::new(0);
    let bytes = AtomicU64::new(0);
    let failed = AtomicBool::new(false);

    let verify_one = |entry: &ArchiveEntry,
                      r: &mut dyn Read,
                      buf: &mut [u8],
                      abort_err: &mut Option<ArchiveError>|
     -> Result<EntryDecision, SzError> {
        if failed.load(Ordering::Relaxed) {
            return Ok(EntryDecision::Stop);
        }
        if let Err(err) = control.check() {
            *abort_err = Some(err);
            return Ok(EntryDecision::Stop);
        }
        if entry.is_anti_item() || entry.name().is_empty() {
            return Ok(EntryDecision::Continue);
        }
        if let Err(err) = normalize_entry_path(entry.name()) {
            *abort_err = Some(err);
            return Ok(EntryDecision::Stop);
        }
        control.set_current(entry.name());
        if !entry.is_directory() {
            let mut sink = MeteredWriter::new(io::sink(), control.clone(), Some(budget.clone()));
            match copy_buffered(r, &mut sink, buf) {
                Ok(n) => {
                    bytes.fetch_add(n, Ordering::Relaxed);
                    tested.fetch_add(1, Ordering::Relaxed);
                    control.inc_files(1);
                }
                Err(e) => {
                    *abort_err = Some(ArchiveError::from(e));
                    return Ok(EntryDecision::Stop);
                }
            }
        }
        Ok(EntryDecision::Continue)
    };

    if archive.blocks.len() > 1 && threads > 1 {
        let mut empty_buf = [0u8; 64];
        let mut abort_err: Option<ArchiveError> = None;
        for (idx, entry) in archive.files.iter().enumerate() {
            if archive.stream_map.file_block_index[idx].is_some() {
                continue;
            }
            let mut empty: &[u8] = &[];
            let _ = verify_one(entry, &mut empty, &mut empty_buf, &mut abort_err)
                .map_err(|e| map_sz_err(e, password.is_some()))?;
            if let Some(err) = abort_err.take() {
                return Err(err);
            }
        }
        drop(file);

        let block_count = archive.blocks.len();
        let pool = build_pool(threads.min(block_count))?;
        let has_pw = password.is_some();
        pool.install(|| {
            (0..block_count).into_par_iter().try_for_each_init(
                || None::<(BufReader<File>, Vec<u8>)>,
                |state, block_idx| -> Result<(), ArchiveError> {
                    if failed.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    control.check()?;
                    let (reader, buf) = match state {
                        Some(pair) => pair,
                        None => state.insert((
                            BufReader::with_capacity(IO_BUF, File::open(archive_path)?),
                            vec![0u8; IO_BUF],
                        )),
                    };
                    let mut local_abort: Option<ArchiveError> = None;
                    let decoder = BlockDecoder::new(1, block_idx, &archive, &pw, reader);
                    let res = decoder.for_each_entries(&mut |entry, r| {
                        match verify_one(entry, r, buf, &mut local_abort)? {
                            EntryDecision::Continue => Ok(true),
                            EntryDecision::SkipBlock | EntryDecision::Stop => Ok(false),
                        }
                    });
                    if let Some(err) = local_abort {
                        failed.store(true, Ordering::Relaxed);
                        return Err(err);
                    }
                    if let Err(err) = res {
                        failed.store(true, Ordering::Relaxed);
                        return Err(map_sz_err(err, has_pw));
                    }
                    Ok(())
                },
            )
        })?;
    } else {
        let mut buf = vec![0u8; IO_BUF];
        let mut abort_err: Option<ArchiveError> = None;
        let mut reader = ArchiveReader::from_archive(archive, file, pw);
        reader.set_thread_count(threads.clamp(1, 256) as u32);
        let res = reader.for_each_entries_with_decision(|entry, r| {
            verify_one(entry, r, &mut buf, &mut abort_err)
        });
        if let Some(err) = abort_err {
            return Err(err);
        }
        res.map_err(|e| map_sz_err(e, password.is_some()))?;
    }

    Ok(VerifyResult {
        archive: archive_path.to_path_buf(),
        format: ArchiveFormat::SevenZ,
        files: tested.load(Ordering::Relaxed),
        bytes: bytes.load(Ordering::Relaxed),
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
    let mut file = BufReader::with_capacity(IO_BUF, File::open(archive_path)?);
    let archive =
        Archive::read(&mut file, &pw).map_err(|e| map_sz_err(e, password.is_some()))?;

    let target_idx = archive
        .files
        .iter()
        .position(|f| {
            !f.is_anti_item()
                && !f.name().is_empty()
                && normalize_entry_path(f.name()).is_ok_and(|n| n == wanted)
        })
        .ok_or_else(|| ArchiveError::EntryNotFound(entry_path.to_owned()))?;

    let target = &archive.files[target_idx];
    if target.is_directory() {
        return Err(ArchiveError::InvalidInput(
            "Directories cannot be previewed.".into(),
        ));
    }
    if !target.has_stream || target.size == 0 {
        return Ok(classify_preview(&wanted, Vec::new(), 0));
    }
    let Some(block_index) = archive.stream_map.file_block_index[target_idx] else {
        return Ok(classify_preview(&wanted, Vec::new(), 0));
    };

    // Decode ONLY the single compression block containing the target entry, and stop as
    // soon as `cap + 1` bytes of the target entry have been read.
    let mut found: Option<ArchivePreview> = None;
    let decoder = BlockDecoder::new(
        default_threads(0) as u32,
        block_index,
        &archive,
        &pw,
        &mut file,
    );
    decoder
        .for_each_entries(&mut |entry, r| {
            if let Ok(norm) = normalize_entry_path(entry.name())
                && norm == wanted
            {
                let mut buf = Vec::new();
                r.take((cap + 1) as u64).read_to_end(&mut buf)?;
                found = Some(classify_preview(&norm, buf, entry.size));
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

fn archive_entry_from_source(item: &super::paths::SourceEntry) -> ArchiveEntry {
    let mut entry = if item.dir {
        ArchiveEntry::new_directory(&item.archive_path)
    } else {
        ArchiveEntry::new_file(&item.archive_path)
    };
    entry.has_stream = !item.dir && item.size > 0;
    if let Some(mtime) = item.mtime
        && let Ok(date) = NtTime::try_from(mtime)
    {
        entry.last_modified_date = date;
        entry.has_last_modified_date = u64::from(date) > 0;
    }
    entry
}

fn drain_cancellable(
    reader: &mut dyn Read,
    buf: &mut [u8],
    control: &JobControl,
) -> Result<(), ArchiveError> {
    loop {
        control.check()?;
        let n = reader.read(buf)?;
        if n == 0 {
            return Ok(());
        }
    }
}

fn build_pool(threads: usize) -> Result<rayon::ThreadPool, ArchiveError> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build()
        .map_err(|e| ArchiveError::Format(format!("Could not start archive worker pool: {e}")))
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
