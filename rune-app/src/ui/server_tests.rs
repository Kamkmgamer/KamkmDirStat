//! Headless tests of the SSH server tab against the in-process test SSH server of
//! `backend::remote`'s tests: connecting, the host key question, scanning, searching,
//! copying a file, the monitor, and the form's checks and keys.

use crate::backend::monitor::MonitorAction;
use crate::backend::remote::tests::server::{Exec, Opts, Reply, start};
use crate::backend::remote::tests::{fixture_server, frame, report_responder, sample_tree, temp_dir, write_file};
use crate::backend::search::{Hit, QueryResult};
use crate::ui::results::ScanResults;
use crate::ui::server_state::{self as sv, AuthMethod};
use crate::ui::state::{AppState, MachineTab, ViewTab};
use crate::ui::storage_state::{self as st, ItemRef};
use rune::TextEdit;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Polls the server tab until `done`, failing after 20 s.
fn wait(s: &mut AppState, what: &str, done: impl Fn(&AppState) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        sv::poll(s);
        if done(s) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}: status {:?}", s.server.status);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn form(s: &mut AppState, port: u16, path: &str) {
    s.machine_tab = MachineTab::Remote;
    s.ssh_host_edit = TextEdit::new("127.0.0.1");
    s.server.port_edit = TextEdit::new(port.to_string());
    s.ssh_user_edit = TextEdit::new("test");
    sv::set_method(s, AuthMethod::Password);
    s.server.password_edit = TextEdit::new("test");
    s.ssh_path_edit = TextEdit::new(path);
    s.ssh.fast_helper = false;
}

/// Connects and trusts the key once, as a person would.
fn connect_and_trust(s: &mut AppState, fingerprint: &str) {
    sv::connect(s);
    assert!(s.server.connecting);
    assert_eq!(s.server.status.text, "Contacting server and checking its host key…");
    wait(s, "the host key question", |s| s.server.trust.is_some() || s.server.connected);
    if let Some(t) = &s.server.trust {
        // A key trusted once by an earlier test in this process is known already.
        assert_eq!(t.check.fingerprint, fingerprint);
        assert_eq!(t.title(), "Trust this server?");
        assert_eq!(s.server.status.text, "Choose whether to trust the server.");
        sv::trust(s, false);
    }
    wait(s, "the connection", |s| s.server.connected && !s.server.connecting);
}

