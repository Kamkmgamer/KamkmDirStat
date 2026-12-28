//! Pure-Rust RAR codec backed by Apache-2.0 `rars` (supports RAR 1.3 through RAR 7,
//! streaming extraction without full-file buffering, and encrypted archives).

use super::control::{ByteBudget, JobControl, MeteredWriter};
use super::paths::{SafeDestRoot, matches_selection, normalize_entry_path};
use super::preview::{ArchivePreview, classify_preview, max_bytes_for};
use super::{
    ArchiveError, ArchiveFormat, ArchiveInfo, ArchiveItem, ArchiveResult, VerifyResult,
    build_result, clamped_buf_cap,
};
use rars::{
    ArchiveReadOptions, ArchiveReader, Error as RarError, ErrorKind, ExtractionDecision,
    ReadCancellation,
};
use std::fs::OpenOptions;
use std::io::{self, BufWriter, Read};
use std::path::Path;

const IO_BUF: usize = 256 * 1024;

pub fn inspect(path: &Path, password: Option<&str>) -> Result<ArchiveInfo, ArchiveError> {
    let opts = ArchiveReadOptions::with_optional_password(password.map(str::as_bytes));
    let archive = ArchiveReader::read_path_with_options(path, opts).map_err(map_rar_err)?;
    let mut items = Vec::new();

    for member in archive.members() {
        if member.meta.is_redirection {
            continue;
        }
        let raw_name = member.meta.name_lossy();
        let Ok(norm) = normalize_entry_path(&raw_name) else {
            continue;
        };
        if norm.is_empty() {
            continue;
        }
        let modified = member
            .times()
            .ok()
            .and_then(|t| t.modified)
            .or_else(|| member.meta.modification_time())
            .map(|ts| ts.unix_seconds());
        let packed = (!member.meta.is_directory && member.meta.packed_size > 0)
            .then_some(member.meta.packed_size);
        let method = if member.meta.is_stored {
            "RAR/Store"
        } else {
            "RAR"
        };
        items.push(ArchiveItem::new(
            &norm,
            member.meta.is_directory,
            member.meta.unpacked_size,
            packed,
            modified,
            member.meta.is_encrypted,
            Some(method.into()),
            member.crc32(),
        )?);
    }

    ArchiveInfo::from_items(path, ArchiveFormat::Rar, items)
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

    let cancel_token = ReadCancellation::from(control.cancel_flag());
    let mut read_opts = ArchiveReadOptions::with_optional_password(password.map(str::as_bytes))
        .with_threads(threads.max(1))
        .with_cancellation(&cancel_token);
    if let Some(limit) = budget.limit() {
        read_opts = read_opts.with_max_total_output_bytes(limit);
    }
    if !selected.is_empty() {
        read_opts = read_opts
            .with_solid_skip_budget(budget.limit().unwrap_or(super::DEFAULT_MAX_OUTPUT_BYTES));
    }
    let archive = ArchiveReader::read_path_with_options(archive_path, read_opts)
        .map_err(map_rar_err)?;

    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut last_selected_idx: Option<usize> = None;
    for (idx, m) in archive.members().enumerate() {
        if m.meta.is_redirection {
            continue;
        }
        if let Ok(norm) = normalize_entry_path(&m.meta.name_lossy())
            && !norm.is_empty()
            && matches_selection(&norm, selected)
        {
            last_selected_idx = Some(idx);
            if !m.meta.is_directory {
                total_files += 1;
                total_bytes = total_bytes.saturating_add(m.meta.unpacked_size);
            }
        }
    }
    control.set_totals(total_files, total_bytes);
    if !selected.is_empty() && last_selected_idx.is_none() {
        return Ok(build_result(
            dest_dir.to_path_buf(),
            ArchiveFormat::Rar,
            control,
        ));
    }

    let mut abort_err: Option<ArchiveError> = None;
    let mut member_idx = 0usize;
    let res = archive.extract_with_control(read_opts, |member| {
        let cur_idx = member_idx;
        member_idx += 1;
        if !selected.is_empty() && last_selected_idx.is_some_and(|last| cur_idx > last) {
            // Stop immediately once all selected members have been visited so solid RAR
            // streams do not decompress and discard the remainder of the archive to EOF.
            return Ok(ExtractionDecision::Stop);
        }
        if let Err(err) = control.check() {
            abort_err = Some(err);
            return Ok(ExtractionDecision::Stop);
        }
        if member.meta.is_redirection {
            return Ok(ExtractionDecision::Skip);
        }
        let raw_name = member.meta.name_lossy();
        let norm = match normalize_entry_path(&raw_name) {
            Ok(n) => n,
            Err(err) => {
                abort_err = Some(err);
                return Ok(ExtractionDecision::Stop);
            }
        };
        if norm.is_empty() || !matches_selection(&norm, selected) {
            return Ok(ExtractionDecision::Skip);
        }
        if member.meta.is_encrypted && password.is_none() {
            abort_err = Some(ArchiveError::PasswordRequired);
            return Ok(ExtractionDecision::Stop);
        }
        let target = match safe_root.resolve(&raw_name) {
            Ok(p) => p,
            Err(err) => {
                abort_err = Some(err);
                return Ok(ExtractionDecision::Stop);
            }
        };
        control.set_current(&norm);

        if member.meta.is_directory {
            if let Err(e) = safe_root.ensure_dir(&target) {
                abort_err = Some(e);
                return Ok(ExtractionDecision::Stop);
            }
            return Ok(ExtractionDecision::Skip);
        }

        if let Some(parent) = target.parent()
            && let Err(e) = safe_root.ensure_dir(parent)
        {
            abort_err = Some(e);
            return Ok(ExtractionDecision::Stop);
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
                return Ok(ExtractionDecision::Stop);
            }
            Err(e) => {
                abort_err = Some(ArchiveError::from(e));
                return Ok(ExtractionDecision::Stop);
            }
        };

        let cap = clamped_buf_cap(member.meta.unpacked_size, IO_BUF);
        let writer = FileCountingWriter::new(
            MeteredWriter::new(
                BufWriter::with_capacity(cap, file),
                control.clone(),
                Some(budget.clone()),
            ),
            control.clone(),
        );
        Ok(ExtractionDecision::Extract(Box::new(writer)))
    });

    if let Some(err) = abort_err {
        return Err(err);
    }
    res.map_err(map_rar_err)?;

    Ok(build_result(
        dest_dir.to_path_buf(),
        ArchiveFormat::Rar,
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
    let cancel_token = ReadCancellation::from(control.cancel_flag());
    let mut read_opts = ArchiveReadOptions::with_optional_password(password.map(str::as_bytes))
        .with_threads(threads.max(1))
        .with_cancellation(&cancel_token);
    if let Some(limit) = budget.limit() {
        read_opts = read_opts.with_max_total_output_bytes(limit);
    }
    let archive = ArchiveReader::read_path_with_options(archive_path, read_opts)
        .map_err(map_rar_err)?;

    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    for m in archive.members() {
        if !m.meta.is_directory && !m.meta.is_redirection {
            total_files += 1;
            total_bytes = total_bytes.saturating_add(m.meta.unpacked_size);
        }
    }
    control.set_totals(total_files, total_bytes);

    let mut abort_err: Option<ArchiveError> = None;
    let res = archive.extract_with_control(read_opts, |member| {
        if let Err(err) = control.check() {
            abort_err = Some(err);
            return Ok(ExtractionDecision::Stop);
        }
        if member.meta.is_redirection {
            return Ok(ExtractionDecision::Skip);
        }
        let raw_name = member.meta.name_lossy();
        let norm = match normalize_entry_path(&raw_name) {
            Ok(n) => n,
            Err(err) => {
                abort_err = Some(err);
                return Ok(ExtractionDecision::Stop);
            }
        };
        control.set_current(&norm);
        if member.meta.is_directory {
            return Ok(ExtractionDecision::Skip);
        }
        if member.meta.is_encrypted && password.is_none() {
            abort_err = Some(ArchiveError::PasswordRequired);
            return Ok(ExtractionDecision::Stop);
        }
        let writer = FileCountingWriter::new(
            MeteredWriter::new(io::sink(), control.clone(), Some(budget.clone())),
            control.clone(),
        );
        Ok(ExtractionDecision::Extract(Box::new(writer)))
    });

    if let Some(err) = abort_err {
        return Err(err);
    }
    res.map_err(map_rar_err)?;

    let snap = control.snapshot();
    Ok(VerifyResult {
        archive: archive_path.to_path_buf(),
        format: ArchiveFormat::Rar,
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
    let opts = ArchiveReadOptions::with_optional_password(password.map(str::as_bytes));
    let archive = ArchiveReader::read_path_with_options(archive_path, opts).map_err(map_rar_err)?;

    for (idx, member) in archive.members().enumerate() {
        if member.meta.is_redirection {
            continue;
        }
        let raw_name = member.meta.name_lossy();
        let Ok(norm) = normalize_entry_path(&raw_name) else {
            continue;
        };
        if norm != wanted {
            continue;
        }
        if member.meta.is_directory {
            return Err(ArchiveError::InvalidInput(
                "Directories cannot be previewed.".into(),
            ));
        }
        if member.meta.is_encrypted && password.is_none() {
            return Err(ArchiveError::PasswordRequired);
        }
        let total = member.meta.unpacked_size;
        let reader = archive.open_member(idx, opts).map_err(map_rar_err)?;
        let mut buf = Vec::new();
        if let Err(io_err) = reader.take((cap + 1) as u64).read_to_end(&mut buf) {
            if let Some(rar_err) = io_err.get_ref().and_then(|e| e.downcast_ref::<RarError>()) {
                return Err(map_rar_err(rar_err.clone()));
            }
            return Err(ArchiveError::from(io_err));
        }
        return Ok(classify_preview(&norm, buf, total));
    }

    Err(ArchiveError::EntryNotFound(entry_path.to_owned()))
}

struct FileCountingWriter<W: io::Write> {
    inner: MeteredWriter<W>,
    control: JobControl,
    counted: bool,
    failed: bool,
}

impl<W: io::Write> FileCountingWriter<W> {
    fn new(inner: MeteredWriter<W>, control: JobControl) -> Self {
        Self {
            inner,
            control,
            counted: false,
            failed: false,
        }
    }

    fn mark_done(&mut self) {
        if !self.counted && !self.failed && !self.control.is_cancelled() {
            self.counted = true;
            self.control.inc_files(1);
        }
    }
}

impl<W: io::Write> io::Write for FileCountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.write(buf) {
            Ok(n) => Ok(n),
            Err(err) => {
                self.failed = true;
                Err(err)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.inner.flush() {
            Ok(()) => {
                self.mark_done();
                Ok(())
            }
            Err(err) => {
                self.failed = true;
                Err(err)
            }
        }
    }
}

impl<W: io::Write> Drop for FileCountingWriter<W> {
    fn drop(&mut self) {
        self.mark_done();
    }
}

fn map_rar_err(err: RarError) -> ArchiveError {
    match err.kind() {
        ErrorKind::PasswordRequired => ArchiveError::PasswordRequired,
        ErrorKind::BadPassword => ArchiveError::WrongPassword,
        ErrorKind::Cancelled => ArchiveError::Cancelled,
        ErrorKind::UnsafePath => ArchiveError::UnsafePath {
            entry: String::new(),
            reason: err.to_string(),
        },
        ErrorKind::ResourceLimit => {
            if let Some(detail) = err.limit_detail() {
                ArchiveError::SizeLimitExceeded {
                    limit: detail.limit,
                }
            } else {
                ArchiveError::Format(err.to_string())
            }
        }
        ErrorKind::Io => {
            let mut cur: Option<&(dyn std::error::Error + 'static)> =
                std::error::Error::source(&err);
            while let Some(source) = cur {
                if let Some(io_err) = source.downcast_ref::<io::Error>() {
                    if io_err.kind() == io::ErrorKind::Interrupted {
                        return ArchiveError::Cancelled;
                    }
                    if let Some(limit) = super::control::extract_limit_error(io_err) {
                        return ArchiveError::SizeLimitExceeded { limit };
                    }
                }
                cur = source.source();
            }
            ArchiveError::Format(err.to_string())
        }
        _ => ArchiveError::Format(err.to_string()),
    }
}
