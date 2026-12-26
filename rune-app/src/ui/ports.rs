//! Live local TCP/UDP open ports and active network connections inspector modal.

use crate::backend::net_ports::{self, PortEntry};
use crate::theme::{self, Palette};
use crate::ui::state::{AppState, ConfirmAction, MachineTab, ViewTab};
use crate::ui::{fs, fs_bold, fs_medium, h_div, icons, storage_state as storage, tool};
use rune::{Color, El, ScrollSpec, TextEdit, col, el, row, text, text_input};
use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[derive(Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtoFilter {
    #[default]
    All,
    Tcp,
    Udp,
}

#[derive(Clone, PartialEq, Eq)]
struct FilterCacheKey {
    revision: u64,
    entries_len: usize,
    listening_only: bool,
    proto: ProtoFilter,
    query: String,
}

struct FilterCache {
    key: FilterCacheKey,
    listening_count: usize,
    filtered: Arc<Vec<usize>>,
}

#[derive(Default)]
pub struct PortsDialog {
    pub open: bool,
    pub loading: bool,
    pub entries: Vec<PortEntry>,
    pub filter: TextEdit,
    pub listening_only: bool,
    pub proto: ProtoFilter,
    pub error: Option<String>,
    pub seq: u64,
    pub revision: u64,
    filter_cache: RefCell<Option<FilterCache>>,
}

/// Opens the Open Ports & Connections inspector and refreshes the live table.
pub fn open(s: &mut AppState) {
    s.ports.open = true;
    refresh(s);
}

/// Closes the Open Ports & Connections modal.
pub fn close(s: &mut AppState) {
    s.ports.open = false;
    s.ports.seq += 1;
}

/// Refreshes local TCP/UDP connections on a background thread.
pub fn refresh(s: &mut AppState) {
    s.ports.seq += 1;
    let seq = s.ports.seq;
    s.ports.loading = true;
    s.ports.error = None;
    storage::bg(
        s,
        "list-net-ports",
        net_ports::list_connections,
        move |s, result| {
            if s.ports.seq != seq {
                return;
            }
            s.ports.loading = false;
            s.ports.revision += 1;
            match result {
                Ok(entries) => {
                    s.ports.entries = entries;
                    s.ports.error = None;
                }
                Err(err) => {
                    s.ports.error = Some(err);
                }
            }
        },
    );
}

fn end_port_process(s: &mut AppState, pid: u32, name: String) {
    if let Some(proc_sample) = s
        .local
        .monitor_sample
        .as_ref()
        .and_then(|sample| sample.processes.iter().find(|p| p.pid == pid))
        .or_else(|| {
            s.local
                .mon
                .process_sample
                .as_ref()
                .and_then(|sample| sample.processes.iter().find(|p| p.pid == pid))
        })
        .cloned()
    {
        s.ask_end_process(&proc_sample, false);
    } else {
        s.confirm = Some(ConfirmAction::EndProcess {
            pid,
            name,
            force: false,
        });
    }
}

fn inspect_port_process(s: &mut AppState, pid: u32) {
    close(s);
    s.machine_tab = MachineTab::Local;
    s.set_tab(ViewTab::Activity);
    crate::ui::processes::select(s, pid);
}

fn contains_ascii_ci(haystack: &str, needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    if needle.len() > h.len() {
        return false;
    }
    h.windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn format_u32_stack(mut n: u32, buf: &mut [u8; 10]) -> &[u8] {
    if n == 0 {
        buf[9] = b'0';
        return &buf[9..];
    }
    let mut pos = 10;
    while n > 0 {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    &buf[pos..]
}

fn matches_entry_words(
    entry: &PortEntry,
    words: &[&[u8]],
    listening_only: bool,
    proto: ProtoFilter,
) -> bool {
    if listening_only && !entry.is_listening() {
        return false;
    }
    match proto {
        ProtoFilter::All => {}
        ProtoFilter::Tcp if !entry.proto.starts_with("TCP") => return false,
        ProtoFilter::Udp if !entry.proto.starts_with("UDP") => return false,
        _ => {}
    }
    if words.is_empty() {
        return true;
    }
    let mut lp_buf = [0u8; 10];
    let mut rp_buf = [0u8; 10];
    let mut pid_buf = [0u8; 10];
    let local_port = format_u32_stack(u32::from(entry.local_port), &mut lp_buf);
    let remote_port = format_u32_stack(u32::from(entry.remote_port), &mut rp_buf);
    let pid = format_u32_stack(entry.pid, &mut pid_buf);
    words.iter().all(|&word| {
        bytes_contain(local_port, word)
            || bytes_contain(remote_port, word)
            || pid == word
            || contains_ascii_ci(entry.proto, word)
            || contains_ascii_ci(entry.state, word)
            || contains_ascii_ci(&entry.local_addr, word)
            || contains_ascii_ci(&entry.remote_addr, word)
            || contains_ascii_ci(&entry.process, word)
    })
}

#[cfg(test)]
fn matches_entry(
    entry: &PortEntry,
    query: &str,
    listening_only: bool,
    proto: ProtoFilter,
) -> bool {
    let q = query.trim().to_ascii_lowercase();
    let words: Vec<&[u8]> = q.split_whitespace().map(str::as_bytes).collect();
    matches_entry_words(entry, &words, listening_only, proto)
}

fn cached_filtered(d: &PortsDialog) -> (usize, Arc<Vec<usize>>) {
    {
        let cache = d.filter_cache.borrow();
        if let Some(c) = cache.as_ref()
            && c.key.revision == d.revision
            && c.key.entries_len == d.entries.len()
            && c.key.listening_only == d.listening_only
            && c.key.proto == d.proto
            && c.key.query == d.filter.text
        {
            return (c.listening_count, Arc::clone(&c.filtered));
        }
    }

    let listening_count = d.entries.iter().filter(|e| e.is_listening()).count();
    let q = d.filter.text.trim().to_ascii_lowercase();
    let words: Vec<&[u8]> = q.split_whitespace().map(str::as_bytes).collect();
    let filtered = Arc::new(
        (0..d.entries.len())
            .filter(|&i| matches_entry_words(&d.entries[i], &words, d.listening_only, d.proto))
            .collect(),
    );
    *d.filter_cache.borrow_mut() = Some(FilterCache {
        key: FilterCacheKey {
            revision: d.revision,
            entries_len: d.entries.len(),
            listening_only: d.listening_only,
            proto: d.proto,
            query: d.filter.text.clone(),
        },
        listening_count,
        filtered: Arc::clone(&filtered),
    });
    (listening_count, filtered)
}

fn state_badge(state: &'static str, p: Palette) -> El {
    let (bg, fg) = match state {
        "LISTEN" => {
            let mut c = theme::hex_color("#3fb950");
            let fg = if p.dark { c } else { theme::hex_color("#1a7f37") };
            c.a = if p.dark { 0.2 } else { 0.14 };
            (c, fg)
        }
        "ESTABLISHED" => (p.accent_surface, p.accent_text),
        "UDP" => (p.surface_raised, p.text_muted),
        "TIME_WAIT" | "CLOSE_WAIT" => {
            let mut c = theme::hex_color("#d29922");
            let fg = if p.dark { c } else { theme::hex_color("#9a6700") };
            c.a = if p.dark { 0.2 } else { 0.14 };
            (c, fg)
        }
        _ => (p.surface_raised, p.text_faint),
    };
    row()
        .h(20.0)
        .px(6.0)
        .center()
        .radius(4.0)
        .fill(bg)
        .child(text(state).font(fs_medium(10.5)).color(fg))
}

/// Renders the Open Ports & Connections modal overlay when open.
pub fn view(s: &AppState, p: Palette) -> Option<El> {
    let d = &s.ports;
    if !d.open {
        return None;
    }

    let total_count = d.entries.len();
    let (listening_count, filtered) = cached_filtered(d);

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (d.revision, d.listening_only, d.proto, &d.filter.text, p.cache_key()).hash(&mut hasher);
    let version = hasher.finish();
    let me = std::process::id();

    let mut dim = if p.dark { Color::BLACK } else { theme::hex_color("#18181e") };
    dim.a = if p.dark { 0.58 } else { 0.28 };
    let shadow = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: if p.dark { 0.5 } else { 0.15 },
    };

    let header = row()
        .w_full()
        .px(18.0)
        .py(14.0)
        .gap(10.0)
        .center_y()
        .child(icons::port(18.0, p.accent_text))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text("Open ports & network connections")
                        .font(fs_bold(15.0))
                        .color(p.text),
                )
                .child(
                    text(if d.loading {
                        "Scanning local TCP and UDP tables…".to_owned()
                    } else {
                        format!(
                            "{listening_count} listening · {total_count} total · {} shown",
                            filtered.len()
                        )
                    })
                    .font(fs(12.0))
                    .color(p.text_muted),
                ),
        )
        .child(
            row()
                .key("ports-refresh")
                .role("button")
                .label("Refresh")
                .focusable(!d.loading)
                .disabled(d.loading)
                .h(28.0)
                .px(10.0)
                .gap(6.0)
                .center()
                .radius(6.0)
                .fill(p.surface)
                .border(1.0, p.border_strong)
                .hover(p.hover)
                .on_press(refresh)
                .child(icons::refresh(13.0, if d.loading { p.text_faint } else { p.text }))
                .child(
                    text("Refresh")
                        .font(fs_medium(12.0))
                        .color(if d.loading { p.text_faint } else { p.text }),
                ),
        )
        .child(
            tool("Close", icons::close_x(14.0, p.text_muted), p)
                .key("ports-close")
                .on_press(close),
        );

    let mut proto_pills = row()
        .gap(2.0)
        .padding(2.0)
        .radius(6.0)
        .fill(p.surface_raised)
        .border(1.0, p.border);
    for (choice, label) in [
        (ProtoFilter::All, "All"),
        (ProtoFilter::Tcp, "TCP"),
        (ProtoFilter::Udp, "UDP"),
    ] {
        let active = d.proto == choice;
        proto_pills = proto_pills.child(
            row()
                .key(format!("ports-proto-{label}"))
                .role("radio")
                .label(label)
                .checked(active)
                .focusable(true)
                .h(26.0)
                .px(8.0)
                .center()
                .radius(4.0)
                .fill(if active { p.accent_surface } else { p.surface_raised })
                .hover(p.hover)
                .on_press(move |s: &mut AppState| {
                    s.ports.proto = choice;
                })
                .child(
                    text(label)
                        .font(fs_medium(11.5))
                        .color(if active { p.accent_text } else { p.text_muted }),
                ),
        );
    }

    let filter_bar = row()
        .w_full()
        .px(18.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .fill(p.surface)
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .h(32.0)
                .px(9.0)
                .gap(7.0)
                .center_y()
                .radius(6.0)
                .fill(p.input_bg)
                .border(1.0, p.input)
                .child(icons::search(14.0, p.text_muted))
                .child(
                    text_input(&d.filter, fs(12.5))
                        .key("ports-filter")
                        .label("Filter ports and connections")
                        .single_line()
                        .w_full()
                        .placeholder("Filter by port (e.g. 8080), process, PID, IP, or state…", p.text_faint)
                        .color(p.text)
                        .on_edit(|s: &mut AppState| &mut s.ports.filter),
                ),
        )
        .child(proto_pills)
        .child(
            row()
                .key("ports-listening-only")
                .role("checkbox")
                .label("Listening only")
                .checked(d.listening_only)
                .focusable(true)
                .h(32.0)
                .px(10.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .fill(if d.listening_only { p.accent_surface } else { p.surface_raised })
                .border(1.0, if d.listening_only { p.accent_text } else { p.border })
                .hover(p.hover)
                .on_press(|s: &mut AppState| {
                    s.ports.listening_only = !s.ports.listening_only;
                })
                .child(
                    text("Listening only")
                        .font(fs_medium(12.0))
                        .color(if d.listening_only { p.accent_text } else { p.text }),
                ),
        );

    let col_head = row()
        .w_full()
        .h(28.0)
        .px(16.0)
        .gap(8.0)
        .center_y()
        .fill(p.surface_raised)
        .child(text("Proto").font(fs_medium(11.0)).color(p.text_muted).w(46.0))
        .child(text("Local address").font(fs_medium(11.0)).color(p.text_muted).grow(1.0).min_w(0.0))
        .child(text("Remote address").font(fs_medium(11.0)).color(p.text_muted).grow(1.0).min_w(0.0))
        .child(text("State").font(fs_medium(11.0)).color(p.text_muted).w(88.0))
        .child(text("PID").font(fs_medium(11.0)).color(p.text_muted).w(54.0))
        .child(text("Process").font(fs_medium(11.0)).color(p.text_muted).w(122.0))
        .child(el().w(112.0));

    let body = if let Some(err) = &d.error {
        col().w_full().h(340.0).padding(18.0).child(
            text(err.clone())
                .font(fs(12.5))
                .color(p.error_fg)
                .wrap(),
        )
    } else if d.loading && d.entries.is_empty() {
        col().w_full().h(340.0).padding(18.0).child(
            text("Loading active TCP and UDP sockets…")
                .font(fs(12.5))
                .color(p.text_muted),
        )
    } else if filtered.is_empty() {
        col().w_full().h(340.0).padding(18.0).child(
            text("No connections match the current filter.")
                .font(fs(12.5))
                .color(p.text_muted),
        )
    } else {
        let count = filtered.len();
        let rows_ref = filtered.clone();
        col()
            .key("ports-list-scroll")
            .w_full()
            .h(360.0)
            .scroll(ScrollSpec::default())
            .child(
                col()
                    .w_full()
                    .growth(rune::GrowthSpec::default())
                    .virtual_rows_version(version)
                    .virtual_rows(
                        count,
                        32.0,
                        |_: &AppState, i| format!("port-row-{i}").into(),
                        move |s: &AppState, i| {
                            let Some(&idx) = rows_ref.get(i) else {
                                return el();
                            };
                            let Some(entry) = s.ports.entries.get(idx) else {
                                return el();
                            };
                            let local = entry.local_endpoint();
                            let copy_local = local.clone();
                            let remote = entry.remote_endpoint();
                            let pid = entry.pid;
                            let proc_name = entry.process.clone();
                            let can_end = pid > 4 && pid != me;
                            let mut r = row()
                                .w_full()
                                .h(32.0)
                                .px(16.0)
                                .gap(8.0)
                                .center_y()
                                .hover(p.hover)
                                .child(
                                    text(entry.proto)
                                        .font(fs_medium(11.5).mono())
                                        .color(p.text_muted)
                                        .w(46.0),
                                )
                                .child(
                                    row()
                                        .role("button")
                                        .label(format!("Copy {local}"))
                                        .help(format!("Click to copy {local}"))
                                        .grow(1.0)
                                        .min_w(0.0)
                                        .on_press_tx(move |s: &mut AppState, tx| {
                                            tx.copy(copy_local.clone());
                                            storage::toast(s, format!("Copied {copy_local}"));
                                        })
                                        .child(
                                            text(local)
                                                .font(fs(11.5).mono())
                                                .color(p.text)
                                                .grow(1.0)
                                                .min_w(0.0)
                                                .truncate(),
                                        ),
                                )
                                .child(
                                    text(remote.clone())
                                        .font(fs(11.5).mono())
                                        .color(p.text_muted)
                                        .grow(1.0)
                                        .min_w(0.0)
                                        .truncate()
                                        .help(remote),
                                )
                                .child(row().w(88.0).child(state_badge(entry.state, p)))
                                .child(
                                    text(if pid == 0 { "—".into() } else { pid.to_string() })
                                        .font(fs(11.5).mono())
                                        .color(p.text_muted)
                                        .w(54.0),
                                )
                                .child(
                                    text(entry.process.clone())
                                        .font(fs(12.0))
                                        .color(p.text)
                                        .w(122.0)
                                        .truncate()
                                        .help(entry.process.clone()),
                                );
                            let mut actions = row().w(112.0).gap(4.0).center_y().justify_end();
                            if pid > 0 {
                                actions = actions.child(
                                    row()
                                        .key(format!("port-inspect-{idx}"))
                                        .role("button")
                                        .label(format!("Inspect {}", entry.process))
                                        .help("Inspect live CPU & memory in Activity")
                                        .focusable(true)
                                        .h(24.0)
                                        .px(7.0)
                                        .center()
                                        .radius(5.0)
                                        .hover(p.accent_surface)
                                        .on_press(move |s: &mut AppState| {
                                            inspect_port_process(s, pid);
                                        })
                                        .child(
                                            text("Inspect")
                                                .font(fs_medium(11.0))
                                                .color(p.accent_text),
                                        ),
                                );
                            }
                            if can_end {
                                actions = actions.child(
                                    row()
                                        .key(format!("port-end-{idx}"))
                                        .role("button")
                                        .label(format!("End {}", entry.process))
                                        .focusable(true)
                                        .h(24.0)
                                        .px(7.0)
                                        .center()
                                        .radius(5.0)
                                        .hover(p.error_surface)
                                        .on_press(move |s: &mut AppState| {
                                            end_port_process(s, pid, proc_name.clone());
                                        })
                                        .child(
                                            text("End")
                                                .font(fs_medium(11.0))
                                                .color(p.error_fg),
                                        ),
                                );
                            }
                            r = r.child(actions);
                            r
                        },
                    ),
            )
    };

    let panel = col()
        .key("ports-dialog")
        .role("dialog")
        .label("Open ports and network connections")
        .w(840.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(header)
        .child(h_div(p.border))
        .child(filter_bar)
        .child(h_div(p.border))
        .child(col_head)
        .child(h_div(p.border))
        .child(body);

    Some(
        el().w_full()
            .h_full()
            .absolute(0.0, 0.0)
            .center()
            .fill(dim)
            .on_press(close)
            .on_escape(|s: &mut AppState, _| close(s))
            .child(panel),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_ports_by_port_process_and_listening_flag() {
        let mut s = AppState::default();
        s.ports.open = true;
        s.ports.entries = vec![
            PortEntry {
                proto: "TCP",
                local_addr: "127.0.0.1".into(),
                local_port: 8080,
                remote_addr: "0.0.0.0".into(),
                remote_port: 0,
                state: "LISTEN",
                pid: 4242,
                process: "vite.exe".into(),
            },
            PortEntry {
                proto: "TCP",
                local_addr: "192.168.1.5".into(),
                local_port: 51234,
                remote_addr: "1.1.1.1".into(),
                remote_port: 443,
                state: "ESTABLISHED",
                pid: 9999,
                process: "browser.exe".into(),
            },
        ];
        assert!(matches_entry(&s.ports.entries[0], "8080", true, ProtoFilter::All));
        assert!(matches_entry(&s.ports.entries[0], "8080", true, ProtoFilter::Tcp));
        assert!(!matches_entry(&s.ports.entries[0], "8080", true, ProtoFilter::Udp));
        assert!(!matches_entry(&s.ports.entries[1], "443", true, ProtoFilter::All));
        assert!(matches_entry(&s.ports.entries[1], "browser 443", false, ProtoFilter::Tcp));

        let mut rt = rune::Runtime::new(
            s,
            |s, cx| {
                let p = s.palette(cx.system_dark());
                view(s, p).unwrap_or_else(el)
            },
            (960.0, 640.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("ports-dialog").is_some());
        assert!(rt.find("ports-listening-only").is_some());
    }
}
