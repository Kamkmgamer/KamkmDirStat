use super::{AppState, Explorer, MachineTab, Palette, Tx, actions, button, format_bytes, fs, load, storage};
use super::actions::Action;
use rune::{El, col, el, row, text};
use std::{
    collections::{HashSet, VecDeque},
    ffi::OsStr,
    fs::{self as disk, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

const HISTORY_LIMIT: usize = 16;
const MAX_COPY_UNDO_ENTRIES: usize = 25_000;
const MAX_TOTAL_UNDO_ENTRIES: usize = 50_000;

#[derive(Default)]
pub(super) struct Transfers {
    queue: VecDeque<Batch>,
    active: Option<Active>,
    undo: VecDeque<Change>,
    redo: VecDeque<Change>,
    last: Option<String>,
    next_id: u64,
    last_sample: Option<(Instant, Progress)>,
}

struct Batch {
    id: u64,
    rename: Option<Vec<PathBuf>>,
    paths: Vec<PathBuf>,
    destination: PathBuf,
    moving: bool,
    action: Option<Action>,
}

struct Active {
    label: &'static str,
    control: Arc<Control>,
    action: Option<Action>,
}

#[repr(u8)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Running = 0,
    Paused = 1,
    Cancelled = 2,
    Finishing = 3,
}

impl Mode {
    #[inline]
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Paused,
            2 => Self::Cancelled,
            3 => Self::Finishing,
            _ => Self::Running,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Progress {
    mode: Mode,
    index: usize,
    items: usize,
    bytes: u64,
    total: Option<u64>,
    elapsed: Duration,
}

#[derive(Default)]
struct Control {
    interactive: bool,
    conflict: Mutex<Conflict>,
    mode: AtomicU8,
    index: AtomicUsize,
    items: AtomicUsize,
    bytes: AtomicU64,
    total: AtomicU64,
    has_total: AtomicBool,
    elapsed_ns: AtomicU64,
    pause_lock: Mutex<()>,
    wake: Condvar,
}

impl Control {
    #[inline]
    fn mode(&self) -> Mode {
        Mode::from_u8(self.mode.load(Ordering::Acquire))
    }

    #[inline]
    fn check(&self) -> io::Result<()> {
        match self.mode() {
            Mode::Running | Mode::Finishing => Ok(()),
            Mode::Cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled")),
            Mode::Paused => self.wait_while_paused(),
        }
    }

    #[cold]
    fn wait_while_paused(&self) -> io::Result<()> {
        let mut guard = self.pause_lock.lock().unwrap();
        loop {
            match self.mode() {
                Mode::Paused => {
                    guard = self.wake.wait(guard).unwrap();
                }
                Mode::Cancelled => {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
                }
                Mode::Running | Mode::Finishing => return Ok(()),
            }
        }
    }

    fn finish(&self) -> io::Result<()> {
        let mut guard = self.pause_lock.lock().unwrap();
        loop {
            match self.mode() {
                Mode::Paused => {
                    guard = self.wake.wait(guard).unwrap();
                }
                Mode::Cancelled => {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
                }
                Mode::Running | Mode::Finishing => {
                    self.mode.store(Mode::Finishing as u8, Ordering::Release);
                    return Ok(());
                }
            }
        }
    }

    fn next(&self, index: usize) {
        let _guard = self.pause_lock.lock().unwrap();
        if self.mode() == Mode::Finishing {
            self.mode.store(Mode::Running as u8, Ordering::Release);
        }
        self.index.store(index, Ordering::Relaxed);
        self.has_total.store(false, Ordering::Release);
        self.total.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
        self.elapsed_ns.store(0, Ordering::Relaxed);
    }

    fn set(&self, mode: Mode) {
        let _guard = self.pause_lock.lock().unwrap();
        if matches!(self.mode(), Mode::Running | Mode::Paused) {
            self.mode.store(mode as u8, Ordering::Release);
            self.wake.notify_all();
        }
    }

    #[inline]
    fn set_items(&self, items: usize) {
        self.items.store(items, Ordering::Relaxed);
    }

    #[inline]
    fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
        self.has_total.store(true, Ordering::Release);
    }

    #[inline]
    fn add_progress(&self, bytes: u64, elapsed: Duration) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.elapsed_ns.fetch_add(ns, Ordering::Relaxed);
    }

    fn snapshot(&self) -> Progress {
        let has_total = self.has_total.load(Ordering::Acquire);
        let total = has_total.then(|| self.total.load(Ordering::Relaxed));
        Progress {
            mode: self.mode(),
            index: self.index.load(Ordering::Relaxed),
            items: self.items.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            total,
            elapsed: Duration::from_nanos(self.elapsed_ns.load(Ordering::Relaxed)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    directory: bool,
    bytes: u64,
    modified: SystemTime,
    identity: (u64, u128),
    permissions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InventoryEntry {
    start: u32,
    len: u32,
    stamp: Stamp,
}

/// Compact flat sorted inventory backed by a single contiguous encoded-path arena.
#[derive(Debug, Clone, Default)]
struct Inventory {
    paths: Vec<u8>,
    entries: Vec<InventoryEntry>,
}

impl Inventory {
    fn with_capacity(entries: usize, path_bytes: usize) -> Self {
        Self {
            paths: Vec::with_capacity(path_bytes),
            entries: Vec::with_capacity(entries),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn total_bytes(&self) -> u64 {
        self.entries
            .iter()
            .fold(0u64, |total, entry| total.saturating_add(entry.stamp.bytes))
    }

    fn push(&mut self, relative: &Path, stamp: Stamp) -> io::Result<()> {
        let bytes = relative.as_os_str().as_encoded_bytes();
        let start = u32::try_from(self.paths.len())
            .map_err(|_| io::Error::other("Transfer inventory path buffer overflow."))?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| io::Error::other("Transfer path too long."))?;
        self.paths.extend_from_slice(bytes);
        self.entries.push(InventoryEntry { start, len, stamp });
        Ok(())
    }

    fn finish(&mut self) {
        let paths = &self.paths;
        self.entries.sort_unstable_by(|a, b| {
            let a_start = a.start as usize;
            let b_start = b.start as usize;
            let pa = &paths[a_start..a_start + a.len as usize];
            let pb = &paths[b_start..b_start + b.len as usize];
            pa.cmp(pb)
        });
    }

    #[inline]
    fn path_bytes(&self, entry: &InventoryEntry) -> &[u8] {
        let start = entry.start as usize;
        &self.paths[start..start + entry.len as usize]
    }

    #[inline]
    fn path_for(&self, entry: &InventoryEntry) -> &Path {
        // SAFETY: every byte range stored in `self.paths` came verbatim from `OsStr::as_encoded_bytes`.
        let os = unsafe { OsStr::from_encoded_bytes_unchecked(self.path_bytes(entry)) };
        Path::new(os)
    }

    #[inline]
    fn path_at(&self, index: usize) -> &Path {
        self.path_for(&self.entries[index])
    }

    fn iter(&self) -> impl Iterator<Item = (&Path, &Stamp)> {
        self.entries
            .iter()
            .map(|entry| (self.path_for(entry), &entry.stamp))
    }
}

impl PartialEq for Inventory {
    fn eq(&self, other: &Self) -> bool {
        if self.entries.len() != other.entries.len() {
            return false;
        }
        self.entries.iter().zip(other.entries.iter()).all(|(a, b)| {
            a.stamp == b.stamp && self.path_bytes(a) == other.path_bytes(b)
        })
    }
}

impl Eq for Inventory {}

enum ChangeKind {
    Copy {
        source: Inventory,
        target: Inventory,
    },
    Move(Stamp),
}

struct Change {
    source: PathBuf,
    target: PathBuf,
    kind: ChangeKind,
}

impl Change {
    fn copy_entries(&self) -> usize {
        match &self.kind {
            ChangeKind::Copy { source, target } => source.len().max(target.len()),
            ChangeKind::Move(_) => 0,
        }
    }
}

fn describe_error(path: &Path, error: io::Error) -> String {
    format!("{}: {error}", path.display())
}

fn checked(path: &Path, meta: Metadata) -> io::Result<Metadata> {
    if crate::backend::cleanup::platform::is_link(path, &meta)
        || !(meta.is_file() || meta.is_dir())
    {
        return Err(io::Error::other(
            "Links, reparse points and special files are unsupported.",
        ));
    }
    Ok(meta)
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<(u64, u128)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|error| io::Error::from_raw_os_error((error.code().0 & 0xffff) as i32))?;
    let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), u128::from(index)))
}

fn open_file(path: &Path, attributes_only: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT.0;
        if attributes_only {
            flags |= FILE_FLAG_BACKUP_SEMANTICS.0;
            options.access_mode(FILE_READ_ATTRIBUTES.0);
        }
        options.custom_flags(flags);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = attributes_only;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

fn stamp(path: &Path, meta: Metadata, _file: Option<&File>) -> io::Result<Stamp> {
    let meta = checked(path, meta)?;
    #[cfg(windows)]
    let identity = identity(_file.ok_or_else(|| io::Error::other("Missing file handle"))?)?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), u128::from(meta.ino()))
    };
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    };
    #[cfg(windows)]
    let permissions = u32::from(meta.permissions().readonly());
    Ok(Stamp {
        directory: meta.is_dir(),
        bytes: if meta.is_file() { meta.len() } else { 0 },
        modified: meta.modified()?,
        identity,
        permissions,
    })
}

