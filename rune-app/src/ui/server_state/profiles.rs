use super::{AppState, AuthMethod, Connection, TextEdit, validate};
use crate::backend::history::remote_key;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Profile {
    pub name: String,
    pub host: String,
    port: String,
    user: String,
    method: AuthMethod,
    folder: String,
    stay_on_fs: bool,
    fast_helper: bool,
}

impl Profile {
    pub fn endpoint(&self) -> String {
        let mut endpoint = if self.user.is_empty() {
            self.host.clone()
        } else {
            format!("{}@{}", self.user, self.host)
        };
        if !self.port.is_empty() {
            endpoint.push(':');
            endpoint.push_str(&self.port);
        }
        endpoint
    }

    fn apply(self, s: &mut AppState) {
        s.ssh_host_edit = TextEdit::new(&self.host);
        s.server.port_edit = TextEdit::new(&self.port);
        s.ssh_user_edit = TextEdit::new(&self.user);
        s.server.method = self.method;
        s.server.key_file_edit = TextEdit::default();
        super::clear_secrets(s);
        s.ssh_path_edit = TextEdit::new(&self.folder);
        s.ssh.stay_on_fs = self.stay_on_fs;
        s.ssh.fast_helper = self.fast_helper;
    }
}

#[derive(Default)]
pub struct Draft {
    pub original_name: Option<String>,
    pub name: TextEdit,
    pub host: TextEdit,
    pub port: TextEdit,
    pub user: TextEdit,
    pub method: AuthMethod,
    pub folder: TextEdit,
    pub stay_on_fs: bool,
    pub fast_helper: bool,
}

impl Draft {
    fn from_form(s: &AppState) -> Self {
        Self {
            host: TextEdit::new(&s.ssh_host_edit.text),
            port: TextEdit::new(&s.server.port_edit.text),
            user: TextEdit::new(&s.ssh_user_edit.text),
            method: s.server.method,
            folder: TextEdit::new(&s.ssh_path_edit.text),
            stay_on_fs: s.ssh.stay_on_fs,
            fast_helper: s.ssh.fast_helper,
            ..Self::default()
        }
    }

    fn from_profile(profile: &Profile) -> Self {
        Self {
            original_name: Some(profile.name.clone()),
            name: TextEdit::new(&profile.name),
            host: TextEdit::new(&profile.host),
            port: TextEdit::new(&profile.port),
            user: TextEdit::new(&profile.user),
            method: profile.method,
            folder: TextEdit::new(&profile.folder),
            stay_on_fs: profile.stay_on_fs,
            fast_helper: profile.fast_helper,
        }
    }

    fn profile(&self) -> Result<Profile, String> {
        let name = self.name.text.trim();
        if name.is_empty() {
            return Err("Enter a name for the SSH profile.".into());
        }
        let connection = Connection {
            host: self.host.text.trim().into(),
            port: self.port.text.trim().into(),
            user: self.user.text.trim().into(),
            ..Default::default()
        };
        validate(&connection)?;
        Ok(Profile {
            name: name.into(),
            host: connection.host,
            port: connection.port,
            user: connection.user,
            method: self.method,
            folder: self.folder.text.trim().into(),
            stay_on_fs: self.stay_on_fs,
            fast_helper: self.fast_helper,
        })
    }
}

#[derive(Default)]
pub struct Profiles {
    pub draft: Option<Draft>,
    pub error: Option<String>,
    pub host_focused: bool,
    saved: OnceLock<Result<Vec<Profile>, String>>,
    by_endpoint: OnceLock<HashMap<String, Vec<String>>>,
    selected: Option<String>,
    // Keep the original address as well as the name. SSH config may resolve
    // an alias to a different hostname, username and port.
    monitor: Option<(String, Option<String>)>,
}

impl Profiles {
    pub(super) fn bind_monitor(&mut self, connection: &Connection) {
        let key = remote_key(&connection.user, &connection.host, &connection.port);
        self.monitor = Some((key, self.selected.clone()));
    }

    pub(super) fn clear_monitor(&mut self) {
        self.monitor = None;
    }

    pub fn clear_selected(&mut self) {
        self.selected = None;
    }

    pub fn is_selected(&self, name: &str) -> bool {
        self.selected.as_deref() == Some(name)
    }

