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

fn gio_path() -> Option<&'static str> {
    static GIO: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    GIO.get_or_init(|| super::look_path("gio")).as_deref()
}

/// Moves p to the Trash: through Finder on macOS, so it can be put back, and with gio, which
/// follows the freedesktop.org Trash specification, on Linux (or the same specification
/// implemented in Rust when gio is missing).
pub(crate) fn move_to_trash(p: &str) -> Result<(), String> {
    move_many_to_trash(&[p])
}

/// Moves multiple paths to the Trash in one batched invocation.
pub(crate) fn move_many_to_trash(paths: &[&str]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let result = if cfg!(target_os = "macos") {
        let items: Vec<String> = paths
            .iter()
            .map(|p| {
                let quoted = p.replace('\\', "\\\\").replace('"', "\\\"");
                format!("(POSIX file \"{quoted}\" as alias)")
            })
            .collect();
        let script = if items.len() == 1 {
            format!("tell application \"Finder\" to delete {}", items[0])
        } else {
            format!("tell application \"Finder\" to delete {{{}}}", items.join(", "))
        };
        run(Command::new("osascript").arg("-e").arg(script))
    } else if let Some(gio) = gio_path() {
        let mut cmd = Command::new(gio);
        cmd.args(["trash", "--"]).args(paths);
        run(&mut cmd)
    } else {
        trash::delete_all(paths).map_err(|_| {
            "Moving to the Trash needs gio, which is part of GLib. Use Delete permanently instead.".to_string()
        })
    };
    result?;
    for &p in paths {
        if fs::symlink_metadata(p).is_ok() {
            return Err("It is still there after moving it to the Trash.".into());
        }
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
