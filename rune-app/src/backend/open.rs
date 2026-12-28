//! Opening files, ported from `open.go`, `open_windows.go` and `open_other.go` (the parts for
//! this computer).
//!
//! Double-clicking a file opens it with the program the system uses for that type. Programs
//! and scripts are run only after asking: [`open_node`] returns
//! `confirm: Some(ConfirmKind::Run)` and the UI asks with [`run_confirm_title`] and
//! [`RUN_CONFIRM_TEXT`], then calls again with `confirmed = true`. Files on an SSH server are
//! copied to this computer first, which the app does only for pictures, videos and music,
//! after asking; that copy belongs to the SFTP module, which picks up
//! `OpenStatus::needs_download`.
//!
//! Every function here may block briefly (the shell, a file manager starting), so the UI
//! should call them from a worker thread.

// The UI wires this API in a later round; until then parts of it are unused.
#![allow(dead_code)]

use crate::backend::tree::ScanTree;
use std::fs;
use std::io;

#[cfg(windows)]
#[path = "open_windows.rs"]
mod platform;
#[cfg(windows)]
pub(crate) use platform::shortcut_folder;
#[cfg(not(windows))]
#[path = "open_other.rs"]
mod platform;

/// Whether Open with… is offered (Windows only).
pub const CAN_OPEN_WITH: bool = cfg!(windows);

/// The title of the question asked before running a program or script.
pub fn run_confirm_title(name: &str) -> String {
    format!("Run {name}?")
}

/// The text of the question asked before running a program or script.
pub const RUN_CONFIRM_TEXT: &str =
    "This is a program or script. Opening it runs it with your permissions. Run it only if you trust where it came from.";

/// The button of the question asked before running a program or script.
pub const RUN_CONFIRM_LABEL: &str = "Run";

/// The file manager's name: "Explorer", "Finder" or "the file manager".
pub fn file_manager_name() -> &'static str {
    if cfg!(windows) {
        "Explorer"
    } else if cfg!(target_os = "macos") {
        "Finder"
    } else {
        "the file manager"
    }
}

/// What to do with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAction {
    /// Open with the default program (a folder opens in the file manager).
    Open,
    /// Show it selected in the file manager.
    Reveal,
    /// The shell's Open with dialog (Windows).
    OpenWith,
    /// Only find its full path, for Copy path.
    Path,
}

/// A question the UI asks before trying again with `confirmed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmKind {
    /// It is a program or script.
    Run,
    /// It is on a server and is copied to this computer first.
    Download,
}

/// What an open request found or did.
#[derive(Debug, Clone, Default)]
pub struct OpenStatus {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
    /// Set when the UI must ask first; nothing was opened.
    pub confirm: Option<ConfirmKind>,
    /// A confirmed server file that the SFTP module has to copy and open.
    pub needs_download: bool,
}

/// Opens things on this computer. Tests replace it so nothing is opened.
pub trait Launcher {
    /// Opens `path` as a double-click does, or with `reveal` shows it selected in the file
    /// manager.
    fn launch(&self, path: &str, reveal: bool) -> Result<(), String>;
    /// Shows the Open with dialog for `path`.
    fn open_with(&self, path: &str) -> Result<(), String>;
}

/// Opens things for real.
pub struct SystemLauncher;

impl Launcher for SystemLauncher {
    fn launch(&self, path: &str, reveal: bool) -> Result<(), String> {
        platform::launch(path, reveal)
    }
    fn open_with(&self, path: &str) -> Result<(), String> {
        platform::open_with(path)
    }
}

/// Opens a file with its default program, or a folder in the file manager, without asking.
pub fn open_default(path: &str) -> Result<(), String> {
    platform::launch(path, false)
}

/// Shows a file or folder selected in Explorer, Finder or the file manager.
pub fn reveal(path: &str) -> Result<(), String> {
    platform::launch(path, true)
}

/// Shows the shell's Open with dialog for a file (Windows; elsewhere an error).
pub fn open_with(path: &str) -> Result<(), String> {
    platform::open_with(path)
}

/// The text Copy path puts on the clipboard (the UI copies it).
pub fn copy_path_text(tree: &ScanTree, id: usize) -> Result<String, String> {
    Ok(item(tree, id)?.path)
}

