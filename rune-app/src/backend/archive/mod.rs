//! Multi-format archive inspection, extraction, creation, integrity testing, and preview.
//!
//! Supported formats:
//! - Browse, preview, verify, and extract: `.zip`, `.7z`, `.rar`, `.tar`, `.tar.gz`/`.tgz`,
//!   `.tar.zst`/`.tzst`, `.gz`, `.zst`
//! - Create: `.zip`, `.7z`, `.tar`, `.tar.gz`, `.tar.zst`, `.gz`, `.zst`
//! - AES-256 encryption: `.zip` and `.7z` (create & extract), plus encrypted `.rar` extraction.

pub mod control;
pub mod detect;
pub mod paths;
pub mod preview;

mod rar_codec;
mod sevenz_codec;
mod tar_codec;
mod zip_codec;

pub use control::{ByteBudget, JobControl, JobMode, JobSnapshot};
pub use detect::{archive_stem, detect_by_extension, detect_format, is_archive_path};
pub use paths::normalize_entry_path;
pub use preview::{ArchivePreview, MAX_TEXT_BYTES};

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Default safety cap for total extracted bytes in a single extraction/test operation (128 GiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 128 * 1024 * 1024 * 1024;

/// Supported archive and single-stream compressed formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
    Tar,
    TarGz,
    TarZst,
    Gz,
    Zst,
}

impl ArchiveFormat {
    /// Formats supported for creating new archives in the UI.
    pub const CREATABLE: [Self; 7] = [
        Self::Zip,
        Self::SevenZ,
        Self::TarZst,
        Self::TarGz,
        Self::Tar,
        Self::Zst,
        Self::Gz,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Zip => "ZIP",
            Self::SevenZ => "7Z",
            Self::Rar => "RAR",
            Self::Tar => "TAR",
            Self::TarGz => "TAR.GZ",
            Self::TarZst => "TAR.ZST",
            Self::Gz => "GZ",
            Self::Zst => "ZST",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Rar => "rar",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
            Self::Gz => "gz",
            Self::Zst => "zst",
        }
    }

    pub const fn supports_create(self) -> bool {
        !matches!(self, Self::Rar)
    }

    pub const fn supports_encryption(self) -> bool {
        matches!(self, Self::Zip | Self::SevenZ)
    }

    #[allow(dead_code)]
    pub const fn is_single_stream(self) -> bool {
        matches!(self, Self::Gz | Self::Zst)
    }
}

/// Compression presets mapped cleanly to each codec's native scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, serde::Serialize, serde::Deserialize)]
pub enum CompressionLevel {
    Store,
    Fast,
    #[default]
    Normal,
    Maximum,
}

impl CompressionLevel {
    pub const ALL: [Self; 4] = [Self::Store, Self::Fast, Self::Normal, Self::Maximum];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Store => "Store",
            Self::Fast => "Fast",
            Self::Normal => "Normal",
            Self::Maximum => "Maximum",
        }
    }

    pub const fn deflate_level(self) -> u32 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Normal => 6,
            Self::Maximum => 9,
        }
    }

    pub const fn zip_level(self) -> i64 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Normal => 6,
            Self::Maximum => 9,
        }
    }

    pub const fn zstd_level(self) -> i32 {
        match self {
            Self::Store => 1,
            Self::Fast => 3,
            Self::Normal => 7,
            Self::Maximum => 19,
        }
    }

    pub const fn lzma2_level(self) -> u32 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Normal => 5,
            Self::Maximum => 9,
        }
    }
}

/// Where an extraction writes its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractDestination {
    /// Directly into the archive's containing folder.
    Here,
    /// Into a subfolder named after the archive's stem beside the archive.
    Subfolder,
    /// Into an explicit caller-selected folder.
    Directory(PathBuf),
}

/// Metadata for one normalized entry inside an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveItem {
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub packed_size: Option<u64>,
    pub modified: Option<i64>,
    pub encrypted: bool,
    pub method: Option<Cow<'static, str>>,
    pub crc32: Option<u32>,
}

impl ArchiveItem {
    pub fn new(
        raw_path: &str,
        dir: bool,
        size: u64,
        packed_size: Option<u64>,
        modified: Option<i64>,
        encrypted: bool,
        method: Option<Cow<'static, str>>,
        crc32: Option<u32>,
    ) -> Result<Self, ArchiveError> {
        let path = normalize_entry_path(raw_path)?;
        Ok(Self {
            path,
            dir,
            size,
            packed_size,
            modified,
            encrypted,
            method,
            crc32,
        })
    }