fn stamp_path(path: &Path) -> io::Result<Stamp> {
    #[cfg(windows)]
    {
        let file = open_file(path, true)?;
        stamp(path, file.metadata()?, Some(&file))
    }
    #[cfg(unix)]
    stamp(path, disk::symlink_metadata(path)?, None)
}

fn directory(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("Transfers require absolute local paths."));
    }
    let resolved = disk::canonicalize(path)?;
    if !checked(&resolved, disk::symlink_metadata(&resolved)?)?.is_dir() {
        return Err(io::Error::other("Expected a regular parent folder."));
    }
    Ok(resolved)
}

fn check_no_ads(name: &std::ffi::OsStr) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if name.encode_wide().any(|unit| unit == u16::from(b':')) {
            return Err(io::Error::other(
                "Alternate data stream paths are unsupported.",
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = name;
    Ok(())
}

fn with_safe_parent(path: &Path) -> io::Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing parent folder."))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Missing file name."))?;
    check_no_ads(name)?;
    Ok(directory(parent)?.join(name))
}

fn ensure_different_tree(target: &Path, root: &Stamp) -> io::Result<()> {
    if root.directory {
        for parent in target.parent().into_iter().flat_map(Path::ancestors) {
            if stamp_path(parent)?.identity == root.identity {
                return Err(io::Error::other(
                    "A folder cannot be transferred into itself.",
                ));
            }
        }
    }
    Ok(())
}