fn item(tree: &ScanTree, id: usize) -> Result<OpenStatus, String> {
    if id >= tree.len() || tree.deleted(id) {
        return Err("That item is not in the scan results.".into());
    }
    let path = tree.path_of(id);
    if path.is_empty() {
        return Err("That item is not in the scan results.".into());
    }
    Ok(OpenStatus {
        name: tree.name(id).to_string(),
        path: if tree.is_local { crate::backend::cleanup::clean_path(&path) } else { path },
        size: tree.size(id),
        is_dir: tree.is_dir(id),
        ..Default::default()
    })
}

/// Opens, reveals, opens with or finds the path of a node of a scan.
pub fn open_node(tree: &ScanTree, id: usize, action: OpenAction, confirmed: bool) -> Result<OpenStatus, String> {
    open_node_with(tree, id, action, confirmed, &SystemLauncher)
}

/// [`open_node`] with the launcher replaced (tests).
pub fn open_node_with(
    tree: &ScanTree,
    id: usize,
    action: OpenAction,
    confirmed: bool,
    launcher: &dyn Launcher,
) -> Result<OpenStatus, String> {
    let mut s = item(tree, id)?;
    if action == OpenAction::Path {
        return Ok(s);
    }
    if tree.is_local {
        return open_local_status(s, action, confirmed, launcher);
    }
    // A file on a server.
    match action {
        OpenAction::Reveal => return Err("Only files on this computer can be shown in a folder window.".into()),
        OpenAction::OpenWith => return Err("Only files on this computer can be opened with another program.".into()),
        _ => {}
    }
    if s.is_dir {
        return Err("Folders on a server cannot be opened here. Click the folder to browse it.".into());
    }
    if !matches!(file_kind(&s.name), FileKind::Image | FileKind::Video | FileKind::Audio) {
        return Err(
            "Only pictures, videos and music on a server can be opened. They are copied to this computer first.".into(),
        );
    }
    if !confirmed {
        s.confirm = Some(ConfirmKind::Download);
    } else {
        s.needs_download = true;
    }
    Ok(s)
}

/// Opens, reveals or opens with a file or folder on this computer given by its full path,
/// as for results of a search of every drive, which are not part of a scan.
pub fn open_local(path: &str, action: OpenAction, confirmed: bool) -> Result<OpenStatus, String> {
    open_local_with(path, action, confirmed, &SystemLauncher)
}

/// [`open_local`] with the launcher replaced (tests).
pub fn open_local_with(path: &str, action: OpenAction, confirmed: bool, launcher: &dyn Launcher) -> Result<OpenStatus, String> {
    if !crate::backend::cleanup::is_abs(path) || path.contains('\0') {
        return Err("That item is not in the scan results.".into());
    }
    let path = crate::backend::cleanup::clean_path(path);
    let meta = stat(&path)?;
    let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.clone());
    let s = OpenStatus { name, size: if meta.is_dir() { 0 } else { meta.len() }, is_dir: meta.is_dir(), path, ..Default::default() };
    if action == OpenAction::Path {
        return Ok(s);
    }
    open_local_status(s, action, confirmed, launcher)
}

fn stat(path: &str) -> Result<fs::Metadata, String> {
    fs::metadata(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            format!("{path} no longer exists.")
        } else {
            crate::backend::cleanup::os_error_text(&e)
        }
    })
}

fn open_local_status(mut s: OpenStatus, action: OpenAction, confirmed: bool, launcher: &dyn Launcher) -> Result<OpenStatus, String> {
    let meta = stat(&s.path)?;
    match action {
        OpenAction::Path => Ok(s),
        OpenAction::OpenWith => launcher.open_with(&s.path).map(|_| s),
        OpenAction::Open if !confirmed && is_program_meta(&s.path, &meta) => {
            s.confirm = Some(ConfirmKind::Run);
            Ok(s)
        }
        OpenAction::Open | OpenAction::Reveal => launcher.launch(&s.path, action == OpenAction::Reveal).map(|_| s),
    }
}

// ---------------------------------------------------------------------------------------------
// Programs and file kinds
// ---------------------------------------------------------------------------------------------

