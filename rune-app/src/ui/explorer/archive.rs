//! Archive browsing, Quick Look previews, Compress/Password dialogs, and background
//! compress/extract/verify jobs integrated natively into Explorer.

use super::{
    AppState, MachineTab, Palette, Sort, Tx, ViewTab, button, format_bytes, format_count, fs,
    fs_medium, h_div, icons, load, storage, tool, toolbar, visit,
};
use crate::backend::archive::{
    self, ArchiveError, ArchiveFolderEntry, ArchiveFormat, ArchiveInfo, ArchivePreview,
    ArchiveResult, CompressionLevel, CreateSpec, ExtractDestination, ExtractSpec, JobControl,
    JobMode, JobSnapshot, VerifyResult,
};
use crate::backend::explorer as fs_explorer;
use crate::theme;
use crate::ui::{fs_bold, v_div};
use rune::{
    Color, El, FileDialogOptions, Image, Key, KeyEvent, PointerPress, ScrollSpec, SurfaceFit,
    TextEdit, col, el, memo, row, text, text_input,
};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Pending archive operation waiting on a password prompt.
#[derive(Clone)]
enum PasswordAction {
    Open {
        archive: PathBuf,
    },
    InspectTreemap {
        archive: PathBuf,
    },
    Preview {
        archive: PathBuf,
        entry: String,
    },
    Extract {
        archive: PathBuf,
        destination: ExtractDestination,
        entries: Vec<String>,
        overwrite: bool,
    },
    Verify {
        archive: PathBuf,
    },
}

/// Modal dialog state for creating archives or entering archive passwords.
enum ArchiveDialog {
    Create {
        inputs: Vec<PathBuf>,
        single_file: bool,
        destination_dir: PathBuf,
        name: TextEdit,
        format: ArchiveFormat,
        level: CompressionLevel,
        password: TextEdit,
        error: Option<String>,
    },
    Password {
        archive_name: String,
        action_label: &'static str,
        action: PasswordAction,
        password: TextEdit,
        error: Option<String>,
    },
}

/// Active background compress, extract, or integrity-test job.
struct ActiveJob {
    label: &'static str,
    target_name: String,
    control: JobControl,
}

/// Last finished archive job banner shown above the listing.
struct FinishedJob {
    message: String,
    error: bool,
    open_dir: Option<PathBuf>,
}

/// Preview shown in the right pane while browsing inside an archive.
enum PreviewContent {
    Loading(String),
    Text {
        entry_name: String,
        body: String,
        note: Option<String>,
    },
    Image {
        entry_name: String,
        image: Image,
        size: u64,
        ready: bool,
    },
    Error(String),
}

#[derive(Clone)]
struct ArchiveRowMeta {
    modified: Box<str>,
    packed: Box<str>,
    size: Box<str>,
}

/// Virtual archive browsing session hosted inside the local Explorer tab.
pub(super) struct ArchiveSession {
    pub info: Arc<ArchiveInfo>,
    pub password: Option<String>,
    pub folder: String,
    pub back: Vec<String>,
    pub forward: Vec<String>,
    pub entries: Arc<[ArchiveFolderEntry]>,
    row_meta: RefCell<HashMap<usize, ArchiveRowMeta>>,
    pub order: Vec<usize>,
    pub selected: BTreeSet<usize>,
    pub cursor: Option<usize>,
    pub anchor: Option<usize>,
    preview: Option<PreviewContent>,
    preview_seq: u64,
    preview_rev: u64,
    revision: u64,
    query: String,
    sort: Sort,
    descending: bool,
}

impl ArchiveSession {
    fn new(info: Arc<ArchiveInfo>, password: Option<String>, sort: Sort, descending: bool) -> Self {
        let entries = info.children_at("");
        let order = sort_entries(&entries, "", sort, descending);
        Self {
            info,
            password,
            folder: String::new(),
            back: Vec::new(),
            forward: Vec::new(),
            entries,
            row_meta: RefCell::new(HashMap::new()),
            order,
            selected: BTreeSet::new(),
            cursor: None,
            anchor: None,
            preview: None,
            preview_seq: 0,
            preview_rev: 0,
            revision: 0,
            query: String::new(),
            sort,
            descending,
        }
    }

    fn reload_folder(&mut self, query: &str, sort: Sort, descending: bool) {
        self.entries = self.info.children_at(&self.folder);
        self.row_meta.borrow_mut().clear();
        self.query = query.to_owned();
        self.sort = sort;
        self.descending = descending;
        self.order = sort_entries(&self.entries, query, sort, descending);
        self.revision += 1;
        self.clear_selection();
    }