fn vacant(path: &Path) -> io::Result<()> {
    match disk::symlink_metadata(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The destination name already exists.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn inventory(root: &Path, control: &Control) -> io::Result<Inventory> {
    let root_canon = with_safe_parent(root)?;
    let root_stamp = stamp_path(&root_canon)?;
    let device = root_stamp.identity.0;
    let mut found = Inventory::default();
    let mut directories = HashSet::new();
    // Each queued `(relative, canonical_path)` sits inside a parent already verified to be a
    // non-link regular directory on `device`, avoiding per-file `fs::canonicalize` syscalls.
    let mut pending = vec![(PathBuf::new(), root_canon)];
    while let Some((relative, path)) = pending.pop() {
        control.check()?;
        let item = if relative.as_os_str().is_empty() {
            root_stamp.clone()
        } else {
            stamp_path(&path)?
        };
        if item.identity.0 != device {
            return Err(io::Error::other(
                "A mounted filesystem occurs inside the source tree.",
            ));
        }
        if item.directory {
            if !directories.insert(item.identity) {
                return Err(io::Error::other(
                    "A repeated directory was found in the source tree.",
                ));
            }
            for child in disk::read_dir(&path)? {
                control.check()?;
                let name = child?.file_name();
                check_no_ads(&name)?;
                pending.push((relative.join(&name), path.join(&name)));
            }
        }
        found.push(&relative, item)?;
    }
    found.finish();
    Ok(found)
}

fn assert_unchanged(actual: &Inventory, expected: &Inventory) -> io::Result<()> {
    if actual != expected {
        return Err(io::Error::other(
            "The file or folder changed. Review its contents before retrying.",
        ));
    }
    Ok(())
}

fn copy_tree(
    source: &Path,
    target: &Path,
    source_inventory: &Inventory,
    control: &Control,
) -> io::Result<Inventory> {
    control.set_total(source_inventory.total_bytes());
    let source_canon = with_safe_parent(source)?;
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("Missing parent folder."))?;
    let parent_id = stamp_path(parent)?.identity;
    let stage = tempfile::Builder::new()
        .prefix(".kamkmdirstat-copy-")
        .tempdir_in(parent)?;
    let staged = stage.path().join("payload");
    let mut buffer = vec![0u8; 1024 * 1024];
    let copied = (|| {
        let mut target_inventory =
            Inventory::with_capacity(source_inventory.len(), source_inventory.paths.len());
        let mut dir_indices: Vec<usize> = Vec::new();
        for (idx, (relative, original)) in source_inventory.iter().enumerate() {
            control.check()?;
            let input = join_relative(&source_canon, relative);
            let output_path = join_relative(&staged, relative);
            if original.directory {
                if stamp_path(&input)? != *original {
                    return Err(io::Error::other("The source changed during the copy."));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    disk::DirBuilder::new()
                        .mode((original.permissions & 0o777) | 0o700)
                        .create(&output_path)?;
                }
                #[cfg(windows)]
                disk::create_dir(&output_path)?;
                dir_indices.push(idx);
                continue;
            }
            // Open with O_NOFOLLOW / FILE_FLAG_OPEN_REPARSE_POINT once and verify stamp on
            // the open handle instead of double-opening + canonicalizing every file.
            let mut file = open_file(&input, false)?;
            if stamp(&input, file.metadata()?, Some(&file))? != *original {
                return Err(io::Error::other("The source changed during the copy."));
            }
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(original.permissions & 0o777);
            }
            let mut output = options.open(&output_path)?;
            let mut written = 0u64;
            loop {
                control.check()?;
                let start = Instant::now();
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                written += count as u64;
                if written > original.bytes {
                    return Err(io::Error::other("The source grew during the copy."));
                }
                output.write_all(&buffer[..count])?;
                control.add_progress(count as u64, start.elapsed());
            }
            if written != original.bytes
                || stamp(&input, file.metadata()?, Some(&file))? != *original
            {
                return Err(io::Error::other("The source changed during the copy."));
            }
            output.set_modified(original.modified)?;
            // Record the target file's Stamp directly from the open handle (preserving volume
            // serial + file index across same-volume atomic rename) instead of re-walking
            // the entire destination tree or calling per-file sync_all().
            let out_stamp = stamp(&output_path, output.metadata()?, Some(&output))?;
            target_inventory.push(relative, out_stamp)?;
        }
        assert_unchanged(&inventory(&source_canon, control)?, source_inventory)?;
        if directory(parent)? != parent || stamp_path(parent)?.identity != parent_id {
            return Err(io::Error::other(
                "The destination folder changed during the copy.",
            ));
        }
        control.finish()?;
        rename_noreplace(&staged, target)?;
        // Stamp directories once after all children exist and the atomic rename completed
        // so directory mtimes match `inventory(target)` for undo verification.
        for idx in dir_indices {
            let rel = source_inventory.path_at(idx);
            let p = join_relative(target, rel);
            target_inventory.push(rel, stamp_path(&p)?)?;
        }
        target_inventory.finish();
        Ok(target_inventory)
    })();
    close_stage(stage, copied)
}

fn join_relative(root: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(relative)
    }
}

fn close_stage<T>(stage: tempfile::TempDir, result: io::Result<T>) -> io::Result<T> {
    let path = stage.path().to_owned();
    match stage.close() {
        Ok(()) => result,
        Err(error) => match result {
            Ok(value) => {
                // The completed transfer is authoritative even if its empty staging folder remains.
                eprintln!(
                    "Could not clean transfer staging folder {}: {error}",
                    path.display()
                );
                Ok(value)
            }
            Err(original) => Err(io::Error::new(
                original.kind(),
                format!("{original}. Could not clean {}: {error}", path.display()),
            )),
        },
    }
}

pub(super) fn rename_noreplace(source: &Path, target: &Path) -> io::Result<()> {
    let source = with_safe_parent(source)?;
    let target = with_safe_parent(target)?;
    let root = stamp_path(&source)?;
    ensure_different_tree(&target, &root)?;
    rename_atomic(&source, &target)
}

#[cfg(windows)]
fn rename_atomic(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW},
        core::PCWSTR,
    };
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let from = wide(source);
    let to = wide(target);
    // No REPLACE_EXISTING or COPY_ALLOWED. A move preserves the complete filesystem object.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|error| io::Error::from_raw_os_error((error.code().0 & 0xffff) as i32))
}

#[cfg(unix)]
fn rename_atomic(source: &Path, target: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(target.as_os_str().as_bytes())?;
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let result = {
        let _ = (from, to);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Atomic no-overwrite moves are unavailable.",
        ));
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    let unsupported = matches!(
        error.raw_os_error(),
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
    ) || error.kind() == io::ErrorKind::Unsupported;
    if !unsupported {
        return Err(error);
    }
    // Fallback for filesystems without atomic no-replace rename (e.g. FAT32/exFAT/FUSE/SMB).
    vacant(target)?;
    if disk::symlink_metadata(source)?.is_file() {
        match disk::hard_link(source, target) {
            Ok(()) => return disk::remove_file(source),
            Err(link_err) if link_err.kind() == io::ErrorKind::AlreadyExists => {
                return Err(link_err);
            }
            Err(_) => {}
        }
    }
    disk::rename(source, target)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Skip,
    Keep,
    Replace,
}
#[derive(Default)]
struct Conflict {
    path: Option<PathBuf>,
    choice: Option<Resolution>,
    all: bool,
}