    #[allow(dead_code)]
    pub fn name(&self) -> &str {
        match self.path.rsplit_once('/') {
            Some((_, n)) => n,
            None => self.path.as_str(),
        }
    }

    #[allow(dead_code)]
    pub fn parent(&self) -> &str {
        match self.path.rsplit_once('/') {
            Some((p, _)) => p,
            None => "",
        }
    }

    /// Compression savings percentage (`0.0..=100.0`) when packed size is known.
    #[allow(dead_code)]
    pub fn savings_pct(&self) -> Option<f64> {
        if self.dir {
            return None;
        }
        let packed = self.packed_size?;
        if self.size == 0 {
            return Some(0.0);
        }
        let pct = (1.0 - packed as f64 / self.size as f64) * 100.0;
        Some((pct * 10.0).round() / 10.0)
    }
}

/// Direct child shown when browsing a virtual folder inside an archive.
#[derive(Debug, Clone)]
pub struct ArchiveFolderEntry {
    pub name: Box<str>,
    pub full_path: Arc<str>,
    pub dir: bool,
    pub size: u64,
    pub packed_size: Option<u64>,
    pub modified: Option<i64>,
    pub encrypted: bool,
    pub method: Option<Cow<'static, str>>,
    pub child_files: usize,
}

impl ArchiveFolderEntry {
    pub fn savings_pct(&self) -> Option<f64> {
        let packed = self.packed_size?;
        if self.size == 0 {
            return None;
        }
        let pct = (1.0 - packed as f64 / self.size as f64) * 100.0;
        Some((pct * 10.0).round() / 10.0)
    }
}

/// Complete archive listing returned by [`inspect`].
#[derive(Debug, Clone)]
pub struct ArchiveInfo {
    pub path: PathBuf,
    pub format: ArchiveFormat,
    pub file_size: u64,
    pub total_size: u64,
    pub total_packed: u64,
    pub files: usize,
    pub folders: usize,
    pub encrypted: bool,
    folder_index: Arc<std::collections::HashMap<String, Arc<[ArchiveFolderEntry]>>>,
}

impl ArchiveInfo {
    pub(crate) fn from_items(
        path: &Path,
        format: ArchiveFormat,
        items: Vec<ArchiveItem>,
    ) -> Result<Self, ArchiveError> {
        let file_size = std::fs::metadata(path)?.len();
        let mut total_size = 0u64;
        let mut total_packed = 0u64;
        let mut files = 0usize;
        let mut folders = 0usize;
        let mut encrypted = false;
        for item in &items {
            if item.dir {
                folders += 1;
            } else {
                files += 1;
                total_size = total_size.saturating_add(item.size);
                total_packed = total_packed.saturating_add(item.packed_size.unwrap_or(0));
            }
            encrypted |= item.encrypted;
        }
        if total_packed == 0 && files > 0 {
            total_packed = file_size;
        }
        let folder_index = Arc::new(Self::build_folder_index(&items));
        Ok(Self {
            path: path.to_path_buf(),
            format,
            file_size,
            total_size,
            total_packed,
            files,
            folders,
            encrypted,
            folder_index,
        })
    }