    fn row_meta(&self, entry_idx: usize) -> ArchiveRowMeta {
        let mut cache = self.row_meta.borrow_mut();
        if let Some(meta) = cache.get(&entry_idx) {
            return meta.clone();
        }
        let entry = &self.entries[entry_idx];
        let modified: Box<str> = entry
            .modified
            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
            .map(|dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default()
            .into();
        let packed: Box<str> = match (entry.packed_size, entry.savings_pct()) {
            (Some(packed), Some(pct)) if pct >= 0.0 => {
                format!("{} (-{pct:.0}%)", format_bytes(packed))
            }
            (Some(packed), Some(pct)) => {
                format!("{} (+{:.0}%)", format_bytes(packed), pct.abs())
            }
            (Some(packed), None) => format_bytes(packed),
            (None, _) => entry.method.as_deref().unwrap_or_default().to_owned(),
        }
        .into();
        let size: Box<str> = if entry.dir && entry.size == 0 {
            "".into()
        } else {
            format_bytes(entry.size).into()
        };
        let meta = ArchiveRowMeta {
            modified,
            packed,
            size,
        };
        cache.insert(entry_idx, meta.clone());
        meta
    }

    fn reorder(&mut self, query: &str, sort: Sort, descending: bool) {
        self.query = query.to_owned();
        self.sort = sort;
        self.descending = descending;
        self.order = sort_entries(&self.entries, query, sort, descending);
        self.revision += 1;
        self.clear_selection();
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.close_preview();
    }

    fn close_preview(&mut self) {
        self.preview = None;
        self.preview_seq += 1;
        self.preview_rev = self.preview_rev.wrapping_add(1);
    }

    fn set_preview(&mut self, content: Option<PreviewContent>) {
        self.preview = content;
        self.preview_rev = self.preview_rev.wrapping_add(1);
    }

    fn entry(&self, row_idx: usize) -> &ArchiveFolderEntry {
        &self.entries[self.order[row_idx]]
    }

    fn select(&mut self, index: usize, toggle: bool, range: bool) {
        if index >= self.order.len() {
            return;
        }
        if !range || self.anchor.is_none() {
            self.anchor = Some(index);
        }
        let previous = self.anchor.unwrap_or(index);
        if !toggle {
            self.selected.clear();
        }
        if range {
            self.selected
                .extend(previous.min(index)..=previous.max(index));
        } else if !self.selected.insert(index) {
            self.selected.remove(&index);
        }
        self.cursor = Some(index);
        self.close_preview();
    }

    fn visit_folder(&mut self, target: String, query: &str, sort: Sort, descending: bool) {
        if self.folder != target {
            self.back.push(std::mem::replace(&mut self.folder, target));
            self.forward.clear();
            self.reload_folder(query, sort, descending);
        }
    }

    fn travel(&mut self, back: bool, query: &str, sort: Sort, descending: bool) -> bool {
        let (from, to) = if back {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        let Some(next) = from.pop() else {
            return false;
        };
        to.push(std::mem::replace(&mut self.folder, next));
        self.reload_folder(query, sort, descending);
        true
    }
}

/// Archive state attached to [`super::Explorer`].
#[derive(Default)]
pub(super) struct ArchiveState {
    pub session: Option<ArchiveSession>,
    dialog: Option<ArchiveDialog>,
    active_job: Option<ActiveJob>,
    last_job: Option<FinishedJob>,
    last_sample: Option<(Instant, JobSnapshot)>,
    opening: bool,
    open_gen: u64,
}

impl ArchiveState {
    pub(super) fn busy(&self) -> bool {
        self.active_job.is_some() || self.opening
    }

    pub(super) fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    pub(super) fn shutdown(&mut self) {
        if let Some(job) = &self.active_job {
            job.control.cancel();
        }
        self.session = None;
        self.dialog = None;
    }

    pub(super) fn close_session(&mut self) {
        self.open_gen += 1;
        self.opening = false;
        self.session = None;
    }
}

pub(super) fn active(state: &AppState) -> bool {
    state.machine_tab == MachineTab::Local && state.explorer.archive.session.is_some()
}

pub(super) fn dialog_open(state: &AppState) -> bool {
    state.explorer.archive.dialog_open()
}

pub(super) fn busy(state: &AppState) -> bool {
    state.explorer.archive.busy()
}

/// Remove stale archive state if its drive is ejected or disconnected.
pub(super) fn drives_removed(state: &mut AppState, removed: &dyn Fn(&Path) -> bool) {
    if state
        .explorer
        .archive
        .session
        .as_ref()
        .is_some_and(|s| removed(&s.info.path))
    {
        state.explorer.archive.close_session();
    }
}

/// Poll active archive job progress and filter/sort updates while browsing an archive.
pub(super) fn poll(state: &mut AppState, tx: &mut Tx) -> bool {
    let mut changed = false;

    if state.machine_tab == MachineTab::Local
        && state.active_tab == ViewTab::Explorer
        && let Some(session) = state.explorer.archive.session.as_mut()
    {
        let query = state.explorer.filter.text.clone();
        let sort = state.explorer.sort;
        let desc = state.explorer.descending;
        if session.query != query || session.sort != sort || session.descending != desc {
            session.reorder(&query, sort, desc);
            changed = true;
        }
        if let Some(PreviewContent::Image { image, ready, .. }) = session.preview.as_mut() {
            let now_ready = image.is_ready();
            if std::mem::replace(ready, now_ready) != now_ready {
                changed = true;
            }
        }
    }

    if state.shell.hidden {
        return changed;
    }
    let arch = &mut state.explorer.archive;
    let Some(job) = &arch.active_job else {
        return changed;
    };
    let interval = Duration::from_millis(120);
    if let Some((at, _)) = &arch.last_sample {
        let elapsed = at.elapsed();
        if elapsed < interval {
            tx.wake_after(interval - elapsed);
            return changed;
        }
    }
    let snap = job.control.snapshot();
    let progressed = arch
        .last_sample
        .as_ref()
        .is_none_or(|(_, prev)| *prev != snap);
    arch.last_sample = Some((Instant::now(), snap));
    tx.wake_after(interval);
    changed || progressed
}

/// Open an archive for browsing inside the Explorer tab.
pub fn open_archive(state: &mut AppState, path: PathBuf) {
    state.machine_tab = MachineTab::Local;
    state.set_tab(ViewTab::Explorer);
    if let Some(parent) = path.parent().filter(|p| p.is_absolute()) {
        let parent_str = parent.to_string_lossy().into_owned();
        if state.explorer.target != Some((MachineTab::Local, true))
            || state.explorer.local.items.is_empty()
            || state.explorer.path() != parent_str
        {
            super::browse_hit(state, &path.to_string_lossy(), false);
        }
    }
    open_archive_with_password(state, path, None);
}

fn open_archive_with_password(state: &mut AppState, path: PathBuf, password: Option<String>) {
    state.explorer.archive.open_gen += 1;
    let generation = state.explorer.archive.open_gen;
    state.explorer.archive.opening = true;
    state.explorer.close_preview();
    let pw = password.clone();
    let target = path.clone();
    storage::bg(
        state,
        "archive-inspect",
        move || archive::inspect(&target, pw.as_deref()),
        move |state, result| {
            if state.explorer.archive.open_gen != generation {
                return;
            }
            state.explorer.archive.opening = false;
            match result {
                Ok(info) => {
                    let sort = state.explorer.sort;
                    let desc = state.explorer.descending;
                    state.explorer.filter = TextEdit::default();
                    state.explorer.query.clear();
                    state.explorer.archive.session =
                        Some(ArchiveSession::new(Arc::new(info), password, sort, desc));
                }
                Err(err) if err.is_password_error() => {
                    let wrong = matches!(err, ArchiveError::WrongPassword);
                    prompt_password(
                        state,
                        &path,
                        "Open archive",
                        PasswordAction::Open { archive: path.clone() },
                        wrong.then(|| "Incorrect password. Try again.".into()),
                    );
                }
                Err(err) => storage::toast_error(state, err.to_string()),
            }
        },
    );
}

/// Exit the active archive back to its containing local folder.
pub(super) fn exit_archive(state: &mut AppState) {
    if state.explorer.archive.session.is_some() {
        state.explorer.archive.close_session();
        state.explorer.filter = TextEdit::default();
        state.explorer.query.clear();
        load(state, false);
    }
}

/// Inspect an archive on a background thread and open its read-only treemap in Storage.
pub fn inspect_archive_in_storage(state: &mut AppState, path: PathBuf, password: Option<String>) {
    let pw = password.clone();
    let target = path.clone();
    storage::bg(
        state,
        "archive-treemap-inspect",
        move || archive::inspect(&target, pw.as_deref()),
        move |state, result| match result {
            Ok(info) => storage::open_archive_treemap(state, Arc::new(info)),
            Err(err) if err.is_password_error() => {
                let wrong = matches!(err, ArchiveError::WrongPassword);
                prompt_password(
                    state,
                    &path,
                    "Inspect in Storage",
                    PasswordAction::InspectTreemap {
                        archive: path.clone(),
                    },
                    wrong.then(|| "Incorrect password. Try again.".into()),
                );
            }
            Err(err) => storage::toast_error(state, err.to_string()),
        },
    );
}

fn unique_archive_name(dir: &Path, stem: &str, ext: &str) -> String {
    let base = format!("{stem}.{ext}");
    if std::fs::symlink_metadata(dir.join(&base)).is_err() {
        return base;
    }
    for n in 2..=999 {
        let candidate = format!("{stem}-{n}.{ext}");
        if std::fs::symlink_metadata(dir.join(&candidate)).is_err() {
            return candidate;
        }
    }
    base
}

/// Open the Create Archive modal for one or more local paths.
pub fn open_create_dialog(state: &mut AppState, inputs: Vec<PathBuf>, destination_dir: PathBuf) {
    if inputs.is_empty() {
        return;
    }
    if state.explorer.archive.active_job.is_some() {
        return storage::toast_error(state, "Wait for the current archive operation to finish.");
    }
    let default_stem = if inputs.len() == 1 {
        inputs[0]
            .file_stem()
            .or_else(|| inputs[0].file_name())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Archive")
            .to_owned()
    } else {
        destination_dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Archive")
            .to_owned()
    };
    let format = ArchiveFormat::Zip;
    let single_file = inputs.len() == 1 && inputs[0].is_file();
    let initial_name = unique_archive_name(&destination_dir, &default_stem, format.extension());
    state.explorer.archive.dialog = Some(ArchiveDialog::Create {
        inputs,
        single_file,
        destination_dir,
        name: TextEdit::new(initial_name),
        format,
        level: CompressionLevel::Normal,
        password: TextEdit::default(),
        error: None,
    });
}

fn prompt_password(
    state: &mut AppState,
    archive: &Path,
    action_label: &'static str,
    action: PasswordAction,
    error: Option<String>,
) {
    let archive_name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_owned();
    state.explorer.archive.dialog = Some(ArchiveDialog::Password {
        archive_name,
        action_label,
        action,
        password: TextEdit::default(),
        error,
    });
}

/// Launch extraction of an archive (or selected entries) to the chosen destination.
pub fn start_extract(
    state: &mut AppState,
    archive_path: PathBuf,
    destination: ExtractDestination,
    entries: Vec<String>,
    password: Option<String>,
    overwrite: bool,
) {
    if state.explorer.archive.active_job.is_some() {
        return storage::toast_error(state, "Wait for the current archive operation to finish.");
    }
    let target_name = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_owned();
    let control = JobControl::new();
    let worker_control = control.clone();
    let spec = ExtractSpec {
        archive: archive_path.clone(),
        destination: destination.clone(),
        password: password.clone(),
        entries: entries.clone(),
        overwrite,
        threads: 0,
        max_output_bytes: None,
    };
    state.explorer.archive.active_job = Some(ActiveJob {
        label: "Extracting",
        target_name,
        control,
    });
    state.explorer.archive.last_job = None;
    state.explorer.archive.last_sample = None;

    storage::bg(
        state,
        "archive-extract",
        move || archive::extract(&spec, &worker_control),
        move |state, result| {
            state.explorer.archive.active_job = None;
            state.explorer.archive.last_sample = None;
            match result {
                Ok(res) => {
                    let msg = format_operation_summary("Extracted", &res);
                    state.explorer.archive.last_job = Some(FinishedJob {
                        message: msg.clone(),
                        error: false,
                        open_dir: Some(res.output),
                    });
                    if state.machine_tab == MachineTab::Local
                        && state.explorer.archive.session.is_none()
                    {
                        load(state, false);
                    }
                    storage::toast(state, msg);
                }
                Err(err) if err.is_password_error() => {
                    let wrong = matches!(err, ArchiveError::WrongPassword);
                    prompt_password(
                        state,
                        &archive_path,
                        "Extract",
                        PasswordAction::Extract {
                            archive: archive_path.clone(),
                            destination,
                            entries,
                            overwrite,
                        },
                        wrong.then(|| "Incorrect password. Try again.".into()),
                    );
                }
                Err(err) => {
                    let msg = err.to_string();
                    state.explorer.archive.last_job = Some(FinishedJob {
                        message: msg.clone(),
                        error: !err.is_cancelled(),
                        open_dir: None,
                    });
                    if err.is_cancelled() {
                        storage::toast(state, msg);
                    } else {
                        storage::toast_error(state, msg);
                    }
                }
            }
        },
    );
}

/// Ask the user for a target folder via the native folder picker, then extract there.
pub fn extract_to_picked_folder(
    state: &mut AppState,
    archive_path: PathBuf,
    entries: Vec<String>,
    password: Option<String>,
    tx: &mut Tx,
) {
    if state.explorer.archive.active_job.is_some() {
        return storage::toast_error(state, "Wait for the current archive operation to finish.");
    }
    let options = FileDialogOptions {
        title: "Choose extraction folder".into(),
        directory: archive_path.parent().map(Path::to_path_buf),
        ..Default::default()
    };
    tx.open_folder(options, move |state: &mut AppState, picked, _| match picked {
        Ok(Some(folder)) => start_extract(
            state,
            archive_path,
            ExtractDestination::Directory(folder),
            entries,
            password,
            false,
        ),
        Ok(None) => {}
        Err(err) => storage::toast_error(state, err.to_string()),
    });
}

/// Run an integrity test on an archive without writing files to disk.
pub fn start_verify(state: &mut AppState, archive_path: PathBuf, password: Option<String>) {
    if state.explorer.archive.active_job.is_some() {
        return storage::toast_error(state, "Wait for the current archive operation to finish.");
    }
    let target_name = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_owned();
    let control = JobControl::new();
    let worker_control = control.clone();
    let target = archive_path.clone();
    let pw = password.clone();
    state.explorer.archive.active_job = Some(ActiveJob {
        label: "Testing",
        target_name,
        control,
    });
    state.explorer.archive.last_job = None;
    state.explorer.archive.last_sample = None;

    storage::bg(
        state,
        "archive-verify",
        move || archive::verify(&target, pw.as_deref(), &worker_control),
        move |state, result| {
            state.explorer.archive.active_job = None;
            state.explorer.archive.last_sample = None;
            match result {
                Ok(res) => {
                    let msg = format_verify_summary(&res);
                    state.explorer.archive.last_job = Some(FinishedJob {
                        message: msg.clone(),
                        error: false,
                        open_dir: None,
                    });
                    storage::toast(state, msg);
                }
                Err(err) if err.is_password_error() => {
                    let wrong = matches!(err, ArchiveError::WrongPassword);
                    prompt_password(
                        state,
                        &archive_path,
                        "Test integrity",
                        PasswordAction::Verify {
                            archive: archive_path.clone(),
                        },
                        wrong.then(|| "Incorrect password. Try again.".into()),
                    );
                }
                Err(err) => {
                    let msg = err.to_string();
                    state.explorer.archive.last_job = Some(FinishedJob {
                        message: msg.clone(),
                        error: !err.is_cancelled(),
                        open_dir: None,
                    });
                    if err.is_cancelled() {
                        storage::toast(state, msg);
                    } else {
                        storage::toast_error(state, msg);
                    }
                }
            }
        },
    );
}

fn start_create(state: &mut AppState, spec: CreateSpec) {
    if state.explorer.archive.active_job.is_some() {
        return storage::toast_error(state, "Wait for the current archive operation to finish.");
    }
    let target_name = spec
        .output
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_owned();
    let control = JobControl::new();
    let worker_control = control.clone();
    state.explorer.archive.active_job = Some(ActiveJob {
        label: "Compressing",
        target_name,
        control,
    });
    state.explorer.archive.last_job = None;
    state.explorer.archive.last_sample = None;

    storage::bg(
        state,
        "archive-create",
        move || archive::create(&spec, &worker_control),
        move |state, result| {
            state.explorer.archive.active_job = None;
            state.explorer.archive.last_sample = None;
            match result {
                Ok(res) => {
                    let msg = format_operation_summary("Created", &res);
                    state.explorer.archive.last_job = Some(FinishedJob {
                        message: msg.clone(),
                        error: false,
                        open_dir: res.output.parent().map(Path::to_path_buf),
                    });
                    if state.machine_tab == MachineTab::Local
                        && state.explorer.archive.session.is_none()
                    {
                        load(state, false);
                    }
                    storage::toast(state, msg);
                }
                Err(err) => {
                    let msg = err.to_string();
                    state.explorer.archive.last_job = Some(FinishedJob {
                        message: msg.clone(),
                        error: !err.is_cancelled(),
                        open_dir: None,
                    });
                    if err.is_cancelled() {
                        storage::toast(state, msg);
                    } else {
                        storage::toast_error(state, msg);
                    }
                }
            }
        },
    );
}

fn preview_selected(state: &mut AppState) {
    let Some(session) = state.explorer.archive.session.as_mut() else {
        return;
    };
    if session.preview.is_some() {
        session.close_preview();
        return;
    }
    let Some(&index) = session.selected.first() else {
        return;
    };
    let entry = session.entry(index).clone();
    if entry.dir {
        session.set_preview(Some(PreviewContent::Text {
            entry_name: entry.name.to_string(),
            body: format!(
                "{}\n\n{} in {} file(s){}",
                entry.full_path,
                format_bytes(entry.size),
                format_count(entry.child_files),
                entry
                    .packed_size
                    .map(|p| format!("\nPacked: {}", format_bytes(p)))
                    .unwrap_or_default()
            ),
            note: None,
        }));
        return;
    }
    let archive_path = session.info.path.clone();
    let password = session.password.clone();
    preview_entry_with_password(state, archive_path, entry.full_path.to_string(), password);
}

fn preview_entry_with_password(
    state: &mut AppState,
    archive_path: PathBuf,
    entry_path: String,
    password: Option<String>,
) {
    let Some(session) = state.explorer.archive.session.as_mut() else {
        return;
    };
    session.preview_seq += 1;
    let seq = session.preview_seq;
    let entry_name = entry_path
        .rsplit('/')
        .next()
        .unwrap_or(&entry_path)
        .to_owned();
    session.set_preview(Some(PreviewContent::Loading(entry_name.clone())));

    let target = archive_path.clone();
    let entry = entry_path.clone();
    let pw = password.clone();
    storage::bg(
        state,
        "archive-preview",
        move || archive::preview(&target, &entry, pw.as_deref()),
        move |state, result| {
            let Some(session) = state.explorer.archive.session.as_mut() else {
                return;
            };
            if session.preview_seq != seq {
                return;
            }
            match result {
                Ok(ArchivePreview::Text {
                    content,
                    truncated,
                    total_size,
                }) => {
                    let note = truncated.then(|| {
                        format!(
                            "Showing the first {} of {}.",
                            format_bytes(archive::MAX_TEXT_BYTES as u64),
                            format_bytes(total_size)
                        )
                    });
                    session.set_preview(Some(PreviewContent::Text {
                        entry_name,
                        body: content,
                        note,
                    }));
                }
                Ok(ArchivePreview::Image {
                    bytes, total_size, ..
                }) => {
                    let image = state.explorer.media.load_bytes(bytes);
                    if let Some(session) = state.explorer.archive.session.as_mut()
                        && session.preview_seq == seq
                    {
                        let ready = image.is_ready();
                        session.set_preview(Some(PreviewContent::Image {
                            entry_name,
                            image,
                            size: total_size,
                            ready,
                        }));
                    }
                }
                Ok(ArchivePreview::Binary { hex, total_size, note }) => {
                    session.set_preview(Some(PreviewContent::Text {
                        entry_name,
                        body: hex,
                        note: Some(format!("{note} ({})", format_bytes(total_size))),
                    }));
                }
                Err(err) if err.is_password_error() => {
                    session.set_preview(None);
                    let wrong = matches!(err, ArchiveError::WrongPassword);
                    prompt_password(
                        state,
                        &archive_path,
                        "Preview entry",
                        PasswordAction::Preview {
                            archive: archive_path.clone(),
                            entry: entry_path,
                        },
                        wrong.then(|| "Incorrect password. Try again.".into()),
                    );
                }
                Err(err) => {
                    session.set_preview(Some(PreviewContent::Error(err.to_string())));
                }
            }
        },
    );
}

fn activate_entry(state: &mut AppState, index: usize) {
    let Some(session) = state.explorer.archive.session.as_mut() else {
        return;
    };
    if index >= session.order.len() {
        return;
    }
    let entry = session.entry(index).clone();
    if entry.dir {
        let query = state.explorer.filter.text.clone();
        let sort = state.explorer.sort;
        let desc = state.explorer.descending;
        session.visit_folder(entry.full_path.to_string(), &query, sort, desc);
    } else {
        session.select(index, false, false);
        preview_selected(state);
    }
}

fn go_up(state: &mut AppState) {
    let query = state.explorer.filter.text.clone();
    let sort = state.explorer.sort;
    let desc = state.explorer.descending;
    let Some(session) = state.explorer.archive.session.as_mut() else {
        return;
    };
    if session.folder.is_empty() {
        exit_archive(state);
    } else {
        let parent = session
            .folder
            .rsplit_once('/')
            .map(|(p, _)| p.to_owned())
            .unwrap_or_default();
        session.visit_folder(parent, &query, sort, desc);
    }
}

pub(super) fn side_button(state: &mut AppState, back: bool) -> bool {
    let query = state.explorer.filter.text.clone();
    let sort = state.explorer.sort;
    let desc = state.explorer.descending;
    let Some(session) = state.explorer.archive.session.as_mut() else {
        return false;
    };
    if session.travel(back, &query, sort, desc) {
        return true;
    }
    if back {
        exit_archive(state);
        return true;
    }
    false
}

/// Handle keyboard events while browsing inside an archive.
pub(super) fn key(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if !active(state) {
        return false;
    }
    let typing = tx.text_focused();
    match &event.key {
        Key::Escape => {
            if let Some(session) = state.explorer.archive.session.as_mut() {
                if session.preview.is_some() {
                    session.close_preview();
                    return true;
                }
            }
            if !state.explorer.filter.text.is_empty() {
                state.explorer.filter = TextEdit::default();
                tx.blur();
                return true;
            }
            exit_archive(state);
            true
        }
        _ if event.is_command('f') => {
            tx.focus("browse-filter", true);
            true
        }
        Key::Left | Key::Right if event.mods.alt => {
            let query = state.explorer.filter.text.clone();
            let sort = state.explorer.sort;
            let desc = state.explorer.descending;
            if let Some(session) = state.explorer.archive.session.as_mut() {
                if !session.travel(event.key == Key::Left, &query, sort, desc)
                    && event.key == Key::Left
                {
                    exit_archive(state);
                }
            }
            true
        }
        Key::Up if event.mods.alt => {
            go_up(state);
            true
        }
        _ if typing => false,
        _ if event.is_command('a') => {
            if let Some(session) = state.explorer.archive.session.as_mut() {
                session.clear_selection();
                session.selected.extend(0..session.order.len());
            }
            true
        }
        _ if event.mods.cmd || event.mods.alt || event.mods.ctrl || event.mods.logo => false,
        Key::Backspace => {
            go_up(state);
            true
        }
        Key::Text(v) if v == " " => {
            preview_selected(state);
            true
        }
        Key::Enter => {
            if let Some(index) = state
                .explorer
                .archive
                .session
                .as_ref()
                .and_then(|s| s.cursor)
            {
                activate_entry(state, index);
            }
            true
        }
        Key::Down | Key::Up | Key::Home | Key::End => {
            if let Some(session) = state.explorer.archive.session.as_mut()
                && !session.order.is_empty()
            {
                let last = session.order.len() - 1;
                let index = match event.key {
                    Key::Home => 0,
                    Key::End => last,
                    Key::Up => session.cursor.unwrap_or(0).saturating_sub(1),
                    _ => session.cursor.map_or(0, |i| (i + 1).min(last)),
                };
                session.select(index, false, event.mods.shift);
                tx.scroll_into_view(format!("archive-row-{index}"));
            }
            true
        }
        _ => false,
    }
}

/// Footer status text when browsing inside an archive.
pub(super) fn footer(state: &AppState) -> Option<String> {
    let session = state.explorer.archive.session.as_ref()?;
    if state.machine_tab != MachineTab::Local {
        return None;
    }
    let info = &session.info;
    let mut line = format!(
        "{} archive ({}) · {} ({} packed)",
        info.format.label(),
        format_bytes(info.file_size),
        format_bytes(info.total_size),
        format_bytes(info.total_packed)
    );
    if info.total_size > 0 && info.total_packed <= info.total_size {
        let pct = (1.0 - info.total_packed as f64 / info.total_size as f64) * 100.0;
        line.push_str(&format!(" · -{pct:.1}%"));
    }
    if info.folders > 0 {
        line.push_str(&format!(
            " · {} files, {} folders",
            format_count(info.files),
            format_count(info.folders)
        ));
    }
    line.push_str(&format!(
        " · {} visible",
        format_count(session.order.len())
    ));
    if !session.selected.is_empty() {
        line.push_str(&format!(
            " · {} selected",
            format_count(session.selected.len())
        ));
    }
    if info.encrypted {
        line.push_str(" · Encrypted");
    }
    Some(line)
}

/// Active/completed archive operation banner rendered inside Explorer.
pub(super) fn job_panel(state: &AppState, palette: Palette) -> Option<El> {
    if state.machine_tab != MachineTab::Local {
        return None;
    }
    let arch = &state.explorer.archive;
    if arch.active_job.is_none() && arch.last_job.is_none() {
        return None;
    }
    let mut panel = col().gap(3.0).px(8.0).py(5.0).fill(palette.surface);

    if let Some(job) = &arch.active_job {
        let snap = job.control.snapshot();
        let state_label = match snap.mode {
            JobMode::Running => {
                if snap.current.is_empty() {
                    "Preparing".to_owned()
                } else {
                    snap.current.clone()
                }
            }
            JobMode::Paused => "Paused".to_owned(),
            JobMode::Cancelled => "Cancelling".to_owned(),
        };
        let mut label = format!("{} {} · {state_label}", job.label, job.target_name);
        if snap.files_total > 0 {
            label.push_str(&format!(
                " · {}/{} files",
                format_count(snap.files_done as usize),
                format_count(snap.files_total as usize)
            ));
        }
        if snap.bytes_total > 0 {
            label.push_str(&format!(
                " · {} / {}",
                format_bytes(snap.bytes_done),
                format_bytes(snap.bytes_total)
            ));
        } else if snap.bytes_done > 0 {
            label.push_str(&format!(" · {}", format_bytes(snap.bytes_done)));
        }
        let speed = snap.speed_bytes_per_sec();
        if snap.mode == JobMode::Running && speed >= 1024.0 {
            label.push_str(&format!(" · {}/s", format_bytes(speed as u64)));
            if let Some(eta) = snap.eta() {
                label.push_str(&format!(" · {} left", format_duration(eta)));
            }
        }

        let mut controls = row().gap(4.0).center_y().child(
            text(label)
                .font(fs(12.0))
                .color(palette.text_muted)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
        if snap.mode == JobMode::Paused {
            controls = controls.child(
                button("Resume", palette, |s| {
                    if let Some(job) = &s.explorer.archive.active_job {
                        job.control.resume();
                    }
                })
                .key("archive-job-resume"),
            );
        } else if snap.mode == JobMode::Running {
            controls = controls.child(
                button("Pause", palette, |s| {
                    if let Some(job) = &s.explorer.archive.active_job {
                        job.control.pause();
                    }
                })
                .key("archive-job-pause"),
            );
        }
        if matches!(snap.mode, JobMode::Running | JobMode::Paused) {
            controls = controls.child(
                button("Cancel", palette, |s| {
                    if let Some(job) = &s.explorer.archive.active_job {
                        job.control.cancel();
                    }
                })
                .key("archive-job-cancel"),
            );
        }
        panel = panel.child(controls);
        let frac = snap.fraction();
        panel = panel.child(
            row()
                .h(3.0)
                .w_full()
                .fill(palette.border)
                .child(el().w_frac(frac).h_full().fill(palette.accent)),
        );
    }

    if let Some(done) = arch.last_job.as_ref().filter(|_| arch.active_job.is_none()) {
        let mut status = row().gap(4.0).center_y().child(
            text(done.message.clone())
                .font(fs(12.0))
                .color(if done.error {
                    palette.error_fg
                } else {
                    palette.text_muted
                })
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
        if let Some(dir) = &done.open_dir {
            let dest = dir.to_string_lossy().into_owned();
            status = status.child(button("Open folder", palette, move |s| {
                s.explorer.archive.close_session();
                visit(s, dest.clone());
            }));
        }
        status = status.child(button("Dismiss", palette, |s| {
            s.explorer.archive.last_job = None;
        }));
        panel = panel.child(status);
    }

    Some(panel)
}

/// Full Explorer body rendered when an archive is open for browsing.
pub(super) fn view(state: &AppState, palette: Palette, width: f32) -> Option<El> {
    if state.machine_tab != MachineTab::Local {
        return None;
    }
    let session = state.explorer.archive.session.as_ref()?;
    let info = &session.info;
    let preview_width = (width * 0.40).clamp(180.0, 320.0);
    let table_width = width - if session.preview.is_some() {
        preview_width + 1.0
    } else {
        0.0
    };

    let archive_name = info
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_owned();

    // Navigation bar with archive breadcrumbs and filter input.
    let mut crumbs = row()
        .grow(1.0)
        .min_w(0.0)
        .h(32.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .scroll_x()
        .radius(5.0)
        .fill(palette.input_bg)
        .border(1.0, palette.input)
        .child(icons::archive(15.0, palette.accent_text));

    if let Some(parent) = info.path.parent() {
        let parent_label = parent
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| parent.to_string_lossy().into_owned());
        crumbs = crumbs
            .child(button(&parent_label, palette, exit_archive).key("archive-crumb-parent"))
            .child(icons::chev_right(12.0, palette.text_faint));
    }
    crumbs = crumbs.child(
        button(&archive_name, palette, |s| {
            let query = s.explorer.filter.text.clone();
            let sort = s.explorer.sort;
            let desc = s.explorer.descending;
            if let Some(sess) = s.explorer.archive.session.as_mut() {
                sess.visit_folder(String::new(), &query, sort, desc);
            }
        })
        .key("archive-crumb-root"),
    );

    if !session.folder.is_empty() {
        let mut accum = String::new();
        for (i, part) in session.folder.split('/').enumerate() {
            if !accum.is_empty() {
                accum.push('/');
            }
            accum.push_str(part);
            let target = accum.clone();
            crumbs = crumbs
                .child(icons::chev_right(12.0, palette.text_faint))
                .child(
                    button(part, palette, move |s| {
                        let query = s.explorer.filter.text.clone();
                        let sort = s.explorer.sort;
                        let desc = s.explorer.descending;
                        if let Some(sess) = s.explorer.archive.session.as_mut() {
                            sess.visit_folder(target.clone(), &query, sort, desc);
                        }
                    })
                    .key(format!("archive-crumb-{i}")),
                );
        }
    }

    let filter_width = (width * 0.24).clamp(140.0, 240.0);
    let nav_bar = toolbar(palette)
        .h(42.0)
        .child(
            tool("Back (Alt+Left)", icons::back(16.0, palette.text), palette).on_press(|s| {
                side_button(s, true);
            }),
        )
        .child(
            tool(
                "Forward (Alt+Right)",
                icons::forward(
                    16.0,
                    if session.forward.is_empty() {
                        palette.text_faint
                    } else {
                        palette.text
                    },
                ),
                palette,
            )
            .disabled(session.forward.is_empty())
            .focusable(!session.forward.is_empty())
            .on_press(|s| {
                side_button(s, false);
            }),
        )
        .child(tool("Parent folder (Alt+Up)", icons::up(16.0, palette.text), palette).on_press(go_up))
        .child(crumbs)
        .child(
            row()
                .w(filter_width)
                .h(32.0)
                .center_y()
                .gap(6.0)
                .px(8.0)
                .radius(5.0)
                .fill(palette.input_bg)
                .border(1.0, palette.input)
                .child(icons::search(15.0, palette.text_muted))
                .child(
                    text_input(&state.explorer.filter, fs(13.0))
                        .key("browse-filter")
                        .label("Filter archive")
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .color(palette.text)
                        .placeholder("Filter archive", palette.text_faint)
                        .on_edit(|s: &mut AppState| &mut s.explorer.filter)
                        .on_submit(|_: &mut AppState, tx| tx.blur()),
                ),
        );

    // Archive action strip.
    let job_busy = state.explorer.archive.active_job.is_some();
    let has_selection = !session.selected.is_empty();
    let single_selection = session.selected.len() == 1;
    let archive_path = info.path.clone();
    let session_pw = session.password.clone();

    let action_btn = |key: &str, label: &str, enabled: bool| {
        row()
            .key(key.to_owned())
            .role("button")
            .label(label.to_owned())
            .focusable(enabled)
            .disabled(!enabled)
            .h(28.0)
            .px(9.0)
            .center_y()
            .radius(5.0)
            .hover(palette.hover)
            .child(
                text(label.to_owned())
                    .font(fs_medium(12.0))
                    .color(if enabled {
                        palette.text
                    } else {
                        palette.text_faint
                    }),
            )
    };

    let action_bar = toolbar(palette)
        .child(
            row()
                .scroll_x()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .gap(4.0)
                .child(
                    action_btn("archive-exit", "Back to folder", true)
                        .on_press(exit_archive),
                )
                .child(el().w(1.0).h(18.0).fill(palette.border))
                .child(
                    action_btn("archive-extract-folder", "Extract all", !job_busy).on_press({
                        let path = archive_path.clone();
                        let pw = session_pw.clone();
                        move |s| {
                            start_extract(
                                s,
                                path.clone(),
                                ExtractDestination::Subfolder,
                                Vec::new(),
                                pw.clone(),
                                false,
                            );
                        }
                    }),
                )
                .child(
                    action_btn(
                        "archive-extract-selected",
                        "Extract selected",
                        !job_busy && has_selection,
                    )
                    .on_press_tx({
                        let path = archive_path.clone();
                        let pw = session_pw.clone();
                        move |s: &mut AppState, tx| {
                            let picks: Vec<String> = s
                                .explorer
                                .archive
                                .session
                                .as_ref()
                                .map(|sess| {
                                    sess.selected
                                        .iter()
                                        .map(|&i| sess.entry(i).full_path.to_string())
                                        .collect()
                                })
                                .unwrap_or_default();
                            if !picks.is_empty() {
                                extract_to_picked_folder(s, path.clone(), picks, pw.clone(), tx);
                            }
                        }
                    }),
                )
                .child(
                    action_btn("archive-extract-to", "Extract to…", !job_busy).on_press_tx({
                        let path = archive_path.clone();
                        let pw = session_pw.clone();
                        move |s, tx| {
                            extract_to_picked_folder(s, path.clone(), Vec::new(), pw.clone(), tx);
                        }
                    }),
                )
                .child(
                    action_btn("archive-verify", "Test integrity", !job_busy).on_press({
                        let path = archive_path.clone();
                        let pw = session_pw.clone();
                        move |s| start_verify(s, path.clone(), pw.clone())
                    }),
                )
                .child(
                    action_btn("archive-treemap", "Inspect in Storage", true).on_press({
                        let info_arc = Arc::clone(info);
                        move |s| storage::open_archive_treemap(s, Arc::clone(&info_arc))
                    }),
                )
                .child(el().w(1.0).h(18.0).fill(palette.border))
                .child(
                    tool(
                        "Preview (Space)",
                        icons::preview(
                            16.0,
                            if single_selection {
                                palette.text
                            } else {
                                palette.text_faint
                            },
                        ),
                        palette,
                    )
                    .key("archive-preview-btn")
                    .checked(session.preview.is_some())
                    .disabled(!single_selection)
                    .focusable(single_selection)
                    .on_press(preview_selected),
                ),
        );

    // Table column header.
    let mut head = toolbar(palette).gap(0.0).px(12.0);
    for (sort, title, col_w) in [
        (Sort::Name, "Name", 0.0),
        (Sort::Modified, "Date modified", 152.0),
        (Sort::Type, "Packed", 142.0),
        (Sort::Size, "Size", 104.0),
    ] {
        if (sort == Sort::Modified && table_width < 520.0)
            || (sort == Sort::Type && table_width < 660.0)
        {
            continue;
        }
        let arrow = if state.explorer.sort != sort {
            ""
        } else if state.explorer.descending {
            " ↓"
        } else {
            " ↑"
        };
        let btn = button(&format!("{title}{arrow}"), palette, move |s| {
            s.explorer.descending = if s.explorer.sort == sort {
                !s.explorer.descending
            } else {
                matches!(sort, Sort::Size | Sort::Modified)
            };
            s.explorer.sort = sort;
        });
        head = head.child(if col_w == 0.0 {
            btn.grow(1.0)
        } else {
            btn.w(col_w)
        });
    }

    // Virtualized archive entries table.
    let mut table = col()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .child(head)
        .child(h_div(palette.border));

    if session.order.is_empty() {
        let msg = if state.explorer.filter.text.is_empty() {
            "This archive folder is empty."
        } else {
            "No matching archive entries."
        };
        table = table.child(
            el().w_full().grow(1.0).padding(18.0).child(
                text(msg)
                    .font(fs(13.0))
                    .color(palette.text_muted),
            ),
        );
    } else {
        let row_h = 34.0f32;
        let show_mod = table_width >= 520.0;
        let show_packed = table_width >= 660.0;
        let open_gen = state.explorer.archive.open_gen;
        let revision = session.revision;
        let palette_key = palette.cache_key();
        let count = session.order.len();
        table = table.child(
            col()
                .key(format!("archive-scroll-{open_gen}-{revision}"))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("archive-rows")
                        .growth(rune::GrowthSpec::default())
                        .w_full()
                        .virtual_rows_version((open_gen, revision))
                        .virtual_overscan(0.5, 0.2)
                        .virtual_rows(
                            count,
                            row_h,
                            |_: &AppState, row_idx| format!("archive-row-{row_idx}").into(),
                            move |state: &AppState, row_idx| {
                                let selected = state
                                    .explorer
                                    .archive
                                    .session
                                    .as_ref()
                                    .is_some_and(|s| s.selected.contains(&row_idx));
                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                (
                                    open_gen,
                                    revision,
                                    row_idx,
                                    selected,
                                    show_mod,
                                    show_packed,
                                    palette_key,
                                )
                                    .hash(&mut h);
                                memo(format!("archive-row-memo-{row_idx}"), h.finish(), || {
                                    archive_row(state, row_idx, palette, row_h, show_mod, show_packed)
                                })
                            },
                        ),
                ),
        );
    }

    let mut content = row().w_full().grow(1.0).min_h(0.0).child(table);
    if let Some(preview) = &session.preview {
        let preview_key = (
            state.explorer.archive.open_gen,
            session.preview_seq,
            session.preview_rev,
        );
        content = content
            .child(v_div(palette.border))
            .child(preview_pane(preview, preview_key, palette, preview_width));
    }

    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .child(nav_bar)
        .child(action_bar)
        .child(h_div(palette.border));

    if let Some(panel) = job_panel(state, palette) {
        body = body.child(panel).child(h_div(palette.border));
    }

    Some(body.child(content))
}

fn archive_row(
    state: &AppState,
    row_idx: usize,
    palette: Palette,
    row_h: f32,
    show_mod: bool,
    show_packed: bool,
) -> El {
    let Some(session) = state.explorer.archive.session.as_ref() else {
        return el();
    };
    if row_idx >= session.order.len() {
        return el();
    }
    let entry = session.entry(row_idx);
    let selected = session.selected.contains(&row_idx);
    let icon = if entry.dir {
        icons::directory(18.0)
    } else if archive::is_archive_path(Path::new(entry.name.as_ref())) {
        icons::archive(17.0, palette.accent_text)
    } else {
        icons::document(17.0, palette.text_muted)
    };
    let mut line = row()
        .key(format!("archive-row-{row_idx}"))
        .role("button")
        .label(entry.name.to_string())
        .w_full()
        .h(row_h)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .fill(if selected {
            palette.accent_surface
        } else {
            palette.canvas
        })
        .hover(palette.hover)
        .on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
            let mods = tx.mods();
            tx.blur();
            if let Some(sess) = s.explorer.archive.session.as_mut() {
                sess.select(row_idx, mods.cmd || mods.ctrl, mods.shift);
            }
        })
        .on_double_press(move |s: &mut AppState| activate_entry(s, row_idx))
        .on_secondary_press(move |s: &mut AppState, at, tx| {
            archive_entry_menu(s, row_idx, at, tx);
        })
        .child(icon);

    if entry.encrypted {
        line = line.child(icons::lock(13.0, palette.text_muted));
    }
    line = line.child(
        text(entry.name.to_string())
            .font(fs(13.0))
            .color(palette.text)
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
    );
    let meta = session.row_meta(session.order[row_idx]);
    if show_mod {
        line = line.child(
            text(meta.modified.as_ref().to_owned())
                .w(152.0)
                .truncate()
                .font(fs(12.0))
                .color(palette.text_muted),
        );
    }
    if show_packed {
        line = line.child(
            text(meta.packed.as_ref().to_owned())
                .w(142.0)
                .truncate()
                .font(fs(12.0))
                .color(palette.text_muted),
        );
    }
    line.child(
        text(meta.size.as_ref().to_owned())
            .w(104.0)
            .truncate()
            .font(fs(12.0))
            .color(palette.text_muted),
    )
}

fn preview_pane(
    preview: &PreviewContent,
    preview_key: (u64, u64, u64),
    palette: Palette,
    width: f32,
) -> El {
    let header_title = match preview {
        PreviewContent::Loading(name)
        | PreviewContent::Text { entry_name: name, .. }
        | PreviewContent::Image { entry_name: name, .. } => name.clone(),
        PreviewContent::Error(_) => "Preview".into(),
    };
    let mut pane = col()
        .w(width)
        .h_full()
        .padding(10.0)
        .gap(8.0)
        .fill(palette.surface)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(6.0)
                .child(
                    text(header_title)
                        .font(fs_medium(12.5))
                        .color(palette.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    tool(
                        "Close preview",
                        icons::close_x(14.0, palette.text),
                        palette,
                    )
                    .on_press(|s: &mut AppState| {
                        if let Some(sess) = s.explorer.archive.session.as_mut() {
                            sess.close_preview();
                        }
                    }),
                ),
        );

    match preview {
        PreviewContent::Loading(_) => {
            pane = pane.child(
                text("Reading archive entry…")
                    .font(fs(12.0))
                    .color(palette.text_muted),
            );
        }
        PreviewContent::Error(err) => {
            pane = pane.child(
                text(err.clone())
                    .w_full()
                    .wrap_anywhere()
                    .font(fs(12.0))
                    .color(palette.error_fg),
            );
        }
        PreviewContent::Image { image, size, .. } => {
            if image.error().is_some() {
                pane = pane.child(
                    text("Could not decode this image. Extract it to open externally.")
                        .w_full()
                        .wrap()
                        .font(fs(12.0))
                        .color(palette.text_muted),
                );
            } else if let Some([w, h]) = image.size() {
                pane = pane
                    .child(
                        text(format!("{w} × {h} · {}", format_bytes(*size)))
                            .font(fs(11.5))
                            .color(palette.text_muted),
                    )
                    .child(
                        el().w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .center()
                            .pixels_fit(image.pixels(), SurfaceFit::Fit),
                    );
            } else {
                pane = pane.child(
                    text("Loading image…")
                        .font(fs(12.0))
                        .color(palette.text_muted),
                );
            }
        }
        PreviewContent::Text { body, note, .. } => {
            if let Some(note) = note {
                pane = pane.child(
                    text(note.clone())
                        .font(fs(11.5))
                        .color(palette.text_muted)
                        .w_full()
                        .wrap(),
                );
            }
            let text_body = memo(
                "archive-preview-body",
                (preview_key, palette.cache_key()),
                || {
                    text(body.clone())
                        .w_full()
                        .wrap_anywhere()
                        .font(fs(12.0).mono())
                        .color(palette.text)
                        .selectable(true)
                },
            );
            pane = pane.child(
                col()
                    .scroll(ScrollSpec::default())
                    .grow(1.0)
                    .min_h(0.0)
                    .w_full()
                    .child(text_body),
            );
        }
    }
    pane
}

fn archive_entry_menu(state: &mut AppState, index: usize, at: PointerPress, tx: &mut Tx) {
    let Some(session) = state.explorer.archive.session.as_mut() else {
        return;
    };
    if index >= session.order.len() {
        return;
    }
    if !session.selected.contains(&index) {
        session.select(index, false, false);
    }
    let single = session.selected.len() == 1;
    let is_dir = session.entry(index).dir;
    let mut items: Vec<(&'static str, String)> = Vec::new();
    if single {
        items.push(("open", if is_dir { "Open" } else { "Preview" }.into()));
    }
    items.push(("extract-folder", "Extract to folder".into()));
    items.push(("extract-here", "Extract here".into()));
    items.push(("extract-to", "Extract to…".into()));
    items.push(("-", String::new()));
    items.push(("copy-entry", "Copy entry path".into()));

    let archive_path = session.info.path.clone();
    let password = session.password.clone();
    let selected_paths: Vec<String> = session
        .selected
        .iter()
        .map(|&i| session.entry(i).full_path.to_string())
        .collect();

    tx.popup_menu(
        super::super::menus::build(&items),
        at,
        move |state: &mut AppState, picked, tx| {
            let Some(id) = picked else {
                return;
            };
            match id {
                "open" => activate_entry(state, index),
                "extract-folder" => start_extract(
                    state,
                    archive_path.clone(),
                    ExtractDestination::Subfolder,
                    selected_paths.clone(),
                    password.clone(),
                    false,
                ),
                "extract-here" => start_extract(
                    state,
                    archive_path.clone(),
                    ExtractDestination::Here,
                    selected_paths.clone(),
                    password.clone(),
                    false,
                ),
                "extract-to" => extract_to_picked_folder(
                    state,
                    archive_path.clone(),
                    selected_paths.clone(),
                    password.clone(),
                    tx,
                ),
                "copy-entry" => tx.copy(selected_paths.join("\r\n")),
                _ => {}
            }
        },
    );
}

/// Modal dialog overlay for Compress and Archive Password prompts.
pub(crate) fn dialog_view(state: &AppState, palette: Palette) -> Option<El> {
    let dialog = state.explorer.archive.dialog.as_ref()?;
    match dialog {
        ArchiveDialog::Create {
            inputs,
            single_file,
            destination_dir,
            name,
            format,
            level,
            password,
            error,
        } => Some(create_dialog_view(
            inputs,
            *single_file,
            destination_dir,
            name,
            *format,
            *level,
            password,
            error.as_deref(),
            palette,
        )),
        ArchiveDialog::Password {
            archive_name,
            action_label,
            password,
            error,
            ..
        } => Some(password_dialog_view(
            archive_name,
            action_label,
            password,
            error.as_deref(),
            palette,
        )),
    }
}

fn backdrop(child: El, p: Palette) -> El {
    let mut c = if p.dark {
        Color::BLACK
    } else {
        theme::hex_color("#18181e")
    };
    c.a = if p.dark { 0.58 } else { 0.28 };
    el().w_full()
        .h_full()
        .absolute(0.0, 0.0)
        .center()
        .fill(c)
        .child(child)
}

#[allow(clippy::too_many_arguments)]
fn create_dialog_view(
    inputs: &[PathBuf],
    single_file: bool,
    destination_dir: &Path,
    name: &TextEdit,
    format: ArchiveFormat,
    level: CompressionLevel,
    password: &TextEdit,
    error: Option<&str>,
    p: Palette,
) -> El {
    let formats: &[ArchiveFormat] = if single_file {
        &ArchiveFormat::CREATABLE
    } else {
        &ArchiveFormat::CREATABLE[..5]
    };

    let mut fmt_row = row().w_full().gap(6.0).flex_wrap();
    for &fmt in formats {
        let active = fmt == format;
        fmt_row = fmt_row.child(
            row()
                .key(format!("archive-fmt-{}", fmt.extension()))
                .role("radio")
                .label(fmt.label())
                .checked(active)
                .focusable(true)
                .h(28.0)
                .px(10.0)
                .center()
                .radius(6.0)
                .fill(if active { p.accent_surface } else { p.surface })
                .border(1.0, if active { p.accent_text } else { p.border_strong })
                .hover(p.hover)
                .on_press(move |s: &mut AppState| {
                    if let Some(ArchiveDialog::Create {
                        destination_dir,
                        name,
                        format: cur,
                        error,
                        ..
                    }) = s.explorer.archive.dialog.as_mut()
                    {
                        let stem = archive::archive_stem(Path::new(&name.text));
                        *cur = fmt;
                        *name = TextEdit::new(unique_archive_name(
                            destination_dir,
                            &stem,
                            fmt.extension(),
                        ));
                        *error = None;
                    }
                })
                .child(
                    text(fmt.label())
                        .font(fs_medium(12.0))
                        .color(if active { p.accent_text } else { p.text }),
                ),
        );
    }

    let mut level_row = row().w_full().gap(6.0);
    for &lvl in &CompressionLevel::ALL {
        let active = lvl == level;
        level_row = level_row.child(
            row()
                .key(format!("archive-lvl-{}", lvl.label()))
                .role("radio")
                .label(lvl.label())
                .checked(active)
                .focusable(true)
                .grow(1.0)
                .h(28.0)
                .center()
                .radius(6.0)
                .fill(if active { p.accent_surface } else { p.surface })
                .border(1.0, if active { p.accent_text } else { p.border_strong })
                .hover(p.hover)
                .on_press(move |s: &mut AppState| {
                    if let Some(ArchiveDialog::Create {
                        level: cur, error, ..
                    }) = s.explorer.archive.dialog.as_mut()
                    {
                        *cur = lvl;
                        *error = None;
                    }
                })
                .child(
                    text(lvl.label())
                        .font(fs_medium(12.0))
                        .color(if active { p.accent_text } else { p.text }),
                ),
        );
    }

    let summary = format!(
        "{} item(s) → {}",
        inputs.len(),
        destination_dir.display()
    );
    let mut body = col()
        .w_full()
        .pt(20.0)
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    el().size(34.0, 34.0)
                        .center()
                        .radius(9.0)
                        .fill(p.accent_surface)
                        .child(icons::archive(19.0, p.accent_text)),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text("Create archive").font(fs_medium(16.0)).color(p.text))
                        .child(
                            text(summary)
                                .font(fs(12.0))
                                .color(p.text_muted)
                                .truncate(),
                        ),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(5.0)
                .child(text("Archive name").font(fs_medium(12.0)).color(p.text))
                .child(
                    row()
                        .w_full()
                        .h(32.0)
                        .px(9.0)
                        .center_y()
                        .radius(6.0)
                        .fill(p.input_bg)
                        .border(1.0, p.input)
                        .child(
                            text_input(name, fs(13.0))
                                .key("archive-create-name")
                                .label("Archive name")
                                .single_line()
                                .w_full()
                                .color(p.text)
                                .on_edit(|s: &mut AppState| match s.explorer.archive.dialog.as_mut()
                                {
                                    Some(ArchiveDialog::Create { name, error, .. }) => {
                                        *error = None;
                                        name
                                    }
                                    _ => &mut s.explorer.name,
                                })
                                .on_submit(|s: &mut AppState, _| submit_create_dialog(s)),
                        ),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(5.0)
                .child(text("Format").font(fs_medium(12.0)).color(p.text))
                .child(fmt_row),
        )
        .child(
            col()
                .w_full()
                .gap(5.0)
                .child(text("Compression").font(fs_medium(12.0)).color(p.text))
                .child(level_row),
        );

    if format.supports_encryption() {
        body = body.child(
            col()
                .w_full()
                .gap(5.0)
                .child(
                    text("Password (optional, AES-256)")
                        .font(fs_medium(12.0))
                        .color(p.text),
                )
                .child(
                    row()
                        .w_full()
                        .h(32.0)
                        .px(9.0)
                        .center_y()
                        .radius(6.0)
                        .fill(p.input_bg)
                        .border(1.0, p.input)
                        .child(
                            text_input(password, fs(13.0))
                                .key("archive-create-password")
                                .label("Optional password")
                                .single_line()
                                .secure()
                                .w_full()
                                .placeholder("Leave blank for no encryption", p.text_faint)
                                .color(p.text)
                                .on_edit(|s: &mut AppState| match s.explorer.archive.dialog.as_mut()
                                {
                                    Some(ArchiveDialog::Create { password, .. }) => password,
                                    _ => &mut s.explorer.name,
                                })
                                .on_submit(|s: &mut AppState, _| submit_create_dialog(s)),
                        ),
                ),
        );
    }

    if let Some(err) = error {
        body = body.child(
            text(err.to_owned())
                .key("archive-create-error")
                .font(fs(12.0))
                .color(p.error_fg)
                .w_full()
                .wrap(),
        );
    }

    let shadow = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: if p.dark { 0.5 } else { 0.14 },
    };
    let panel = col()
        .key("archive-create-dialog")
        .role("dialog")
        .w(490.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(body)
        .child(h_div(p.border))
        .child(
            row()
                .w_full()
                .px(20.0)
                .py(12.0)
                .justify_end()
                .gap(8.0)
                .fill(p.surface)
                .child(
                    row()
                        .key("archive-create-cancel")
                        .role("button")
                        .label("Cancel")
                        .focusable(true)
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.surface)
                        .border(1.0, p.border_strong)
                        .hover(p.hover)
                        .on_press(|s: &mut AppState| s.explorer.archive.dialog = None)
                        .child(text("Cancel").font(fs_medium(12.5)).color(p.text)),
                )
                .child(
                    row()
                        .key("archive-create-submit")
                        .role("button")
                        .label("Create archive")
                        .focusable(true)
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.accent)
                        .hover(p.accent_hover)
                        .on_press(submit_create_dialog)
                        .child(text("Create archive").font(fs_bold(12.5)).color(p.accent_fg)),
                ),
        );

    backdrop(panel, p)
        .on_press(|s: &mut AppState| s.explorer.archive.dialog = None)
        .on_escape(|s: &mut AppState, _| s.explorer.archive.dialog = None)
}

