//! Every-drive search on systems other than Windows, ported from `other.go`: it is not
//! available, and every call says so.

use super::{DriveState, Status};
use crate::backend::search::{Query, QueryResult};
use std::sync::atomic::AtomicBool;

const DRIVES_WINDOWS_ONLY: &str = "Searching every drive without a scan is available on Windows.";

pub fn search(_q: &Query, _cancel: Option<&AtomicBool>) -> Result<QueryResult, String> {
    Err(DRIVES_WINDOWS_ONLY.to_string())
}

pub fn current() -> Status {
    Status { drives: Vec::<DriveState>::new(), ..Default::default() }
}

pub fn refresh(_root: &str) -> Result<(), String> {
    Err(DRIVES_WINDOWS_ONLY.to_string())
}

pub fn setup_service(_install: bool) -> Result<(), String> {
    Err(DRIVES_WINDOWS_ONLY.to_string())
}

pub fn stop() {}

/// The background indexer is a Windows service; nothing to run here.
pub fn handle_service_command(_args: &[String]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_says_windows_only() {
        assert_eq!(search(&Query::default(), None).unwrap_err(), DRIVES_WINDOWS_ONLY);
        assert_eq!(refresh("/").unwrap_err(), DRIVES_WINDOWS_ONLY);
        assert_eq!(setup_service(true).unwrap_err(), DRIVES_WINDOWS_ONLY);
        let st = current();
        assert!(!st.supported && st.drives.is_empty());
        assert!(!handle_service_command(&["--index-service".into()]));
        stop();
    }
}