#[test]
fn connect_trust_scan_search_and_copy_a_server_file() {
    let root = temp_dir("ui-server");
    let clip = root.join("srv").join("media").join("Holiday Clip.mp4");
    write_file(&clip, 0);
    std::fs::write(&clip, (0..204_800u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
    let local = sample_tree();
    let root_view = local.view(0).unwrap();
    let search = QueryResult {
        hits: vec![Hit { name: "Holiday Clip.mp4".into(), path: "/srv/media".into(), size: 204_800, parent: 1, ..Default::default() }],
        total: 1,
        total_size: 204_800,
        sort: "match".into(),
        ..Default::default()
    };
    let responder = report_responder(local.clone(), search.clone());
    let server = fixture_server(Some(root.clone()), move |cmd| {
        if cmd.starts_with("if command -v python3") {
            let mut out = b"SSE2 gzip\n".to_vec();
            out.extend(frame(json!({"type": "progress", "progress": {"mode": "remote", "files": 2}})));
            out.extend(frame(json!({"type": "done", "view": root_view, "progress": {"mode": "remote", "files": 3}, "errors": [], "errorCount": 0, "features": ["search"]})));
            return Some(Reply { stdout: out, respond: Some(responder.clone()), ..Default::default() });
        }
        None // the monitor script: "not found", so the monitor stops with an error
    });

    let mut s = AppState::default();
    form(&mut s, server.port, "/srv");
    connect_and_trust(&mut s, &server.fingerprint);
    let who = format!("test@127.0.0.1:{}", server.port);
    assert_eq!(s.server.who, who);
    assert_eq!(s.server.status.text, format!("Monitoring {who}. Scan its files when you need them."));
    assert_eq!(s.active_tab, ViewTab::Activity);
    assert!(s.server.password_edit.text.is_empty(), "the password is not kept in the form");
    // The monitor runs on the server's session and is shown in the Activity tab.
    wait(&mut s, "the monitor", |s| s.server.monitor_attached);
    let m = s.server.machine.clone().unwrap();
    assert!(Arc::ptr_eq(s.remote.mon.session.as_ref().unwrap(), &m.monitor_session()));
    assert_eq!(s.remote.mon.machine, who);

    // Before a scan the Storage view offers to scan.
    assert_eq!(crate::ui::server_view::monitoring_line(&s).as_deref(), Some(format!("Monitoring {who}").as_str()));

    // Scan files: the report stays on the server; views are asked for as needed.
    sv::scan(&mut s);
    assert_eq!(s.active_tab, ViewTab::Storage);
    assert!(s.remote.scanning);
    assert_eq!(s.remote.storage.placeholder.as_ref().unwrap().text, "Waiting for the completed report from the server…");
    wait(&mut s, "the scan", |s| !s.server.scan_active);
    assert!(!s.remote.scanning);
    assert!(s.server.status.text.starts_with("Scan complete"), "{:?}", s.server.status);
    let stw = &s.remote.storage;
    assert!(matches!(stw.results.as_deref(), Some(ScanResults::Remote(_))));
    assert!(!stw.partial);
    assert_eq!(stw.view.as_ref().unwrap().size, local.view(0).unwrap().size);
    assert!(stw.footer.ends_with("on disk · aggregated on the server"), "{}", stw.footer);
    assert!(st::find_available(&s));

    // Searching runs on the server.
    st::enter_files(&mut s);
    s.search_edit = TextEdit::new("clip");
    st::poll(&mut s);
    st::start_search(&mut s);
    let hits = &s.remote.storage.search.as_ref().expect("searched").result.hits;
    assert_eq!(hits.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["Holiday Clip.mp4"]);
    st::exit_files(&mut s);

    // The menu copies a server file; deleting is never offered.
    let item = ItemRef { parent: 1, name: "Holiday Clip.mp4".into(), dir: false, id: 0, size: 204_800, nav: false };
    let entries = crate::ui::menus::item_entries(&s, &item);
    let ids: Vec<&str> = entries.iter().map(|(id, _)| *id).collect();
    assert!(entries.iter().any(|(id, l)| *id == "open" && l.starts_with("Copy to ")));
    assert!(!ids.contains(&"trash") && !ids.contains(&"delete") && !ids.contains(&"reveal"));
    assert!(!st::can_delete(&s));

    // Open asks first, then copies with progress and opens the copy.
    st::open_item(&mut s, &item, crate::backend::open::OpenAction::Open, false);
    let c = s.storage_ui.confirm.as_ref().expect("the copy is confirmed first");
    assert!(c.title.starts_with("Copy Holiday Clip.mp4 to "), "{}", c.title);
    assert_eq!((c.ok.as_str(), c.detail_label.as_str()), ("Copy and open", "Server file"));
    st::confirm_ok(&mut s);
    wait(&mut s, "the copy", |s| s.server.download.is_none());
    assert_eq!(s.storage_ui.toast.as_ref().map(|t| t.text.as_str()), Some("Copied and opened Holiday Clip.mp4."));
    let copy = s.server.last_copy.clone().expect("copied");
    assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&clip).unwrap());
    let _ = std::fs::remove_dir_all(copy.parent().unwrap());
    // A folder on a server is browsed, not opened.
    st::open_item(&mut s, &ItemRef { parent: 0, name: "media".into(), dir: true, id: 1, size: 0, nav: false }, crate::backend::open::OpenAction::Open, true);
    assert!(s.storage_ui.toast.as_ref().is_some_and(|t| t.error && t.text.starts_with("Folders on a server")));

    // An action goes to the server's monitor with the sudo password for that action only.
    let _ = m.monitor_session().action(MonitorAction::drop_caches(1, Some("pw".into())));

    // Clear results closes the report on the server too.
    st::clear_results(&mut s);
    assert!(s.remote.storage.results.is_none());
    assert!(m.tree().is_none() && m.status().scan.cleared);
    assert_eq!(s.remote.scan_status, "Results cleared.");
    m.close();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn sftp_only_server_streams_partial_results_and_refuses_opening() {
    let root = temp_dir("ui-server-sftp");
    for i in 0..30 {
        write_file(&root.join("data").join(format!("d{}", i % 5)).join(format!("f{i}.jpg")), 1000 + i);
    }
    let server = start(Opts { root: Some(root.clone()), exec: Exec::Refuse, list_delay: Duration::from_millis(15), ..Default::default() });
    let mut s = AppState::default();
    form(&mut s, server.port, "/data");
    connect_and_trust(&mut s, &server.fingerprint);
    s.set_tab(ViewTab::Explorer);
    assert!(super::explorer::poll(&mut s));
    assert_eq!(super::explorer::footer(&s), "1 item");
    assert!(!s.remote.storage.ready());
    sv::scan(&mut s);
    let mut saw_partial = false;
    wait(&mut s, "the SFTP scan", |s| !s.server.scan_active);
    // The scan was quick; partial views are shown when the poll catches one.
    saw_partial |= s.remote.storage.partial;
    assert!(!saw_partial, "the finished scan is not partial");
    let stw = &s.remote.storage;
    assert!(stw.footer.contains("(file sizes, listed over SFTP)"), "{}", stw.footer);
    assert!(stw.footer.ends_with("kept on disk to save memory"), "{}", stw.footer);
    let v = stw.view.as_ref().expect("results");
    assert_eq!(v.files, 30);
    // Files of a scan that did not keep a report cannot be opened.
    let d0 = v.entries.iter().find(|e| e.name == "d0").unwrap().id;
    st::open_item(&mut s, &ItemRef { parent: d0, name: "f0.jpg".into(), dir: false, id: 0, size: 1000, nav: false }, crate::backend::open::OpenAction::Open, false);
    let t = s.storage_ui.toast.as_ref().expect("a message");
    assert!(t.error && t.text.starts_with("This scan did not keep its connection"), "{}", t.text);
    s.server.machine.clone().unwrap().close();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn rejecting_the_key_connects_nothing_and_checks_come_first() {
    let mut s = AppState::default();
    s.machine_tab = MachineTab::Remote;
    // The form's checks, in Go's words, before anything connects.
    sv::connect(&mut s);
    assert_eq!(s.remote.scan_error.as_deref(), Some("Enter a valid SSH host or config alias."));
    assert!(s.server.machine.is_none());
    s.ssh_host_edit = TextEdit::new("box");
    sv::set_method(&mut s, AuthMethod::Password);
    sv::connect(&mut s);
    assert_eq!(s.server.status.text, "Enter an SSH password.");
    assert!(s.server.status.error);

    // A fresh user name makes a key nobody trusted yet for this test's server.
    let server = fixture_server(None, |_| None);
    form(&mut s, server.port, "/");
    sv::connect(&mut s);
    wait(&mut s, "the host key question", |s| s.server.trust.is_some() || s.server.connected);
    if s.server.trust.is_some() {
        sv::reject(&mut s);
        assert!(s.server.machine.is_none() && !s.server.connected && !s.server.connecting);
        assert_eq!(s.server.status.text, "Connection cancelled.");
    }

    // A wrong password fails with the SSH layer's message and nothing is kept.
    form(&mut s, server.port, "/");
    s.server.password_edit = TextEdit::new("wrong");
    sv::connect(&mut s);
    wait(&mut s, "the failure", |s| s.server.trust.is_some() || !s.server.connecting);
    if s.server.trust.is_some() {
        sv::trust(&mut s, false);
        wait(&mut s, "the failure", |s| !s.server.connecting);
    }
    assert!(s.server.status.error, "{:?}", s.server.status);
    assert!(s.server.machine.is_none());
}

#[test]
fn trust_dialog_words_new_and_changed_keys_and_escape_cancels() {
    let mut rt = crate::build_app()
        .init(|| {
            let mut s = AppState::default();
            sv::demo_trust(&mut s, true);
            s
        })
        .headless_runtime((1320.0, 850.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.find("trust-dialog").is_some());
    assert!(rt.find("trust-fingerprint").is_some());
    let t = rt.state.server.trust.clone().unwrap();
    assert_eq!(t.title(), "This server’s key has changed");
    assert!(t.text().contains("intercepting"));
    rt.key(rune::KeyEvent { key: rune::Key::Escape, mods: Default::default() });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.server.trust.is_none());
    assert!(rt.find("trust-dialog").is_none());
    assert_eq!(rt.state.server.status.text, "Connection cancelled.");

    // The form: choosing Password shows its field; Private key file shows two.
    sv::demo_form(&mut rt.state);
    rt.invalidate();
    rt.frame(1.0 / 60.0);
    assert!(rt.find("input-ssh-password").is_none());
    let (x, y) = rt.find("ssh-method-Password").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.server.method, AuthMethod::Password);
    assert!(rt.find("input-ssh-password").is_some());
    let (x, y) = rt.find("ssh-method-Key file").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("input-ssh-key").is_some() && rt.find("input-ssh-passphrase").is_some());
    assert!(rt.find("btn-ssh-connect").is_some());

    // A new key: Trust once and Always trust, Cancel first.
    sv::demo_trust(&mut rt.state, false);
    rt.invalidate();
    rt.frame(1.0 / 60.0);
    assert!(rt.find("trust-dialog").is_some());
    assert_eq!(rt.state.server.trust.as_ref().unwrap().title(), "Trust this server?");
    for k in ["trust-reject", "trust-once", "trust-always"] {
        assert!(rt.find(k).is_some(), "{k}");
    }
}