    pub fn monitor_name(&self, machine: &str) -> Option<&str> {
        let (entered, preferred) = match &self.monitor {
            Some((entered, preferred)) => (entered.as_str(), preferred.as_deref()),
            None if !machine.is_empty() => (machine, None),
            None => return None,
        };
        // Activity can render at display frequency. Index once per profile edit.
        let endpoints = self.by_endpoint.get_or_init(|| {
            let mut index = HashMap::<_, Vec<_>>::new();
            for profile in self.saved().unwrap_or_default() {
                let key = remote_key(&profile.user, &profile.host, &profile.port);
                index.entry(key).or_default().push(profile.name.clone());
            }
            index
        });
        let names = endpoints.get(entered).or_else(|| endpoints.get(machine))?;
        match names.as_slice() {
            [name] => Some(name),
            _ => preferred.filter(|name| names.iter().any(|n| n.as_str() == *name)),
        }
    }

    fn rename_selection(&mut self, old: &str, new: Option<String>) {
        if self.selected.as_deref() == Some(old) {
            self.selected = new.clone();
        }
        if let Some((_, name)) = &mut self.monitor
            && name.as_deref() == Some(old)
        {
            *name = new;
        }
    }

    pub fn saved(&self) -> Result<&[Profile], &str> {
        self.saved
            .get_or_init(|| {
                if cfg!(test) {
                    return Ok(Vec::new());
                }
                read(&crate::settings::settings_dir())
            })
            .as_deref()
            .map_err(String::as_str)
    }

    pub fn suggestion(&self, host: &str) -> Option<&Profile> {
        let query = host.trim().to_lowercase();
        if query.is_empty() {
            return None;
        }
        self.saved()
            .ok()?
            .iter()
            .filter_map(|profile| {
                let name = profile.name.to_lowercase();
                let host = profile.host.to_lowercase();
                let rank = if name == query {
                    0
                } else if host == query {
                    1
                } else if name.starts_with(&query) || host.starts_with(&query) {
                    2
                } else if name.contains(&query) || host.contains(&query) {
                    3
                } else {
                    return None;
                };
                Some((rank, profile))
            })
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, profile)| profile)
    }
}

