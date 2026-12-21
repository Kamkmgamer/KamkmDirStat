use super::{AppState, StatusLine, TextEdit, start_poller};
use crate::format::format_bytes;
use rune::{FileDialogOptions, FileDialogResult, Tx};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct Transfers {
    pub enabled: bool,
    pub remote_path: TextEdit,
    pub status: StatusLine,
    pub progress: Option<u32>,
    active: Option<Arc<Transfer>>,
}

#[derive(Default)]
struct Transfer {
    cancel: AtomicBool,
    state: Mutex<TransferState>,
}

#[derive(Default)]
struct TransferState {
    done: u64,
    total: u64,
    result: Option<Result<u64, String>>,
}

impl Transfers {
    pub fn active(&self) -> bool {
        self.active.is_some()
    }

    pub fn reset(&mut self) {
        if let Some(transfer) = &self.active {
            transfer.cancel.store(true, Ordering::Relaxed);
        }
        *self = Self::default();
    }

    pub fn poll_signature(&self) -> impl Fn() -> (u64, u64, bool) + Send + 'static + use<> {
        let active = self.active.clone();
        move || {
            active.as_ref().map_or((0, 0, false), |transfer| {
                let state = transfer.state.lock().unwrap_or_else(|e| e.into_inner());
                (state.done, state.total, state.result.is_some())
            })
        }
    }
}

fn remote_file(path: &str) -> Result<&str, String> {
    if !path.starts_with('/')
        || path.contains(['\0', '\r', '\n'])
        || matches!(path.rsplit('/').next(), Some("" | "." | ".."))
        || path.split('/').any(|s| matches!(s, "." | ".."))
    {
        return Err(
            "Enter an absolute remote path to a single file, such as /home/me/report.txt.".into(),
        );
    }
    Ok(path)
}

pub fn ready(s: &AppState) -> bool {
    s.server.connected
        && !s.server.connecting
        && s.server
            .machine
            .as_ref()
            .is_some_and(|machine| machine.session().is_some())
}

pub fn toggle(s: &mut AppState) {
    if ready(s) && !s.server.transfers.active() {
        s.server.transfers.enabled = !s.server.transfers.enabled;
    }
}

fn status(s: &mut AppState, text: impl Into<String>, error: bool, busy: bool) {
    s.server.transfers.status = StatusLine {
        text: text.into(),
        error,
        busy,
    };
}

pub fn pick(s: &mut AppState, tx: &mut Tx, upload: bool) {
    if !ready(s) || !s.server.transfers.enabled || s.server.transfers.active() {
        return;
    }
    let remote = match remote_file(&s.server.transfers.remote_path.text) {
        Ok(path) => path.to_owned(),
        Err(e) => {
            s.server.transfers.progress = None;
            status(s, e, true, false);
            return;
        }
    };
    let transfer = Arc::new(Transfer::default());
    s.server.transfers.active = Some(transfer.clone());
    s.server.transfers.progress = None;
    status(s, "Waiting for the local file picker…", false, true);
    let options = FileDialogOptions {
        title: if upload {
            "Choose a file to upload".into()
        } else {
            "Save downloaded file".into()
        },
        ..Default::default()
    };
    let chosen = move |s: &mut AppState, result: FileDialogResult, _: &mut Tx| {
        if !s
            .server
            .transfers
            .active
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &transfer))
        {
            return;
        }
        if transfer.cancel.load(Ordering::Relaxed) {
            s.server.transfers.active = None;
            status(s, "Transfer stopped.", false, false);
            return;
        }
        match result {
            Ok(Some(local)) => start(s, transfer, remote, local, upload),
            Ok(None) => {
                s.server.transfers.active = None;
                status(s, "File selection cancelled.", false, false);
            }
            Err(e) => {
                s.server.transfers.active = None;
                status(s, e.to_string(), true, false);
            }
        }
    };
    if upload {
        tx.open_file(options, chosen);
    } else {
        tx.save_file(options, chosen);
    }
}