/// File types that are opened by running them, so the app asks first.
const PROGRAM_TYPES: &[&str] = &[
    "exe", "com", "bat", "cmd", "msi", "msp", "msc", "ps1", "psm1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "scr", "pif",
    "lnk", "url", "reg", "hta", "cpl", "jar", "inf", "application", "appref-ms", "gadget", "scf", "sh", "bash", "zsh",
    "csh", "ksh", "command", "tool", "app", "appimage", "run", "desktop", "bin", "out", "py", "pyw", "pl", "rb",
];

/// The extension of a file name without the dot, as the treemap colours it: a name that
/// starts with a dot or whose extension is longer than 11 characters has none.
fn ext_raw(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 12 => &name[i + 1..],
        _ => "",
    }
}

/// The lower-case extension of a file name, without the dot.
pub fn file_ext(name: &str) -> String {
    ext_raw(name).to_lowercase()
}

/// A broad file type, decided by the extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Other,
    Image,
    Video,
    Audio,
    Document,
    Archive,
}

/// The broad type of a file name. (.ts is left out of videos: on most computers it is
/// TypeScript.)
pub fn file_kind(name: &str) -> FileKind {
    let raw = ext_raw(name).as_bytes();
    if raw.is_empty() || raw.len() > 11 {
        return FileKind::Other;
    }
    let mut lower = [0u8; 11];
    for (dst, &b) in lower.iter_mut().zip(raw) {
        *dst = b.to_ascii_lowercase();
    }
    match &lower[..raw.len()] {
        b"jpg" | b"jpeg" | b"jpe" | b"jfif" | b"png" | b"gif" | b"bmp" | b"webp" | b"tif"
        | b"tiff" | b"heic" | b"heif" | b"avif" | b"svg" | b"ico" | b"psd" | b"jxl" | b"raw"
        | b"cr2" | b"cr3" | b"nef" | b"arw" | b"dng" | b"orf" | b"rw2" | b"raf" => FileKind::Image,

        b"mp4" | b"m4v" | b"mkv" | b"mov" | b"avi" | b"wmv" | b"flv" | b"webm" | b"mpg"
        | b"mpeg" | b"m2ts" | b"mts" | b"3gp" | b"vob" | b"ogv" | b"divx" => FileKind::Video,

        b"mp3" | b"wav" | b"flac" | b"aac" | b"m4a" | b"ogg" | b"oga" | b"opus" | b"wma"
        | b"aif" | b"aiff" | b"alac" | b"mid" | b"midi" | b"ape" => FileKind::Audio,

        b"pdf" | b"doc" | b"docx" | b"docm" | b"odt" | b"rtf" | b"txt" | b"md" | b"xls"
        | b"xlsx" | b"xlsm" | b"ods" | b"csv" | b"ppt" | b"pptx" | b"odp" | b"epub" | b"mobi"
        | b"azw3" | b"pages" | b"numbers" | b"key" | b"tex" => FileKind::Document,

        b"zip" | b"rar" | b"7z" | b"tar" | b"gz" | b"tgz" | b"bz2" | b"xz" | b"zst" | b"lz4"
        | b"lzma" | b"iso" | b"dmg" | b"cab" => FileKind::Archive,

        _ => FileKind::Other,
    }
}

/// Whether opening the file or folder at `path` runs it (a program, a script, a shortcut, an
/// app bundle on macOS, or an executable file without a document type on macOS and Linux).
pub fn is_program(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|m| is_program_meta(path, &m))
}