fn password_dialog_view(
    archive_name: &str,
    action_label: &'static str,
    password: &TextEdit,
    error: Option<&str>,
    p: Palette,
) -> El {
    let mut body = col()
        .w_full()
        .pt(20.0)
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    el().size(34.0, 34.0)
                        .center()
                        .radius(9.0)
                        .fill(p.accent_surface)
                        .child(icons::lock(18.0, p.accent_text)),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text("Password required").font(fs_medium(16.0)).color(p.text))
                        .child(
                            text(format!("{action_label}: {archive_name}"))
                                .font(fs(12.0))
                                .color(p.text_muted)
                                .truncate(),
                        ),
                ),
        )
        .child(
            row()
                .w_full()
                .h(32.0)
                .px(9.0)
                .center_y()
                .radius(6.0)
                .fill(p.input_bg)
                .border(1.0, p.input)
                .child(
                    text_input(password, fs(13.0))
                        .key("archive-password-input")
                        .label("Archive password")
                        .single_line()
                        .secure()
                        .w_full()
                        .placeholder("Enter password", p.text_faint)
                        .color(p.text)
                        .on_edit(|s: &mut AppState| match s.explorer.archive.dialog.as_mut() {
                            Some(ArchiveDialog::Password {
                                password, error, ..
                            }) => {
                                *error = None;
                                password
                            }
                            _ => &mut s.explorer.name,
                        })
                        .on_submit(|s: &mut AppState, _| submit_password_dialog(s)),
                ),
        )
        .child(
            text("Used only for this archive session; never saved to disk.")
                .font(fs(11.5))
                .color(p.text_faint),
        );

    if let Some(err) = error {
        body = body.child(
            text(err.to_owned())
                .key("archive-password-error")
                .font(fs(12.0))
                .color(p.error_fg)
                .w_full()
                .wrap(),
        );
    }

    let shadow = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: if p.dark { 0.5 } else { 0.14 },
    };
    let panel = col()
        .key("archive-password-dialog")
        .role("dialog")
        .w(430.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(body)
        .child(h_div(p.border))
        .child(
            row()
                .w_full()
                .px(20.0)
                .py(12.0)
                .justify_end()
                .gap(8.0)
                .fill(p.surface)
                .child(
                    row()
                        .key("archive-password-cancel")
                        .role("button")
                        .label("Cancel")
                        .focusable(true)
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.surface)
                        .border(1.0, p.border_strong)
                        .hover(p.hover)
                        .on_press(|s: &mut AppState| s.explorer.archive.dialog = None)
                        .child(text("Cancel").font(fs_medium(12.5)).color(p.text)),
                )
                .child(
                    row()
                        .key("archive-password-submit")
                        .role("button")
                        .label(action_label)
                        .focusable(true)
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.accent)
                        .hover(p.accent_hover)
                        .on_press(submit_password_dialog)
                        .child(text(action_label).font(fs_bold(12.5)).color(p.accent_fg)),
                ),
        );

    backdrop(panel, p)
        .on_press(|s: &mut AppState| s.explorer.archive.dialog = None)
        .on_escape(|s: &mut AppState, _| s.explorer.archive.dialog = None)
}