fn resolve(control: &Control, target: &Path) -> io::Result<Resolution> {
    if !control.interactive {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The destination name already exists.",
        ));
    }
    let mut question = control.conflict.lock().unwrap();
    if question.all
        && let Some(chosen) = question.choice
    {
        return Ok(chosen);
    }
    question.path = Some(target.to_path_buf());
    question.choice = None;
    loop {
        if control.mode() == Mode::Cancelled {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        if let Some(chosen) = question.choice {
            question.path = None;
            return Ok(chosen);
        }
        question = control
            .wake
            .wait_timeout(question, Duration::from_millis(250))
            .unwrap()
            .0;
    }
}
fn choose_conflict(state: &mut AppState, choice: Resolution) {
    if let Some(active) = &state.explorer.transfers.active {
        let mut question = active.control.conflict.lock().unwrap();
        question.choice = Some(choice);
        active.control.wake.notify_all();
    }
}
fn alternative(target: &Path) -> io::Result<PathBuf> {
    let stem = target.file_stem().ok_or_else(|| io::Error::other("Missing file name."))?.to_owned();

    for i in 2..=10000 {
        let mut name = stem.clone();
        name.push(format!(" ({i})"));
        if let Some(ext)=target.extension(){name.push(".");name.push(ext);}
        let path=target.with_file_name(&name);
        match disk::symlink_metadata(&path){
            Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(path),
            Err(e)=>return Err(e),Ok(_)=>()
        }
    }
    Err(io::Error::other("No available name."))
}
fn transfer_item(source: &Path, target: &Path, moving: bool, control: &Control) -> io::Result<Option<Change>> {
    match vacant(target) {
        Ok(())=>return transfer(source,target,moving,control).map(Some),
        Err(e) if e.kind()!=io::ErrorKind::AlreadyExists=>return Err(e),
        _=>()
    }
    let existing = stamp_path(target)?;
    match resolve(control, target)? {
        Resolution::Skip => Ok(None),
        Resolution::Keep => transfer(source, &alternative(target)?, moving, control).map(Some),
        Resolution::Replace => {
            let target = with_safe_parent(target)?;
            let src = stamp_path(source)?;
            if src.directory || existing.directory || src.identity == existing.identity {
                return Err(io::Error::other("Replace is for two different regular files. Use Keep both for folders."));
            }
            let backup = alternative(&target)?;
            control.check()?;
            if stamp_path(&target)?!=existing {return Err(io::Error::other("Destination changed during review."))}
            rename_noreplace(&target,&backup)?;
            // A failed replacement must keep the original even if its name was taken again.
            match transfer(source,&target,moving,control) {
                Ok(c)=>Ok(Some(c)),
                Err(e)=>{
                    if rename_noreplace(&backup,&target).is_err(){return Err(io::Error::other(format!("{e}. Original saved at {}",backup.display())))}
                    Err(e)
                }
            }
        }
    }
}
fn verify_contents(
    source: &Path,
    target: &Path,
    original: &Inventory,
    copied: &Inventory,
    control: &Control,
) -> io::Result<()> {
    let mut a = vec![0; 256 * 1024];
    let mut b = vec![0; 256 * 1024];
    for (rel, stamp) in original.iter() {
        control.check()?;
        if stamp.directory {
            continue;
        }
        let mut first = open_file(&join_relative(source, rel), false)?;
        let mut second = open_file(&join_relative(target, rel), false)?;
        let mut remaining = stamp.bytes;
        while remaining > 0 {
            control.check()?;
            let n = remaining.min(a.len() as u64) as usize;
            first.read_exact(&mut a[..n])?;
            second.read_exact(&mut b[..n])?;
            if a[..n]!=b[..n]{return Err(io::Error::other("Verification failed. Original left in place."))}
            remaining-=n as u64;
        }
    }
    assert_unchanged(&inventory(target, control)?, copied)?;
    assert_unchanged(&inventory(source, control)?, original)
}

fn move_verified(source: &Path, target: &Path, control: &Control) -> io::Result<()> {
    let src = stamp_path(source)?;
    let parent = target.parent().ok_or_else(|| io::Error::other("Missing destination."))?;
    if src.identity.0 == stamp_path(parent)?.identity.0 {
        control.finish()?;
        match rename_noreplace(source, target) {
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => control.next(control.index.load(Ordering::Relaxed)),
            result => return result,
        }
    }
    let before = inventory(source, control)?;
    let after = copy_tree(source, target, &before, control)?;
    control.next(control.index.load(Ordering::Relaxed));
    verify_contents(source, target, &before, &after, control)?;
    control.finish()?;
    // Retain the original's metadata and any alternate streams in the system trash.
    trash::delete(source).map_err(|e| io::Error::other(format!("Copy verified. Could not trash the source: {e}")))
}

fn transfer(source: &Path, target: &Path, moving: bool, control: &Control) -> io::Result<Change> {
    let source = with_safe_parent(source)?;
    let target = with_safe_parent(target)?;
    let root = stamp_path(&source)?;
    ensure_different_tree(&target, &root)?;
    vacant(&target)?;
    let kind = if moving {
        move_verified(&source, &target, control)?;
        ChangeKind::Move(stamp_path(&target)?)
    } else {
        let source_inventory = inventory(&source, control)?;
        let target_inventory = copy_tree(&source, &target, &source_inventory, control)?;
        ChangeKind::Copy {
            source: source_inventory,
            target: target_inventory,
        }
    };
    Ok(Change {
        source,
        target,
        kind,
    })
}

fn undo_copy(target: &Path, expected: &Inventory, control: &Control) -> io::Result<()> {
    let target = with_safe_parent(target)?;
    assert_unchanged(&inventory(&target, control)?, expected)?;
    control.finish()?;
    trash::delete(&target).map_err(io::Error::other)
}

fn replay(change: &mut Change, undo: bool, control: &Control) -> io::Result<()> {
    let Change {
        source,
        target,
        kind,
    } = change;
    match kind {
        ChangeKind::Move(expected) => {
            let (from, to) = if undo {
                (&*target, &*source)
            } else {
                (&*source, &*target)
            };
            let from = with_safe_parent(from)?;
            if stamp_path(&from)? != *expected {
                return Err(io::Error::other(
                    "The moved item changed. Review it before retrying.",
                ));
            }
            control.finish()?;
            move_verified(&from, to, control)?;
            *expected = stamp_path(to)?;
            Ok(())
        }
        ChangeKind::Copy {
            target: expected, ..
        } if undo => undo_copy(target, expected, control),
        ChangeKind::Copy {
            source: original,
            target: expected,
        } => {
            let source = with_safe_parent(source)?;
            let target = with_safe_parent(target)?;
            vacant(&target)?;
            assert_unchanged(&inventory(&source, control)?, original)?;
            *expected = copy_tree(&source, &target, original, control)?;
            Ok(())
        }
    }
}

pub(super) fn busy(explorer: &Explorer) -> bool {
    let transfers = &explorer.transfers;
    transfers.active.is_some() || !transfers.queue.is_empty()
}

pub(super) fn toolbar_status(explorer: &Explorer, action: Action) -> Option<&'static str> {
    let transfers = &explorer.transfers;
    if let Some(active) = transfers.active.as_ref().filter(|active| active.action == Some(action)) {
        return Some(match active.control.mode() {
            Mode::Paused => "Paused",
            Mode::Cancelled => "Cancelling…",
            _ if action == Action::Rename => "Renaming…",
            _ => "Pasting…",
        });
    }
    transfers.queue.iter().any(|batch| batch.action == Some(action)).then_some("Queued")
}

pub(super) fn shutdown(explorer: &mut Explorer) {
    if let Some(active) = &explorer.transfers.active {
        active.control.set(Mode::Cancelled);
    }
    explorer.transfers.queue.clear();
}

