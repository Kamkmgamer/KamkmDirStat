//! File opening, Explorer/Finder reveal, Recycle Bin / Trash, and permanent deletion.

use std::fs;
use std::path::Path;
#[cfg(any(windows, target_os = "macos"))]
use std::process::Command;

pub fn delete_to_trash(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Refusing to delete an empty path.".into());
    }
    trash::delete(path).map_err(|e| format!("Could not move to Recycle Bin: {e}"))
}

pub fn delete_permanently(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Refusing to delete an empty path.".into());
    }
    let p = Path::new(path);
    let meta = fs::symlink_metadata(p).map_err(|e| e.to_string())?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(p).map_err(|e| format!("Could not delete folder: {e}"))
    } else {
        fs::remove_file(p).map_err(|e| format!("Could not delete file: {e}"))
    }
}

pub fn open_path(path: &str) -> Result<(), String> {
    open::that(path).map_err(|e| format!("Could not open {path}: {e}"))
}

pub fn reveal_in_file_manager(path: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        Command::new("explorer")
            .arg(format!("/select,{path}"))
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .args(["-R", path])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let parent = Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());
        open::that(parent).map_err(|e| e.to_string())
    }
}