fn submit_create_dialog(state: &mut AppState) {
    let Some(ArchiveDialog::Create {
        inputs,
        destination_dir,
        name,
        format,
        level,
        password,
        error,
        ..
    }) = state.explorer.archive.dialog.as_mut()
    else {
        return;
    };

    let raw_name = name.text.trim();
    if raw_name.is_empty() {
        *error = Some("Enter an archive name.".into());
        return;
    }
    let ext = format.extension();
    let final_name = if raw_name.to_ascii_lowercase().ends_with(&format!(".{ext}")) {
        raw_name.to_owned()
    } else {
        format!("{raw_name}.{ext}")
    };
    let output = match fs_explorer::child(destination_dir, &final_name) {
        Ok(path) => path,
        Err(err) => {
            *error = Some(err.to_string());
            return;
        }
    };
    if std::fs::symlink_metadata(&output).is_ok() {
        *error = Some(format!("'{final_name}' already exists in this folder."));
        return;
    }
    let pw = if format.supports_encryption() && !password.text.is_empty() {
        Some(password.text.clone())
    } else {
        None
    };
    let spec = CreateSpec {
        inputs: inputs.clone(),
        output,
        format: *format,
        level: *level,
        password: pw,
        threads: 0,
    };
    state.explorer.archive.dialog = None;
    start_create(state, spec);
}