    /// Pre-indexes every virtual folder's direct children once during background inspection
    /// so UI folder navigation (`children_at`) is O(1) via `Arc` cloning instead of deep-cloning.
    fn build_folder_index(
        items: &[ArchiveItem],
    ) -> std::collections::HashMap<String, Arc<[ArchiveFolderEntry]>> {
        use std::collections::HashMap;

        struct Bucket {
            folders: BTreeMap<String, ArchiveFolderEntry>,
            files: Vec<ArchiveFolderEntry>,
        }

        let mut map: HashMap<String, Bucket> = HashMap::new();
        map.insert(
            String::new(),
            Bucket {
                folders: BTreeMap::new(),
                files: Vec::new(),
            },
        );

        for item in items {
            if item.path.is_empty() {
                continue;
            }
            let bytes = item.path.as_bytes();
            let mut prefix_end = 0usize;
            loop {
                let prefix = &item.path[..prefix_end];
                let rel_start = if prefix_end == 0 { 0 } else { prefix_end + 1 };
                let rel = &item.path[rel_start..];
                if rel.is_empty() {
                    break;
                }
                let next_slash = bytes[rel_start..].iter().position(|&b| b == b'/');
                let bucket = match map.get_mut(prefix) {
                    Some(b) => b,
                    None => map.entry(prefix.to_owned()).or_insert_with(|| Bucket {
                        folders: BTreeMap::new(),
                        files: Vec::new(),
                    }),
                };
                if let Some(off) = next_slash {
                    let head_end = rel_start + off;
                    let head = &item.path[rel_start..head_end];
                    let slot = match bucket.folders.get_mut(head) {
                        Some(s) => s,
                        None => bucket.folders.entry(head.to_owned()).or_insert_with(|| {
                            ArchiveFolderEntry {
                                name: head.into(),
                                full_path: Arc::from(&item.path[..head_end]),
                                dir: true,
                                size: 0,
                                packed_size: None,
                                modified: item.modified,
                                encrypted: false,
                                method: None,
                                child_files: 0,
                            }
                        }),
                    };
                    if !item.dir {
                        slot.size = slot.size.saturating_add(item.size);
                        slot.child_files += 1;
                        if let Some(p) = item.packed_size {
                            slot.packed_size =
                                Some(slot.packed_size.unwrap_or(0).saturating_add(p));
                        }
                        slot.encrypted |= item.encrypted;
                    }
                    if let Some(m) = item.modified {
                        slot.modified = Some(slot.modified.map_or(m, |cur| cur.max(m)));
                    }
                    prefix_end = head_end;
                } else if item.dir {
                    let slot = match bucket.folders.get_mut(rel) {
                        Some(s) => s,
                        None => bucket.folders.entry(rel.to_owned()).or_insert_with(|| {
                            ArchiveFolderEntry {
                                name: rel.into(),
                                full_path: Arc::from(item.path.as_str()),
                                dir: true,
                                size: 0,
                                packed_size: None,
                                modified: item.modified,
                                encrypted: item.encrypted,
                                method: item.method.clone(),
                                child_files: 0,
                            }
                        }),
                    };
                    if slot.modified.is_none() {
                        slot.modified = item.modified;
                    }
                    break;
                } else {
                    bucket.files.push(ArchiveFolderEntry {
                        name: rel.into(),
                        full_path: Arc::from(item.path.as_str()),
                        dir: false,
                        size: item.size,
                        packed_size: item.packed_size,
                        modified: item.modified,
                        encrypted: item.encrypted,
                        method: item.method.clone(),
                        child_files: 0,
                    });
                    break;
                }
            }
        }

        map.into_iter()
            .map(|(prefix, bucket)| {
                let mut out: Vec<ArchiveFolderEntry> =
                    Vec::with_capacity(bucket.folders.len() + bucket.files.len());
                out.extend(bucket.folders.into_values());
                out.extend(bucket.files);
                (prefix, Arc::from(out))
            })
            .collect()
    }

    /// Return the direct children at virtual folder `dir_prefix` ("" for root, "a/b" for subfolder)
    /// as an O(1) shared slice without deep-cloning.
    pub fn children_at(&self, dir_prefix: &str) -> Arc<[ArchiveFolderEntry]> {
        let prefix = dir_prefix.trim_matches('/');
        self.folder_index
            .get(prefix)
            .cloned()
            .unwrap_or_else(|| Arc::from([]))
    }

    /// Converts this archive's entry listing into a finalized [`crate::backend::tree::ScanTree`]
    /// so the user can inspect what consumes space inside the archive using the Storage treemap.
    pub fn to_scan_tree(&self) -> crate::backend::tree::ScanTree {
        use crate::backend::tree::ScanTree;

        let root_name = self
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Archive");
        let mut tree = ScanTree::new_root(root_name.to_owned(), root_name.to_owned(), false);
        let approx_nodes = self.files.saturating_add(self.folders);
        tree.reserve(approx_nodes, approx_nodes.saturating_mul(16));

        let mut stack: Vec<(&str, usize)> = vec![("", tree.root)];
        while let Some((prefix, parent_id)) = stack.pop() {
            let Some(children) = self.folder_index.get(prefix) else {
                continue;
            };
            for entry in children.iter() {
                if entry.dir {
                    let id = tree.add_node_str(parent_id, &entry.name, "", 0, true, false);
                    stack.push((&entry.full_path, id));
                } else {
                    tree.add_node_str(parent_id, &entry.name, "", entry.size, false, false);
                }
            }
        }

        tree.finalize();
        tree.source_note = format!(
            "{} archive · {} packed ({} files)",
            self.format.label(),
            crate::format::format_bytes(self.total_packed),
            crate::format::format_count(self.files)
        );
        tree
    }
}

