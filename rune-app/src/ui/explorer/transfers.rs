use super::{AppState, Explorer, MachineTab, Palette, Tx, actions, button, format_bytes, fs, load, storage};
use super::actions::Action;
use rune::{El, col, el, row, text};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs::{self as disk, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime},
};

const HISTORY_LIMIT: usize = 16;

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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Running,
    Paused,
    Cancelled,
    Finishing,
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
    progress: Mutex<Progress>,
    wake: Condvar,
}

impl Control {
    fn check(&self) -> io::Result<()> {
        let mut progress = self.progress.lock().unwrap();
        while progress.mode == Mode::Paused {
            progress = self.wake.wait(progress).unwrap();
        }
        if progress.mode == Mode::Cancelled {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        Ok(())
    }

    fn finish(&self) -> io::Result<()> {
        let mut progress = self.progress.lock().unwrap();
        while progress.mode == Mode::Paused {
            progress = self.wake.wait(progress).unwrap();
        }
        if progress.mode == Mode::Cancelled {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        progress.mode = Mode::Finishing;
        Ok(())
    }

    fn next(&self, index: usize) {
        let mut progress = self.progress.lock().unwrap();
        if progress.mode == Mode::Finishing {
            progress.mode = Mode::Running;
        }
        progress.index = index;
        progress.total = None;
        progress.bytes = 0;
        progress.elapsed = Duration::ZERO;
    }

    fn set(&self, mode: Mode) {
        let mut progress = self.progress.lock().unwrap();
        if matches!(progress.mode, Mode::Running | Mode::Paused) {
            progress.mode = mode;
            self.wake.notify_all();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    directory: bool,
    bytes: u64,
    modified: SystemTime,
    identity: (u64, u128),
    permissions: u32,
}

type Inventory = BTreeMap<PathBuf, Stamp>;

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
        let mut flags = 0;
        if attributes_only {
            flags |= FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0;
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

fn with_safe_parent(path: &Path) -> io::Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing parent folder."))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Missing file name."))?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if name.encode_wide().any(|unit| unit == u16::from(b':')) {
            return Err(io::Error::other(
                "Alternate data stream paths are unsupported.",
            ));
        }
    }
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
    let root_stamp = stamp_path(root)?;
    let device = root_stamp.identity.0;
    let mut found = BTreeMap::new();
    let mut directories = HashSet::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        control.check()?;
        let path = with_safe_parent(&join_relative(root, &relative))?;
        let item = stamp_path(&path)?;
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
                pending.push(relative.join(child?.file_name()));
            }
        }
        found.insert(relative, item);
    }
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
    control.progress.lock().unwrap().total = Some(
        source_inventory
            .values()
            .fold(0u64, |total, item| total.saturating_add(item.bytes)),
    );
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
        for (relative, original) in source_inventory {
            control.check()?;
            let input = with_safe_parent(&join_relative(source, relative))?;
            let output = join_relative(&staged, relative);
            if stamp_path(&input)? != *original {
                return Err(io::Error::other("The source changed during the copy."));
            }
            if original.directory {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    disk::DirBuilder::new()
                        .mode((original.permissions & 0o777) | 0o700)
                        .create(output)?;
                }
                #[cfg(windows)]
                disk::create_dir(output)?;
                continue;
            }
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
            let mut output = options.open(output)?;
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
                let mut progress = control.progress.lock().unwrap();
                progress.bytes += count as u64;
                progress.elapsed += start.elapsed();
            }
            if written != original.bytes || stamp(&input, file.metadata()?, Some(&file))? != *original {
                return Err(io::Error::other("The source changed during the copy."));
            }
            output.set_modified(original.modified)?;
            output.sync_all()?;
        }
        assert_unchanged(&inventory(source, control)?, source_inventory)?;
        let _staged_inventory = inventory(&staged, control)?;
        if directory(parent)? != parent || stamp_path(parent)?.identity != parent_id {
            return Err(io::Error::other(
                "The destination folder changed during the copy.",
            ));
        }
        control.finish()?;
        rename_noreplace(&staged, target)?;
        inventory(target, control)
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

fn transfer(source: &Path, target: &Path, moving: bool, control: &Control) -> io::Result<Change> {
    let source = with_safe_parent(source)?;
    let target = with_safe_parent(target)?;
    let root = stamp_path(&source)?;
    ensure_different_tree(&target, &root)?;
    vacant(&target)?;
    let kind = if moving {
        control.finish()?;
        rename_noreplace(&source, &target).map_err(|error| {
            if error.kind() == io::ErrorKind::CrossesDevices {
                io::Error::other(
                    "This move spans filesystems. Copy the selection to that folder instead.",
                )
            } else {
                error
            }
        })?;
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
            rename_noreplace(&from, to)?;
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
        return Some(match active.control.progress.lock().unwrap().mode {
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

fn push_history(history: &mut VecDeque<Change>, change: Change) {
    if history.len() >= HISTORY_LIMIT {
        history.pop_front();
    }
    history.push_back(change);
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
    let control = Arc::new(Control::default());
    control.progress.lock().unwrap().items = items;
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
                            push_history(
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
                            push_history(&mut changes, change);
                            completed += 1;
                        }
                    }
                } else {
                    for (index, source) in batch.paths.into_iter().enumerate() {
                        control.next(index);
                        control.check().map_err(|error| error.to_string())?;
                        let name = source.file_name().ok_or("Missing source name.")?;
                        let target = destination.join(name);
                        let change = transfer(&source, &target, batch.moving, control)
                            .map_err(|error| describe_error(&source, error))?;
                        push_history(&mut changes, change);
                        completed += 1;
                    }
                }
                Ok::<_, String>(())
            })();
            (changes, completed, result)
        },
        move |state, (changes, completed, result)| {
            if completed > 0 {
                let transfers = &mut state.explorer.transfers;
                transfers.redo.clear();
                for change in changes {
                    push_history(&mut transfers.undo, change);
                }
                refresh(state);
            }
            let result = result
                .map(|()| format!("{label} complete. {completed} item(s)."))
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
                    let stack = if backward {
                        &mut transfers.redo
                    } else {
                        &mut transfers.undo
                    };
                    push_history(stack, change);
                    refresh(state);
                    format!("{label} complete.")
                }
                Err(error) => {
                    let stack = if backward {
                        &mut transfers.undo
                    } else {
                        &mut transfers.redo
                    };
                    push_history(stack, change);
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
    let current = *active.control.progress.lock().unwrap();
    let changed = transfers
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
        let progress = active.control.progress.lock().unwrap();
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
}
