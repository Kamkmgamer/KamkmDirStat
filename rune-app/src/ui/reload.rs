//! Hand the local session directly to the new executable over its stdin.
//! No credentials or temporary session file. The new process waits until the
//! old one closes its history and preferences before opening the same profile.
use super::{
    explorer,
    state::{AppState, MachineTab, ViewTab},
    theme_edit::ThemePane,
};
use std::{
    io::{Read, Write},
    path::Path,
    process::{ChildStdin, Command, Stdio},
};

const ARG: &str = "--kamkm-resume";
const LIMIT: usize = 2 << 20;

fn session_path() -> std::path::PathBuf {
    crate::settings::settings_dir().join("local-session.json")
}

pub(crate) fn forget_saved_session() {
    if !cfg!(test) && !rune::is_headless() {
        let _ = std::fs::remove_file(session_path());
    }
}

pub(crate) fn save_on_exit(s: &AppState) {
    if !s.settings.restore_session || cfg!(test) || rune::is_headless() {
        return;
    }
    let path = session_path();
    let result = (|| -> std::io::Result<()> {
        let mut session = Session::capture(s);
        session.updated = false;
        if s.machine_tab == MachineTab::Remote {
            session.processes.clear();
            session.search.clear();
        }
        let bytes = serde_json::to_vec(&session)?;
        if bytes.len() > LIMIT {
            return Err(std::io::Error::other("session exceeds the size limit"));
        }
        let parent = path.parent().unwrap();
        std::fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(&bytes)?;
        tmp.persist(path)?;
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("Could not save the local session: {e}");
    }
}

pub(crate) fn restore_on_start(s: &mut AppState) {
    if let Ok(file) = std::fs::File::open(session_path()) {
        let mut bytes = Vec::new();
        if file.take((LIMIT + 1) as u64).read_to_end(&mut bytes).is_ok()
            && bytes.len() <= LIMIT
            && let Ok(mut session) = serde_json::from_slice::<Session>(&bytes)
        {
            session.updated = false;
            session.restore(s);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Session {
    tab: ViewTab,
    folders: explorer::SavedFolders,
    processes: String,
    search: String,
    local_folder: String,
    updated: bool,
}

impl Session {
    fn capture(s: &AppState) -> Self {
        Self {
            tab: s.active_tab,
            folders: s.explorer.saved_folders(),
            processes: s.proc_filter_edit.text.clone(),
            search: s.search_edit.text.clone(),
            local_folder: s.local_folder_edit.text.clone(),
            updated: s.preferences.installed.is_some(),
        }
    }

    pub fn restore(self, s: &mut AppState) {
        s.machine_tab = MachineTab::Local;
        s.set_tab(self.tab);
        s.proc_filter_edit = rune::TextEdit::new(self.processes);
        s.search_edit = rune::TextEdit::new(self.search);
        s.local_folder_edit = rune::TextEdit::new(self.local_folder);
        explorer::restore_folders(s, self.folders);
        if self.updated {
            s.show_toast(
                "Update complete".into(),
                "Your local session has been restored.".into(),
                false,
            );
        }
    }
}

pub fn receive() -> Option<Session> {
    if !std::env::args_os().skip(1).any(|arg| arg == ARG) {
        return None;
    }
    let mut data = Vec::new();
    std::io::stdin().lock().take((LIMIT + 1) as u64).read_to_end(&mut data).ok()?;
    if data.len() > LIMIT {
        return None;
    }
    serde_json::from_slice(&data).ok()
}

pub(super) fn blocked(s: &AppState) -> Option<&'static str> {
    if s.commands.open {
        return Some("Close the command palette to continue.");
    }
    if s.shell.hidden || s.shell.exiting {
        return Some("The window is in the background.");
    }
    if s.local.scanning
        || s.remote.scanning
        || s.drives_ui.busy
        || s.storage_ui.deleting
        || s.local.storage.clean.as_ref().is_some_and(|c| c.busy())
        || !s.local.mon.pending.is_empty()
        || s.preferences.login_busy
    {
        return Some("Waiting for background work to finish.");
    }
    if !s.server.parked.is_empty()
        || s.server.connected
        || s.server.connecting
        || s.machine_tab == MachineTab::Remote
        || s.server.scan_active
        || s.server.download.is_some()
        || s.server.transfers.active()
    {
        return Some("Finish your SSH session and return to this computer.");
    }
    if s.local.storage.results.is_some() {
        return Some("The current scan will stay open until you quit.");
    }
    if s.workflow.running
        || s.explorer.reload_blocked()
        || s.ports.open
        || s.confirm.is_some()
        || s.act.confirm.is_some()
        || s.layout_editing
        || s.popup_request.is_some()
        || s.storage_ui.confirm.is_some()
        || s.theme_pane != ThemePane::None
        || s.server.profiles.draft.is_some()
        || s.hist.drag.is_some()
        || s.hist.custom.is_some()
    {
        return Some("Finish editing, browsing media or tracking activity before restarting.");
    }
    None
}

pub struct Handoff {
    pipe: ChildStdin,
    bytes: Vec<u8>,
}

impl Handoff {
    fn start(exe: &Path, session: Session) -> Result<Self, String> {
        let bytes = serde_json::to_vec(&session).map_err(|e| e.to_string())?;
        if bytes.len() > LIMIT {
            return Err("Too many open folders to restore automatically.".into());
        }
        let mut child = Command::new(exe)
            .args(["--", ARG])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not start the app. {e}"))?;
        Ok(Self {
            pipe: child.stdin.take().ok_or("Could not open a restart channel.")?,
            bytes,
        })
    }

    pub fn finish(mut self) {
        let _ = self.pipe.write_all(&self.bytes);
    }
}

pub(super) fn restart(s: &mut AppState) -> Result<(), String> {
    if let Some(reason) = blocked(s) {
        return Err(reason.into());
    }
    if s.preferences.handoff.is_some() || s.preferences.busy {
        return Err("An update is in progress.".into());
    }
    let handle = s.handle.as_ref().ok_or("Restart is only available in the desktop app.")?;
    let exe = match &s.preferences.installed {
        Some(path) => path.clone(),
        None => std::env::current_exe().map_err(|e| e.to_string())?,
    };
    s.preferences.handoff = Some(Handoff::start(&exe, Session::capture(s))?);
    s.shell.exiting = true;
    handle.quit();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_the_local_view_and_defers_during_work() {
        let mut s = AppState::default();
        let root = env!("CARGO_MANIFEST_DIR");
        explorer::browse_hit(&mut s, root, true);
        s.proc_filter_edit = rune::TextEdit::new("explorer");
        s.server.password_edit = rune::TextEdit::new("not part of a restart");
        let bytes = serde_json::to_vec(&Session::capture(&s)).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("not part of a restart"));
        let mut fresh = AppState::default();
        serde_json::from_slice::<Session>(&bytes).unwrap().restore(&mut fresh);
        assert_eq!(fresh.active_tab, ViewTab::Explorer);
        assert_eq!(fresh.proc_filter_edit.text, "explorer");
        assert!(explorer::can_save_macro(&fresh));
        assert!(blocked(&fresh).is_none());
        fresh.local.scanning = true;
        assert!(blocked(&fresh).is_some());
        fresh.local.scanning = false;
        fresh.server.connected = true;
        assert!(blocked(&fresh).is_some());
    }
}