pub(super) fn drives_removed(explorer: &mut Explorer, removed: impl Fn(&Path) -> bool) {
    let transfers = &mut explorer.transfers;
    transfers.queue.retain(|batch| {
        !removed(&batch.destination) && !batch.paths.iter().any(|p| removed(p))
    });
    transfers
        .undo
        .retain(|c| !removed(&c.source) && !removed(&c.target));
    transfers
        .redo
        .retain(|c| !removed(&c.source) && !removed(&c.target));
}

pub(super) fn enqueue(
    state: &mut AppState,
    paths: Vec<PathBuf>,
    destination: PathBuf,
    moving: bool,
    action: Option<Action>,
) {
    if paths.is_empty() || state.machine_tab != MachineTab::Local {
        return;
    }
    let transfers = &mut state.explorer.transfers;
    transfers.next_id += 1;
    transfers.queue.push_back(Batch {
        id: transfers.next_id,
        rename: None,
        paths,
        destination,
        moving,
        action,
    });
    start_next(state);
}

fn push_batch_change(history: &mut VecDeque<Change>, change: Change) {
    if change.copy_entries() > MAX_COPY_UNDO_ENTRIES {
        return;
    }
    if history.len() >= HISTORY_LIMIT {
        history.pop_front();
    }
    history.push_back(change);
}

fn evict_oldest_copy(stack: &mut VecDeque<Change>) -> bool {
    if let Some(pos) = stack
        .iter()
        .position(|change| matches!(change.kind, ChangeKind::Copy { .. }))
    {
        stack.remove(pos);
        true
    } else {
        false
    }
}

impl Transfers {
    fn retained_copy_entries(&self) -> usize {
        self.undo
            .iter()
            .chain(self.redo.iter())
            .map(Change::copy_entries)
            .sum()
    }

    fn push_history(&mut self, to_undo: bool, change: Change) {
        if change.copy_entries() > MAX_COPY_UNDO_ENTRIES {
            return;
        }
        {
            let stack = if to_undo {
                &mut self.undo
            } else {
                &mut self.redo
            };
            if stack.len() >= HISTORY_LIMIT {
                stack.pop_front();
            }
            stack.push_back(change);
        }
        while self.retained_copy_entries() > MAX_TOTAL_UNDO_ENTRIES {
            let evicted = if to_undo {
                evict_oldest_copy(&mut self.redo) || evict_oldest_copy(&mut self.undo)
            } else {
                evict_oldest_copy(&mut self.undo) || evict_oldest_copy(&mut self.redo)
            };
            if !evicted {
                break;
            }
        }
    }
}

pub(super) fn rename(state: &mut AppState, pairs: Vec<(PathBuf, PathBuf)>) {
    if pairs.is_empty() || state.machine_tab != MachineTab::Local || busy(&state.explorer) {
        return;
    }
    let (paths, targets): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
    let destination = state.explorer.path().into();
    let transfers = &mut state.explorer.transfers;
    transfers.next_id += 1;
    transfers.queue.push_back(Batch {
        id: transfers.next_id,
        rename: Some(targets),
        paths,
        destination,
        moving: true,
        action: Some(Action::Rename),
    });
    start_next(state);
}

fn worker<T: Send + 'static>(
    state: &mut AppState,
    label: &'static str,
    items: usize,
    action: Option<Action>,
    work: impl FnOnce(&Control) -> T + Send + 'static,
    done: impl FnOnce(&mut AppState, T) + Send + 'static,
) {
    let control = Arc::new(Control { interactive: state.handle.is_some(), ..Default::default() });
    control.set_items(items);
    state.explorer.transfers.active = Some(Active {
        label,
        control: control.clone(),
        action,
    });
    state.explorer.transfers.last_sample = None;
    let finish = move |state: &mut AppState, result| {
        state.explorer.transfers.active = None;
        done(state, result);
        start_next(state);
    };
    if let Some(handle) = state.handle.clone() {
        let spawned = std::thread::Builder::new()
            .name("explorer-transfer".into())
            .spawn(move || {
                let result = work(&control);
                handle.update(move |state, _| finish(state, result));
            });
        if let Err(error) = spawned {
            state.explorer.transfers.active = None;
            state.explorer.transfers.last = Some(error.to_string());
            if let Some(action) = action {
                actions::result(state, action, &Err(error.to_string()));
            }
            storage::toast_error(state, error.to_string());
        }
    } else {
        let result = work(&control);
        finish(state, result);
    }
}