/// Parameters for creating an archive.
#[derive(Debug, Clone)]
pub struct CreateSpec {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub format: ArchiveFormat,
    pub level: CompressionLevel,
    pub password: Option<String>,
    pub threads: usize,
}

/// Parameters for extracting an archive.
#[derive(Debug, Clone)]
pub struct ExtractSpec {
    pub archive: PathBuf,
    pub destination: ExtractDestination,
    pub password: Option<String>,
    /// Empty means extract every entry; otherwise normalized paths or folder prefixes.
    pub entries: Vec<String>,
    pub overwrite: bool,
    pub threads: usize,
    /// Safety limit on total extracted bytes (`None` uses [`DEFAULT_MAX_OUTPUT_BYTES`], `Some(0)` disables).
    pub max_output_bytes: Option<u64>,
}

/// Summary returned after creating or extracting an archive.
#[derive(Debug, Clone)]
pub struct ArchiveResult {
    pub output: PathBuf,
    #[allow(dead_code)]
    pub format: ArchiveFormat,
    pub files: u64,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub speed_bytes_per_sec: f64,
}

/// Summary returned after verifying archive integrity.
#[derive(Debug, Clone)]
pub struct VerifyResult {
    #[allow(dead_code)]
    pub archive: PathBuf,
    #[allow(dead_code)]
    pub format: ArchiveFormat,
    pub files: u64,
    pub bytes: u64,
    pub elapsed_ms: u64,
}

/// Errors produced by archive operations.
#[derive(Debug)]
pub enum ArchiveError {
    Io(io::Error),
    UnsupportedFormat(String),
    UnsafePath { entry: String, reason: String },
    PasswordRequired,
    WrongPassword,
    AlreadyExists(String),
    EntryNotFound(String),
    SizeLimitExceeded { limit: u64 },
    InvalidInput(String),
    Cancelled,
    Format(String),
}

