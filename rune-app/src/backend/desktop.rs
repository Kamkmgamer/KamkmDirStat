//! Safe removal for the local desktop.

#[cfg(not(windows))]
use std::path::Path;

#[cfg(windows)]
mod eject;

#[cfg(windows)]
pub use self::{
    eject::eject,
};

#[cfg(not(windows))]
pub fn eject(_root: &Path) -> Result<(), String> {
    Err("Safe USB ejection is supported only on Windows".into())
}

#[cfg(all(test, not(windows)))]
#[test]
fn unsupported_desktop_operations() {
    assert!(eject(Path::new("/")).is_err());
}
