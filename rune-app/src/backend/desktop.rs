//! Native file clipboard and safe removal for the local desktop.

#[cfg(not(windows))]
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod eject;

#[cfg(windows)]
pub use self::{
    clipboard::{clear_files, get_files, put_files},
    eject::eject,
};

#[cfg(not(windows))]
pub fn put_files(_paths: &[PathBuf], _moving: bool) -> Result<(), String> {
    Err("The system file clipboard is supported only on Windows".into())
}

#[cfg(not(windows))]
pub fn get_files() -> Result<Option<(Vec<PathBuf>, bool)>, String> {
    Ok(None)
}

#[cfg(not(windows))]
pub fn clear_files() -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
pub fn eject(_root: &Path) -> Result<(), String> {
    Err("Safe USB ejection is supported only on Windows".into())
}

#[cfg(all(test, not(windows)))]
#[test]
fn unsupported_desktop_operations() {
    assert_eq!(get_files(), Ok(None));
    assert!(put_files(&[], false).is_err());
    assert!(eject(Path::new("/")).is_err());
}