fn start_next(state: &mut AppState) {
    let transfers = &mut state.explorer.transfers;
    if transfers.active.is_some() {
        return;
    }
    let Some(batch) = transfers.queue.pop_front() else {
        return;
    };
    let count = batch.paths.len();
    let action = batch.action;
    let label = if batch.rename.is_some() {
        "Rename"
    } else if batch.moving {
        "Move"
    } else {
        "Copy"
    };
    worker(
        state,
        label,
        count,
        action,
        move |control| {
            let mut changes = VecDeque::new();
            let mut completed = 0;
            let mut skipped = 0;
            let result = (|| {
                let destination = directory(&batch.destination)
                    .map_err(|error| describe_error(&batch.destination, error))?;
                if let Some(targets) = &batch.rename {
                    let norm = |p: &Path| {
                        let s = p.to_string_lossy();
                        if cfg!(any(windows, target_os = "macos")) {
                            s.to_lowercase()
                        } else {
                            s.into_owned()
                        }
                    };
                    let pairs: Vec<(PathBuf, PathBuf)> = batch
                        .paths
                        .into_iter()
                        .zip(targets.iter().cloned())
                        .collect();
                    let sources: HashSet<String> = pairs.iter().map(|(s, _)| norm(s)).collect();
                    let needs_staging = pairs.iter().any(|(_, t)| sources.contains(&norm(t)));
                    for (_, target) in &pairs {
                        control.check().map_err(|e| e.to_string())?;
                        if !sources.contains(&norm(target)) {
                            vacant(target).map_err(|e| describe_error(target, e))?;
                        }
                    }
                    if needs_staging {
                        let stage = tempfile::Builder::new()
                            .prefix(".kamkmdirstat-rename-")
                            .tempdir_in(&destination)
                            .map_err(|e| describe_error(&destination, e))?;
                        let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> =
                            Vec::with_capacity(pairs.len());
                        for (index, (source, target)) in pairs.into_iter().enumerate() {
                            control.check().map_err(|e| e.to_string())?;
                            let src = with_safe_parent(&source)
                                .map_err(|e| describe_error(&source, e))?;
                            let dst = with_safe_parent(&target)
                                .map_err(|e| describe_error(&target, e))?;
                            let tmp = stage.path().join(format!("item-{index}"));
                            if let Err(err) = rename_noreplace(&src, &tmp) {
                                for (orig, moved, _) in staged.into_iter().rev() {
                                    let _ = rename_noreplace(&moved, &orig);
                                }
                                return Err(describe_error(&source, err));
                            }
                            staged.push((src, tmp, dst));
                        }
                        if let Err(err) = control.finish() {
                            for (orig, moved, _) in staged.into_iter().rev() {
                                let _ = rename_noreplace(&moved, &orig);
                            }
                            return Err(err.to_string());
                        }
                        for (src, tmp, dst) in staged {
                            rename_noreplace(&tmp, &dst).map_err(|e| describe_error(&dst, e))?;
                            let st = stamp_path(&dst).map_err(|e| describe_error(&dst, e))?;
                            push_batch_change(
                                &mut changes,
                                Change {
                                    source: src,
                                    target: dst,
                                    kind: ChangeKind::Move(st),
                                },
                            );
                            completed += 1;
                        }
                    } else {
                        for (index, (source, target)) in pairs.into_iter().enumerate() {
                            control.next(index);
                            control.check().map_err(|error| error.to_string())?;
                            let change = transfer(&source, &target, batch.moving, control)
                                .map_err(|error| describe_error(&source, error))?;
                            push_batch_change(&mut changes, change);
                            completed += 1;
                        }
                    }
                } else {
                    for (index, source) in batch.paths.into_iter().enumerate() {
                        control.next(index);
                        control.check().map_err(|error| error.to_string())?;
                        let name = source.file_name().ok_or("Missing source name.")?;
                        let target = destination.join(name);
                        let Some(change) = transfer_item(&source, &target, batch.moving, control)
                            .map_err(|error| describe_error(&source, error))?
                        else {
                            skipped += 1;
                            continue;
                        };
                        push_batch_change(&mut changes, change);
                        completed += 1;
                    }
                }
                Ok::<_, String>(())
            })();
            (changes, completed, skipped, result)
        },
        move |state, (changes, completed, skipped, result)| {
            if completed > 0 && state.settings.storage_tools.operation_log {
                let log = &mut state.settings.storage_tools.recent_operations;
                for change in &changes {
                    log.insert(
                        0,
                        format!(
                            "{} · {label} · {} → {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M"),
                            change.source.display(),
                            change.target.display()
                        ),
                    );
                }
                log.truncate(50);
                state.save_prefs();
            }
            if completed > 0 {
                let transfers = &mut state.explorer.transfers;
                transfers.redo.clear();
                for change in changes {
                    transfers.push_history(true, change);
                }
                refresh(state);
            }
            let result = result
                .map(|()| if skipped>0 {format!("{label} complete. {completed} item(s), {skipped} skipped.")} else {format!("{label} complete. {completed} item(s).")})
                .map_err(|error| format!("{label} stopped after {completed} of {count} item(s). {error}"));
            if let Some(action) = action {
                actions::result(state, action, &result);
            }
            let message = result.unwrap_or_else(|message| message);
            state.explorer.transfers.last = Some(message.clone());
            storage::toast(state, message);
        },
    );
}

fn refresh(state: &mut AppState) {
    if state.machine_tab == MachineTab::Local
        && state.explorer.target == Some((MachineTab::Local, true))
    {
        load(state, false);
        if let Some(path) = state.explorer.pane.path.clone() {
            super::split::open(state, path);
        }
    }
}

fn history(state: &mut AppState, backward: bool) {
    let explorer = &mut state.explorer;
    if busy(explorer) || explorer.busy || state.machine_tab != MachineTab::Local {
        return;
    }
    let transfers = &mut explorer.transfers;
    let stack = if backward {
        &mut transfers.undo
    } else {
        &mut transfers.redo
    };
    let Some(mut change) = stack.pop_back() else {
        return;
    };
    let label = if backward { "Undo" } else { "Redo" };
    worker(
        state,
        label,
        1,
        None,
        move |control| {
            let result = replay(&mut change, backward, control);
            (change, result)
        },
        move |state, (change, result)| {
            let transfers = &mut state.explorer.transfers;
            let message = match result {
                Ok(()) => {
                    transfers.push_history(!backward, change);
                    refresh(state);
                    format!("{label} complete.")
                }
                Err(error) => {
                    transfers.push_history(backward, change);
                    format!("{label} stopped. {error}")
                }
            };
            state.explorer.transfers.last = Some(message.clone());
            storage::toast(state, message);
        },
    );
}

pub(super) fn undo(state: &mut AppState) {
    history(state, true);
}

pub(super) fn redo(state: &mut AppState) {
    history(state, false);
}

pub(super) fn poll(state: &mut AppState, tx: &mut Tx) -> bool {
    if state.machine_tab != MachineTab::Local
        || state.active_tab != super::ViewTab::Explorer
        || state.shell.hidden
    {
        return false;
    }
    let transfers = &mut state.explorer.transfers;
    let Some(active) = &transfers.active else {
        return false;
    };
    let interval = Duration::from_millis(150);
    if let Some((time, _)) = transfers.last_sample {
        let elapsed = time.elapsed();
        if elapsed < interval {
            tx.wake_after(interval - elapsed);
            return false;
        }
    }
    let current = active.control.snapshot();
    let changed = active.control.conflict.lock().unwrap().path.is_some() || transfers
        .last_sample
        .is_none_or(|(_, previous)| previous != current);
    transfers.last_sample = Some((Instant::now(), current));
    tx.wake_after(interval);
    changed
}

fn set_mode(state: &mut AppState, mode: Mode) {
    if let Some(active) = &state.explorer.transfers.active {
        active.control.set(mode);
    }
}

fn line(label: String, palette: Palette) -> El {
    text(label)
        .font(fs(12.0))
        .color(palette.text_muted)
        .min_w(0.0)
        .truncate()
}

fn duration(seconds: f64) -> String {
    let seconds = seconds.ceil() as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, seconds / 60 % 60)
    }
}