fn submit_password_dialog(state: &mut AppState) {
    let Some(ArchiveDialog::Password {
        action,
        password,
        error,
        ..
    }) = state.explorer.archive.dialog.as_mut()
    else {
        return;
    };
    if password.text.is_empty() {
        *error = Some("Enter a password.".into());
        return;
    }
    let pw = std::mem::take(&mut password.text);
    let next = action.clone();
    state.explorer.archive.dialog = None;

    match next {
        PasswordAction::Open { archive } => open_archive_with_password(state, archive, Some(pw)),
        PasswordAction::InspectTreemap { archive } => {
            inspect_archive_in_storage(state, archive, Some(pw));
        }
        PasswordAction::Preview { archive, entry } => {
            if let Some(sess) = state.explorer.archive.session.as_mut()
                && sess.info.path == archive
            {
                sess.password = Some(pw.clone());
            }
            preview_entry_with_password(state, archive, entry, Some(pw));
        }
        PasswordAction::Extract {
            archive,
            destination,
            entries,
            overwrite,
        } => {
            if let Some(sess) = state.explorer.archive.session.as_mut()
                && sess.info.path == archive
            {
                sess.password = Some(pw.clone());
            }
            start_extract(state, archive, destination, entries, Some(pw), overwrite);
        }
        PasswordAction::Verify { archive } => start_verify(state, archive, Some(pw)),
    }
}