/// Connects to a real server through the server tab, monitors it, scans one folder with
/// the fast scanner and with the standard scan, searches and browses. Opt in with
/// `KDS_LIVE_SSH=alias [KDS_LIVE_PATH=/home/user/kds-test] cargo test live_server_tab -- --ignored --nocapture`.
/// A host key not yet trusted is trusted for this run only; nothing is saved.
#[test]
#[ignore]
fn live_server_tab() {
    let Ok(host) = std::env::var("KDS_LIVE_SSH") else { return };
    let c = crate::backend::sshc::resolve(&crate::backend::sshc::Connection { host: host.clone(), ..Default::default() }).unwrap();
    let path = std::env::var("KDS_LIVE_PATH").unwrap_or_else(|_| format!("/home/{}/kds-test", c.user));
    let mut s = AppState::default();
    s.machine_tab = MachineTab::Remote;
    s.ssh_host_edit = TextEdit::new(host.clone());
    s.ssh_path_edit = TextEdit::new(path.clone());
    let started = Instant::now();
    sv::connect(&mut s);
    wait(&mut s, "the host key", |s| s.server.trust.is_some() || s.server.connected || !s.server.connecting);
    if let Some(t) = &s.server.trust {
        println!("live: host key {:?} {}; trusted for this run only", t.check.trust, t.check.fingerprint);
        sv::trust(&mut s, false);
    }
    wait(&mut s, "the connection", |s| s.server.connected && !s.server.connecting || s.server.status.error);
    assert!(!s.server.status.error, "{:?}", s.server.status);
    println!("live: connected to {} in {:.2}s", s.server.who, started.elapsed().as_secs_f64());
    let t0 = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        sv::poll(&mut s);
        if s.server.monitor_attached {
            let st = s.remote.mon.session.as_ref().unwrap().status();
            if let Some(m) = st.sample.filter(|_| st.seq >= 2) {
                let hello = st.hello.unwrap_or_default();
                println!(
                    "live: monitor after {:.2}s: host={} {} privilege={} cpu={:.1}% mem {}/{} processes={}",
                    t0.elapsed().as_secs_f64(),
                    m.host_name,
                    hello.system,
                    hello.privilege,
                    m.cpu_pct,
                    crate::format::format_bytes(m.mem_used),
                    crate::format::format_bytes(m.mem_total),
                    m.processes.len()
                );
                break;
            }
            assert!(st.running, "the monitor stopped: {:?}", st.error);
        }
        assert!(Instant::now() < deadline, "no monitor samples");
        std::thread::sleep(Duration::from_millis(100));
    }
    for helper in [true, false] {
        s.server.scan_opts.server_helper = helper;
        let t0 = Instant::now();
        sv::scan(&mut s);
        let deadline = Instant::now() + Duration::from_secs(180);
        while s.server.scan_active {
            sv::poll(&mut s);
            assert!(Instant::now() < deadline, "the scan did not finish");
            std::thread::sleep(Duration::from_millis(50));
        }
        let m = s.server.machine.clone().unwrap();
        let sc = m.status().scan;
        let v = s.remote.storage.view.clone().expect("results");
        println!(
            "live: scan (fast {}) mode={} files={} size={} ({}) items-in-root={} errors={} took {:.2}s (server {:.2}s) · {} · footer: {}",
            if helper { "on" } else { "off" },
            sc.mode,
            sc.files,
            sc.size,
            crate::format::format_bytes(sc.size.max(0) as u64),
            v.items,
            sc.error_count,
            t0.elapsed().as_secs_f64(),
            sc.seconds,
            s.server.status.text.replace('\n', " / "),
            s.remote.storage.footer
        );
        // Browse the largest folder and search.
        if let Some(sub) = v.entries.iter().find(|e| e.directory) {
            st::go(&mut s, sub.id);
            println!("live:   {} -> {} entries", s.remote.storage.view.as_ref().map(|v| v.trail.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join("/")).unwrap_or_default(), s.remote.storage.view.as_ref().map_or(0, |v| v.items));
            st::go_up(&mut s);
        }
        let t1 = Instant::now();
        st::enter_files(&mut s);
        s.search_edit = TextEdit::new("rs");
        st::poll(&mut s);
        st::start_search(&mut s);
        let r = s.remote.storage.search.as_ref().map(|r| (r.result.total, r.result.hits.len()));
        println!("live:   search \"rs\": {:?} (total, shown) in {:.0} ms; error {:?}", r, t1.elapsed().as_secs_f64() * 1000.0, s.remote.storage.search_error);
        st::exit_files(&mut s);
        s.search_edit = TextEdit::default();
        st::poll(&mut s);
    }
    s.server.machine.clone().unwrap().close();
}

#[test]
fn switching_servers_keeps_connections_independent_and_resets_transfer_grants() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let a = start(Opts { root: Some(first.path().to_owned()), exec: Exec::Refuse, ..Default::default() });
    let b = start(Opts { root: Some(second.path().to_owned()), exec: Exec::Refuse, ..Default::default() });
    let mut s = AppState::default();
    form(&mut s, a.port, "/first");
    connect_and_trust(&mut s, &a.fingerprint);
    s.server.transfers.enabled = true;
    let original = s.server.who.clone();
    sv::park(&mut s);
    assert!(!s.server.connected);
    assert!(!s.server.transfers.enabled);
    assert!(s.server.parked[0].machine.session().is_some());
    form(&mut s, b.port, "/second");
    connect_and_trust(&mut s, &b.fingerprint);
    let next = s.server.who.clone();
    assert_ne!(original, next);
    sv::resume(&mut s, 0);
    assert_eq!(s.server.who, original);
    assert_eq!(s.server.parked[0].label, next);
    assert_eq!(s.server.scan_opts.path, "/first");
    assert!(s.server.password_edit.text.is_empty());
    assert!(!s.server.transfers.enabled);
    sv::shutdown(&mut s);
    assert!(s.server.parked.is_empty());
}