pub(super) fn panel(state: &AppState, palette: Palette) -> Option<El> {
    let transfers = &state.explorer.transfers;
    if state.machine_tab != MachineTab::Local
        || (transfers.active.is_none() && transfers.last.is_none())
    {
        return None;
    }
    let mut panel = col().gap(3.0).px(8.0).py(4.0).fill(palette.surface);
    if let Some(active) = &transfers.active {
        let conflict = active.control.conflict.lock().unwrap();
        if let Some(path) = &conflict.path {
            let all = conflict.all;
            return Some(
                panel
                    .child(line(
                        format!("{} exists. Replace saves the old file under a numbered name.", path.display()),
                        palette,
                    ))
                    .child(
                        row()
                            .gap(5.)
                            .flex_wrap()
                            .child(button(if all { "✓ Apply to all" } else { "Apply to all" }, palette, move |s| {
                                if let Some(a) = &s.explorer.transfers.active {
                                    a.control.conflict.lock().unwrap().all = !all;
                                }
                            }))
                            .child(button("Skip", palette, |s| choose_conflict(s, Resolution::Skip)))
                            .child(button("Keep both", palette, |s| choose_conflict(s, Resolution::Keep)))
                            .child(button("Replace", palette, |s| choose_conflict(s, Resolution::Replace)))
                            .child(button("Cancel", palette, |s| set_mode(s, Mode::Cancelled))),
                    ),
            );
        }
        drop(conflict);
        let progress = active.control.snapshot();
        let detail = match progress.mode {
            Mode::Running if progress.total.is_none() => "Preparing",
            Mode::Running => "Transferring",
            Mode::Paused => "Paused",
            Mode::Cancelled => "Cancelling",
            Mode::Finishing => "Finishing",
        };
        let mut label = format!(
            "{} {} of {} · {detail}",
            active.label,
            progress.index + 1,
            progress.items
        );
        if let Some(total) = progress.total {
            let copied = format_bytes(progress.bytes);
            let total_text = format_bytes(total);
            label.push_str(&format!(" · {copied} / {total_text}"));
            if progress.elapsed > Duration::ZERO
                && progress.bytes > 0
                && progress.mode == Mode::Running
            {
                let rate = progress.bytes as f64 / progress.elapsed.as_secs_f64();
                let left = total.saturating_sub(progress.bytes) as f64 / rate;
                label.push_str(&format!(
                    " · {}/s · {} left",
                    format_bytes(rate as u64),
                    duration(left)
                ));
            }
        }
        let mut actions = row()
            .gap(4.0)
            .center_y()
            .child(el().grow(1.0).min_w(0.0).child(line(label, palette)));
        if progress.mode == Mode::Paused {
            actions = actions.child(button("Resume", palette, |s| set_mode(s, Mode::Running)));
        } else if progress.mode == Mode::Running {
            actions = actions.child(button("Pause", palette, |s| set_mode(s, Mode::Paused)));
        }
        if matches!(progress.mode, Mode::Paused | Mode::Running) {
            actions = actions.child(button("Cancel", palette, |s| set_mode(s, Mode::Cancelled)));
        }
        panel = panel.child(actions);
        if let Some(total) = progress.total.filter(|&total| total > 0) {
            let fraction = (progress.bytes as f64 / total as f64).clamp(0.0, 1.0) as f32;
            panel = panel.child(
                row()
                    .h(3.0)
                    .fill(palette.border)
                    .child(el().w_frac(fraction).h_full().fill(palette.accent)),
            );
        }
    }
    if let Some(last) = transfers
        .last
        .as_ref()
        .filter(|_| transfers.active.is_none())
    {
        let mut status = row()
            .center_y()
            .child(el().grow(1.0).min_w(0.0).child(line(last.clone(), palette)));
        if transfers.active.is_none() && !transfers.undo.is_empty() {
            status = status.child(button("Undo", palette, undo));
        }
        if transfers.active.is_none() && !transfers.redo.is_empty() {
            status = status.child(button("Redo", palette, redo));
        }
        status = status.child(button("Dismiss", palette, |s| {
            s.explorer.transfers.last = None
        }));
        panel = panel.child(status);
    }
    for batch in transfers.queue.iter().take(3) {
        let id = batch.id;
        let verb = if batch.moving { "Move" } else { "Copy" };
        let label = format!(
            "Queued · {verb} {} item(s) to {}",
            batch.paths.len(),
            batch.destination.display()
        );
        panel = panel.child(
            row()
                .center_y()
                .child(el().grow(1.0).min_w(0.0).child(line(label, palette)))
                .child(button("Remove", palette, move |s| {
                    s.explorer.transfers.queue.retain(|queued| queued.id != id)
                })),
        );
    }
    if transfers.queue.len() > 3 {
        panel = panel.child(line(
            format!("{} more queued", transfers.queue.len() - 3),
            palette,
        ));
    }
    Some(panel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("original");
        let target = root.path().join("copy");
        disk::create_dir_all(source.join("subfolder")).unwrap();
        disk::create_dir(source.join("empty")).unwrap();
        disk::write(source.join("subfolder").join("data"), b"original data").unwrap();
        (root, source, target)
    }

    #[test]
    fn recursive_copy_keeps_empty_directories_and_refuses_collisions() {
        let (root, source, target) = fixture();
        let control = Control::default();
        let change = transfer(&source, &target, false, &control).unwrap();
        assert!(target.join("empty").is_dir());
        assert_eq!(
            disk::read(target.join("subfolder").join("data")).unwrap(),
            b"original data"
        );
        if let ChangeKind::Copy {
            target: expected, ..
        } = change.kind
        {
            assert_eq!(inventory(&target, &Control::default()).unwrap(), expected);
        } else {
            panic!("expected copy history");
        }
        assert_eq!(
            transfer(&source, &target, false, &Control::default())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(disk::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn moving_folders_can_be_undone_and_redone_without_overwriting() {
        let (_root, source, target) = fixture();
        let mut change = transfer(&source, &target, true, &Control::default()).unwrap();
        assert!(!source.exists());
        disk::create_dir(&source).unwrap();
        assert_eq!(
            replay(&mut change, true, &Control::default())
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        disk::remove_dir(&source).unwrap();
        replay(&mut change, true, &Control::default()).unwrap();
        assert!(source.join("empty").exists());
        replay(&mut change, false, &Control::default()).unwrap();
        assert!(!source.exists());
        assert!(target.join("subfolder").join("data").exists());
    }

    #[test]
    fn copy_undo_refuses_new_contents_and_redo_copies_from_the_original() {
        let (_root, source, target) = fixture();
        let mut change = transfer(&source, &target, false, &Control::default()).unwrap();
        disk::write(target.join("new"), b"independent work").unwrap();
        assert!(replay(&mut change, true, &Control::default()).is_err());
        assert_eq!(disk::read(target.join("new")).unwrap(), b"independent work");
        disk::remove_dir_all(&target).unwrap();
        replay(&mut change, false, &Control::default()).unwrap();
        disk::remove_dir_all(&target).unwrap();
        disk::write(source.join("new"), b"new source contents").unwrap();
        assert!(replay(&mut change, false, &Control::default()).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn cancellation_keeps_source_and_removes_staging() {
        let (root, source, target) = fixture();
        let original = inventory(&source, &Control::default()).unwrap();
        let (source, target) = (
            with_safe_parent(&source).unwrap(),
            with_safe_parent(&target).unwrap(),
        );
        let control = Control::default();
        control.set(Mode::Cancelled);
        let result = copy_tree(&source, &target, &original, &control);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(!target.exists());
        assert!(source.is_dir());
        assert_eq!(disk::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_transferring_a_folder_into_itself() {
        let (_root, source, _) = fixture();
        for moving in [false, true] {
            let target = source.join("empty").join("nested");
            assert!(transfer(&source, &target, moving, &Control::default()).is_err());
            assert!(!target.exists());
        }
    }

    #[test]
    fn rejects_nested_directory_links() {
        let (_root, source, target) = fixture();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, source.join("link")).unwrap();
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(&source, source.join("link")) {
            if error.raw_os_error() == Some(1314) {
                return;
            }
            panic!("could not create test link: {error}");
        }
        assert!(transfer(&source, &target, false, &Control::default()).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn pause_blocks_until_the_operation_resumes() {
        let control = Arc::new(Control::default());
        control.set(Mode::Paused);
        let worker = control.clone();
        let (send, receive) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || send.send(worker.check()).unwrap());
        assert!(receive.recv_timeout(Duration::from_millis(30)).is_err());
        control.set(Mode::Running);
        assert!(
            receive
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_ok()
        );
        thread.join().unwrap();
    }

    #[test]
    fn compact_inventory_orders_and_compares_independently_of_insertion_order() {
        let dummy = |dir: bool, bytes: u64| Stamp {
            directory: dir,
            bytes,
            modified: SystemTime::UNIX_EPOCH,
            identity: (1, u128::from(bytes)),
            permissions: 0,
        };
        let mut a = Inventory::default();
        a.push(Path::new("sub/file.txt"), dummy(false, 42)).unwrap();
        a.push(Path::new(""), dummy(true, 0)).unwrap();
        a.push(Path::new("sub"), dummy(true, 0)).unwrap();
        a.finish();

        let mut b = Inventory::default();
        b.push(Path::new(""), dummy(true, 0)).unwrap();
        b.push(Path::new("sub"), dummy(true, 0)).unwrap();
        b.push(Path::new("sub/file.txt"), dummy(false, 42)).unwrap();
        b.finish();

        assert_eq!(a, b);
        assert_eq!(a.total_bytes(), 42);
        let ordered: Vec<&Path> = a.iter().map(|(p, _)| p).collect();
        assert_eq!(
            ordered,
            vec![Path::new(""), Path::new("sub"), Path::new("sub/file.txt")]
        );
    }

    #[test]
    fn copy_undo_budget_skips_oversized_and_evicts_oldest_copies_preserving_moves() {
        let dummy_stamp = Stamp {
            directory: false,
            bytes: 1,
            modified: SystemTime::UNIX_EPOCH,
            identity: (1, 1),
            permissions: 0,
        };
        let make_copy = |count: usize, tag: &str| {
            let mut inv = Inventory::with_capacity(count, count * 8);
            for i in 0..count {
                inv.push(Path::new(&format!("f{i}")), dummy_stamp.clone())
                    .unwrap();
            }
            inv.finish();
            Change {
                source: PathBuf::from(format!("/src/{tag}")),
                target: PathBuf::from(format!("/dst/{tag}")),
                kind: ChangeKind::Copy {
                    source: inv.clone(),
                    target: inv,
                },
            }
        };
        let make_move = |tag: &str| Change {
            source: PathBuf::from(format!("/src/{tag}")),
            target: PathBuf::from(format!("/dst/{tag}")),
            kind: ChangeKind::Move(dummy_stamp.clone()),
        };

        let mut transfers = Transfers::default();
        transfers.push_history(true, make_move("m1"));
        // Oversized copy (> MAX_COPY_UNDO_ENTRIES) is skipped.
        transfers.push_history(true, make_copy(MAX_COPY_UNDO_ENTRIES + 1, "huge"));
        assert_eq!(transfers.undo.len(), 1);
        assert_eq!(transfers.retained_copy_entries(), 0);

        // Add two 20k copies and a move: 40k <= 50k, all kept.
        transfers.push_history(true, make_copy(20_000, "c1"));
        transfers.push_history(true, make_move("m2"));
        transfers.push_history(true, make_copy(20_000, "c2"));
        assert_eq!(transfers.undo.len(), 4);
        assert_eq!(transfers.retained_copy_entries(), 40_000);

        // Adding a third 20k copy pushes total to 60k > 50k: evicts oldest copy (c1) while keeping m1 and m2.
        transfers.push_history(true, make_copy(20_000, "c3"));
        assert_eq!(transfers.retained_copy_entries(), 40_000);
        let tags: Vec<String> = transfers
            .undo
            .iter()
            .map(|c| c.source.to_string_lossy().into_owned())
            .collect();
        assert_eq!(tags, vec!["/src/m1", "/src/m2", "/src/c2", "/src/c3"]);
    }
}

#[cfg(test)]
mod transfer_policy_tests {
    use super::*;
    #[test]
    fn decisions_keep_both_skip_or_backup_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        disk::write(&a, "A").unwrap();
        disk::write(&b, "B").unwrap();
        for choice in [Resolution::Skip, Resolution::Keep, Resolution::Replace] {
            let control = Control { interactive: true, ..Default::default() };
            *control.conflict.lock().unwrap() = Conflict { choice: Some(choice), all: true, path: None };
            let copied = transfer_item(&a, &b, false, &control).unwrap();
            assert_eq!(copied.is_none(), choice == Resolution::Skip);
        }
        assert_eq!(disk::read(&b).unwrap(), b"A");
        assert_eq!(disk::read(dir.path().join("b (2).txt")).unwrap(), b"A");
        assert_eq!(disk::read(dir.path().join("b (3).txt")).unwrap(), b"B");
    }
    #[test]
    fn verification_refuses_same_size_different_content() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        disk::write(&a, "A").unwrap();
        disk::write(&b, "B").unwrap();
        let c = Control::default();
        let check = || verify_contents(&a, &b, &inventory(&a, &c).unwrap(), &inventory(&b, &c).unwrap(), &c);
        assert!(check().is_err());
        disk::write(&b, "A").unwrap();
        check().unwrap();
    }
}