fn sort_entries(
    entries: &[ArchiveFolderEntry],
    query: &str,
    sort: Sort,
    descending: bool,
) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let mut indices: Vec<usize> = (0..entries.len())
        .filter(|&i| query.is_empty() || entries[i].name.to_lowercase().contains(&query))
        .collect();
    indices.sort_unstable_by(|&a, &b| {
        let (left, right) = (&entries[a], &entries[b]);
        right.dir.cmp(&left.dir).then_with(|| {
            let ord = match sort {
                Sort::Name => std::cmp::Ordering::Equal,
                Sort::Size => left.size.cmp(&right.size),
                Sort::Modified => left.modified.cmp(&right.modified),
                Sort::Type => left
                    .packed_size
                    .unwrap_or(0)
                    .cmp(&right.packed_size.unwrap_or(0)),
            }
            .then_with(|| {
                left.name
                    .bytes()
                    .map(|b| b.to_ascii_lowercase())
                    .cmp(right.name.bytes().map(|b| b.to_ascii_lowercase()))
            })
            .then_with(|| left.name.cmp(&right.name));
            if descending { ord.reverse() } else { ord }
        })
    });
    indices
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs().max(1);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_operation_summary(verb: &str, res: &ArchiveResult) -> String {
    let secs = res.elapsed_ms as f64 / 1000.0;
    let speed = if res.speed_bytes_per_sec >= 1024.0 {
        format!(" · {}/s", format_bytes(res.speed_bytes_per_sec as u64))
    } else {
        String::new()
    };
    format!(
        "{verb} {} file(s) ({}) in {secs:.1}s{speed}.",
        format_count(res.files as usize),
        format_bytes(res.bytes)
    )
}