fn read(dir: &Path) -> Result<Vec<Profile>, String> {
    let bytes = match std::fs::read(dir.join("ssh-profiles.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn write(dir: &Path, profiles: &[Profile]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(profiles).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist(dir.join("ssh-profiles.json"))
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn select(s: &mut AppState, name: &str) -> bool {
    if s.server.connecting {
        return false;
    }
    let Some(profile) = s
        .server
        .profiles
        .saved()
        .ok()
        .and_then(|profiles| profiles.iter().find(|profile| profile.name == name))
        .cloned()
    else {
        return false;
    };
    s.server.profiles.selected = Some(profile.name.clone());
    profile.apply(s);
    super::st::toast(s, "Profile loaded. Select Connect to use it.");
    true
}

pub fn begin(s: &mut AppState, name: Option<&str>) {
    let draft = match name {
        None => Draft::from_form(s),
        Some(name) => {
            let Some(profile) = s.server.profiles
                .saved()
                .ok()
                .and_then(|saved| saved.iter().find(|profile| profile.name == name))
            else {
                return;
            };
            Draft::from_profile(profile)
        }
    };
    s.server.profiles.draft = Some(draft);
    s.server.profiles.error = None;
}

pub fn cancel(s: &mut AppState) {
    s.server.profiles.draft = None;
    s.server.profiles.error = None;
}

pub fn save(s: &mut AppState) {
    let Some(draft) = s.server.profiles.draft.as_ref() else {
        return;
    };
    let original = draft.original_name.clone();
    let name = draft.name.text.trim().to_owned();
    let result = draft.profile().and_then(|profile| {
        change(
            &mut s.server.profiles,
            &crate::settings::settings_dir(),
            |profiles| upsert(profiles, original.as_deref(), profile),
        )
    });
    match result {
        Ok(()) => {
            if let Some(old) = original {
                s.server.profiles.rename_selection(&old, Some(name));
            }
            cancel(s);
        }
        Err(e) => s.server.profiles.error = Some(e),
    }
}

fn upsert(
    profiles: &mut Vec<Profile>,
    original: Option<&str>,
    profile: Profile,
) -> Result<(), String> {
    if profiles
        .iter()
        .any(|other| other.name == profile.name && Some(other.name.as_str()) != original)
    {
        return Err("A profile with this name already exists.".into());
    }
    if let Some(original) = original {
        let Some(old) = profiles.iter_mut().find(|old| old.name == original) else {
            return Err(
                "This SSH profile was removed. Reopen the editor to create it again.".into(),
            );
        };
        *old = profile;
    } else {
        profiles.push(profile);
    }
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(())
}

pub fn remove(s: &mut AppState) {
    let Some(name) = s
        .server
        .profiles
        .draft
        .as_ref()
        .and_then(|draft| draft.original_name.clone())
    else {
        return;
    };
    match change(
        &mut s.server.profiles,
        &crate::settings::settings_dir(),
        |profiles| {
            profiles.retain(|profile| profile.name != name);
            Ok(())
        },
    ) {
        Ok(()) => {
            s.server.profiles.rename_selection(&name, None);
            cancel(s);
        }
        Err(e) => s.server.profiles.error = Some(e),
    }
}

fn change(
    state: &mut Profiles,
    dir: &Path,
    update: impl FnOnce(&mut Vec<Profile>) -> Result<(), String>,
) -> Result<(), String> {
    let mut profiles = read(dir)?;
    update(&mut profiles)?;
    write(dir, &profiles)?;
    state.saved = OnceLock::from(Ok(profiles));
    state.by_endpoint.take();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, host: &str) -> Profile {
        Draft {
            name: TextEdit::new(name),
            host: TextEdit::new(host),
            port: TextEdit::new("2222"),
            user: TextEdit::new("builder"),
            method: AuthMethod::Key,
            folder: TextEdit::new("/data"),
            stay_on_fs: true,
            fast_helper: true,
            ..Draft::default()
        }
        .profile()
        .unwrap()
    }

    #[test]
    fn activity_uses_the_connected_profile_even_when_the_form_changes() {
        use crate::ui::state::{MachineTab, ViewTab};
        let mut s = AppState::default();
        s.server.profiles.saved = OnceLock::from(Ok(vec![
            profile("Build server", "ci-alias"),
            profile("Second profile", "ci-alias"),
            profile("Backup", "backup.example"),
        ]));
        assert!(select(&mut s, "Second profile"));
        let connection = super::super::form_connection(&s);
        s.server.profiles.bind_monitor(&connection);
        s.active_tab = ViewTab::Activity;
        s.machine_tab = MachineTab::Remote;
        s.remote.mon.who = "builder@resolved.example:2222".into();
        s.remote.mon.machine = s.remote.mon.who.clone();
        s.remote.mon.hello = Some(Default::default());
        assert!(select(&mut s, "Backup"));

        let mut rt = rune::Runtime::new(s, crate::ui::view, (1140., 720.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("act-source").is_none());
        assert!(rt.find("act-privilege").is_none());
        assert!(rt.find("act-title").is_some());
        assert!(rt.elements().into_iter().any(|e| e.text.as_deref() == Some("Second profile")));
        assert!(!rt.elements().into_iter().any(|e| e.text.as_deref() == Some("builder@resolved.example:2222")));
    }

    #[test]
    fn activity_matches_the_whole_address_and_refreshes_after_edits() {
        let dir = tempfile::tempdir().unwrap();
        let mut profiles = Profiles::default();
        let mut saved = profile("Main", "Box");
        saved.port.clear();
        change(&mut profiles, dir.path(), |all| upsert(all, None, saved.clone())).unwrap();
        assert_eq!(profiles.monitor_name("builder@box:22"), Some("Main"));
        assert_eq!(profiles.monitor_name("builder@box:2222"), None);
        assert_eq!(profiles.monitor_name("other@box:22"), None);
        saved.name = "Production".into();
        change(&mut profiles, dir.path(), |all| upsert(all, Some("Main"), saved)).unwrap();
        assert_eq!(profiles.monitor_name("builder@box:22"), Some("Production"));
    }

    #[test]
    fn profiles_round_trip_rename_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = Profiles::default();
        let original = profile("build", "buildbox");
        change(&mut state, dir.path(), |profiles| {
            upsert(profiles, None, original.clone())
        })
        .unwrap();
        assert_eq!(read(dir.path()).unwrap(), vec![original.clone()]);

        let mut draft = Draft::from_profile(&original);
        draft.name = TextEdit::new("CI");
        let renamed = draft.profile().unwrap();
        change(&mut state, dir.path(), |profiles| {
            upsert(profiles, Some("build"), renamed.clone())
        })
        .unwrap();
        assert!(
            change(&mut state, dir.path(), |profiles| upsert(
                profiles,
                None,
                renamed.clone()
            ))
            .is_err()
        );
        assert_eq!(read(dir.path()).unwrap(), vec![renamed.clone()]);
        assert_eq!(state.saved().unwrap(), &[renamed]);
        change(&mut state, dir.path(), |profiles| {
            profiles.clear();
            Ok(())
        })
        .unwrap();
        assert!(state.saved().unwrap().is_empty());
        assert!(read(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn suggestions_fill_the_form_without_changing_the_connection() {
        let mut s = AppState::default();
        let saved = profile("CI Builder", "buildbox.example");
        s.server.profiles.saved =
            OnceLock::from(Ok(vec![profile("Backup", "backup.example"), saved.clone()]));
        for query in ["CI", "BUILDBOX", ".example", "ci builder"] {
            assert!(s.server.profiles.suggestion(query).is_some(), "{query}");
        }
        for query in ["", "  ", "elsewhere"] {
            assert!(s.server.profiles.suggestion(query).is_none(), "{query}");
        }
        assert_eq!(s.server.profiles.suggestion("BUILD").unwrap(), &saved);

        s.server.who = "current@server".into();
        s.server.connected = true;
        s.server.password_edit = TextEdit::new("secret-password");
        s.server.passphrase_edit = TextEdit::new("secret-passphrase");
        s.server.key_file_edit = TextEdit::new("/private-key");
        s.server.connecting = true;
        assert!(!select(&mut s, "CI Builder"));
        s.server.connecting = false;
        assert!(select(&mut s, "CI Builder"));
        assert_eq!(s.server.who, "current@server");
        assert!(s.server.connected);
        assert_eq!(s.ssh_host_edit.text, "buildbox.example");
        assert_eq!(s.ssh_user_edit.text, "builder");
        assert_eq!(s.server.port_edit.text, "2222");
        assert_eq!(s.ssh_path_edit.text, "/data");
        assert!(s.ssh.stay_on_fs && s.ssh.fast_helper);
        assert_eq!(s.server.method, AuthMethod::Key);
        assert!(s.server.key_file_edit.text.is_empty());
        assert!(s.server.password_edit.text.is_empty());
        assert!(s.server.passphrase_edit.text.is_empty());
        s.server.password_edit = TextEdit::new("secret-password");
        s.server.passphrase_edit = TextEdit::new("secret-passphrase");
        s.server.key_file_edit = TextEdit::new("/private-key");
        begin(&mut s, None);
        let draft = s.server.profiles.draft.as_mut().unwrap();
        draft.name = TextEdit::new("CI Builder");
        let captured = draft.profile().unwrap();
        assert_eq!(captured, saved);
        let json = serde_json::to_string(&captured).unwrap();
        for credential in ["key_file", "password", "passphrase"] {
            assert!(!json.contains(credential));
        }
    }

    #[test]
    fn tab_completes_a_focused_host_suggestion() {
        fn view(s: &AppState, _: &mut rune::Cx<AppState>) -> rune::El {
            crate::ui::server_view::panel(s, s.palette(true))
        }

        let mut s = AppState::default();
        s.ssh_host_edit = TextEdit::new("CI");
        s.server.profiles.saved =
            OnceLock::from(Ok(vec![profile("CI Builder", "buildbox.example")]));
        let mut rt = rune::Runtime::new(s, view, (310.0, 850.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);

        let (x, y) = rt.find("input-ssh-host").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("ssh-host-suggestion").is_some());
        assert_eq!(rt.state.ssh_host_edit.text, "CI");

        rt.key(rune::KeyEvent {
            key: rune::Key::Tab,
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.ssh_host_edit.text, "buildbox.example");
        assert_eq!(rt.state.ssh_user_edit.text, "builder");
        assert!(!rt.state.server.profiles.host_focused);
        assert!(rt.find("ssh-host-suggestion").is_none());
        assert!(!rt.state.server.connecting);
    }
}