impl ArchiveError {
    pub fn is_password_error(&self) -> bool {
        matches!(self, Self::PasswordRequired | Self::WrongPassword)
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::UnsupportedFormat(msg) => write!(f, "Unsupported archive format: {msg}"),
            Self::UnsafePath { entry, reason } => {
                write!(f, "Blocked unsafe archive path '{entry}': {reason}")
            }
            Self::PasswordRequired => write!(f, "A password is required for this archive."),
            Self::WrongPassword => write!(f, "Incorrect password for this archive."),
            Self::AlreadyExists(path) => write!(f, "Destination already exists: {path}"),
            Self::EntryNotFound(name) => write!(f, "Entry not found in archive: {name}"),
            Self::SizeLimitExceeded { limit } => {
                write!(f, "Extracted data exceeded safety limit ({limit} bytes).")
            }
            Self::InvalidInput(msg) => write!(f, "{msg}"),
            Self::Cancelled => write!(f, "Operation cancelled."),
            Self::Format(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ArchiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ArchiveError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::Interrupted {
            return Self::Cancelled;
        }
        if let Some(limit) = control::extract_limit_error(&err) {
            return Self::SizeLimitExceeded { limit };
        }
        Self::Io(err)
    }
}

/// Resolve the number of worker threads when `requested == 0`.
pub fn default_threads(requested: usize) -> usize {
    if requested > 0 {
        return requested;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 32)
}

/// Resolve an [`ExtractDestination`] to a concrete directory path.
pub fn resolve_destination(archive: &Path, destination: &ExtractDestination) -> PathBuf {
    let parent = archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match destination {
        ExtractDestination::Here => parent.to_path_buf(),
        ExtractDestination::Subfolder => parent.join(archive_stem(archive)),
        ExtractDestination::Directory(dir) => dir.clone(),
    }
}

fn effective_budget(limit: Option<u64>) -> ByteBudget {
    match limit {
        Some(0) => ByteBudget::unlimited(),
        Some(bytes) => ByteBudget::new(bytes),
        None => ByteBudget::new(DEFAULT_MAX_OUTPUT_BYTES),
    }
}

/// List archive contents without extracting files to disk.
pub fn inspect(path: &Path, password: Option<&str>) -> Result<ArchiveInfo, ArchiveError> {
    let format = detect_format(path)?;
    let pw = password.filter(|s| !s.is_empty());
    match format {
        ArchiveFormat::Zip => zip_codec::inspect(path),
        ArchiveFormat::SevenZ => sevenz_codec::inspect(path, pw),
        ArchiveFormat::Rar => rar_codec::inspect(path, pw),
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarZst
        | ArchiveFormat::Gz
        | ArchiveFormat::Zst => tar_codec::inspect(path, format),
    }
}

/// Extract an archive (in full or selected entries) with Zip-Slip defense, decompression limit,
/// pause/resume, and cooperative cancellation.
pub fn extract(spec: &ExtractSpec, control: &JobControl) -> Result<ArchiveResult, ArchiveError> {
    control.check()?;
    let format = detect_format(&spec.archive)?;
    let dest_dir = resolve_destination(&spec.archive, &spec.destination);
    let pw = spec.password.as_deref().filter(|s| !s.is_empty());
    let threads = default_threads(spec.threads);
    let budget = effective_budget(spec.max_output_bytes);

    match format {
        ArchiveFormat::Zip => zip_codec::extract(
            &spec.archive,
            &dest_dir,
            pw,
            &spec.entries,
            spec.overwrite,
            threads,
            &budget,
            control,
        ),
        ArchiveFormat::SevenZ => sevenz_codec::extract(
            &spec.archive,
            &dest_dir,
            pw,
            &spec.entries,
            spec.overwrite,
            threads,
            &budget,
            control,
        ),
        ArchiveFormat::Rar => rar_codec::extract(
            &spec.archive,
            &dest_dir,
            pw,
            &spec.entries,
            spec.overwrite,
            threads,
            &budget,
            control,
        ),
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarZst
        | ArchiveFormat::Gz
        | ArchiveFormat::Zst => tar_codec::extract(
            &spec.archive,
            &dest_dir,
            format,
            &spec.entries,
            spec.overwrite,
            &budget,
            control,
        ),
    }
}

/// Create a new archive in a supported format.
pub fn create(spec: &CreateSpec, control: &JobControl) -> Result<ArchiveResult, ArchiveError> {
    control.check()?;
    if !spec.format.supports_create() {
        return Err(ArchiveError::UnsupportedFormat(format!(
            "Creating {} archives is not supported. Choose ZIP, 7Z, or TAR.ZST.",
            spec.format.label()
        )));
    }
    let pw = spec.password.as_deref().filter(|s| !s.is_empty());
    if pw.is_some() && !spec.format.supports_encryption() {
        return Err(ArchiveError::InvalidInput(format!(
            "{} does not support password encryption. Choose ZIP or 7Z.",
            spec.format.label()
        )));
    }
    let threads = default_threads(spec.threads);
    match spec.format {
        ArchiveFormat::Zip => zip_codec::create(
            &spec.inputs,
            &spec.output,
            spec.level,
            pw,
            threads,
            control,
        ),
        ArchiveFormat::SevenZ => sevenz_codec::create(
            &spec.inputs,
            &spec.output,
            spec.level,
            pw,
            threads,
            control,
        ),
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarZst
        | ArchiveFormat::Gz
        | ArchiveFormat::Zst => tar_codec::create(
            &spec.inputs,
            &spec.output,
            spec.format,
            spec.level,
            threads,
            control,
        ),
        ArchiveFormat::Rar => Err(ArchiveError::UnsupportedFormat(
            "Creating RAR archives is not supported.".into(),
        )),
    }
}

/// Verify archive readability, path safety, and decompression integrity without writing files.
pub fn verify(
    path: &Path,
    password: Option<&str>,
    control: &JobControl,
) -> Result<VerifyResult, ArchiveError> {
    control.check()?;
    let format = detect_format(path)?;
    let pw = password.filter(|s| !s.is_empty());
    let threads = default_threads(0);
    let budget = ByteBudget::new(DEFAULT_MAX_OUTPUT_BYTES);
    match format {
        ArchiveFormat::Zip => zip_codec::verify(path, pw, &budget, control),
        ArchiveFormat::SevenZ => sevenz_codec::verify(path, pw, threads, &budget, control),
        ArchiveFormat::Rar => rar_codec::verify(path, pw, threads, &budget, control),
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarZst
        | ArchiveFormat::Gz
        | ArchiveFormat::Zst => tar_codec::verify(path, format, &budget, control),
    }
}

/// Read bounded bytes of a single archive entry for native in-app preview.
pub fn preview(
    path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<ArchivePreview, ArchiveError> {
    let format = detect_format(path)?;
    let pw = password.filter(|s| !s.is_empty());
    match format {
        ArchiveFormat::Zip => zip_codec::preview(path, entry_path, pw),
        ArchiveFormat::SevenZ => sevenz_codec::preview(path, entry_path, pw),
        ArchiveFormat::Rar => rar_codec::preview(path, entry_path, pw),
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarZst
        | ArchiveFormat::Gz
        | ArchiveFormat::Zst => tar_codec::preview(path, format, entry_path),
    }
}

pub(crate) fn build_result(
    output: PathBuf,
    format: ArchiveFormat,
    control: &JobControl,
) -> ArchiveResult {
    let snap = control.snapshot();
    ArchiveResult {
        output,
        format,
        files: snap.files_done,
        bytes: snap.bytes_done,
        elapsed_ms: snap.active_elapsed.as_millis() as u64,
        speed_bytes_per_sec: snap.speed_bytes_per_sec(),
    }
}

/// Copies all bytes from `reader` into `writer` using a caller-owned scratch buffer,
/// coalescing small reads into buffer-sized writes without per-file `BufWriter` allocations.
pub(crate) fn copy_buffered<R: io::Read + ?Sized, W: io::Write + ?Sized>(
    reader: &mut R,
    writer: &mut W,
    buf: &mut [u8],
) -> io::Result<u64> {
    debug_assert!(!buf.is_empty());
    let mut total = 0u64;
    let mut filled = 0usize;
    loop {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            if filled > 0 {
                writer.write_all(&buf[..filled])?;
                total += filled as u64;
            }
            return Ok(total);
        }
        filled += n;
        if filled == buf.len() {
            writer.write_all(&buf[..filled])?;
            total += filled as u64;
            filled = 0;
        }
    }
}

/// Returns a per-file I/O buffer capacity clamped to `4096..=max_cap` based on `file_size`.
pub(crate) fn clamped_buf_cap(file_size: u64, max_cap: usize) -> usize {
    usize::try_from(file_size)
        .unwrap_or(max_cap)
        .clamp(4096, max_cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_zip_7z_tar_targz_tarzst_gz_zst_and_encrypts() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("project");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("hello.txt"), b"Hello KamkmDirStat archive engine!\n").unwrap();
        std::fs::write(src.join("nested/data.bin"), vec![0x42u8; 4096]).unwrap();
        let single = dir.path().join("single.log");
        std::fs::write(&single, b"single-stream payload\n".repeat(128)).unwrap();

        for (format, name, password) in [
            (ArchiveFormat::Zip, "out.zip", None),
            (ArchiveFormat::Zip, "enc.zip", Some("s3cr3t!")),
            (ArchiveFormat::SevenZ, "out.7z", None),
            (ArchiveFormat::SevenZ, "enc.7z", Some("s3cr3t!")),
            (ArchiveFormat::Tar, "out.tar", None),
            (ArchiveFormat::TarGz, "out.tar.gz", None),
            (ArchiveFormat::TarZst, "out.tar.zst", None),
        ] {
            let archive_path = dir.path().join(name);
            let control = JobControl::new();
            let res = create(
                &CreateSpec {
                    inputs: vec![src.clone()],
                    output: archive_path.clone(),
                    format,
                    level: CompressionLevel::Fast,
                    password: password.map(str::to_owned),
                    threads: 2,
                },
                &control,
            )
            .unwrap();
            assert_eq!(res.format, format);
            assert!(archive_path.exists());
            assert_eq!(detect_format(&archive_path).unwrap(), format);

            let info = inspect(&archive_path, password).unwrap();
            assert_eq!(info.files, 2);
            assert_eq!(info.encrypted, password.is_some());
            let scan_tree = info.to_scan_tree();
            assert!(!scan_tree.is_local);
            assert_eq!(scan_tree.files(scan_tree.root), 2);
            assert_eq!(scan_tree.size(scan_tree.root), info.total_size);
            let root_entries = info.children_at("");
            assert_eq!(root_entries.len(), 1);
            assert_eq!(root_entries[0].name.as_ref(), "project");
            assert!(root_entries[0].dir);

            let prev = preview(&archive_path, "project/hello.txt", password).unwrap();
            match prev {
                ArchivePreview::Text { content, .. } => {
                    assert!(content.contains("Hello KamkmDirStat"));
                }
                other => panic!("expected text preview, got {other:?}"),
            }

            let v = verify(&archive_path, password, &JobControl::new()).unwrap();
            assert_eq!(v.files, 2);

            if password.is_some() {
                let bad = extract(
                    &ExtractSpec {
                        archive: archive_path.clone(),
                        destination: ExtractDestination::Directory(dir.path().join(format!("{name}-bad"))),
                        password: Some("wrong".into()),
                        entries: Vec::new(),
                        overwrite: true,
                        threads: 2,
                        max_output_bytes: None,
                    },
                    &JobControl::new(),
                );
                assert!(bad.unwrap_err().is_password_error());
            }

            let out_dir = dir.path().join(format!("extracted-{name}"));
            let ex = extract(
                &ExtractSpec {
                    archive: archive_path.clone(),
                    destination: ExtractDestination::Directory(out_dir.clone()),
                    password: password.map(str::to_owned),
                    entries: Vec::new(),
                    overwrite: false,
                    threads: 2,
                    max_output_bytes: None,
                },
                &JobControl::new(),
            )
            .unwrap();
            assert_eq!(ex.files, 2);
            assert_eq!(
                std::fs::read(out_dir.join("project/hello.txt")).unwrap(),
                b"Hello KamkmDirStat archive engine!\n"
            );
            assert_eq!(
                std::fs::read(out_dir.join("project/nested/data.bin")).unwrap(),
                vec![0x42u8; 4096]
            );
        }

        // Single-stream formats (.gz, .zst)
        for (format, name) in [(ArchiveFormat::Gz, "single.log.gz"), (ArchiveFormat::Zst, "single.log.zst")] {
            let archive_path = dir.path().join(name);
            create(
                &CreateSpec {
                    inputs: vec![single.clone()],
                    output: archive_path.clone(),
                    format,
                    level: CompressionLevel::Normal,
                    password: None,
                    threads: 2,
                },
                &JobControl::new(),
            )
            .unwrap();
            assert_eq!(detect_format(&archive_path).unwrap(), format);
            let out_dir = dir.path().join(format!("ex-{name}"));
            extract(
                &ExtractSpec {
                    archive: archive_path,
                    destination: ExtractDestination::Directory(out_dir.clone()),
                    password: None,
                    entries: Vec::new(),
                    overwrite: false,
                    threads: 2,
                    max_output_bytes: None,
                },
                &JobControl::new(),
            )
            .unwrap();
            assert_eq!(
                std::fs::read(out_dir.join("single.log")).unwrap(),
                std::fs::read(&single).unwrap()
            );
        }
    }