fn format_verify_summary(res: &VerifyResult) -> String {
    let secs = res.elapsed_ms as f64 / 1000.0;
    format!(
        "Archive OK · {} file(s) ({}) verified in {secs:.1}s.",
        format_count(res.files as usize),
        format_bytes(res.bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_archive_workflow_creates_opens_previews_and_extracts() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("docs");
        std::fs::create_dir(&src_dir).unwrap();
        std::fs::write(src_dir.join("readme.txt"), b"KamkmDirStat native archive test").unwrap();

        let mut state = AppState::default();
        super::super::browse_hit(&mut state, dir.path().to_str().unwrap(), true);
        open_create_dialog(&mut state, vec![src_dir.clone()], dir.path().to_path_buf());
        assert!(dialog_open(&state));
        submit_create_dialog(&mut state);
        assert!(!dialog_open(&state));

        let zip_path = dir.path().join("docs.zip");
        assert!(zip_path.is_file());

        open_archive(&mut state, zip_path.clone());
        assert!(active(&state));
        assert_eq!(state.explorer.archive.session.as_ref().unwrap().order.len(), 1);
        activate_entry(&mut state, 0); // enter "docs"
        assert_eq!(state.explorer.archive.session.as_ref().unwrap().folder, "docs");
        activate_entry(&mut state, 0); // preview "readme.txt"
        match state.explorer.archive.session.as_ref().unwrap().preview.as_ref() {
            Some(PreviewContent::Text { body, .. }) => {
                assert!(body.contains("KamkmDirStat native archive test"));
            }
            _ => panic!("expected text preview inside archive"),
        }

        let extract_dir = dir.path().join("out");
        start_extract(
            &mut state,
            zip_path,
            ExtractDestination::Directory(extract_dir.clone()),
            Vec::new(),
            None,
            false,
        );
        assert_eq!(
            std::fs::read_to_string(extract_dir.join("docs/readme.txt")).unwrap(),
            "KamkmDirStat native archive test"
        );
    }

    #[test]
    fn archive_dialogs_and_view_render_in_rune_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, b"hello archive ui").unwrap();
        let mut state = AppState::default();
        super::super::browse_hit(&mut state, dir.path().to_str().unwrap(), true);
        open_create_dialog(&mut state, vec![file], dir.path().to_path_buf());

        let mut rt = rune::Runtime::new(
            state,
            crate::ui::view,
            (1100.0, 680.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("archive-create-dialog").is_some());
        assert!(rt.find("archive-create-submit").is_some());
        rt.click("archive-create-submit");
        rt.frame(0.016);
        assert!(rt.find("archive-create-dialog").is_none());

        let zip_path = dir.path().join("note.zip");
        assert!(zip_path.is_file());
        rt.update(|s, _| open_archive(s, zip_path));
        rt.frame(0.016);
        assert!(rt.find("archive-crumb-root").is_some());
        assert!(rt.find("archive-row-0").is_some());
        rt.click("archive-exit");
        rt.frame(0.016);
        assert!(!active(&rt.state));
    }
}