fn start(s: &mut AppState, transfer: Arc<Transfer>, remote: String, local: PathBuf, upload: bool) {
    let Some(session) = s
        .server
        .machine
        .as_ref()
        .and_then(|machine| machine.session())
    else {
        s.server.transfers.active = None;
        status(
            s,
            "The SSH connection closed. Reconnect to transfer files.",
            true,
            false,
        );
        return;
    };
    status(
        s,
        if upload {
            "Uploading…"
        } else {
            "Downloading…"
        },
        false,
        true,
    );
    let worker = std::thread::Builder::new()
        .name("server-transfer".into())
        .spawn(move || {
            let result = session
                .sftp_cancellable(Some(&transfer.cancel))
                .and_then(|sftp| {
                    let mut progress = |done, total| {
                        let mut state = transfer.state.lock().unwrap_or_else(|e| e.into_inner());
                        state.done = done;
                        state.total = total;
                    };
                    let result = if upload {
                        sftp.upload_new(&local, &remote, &mut progress, &transfer.cancel)
                    } else {
                        sftp.download_new(&remote, &local, &mut progress, &transfer.cancel)
                    };
                    sftp.close();
                    result
                });
            transfer
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .result = Some(result);
        });
    if let Err(e) = worker {
        s.server.transfers.active = None;
        status(
            s,
            format!("Could not start the file transfer. {e}"),
            true,
            false,
        );
        return;
    }
    start_poller(s);
}

pub fn cancel(s: &mut AppState) {
    if let Some(transfer) = &s.server.transfers.active {
        transfer.cancel.store(true, Ordering::Relaxed);
        status(s, "Cancelling transfer…", false, true);
    }
}

pub fn poll(s: &mut AppState) {
    let Some(transfer) = &s.server.transfers.active else {
        return;
    };
    let (done, total, result) = {
        let mut state = transfer.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.done, state.total, state.result.take())
    };
    let cancelling = transfer.cancel.load(Ordering::Relaxed);
    if let Some(result) = result {
        s.server.transfers.active = None;
        s.server.transfers.progress = None;
        match result {
            Ok(bytes) => status(
                s,
                format!("Transfer complete. {} transferred.", format_bytes(bytes)),
                false,
                false,
            ),
            Err(e) if cancelling => status(s, format!("Transfer stopped. {e}"), false, false),
            Err(e) => status(s, format!("Transfer failed. {e}"), true, false),
        }
    } else if !cancelling && (total > 0 || done > 0) {
        s.server.transfers.progress =
            (total > 0).then(|| (u128::from(done.min(total)) * 100 / u128::from(total)) as u32);
        let text = if total > 0 {
            format!(
                "{} of {} transferred",
                format_bytes(done),
                format_bytes(total)
            )
        } else {
            format!("{} transferred", format_bytes(done))
        };
        status(s, text, false, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_requires_an_absolute_file_path() {
        for path in [
            "",
            "file",
            "/",
            "/folder/",
            "/folder/.",
            "/folder/..",
            "/a\0b",
            "/a\nb",
        ] {
            assert!(remote_file(path).is_err(), "{path:?}");
        }
        assert_eq!(
            remote_file("/home/user/my file ").unwrap(),
            "/home/user/my file "
        );
    }

    #[test]
    fn cancelling_waits_for_the_worker_before_allowing_another_transfer() {
        let mut s = AppState::default();
        let active = Arc::new(Transfer::default());
        s.server.transfers.active = Some(active.clone());
        cancel(&mut s);
        assert!(active.cancel.load(Ordering::Relaxed));
        assert!(s.server.transfers.active());
        active.state.lock().unwrap().result = Some(Err("Cancelled".into()));
        poll(&mut s);
        assert!(!s.server.transfers.active());
        assert!(!s.server.transfers.status.busy);
    }

    #[test]
    fn transfers_are_opt_in_and_reset_on_connection_change() {
        let mut transfers = Transfers::default();
        assert!(!transfers.enabled);
        transfers.enabled = true;
        let active = Arc::new(Transfer::default());
        transfers.active = Some(active.clone());
        transfers.reset();
        assert!(active.cancel.load(Ordering::Relaxed));
        assert!(!transfers.enabled);
        assert!(!transfers.active());
    }
}
