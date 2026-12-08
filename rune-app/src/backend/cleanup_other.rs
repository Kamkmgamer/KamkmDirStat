//! macOS and Linux parts of Clean up and Delete, ported from `cleanup_other.go`.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

pub(crate) fn hide_window(_: &mut Command) {}

pub(crate) fn is_link(_: &Path, meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// Removes a file or a link (never what it points at).
pub(crate) fn remove_entry(p: &Path, _: &fs::Metadata) -> io::Result<()> {
    fs::remove_file(p)
}

/// Makes a folder writable, as Go's module cache needs before it can be removed.
pub(crate) fn make_writable(p: &Path, meta: &fs::Metadata) {
    #[cfg(unix)]
    if meta.is_dir() {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = (p, meta);
}

/// The Trash of macOS and Linux is a folder in the user's folder, found in the scan.
pub(crate) fn recycle_bin_size() -> Result<(u64, u64), String> {
    Err("There is no Recycle Bin here.".into())
}

pub(crate) fn empty_recycle_bin() -> Result<(), String> {
    Err("There is no Recycle Bin here.".into())
}

/// Moves p to the Trash: through Finder on macOS, so it can be put back, and with gio, which
/// follows the freedesktop.org Trash specification, on Linux (or the same specification
/// implemented in Rust when gio is missing).
pub(crate) fn move_to_trash(p: &str) -> Result<(), String> {
    let result = if cfg!(target_os = "macos") {
        let quoted = p.replace('\\', "\\\\").replace('"', "\\\"");
        run(Command::new("osascript").arg("-e").arg(format!("tell application \"Finder\" to delete (POSIX file \"{quoted}\" as alias)")))
    } else if let Some(gio) = super::look_path("gio") {
        run(Command::new(gio).args(["trash", "--", p]))
    } else {
        trash::delete(p).map_err(|_| {
            "Moving to the Trash needs gio, which is part of GLib. Use Delete permanently instead.".to_string()
        })
    };
    result?;
    if fs::symlink_metadata(p).is_ok() {
        return Err("It is still there after moving it to the Trash.".into());
    }
    Ok(())
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let out = cmd.output().map_err(|e| super::os_error_text(&e))?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Err(super::first_line(&text, &out.status.to_string()))
}