/// [`is_program`] for a file whose metadata is known.
pub fn is_program_meta(path: &str, meta: &fs::Metadata) -> bool {
    let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = file_ext(&name);
    if meta.is_dir() {
        return cfg!(target_os = "macos") && ext == "app"; // an app bundle runs when opened
    }
    if PROGRAM_TYPES.contains(&ext.as_str()) {
        return true;
    }
    // On Linux and macOS an executable file without a document type runs when opened.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0 && file_kind(&name) == FileKind::Other
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::cleanup::test_util::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        launched: RefCell<Vec<(String, bool)>>,
        opened_with: RefCell<Vec<String>>,
    }

    impl Launcher for Fake {
        fn launch(&self, path: &str, reveal: bool) -> Result<(), String> {
            self.launched.borrow_mut().push((path.into(), reveal));
            Ok(())
        }
        fn open_with(&self, path: &str) -> Result<(), String> {
            self.opened_with.borrow_mut().push(path.into());
            Ok(())
        }
    }

    #[test]
    fn open_with_action() {
        let dir = TempDir::new();
        let notes = dir.join(&["Users", "me", "notes.txt"]);
        write_sized(&notes, 3);
        let tree = scan(&dir.str());
        let id = node(&tree, &["Users", "me", "notes.txt"]);
        let fake = Fake::default();
        let s = open_node_with(&tree, id, OpenAction::OpenWith, false, &fake).unwrap();
        assert_eq!(*fake.opened_with.borrow(), vec![notes.clone()]);
        assert_eq!(s.path, notes);
        assert_eq!(copy_path_text(&tree, id).unwrap(), notes);
    }

    #[test]
    fn programs_are_confirmed_before_running() {
        let dir = TempDir::new();
        let script = dir.join(&["run.bat"]);
        let doc = dir.join(&["report.pdf"]);
        write_sized(&script, 3);
        write_sized(&doc, 3);
        let tree = scan(&dir.str());
        let fake = Fake::default();
        let s = open_node_with(&tree, node(&tree, &["run.bat"]), OpenAction::Open, false, &fake).unwrap();
        assert_eq!(s.confirm, Some(ConfirmKind::Run));
        assert!(fake.launched.borrow().is_empty());
        open_node_with(&tree, node(&tree, &["run.bat"]), OpenAction::Open, true, &fake).unwrap();
        open_node_with(&tree, node(&tree, &["report.pdf"]), OpenAction::Open, false, &fake).unwrap();
        open_node_with(&tree, node(&tree, &["report.pdf"]), OpenAction::Reveal, false, &fake).unwrap();
        assert_eq!(*fake.launched.borrow(), vec![(script.clone(), false), (doc.clone(), false), (doc.clone(), true)]);
        assert!(is_program(&script));
        assert!(!is_program(&doc));
        // Showing a program in its folder does not ask.
        let s = open_local_with(&script, OpenAction::Reveal, false, &fake).unwrap();
        assert_eq!(s.confirm, None);
        // Gone files say so.
        let gone = dir.join(&["gone.txt"]);
        assert_eq!(open_local_with(&gone, OpenAction::Open, false, &fake).unwrap_err(), format!("{gone} no longer exists."));
    }

    #[test]
    fn server_files_are_downloaded_after_asking() {
        let mut t = ScanTree::new_root("/srv".into(), "/srv".into(), false);
        let pic = t.add_node(0, "cat.jpg".into(), "/srv/cat.jpg".into(), 10, false, false);
        let log = t.add_node(0, "app.log".into(), "/srv/app.log".into(), 10, false, false);
        let dir = t.add_node(0, "data".into(), "/srv/data".into(), 0, true, false);
        t.finalize();
        let fake = Fake::default();
        assert_eq!(open_node_with(&t, pic, OpenAction::Open, false, &fake).unwrap().confirm, Some(ConfirmKind::Download));
        assert!(open_node_with(&t, pic, OpenAction::Open, true, &fake).unwrap().needs_download);
        assert!(open_node_with(&t, log, OpenAction::Open, true, &fake).unwrap_err().starts_with("Only pictures"));
        assert!(open_node_with(&t, dir, OpenAction::Open, true, &fake).unwrap_err().starts_with("Folders on a server"));
        assert!(open_node_with(&t, pic, OpenAction::Reveal, true, &fake).is_err());
        assert!(open_node_with(&t, pic, OpenAction::OpenWith, true, &fake).is_err());
        assert_eq!(open_node_with(&t, pic, OpenAction::Path, false, &fake).unwrap().path, "/srv/cat.jpg");
        assert!(fake.launched.borrow().is_empty());
    }

    #[test]
    fn kinds_and_extensions() {
        assert_eq!(file_kind("a.JPG"), FileKind::Image);
        assert_eq!(file_kind("clip.WebM"), FileKind::Video);
        assert_eq!(file_kind("track.FLAC"), FileKind::Audio);
        assert_eq!(file_kind("slides.PPTX"), FileKind::Document);
        assert_eq!(file_kind("bundle.7Z"), FileKind::Archive);
        assert_eq!(file_kind("movie.ts"), FileKind::Other);
        assert_eq!(file_kind(".bashrc"), FileKind::Other);
        assert_eq!(file_kind("noext"), FileKind::Other);
        assert_eq!(file_ext("x.verylongextension"), "");
        assert_eq!(file_ext("Setup.EXE"), "exe");
    }
}
