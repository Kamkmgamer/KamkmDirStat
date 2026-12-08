//! macOS and Linux parts of opening files, ported from `open_other.go`.

use std::path::Path;
use std::process::{Command, Stdio};

/// Starts a program and reaps it in the background.
fn start(cmd: &mut Command) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| crate::backend::cleanup::os_error_text(&e))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// A file:// URI for a full path.
fn file_uri(p: &str) -> String {
    let mut s = String::from("file://");
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// Asks the file manager to show the item selected, through the freedesktop.org
/// FileManager1 interface that Nautilus, Dolphin, Nemo, Caja and others offer.
fn show_items(p: &str) -> bool {
    let Some(dbus) = crate::backend::cleanup::look_path("dbus-send") else {
        return false;
    };
    Command::new(dbus)
        .args([
            "--session",
            "--print-reply",
            "--reply-timeout=3000",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
        ])
        .arg(format!("array:string:{}", file_uri(p)))
        .arg("string:")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Opens p with its default program, or with reveal shows it in the file manager.
pub(super) fn launch(p: &str, reveal: bool) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return if reveal { start(Command::new("open").args(["-R", p])) } else { start(Command::new("open").arg(p)) };
    }
    if reveal {
        if show_items(p) {
            return Ok(());
        }
        // File managers differ in how they select an item, so open its folder.
        let dir = Path::new(p).parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string());
        return start(Command::new("xdg-open").arg(dir));
    }
    start(Command::new("xdg-open").arg(p))
}

pub(super) fn open_with(_: &str) -> Result<(), String> {
    Err("Open with is not available here.".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_uris_are_escaped() {
        assert_eq!(super::file_uri("/home/me/a b#.txt"), "file:///home/me/a%20b%23.txt");
    }
}