    #[test]
    fn enforces_selective_extraction_and_decompression_budget() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("bundle");
        std::fs::create_dir_all(src.join("keep")).unwrap();
        std::fs::create_dir_all(src.join("skip")).unwrap();
        std::fs::write(src.join("keep/a.txt"), vec![b'A'; 4096]).unwrap();
        std::fs::write(src.join("skip/b.txt"), vec![b'B'; 4096]).unwrap();

        let archive_path = dir.path().join("bundle.zip");
        create(
            &CreateSpec {
                inputs: vec![src],
                output: archive_path.clone(),
                format: ArchiveFormat::Zip,
                level: CompressionLevel::Normal,
                password: None,
                threads: 2,
            },
            &JobControl::new(),
        )
        .unwrap();

        let partial = dir.path().join("partial");
        extract(
            &ExtractSpec {
                archive: archive_path.clone(),
                destination: ExtractDestination::Directory(partial.clone()),
                password: None,
                entries: vec!["bundle/keep".into()],
                overwrite: false,
                threads: 2,
                max_output_bytes: None,
            },
            &JobControl::new(),
        )
        .unwrap();
        assert!(partial.join("bundle/keep/a.txt").is_file());
        assert!(!partial.join("bundle/skip/b.txt").exists());

        let bombed = extract(
            &ExtractSpec {
                archive: archive_path,
                destination: ExtractDestination::Directory(dir.path().join("bomb-out")),
                password: None,
                entries: Vec::new(),
                overwrite: true,
                threads: 1,
                max_output_bytes: Some(512),
            },
            &JobControl::new(),
        );
        assert!(matches!(
            bombed,
            Err(ArchiveError::SizeLimitExceeded { limit: 512 })
        ));
    }
}
