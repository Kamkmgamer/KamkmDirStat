//! Multi-folder staging basket ("The Shelf") and persistent color tags for Explorer items.

use super::*;
use crate::theme;
use std::collections::BTreeMap;

/// Built-in color tags: `(id, label, hex)`.
pub(super) const TAGS: [(&str, &str, &str); 6] = [
    ("red", "Red", "#e5534b"),
    ("orange", "Orange", "#f0883e"),
    ("yellow", "Yellow", "#d29922"),
    ("green", "Green", "#3fb950"),
    ("blue", "Blue", "#58a6ff"),
    ("purple", "Purple", "#bc8cff"),
];

const MAX_SAVED_TAGS: usize = 4096;

/// Staging basket collecting file/folder paths across multiple directories.
#[derive(Default)]
pub(super) struct Shelf {
    pub items: Vec<PathBuf>,
    pub open: bool,
}

/// Resolves a canonical tag ID to `(label, color)`.
pub(super) fn tag_info(id: &str) -> Option<(&'static str, &'static str, rune::Color)> {
    let lower = id.trim().to_ascii_lowercase();
    TAGS.iter()
        .find(|(tid, _, _)| *tid == lower)
        .map(|(tid, label, hex)| (*tid, *label, theme::hex_color(hex)))
}

/// Normalizes a local path key for persisted tag lookup.
pub(crate) fn tag_key(path: &str) -> String {
    normalize_local_path(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

/// Returns the canonical color tag ID assigned to `path`, if any.
pub(super) fn get_tag<'a>(s: &'a AppState, path: &str) -> Option<&'a str> {
    if s.settings.file_tags.is_empty() {
        return None;
    }
    let key = tag_key(path);
    let raw = s.settings.file_tags.get(&key)?;
    Some(tag_info(raw).map_or(raw.as_str(), |(tid, _, _)| tid))
}

/// Builds a direct-child tag lookup map (`normalized_filename -> canonical_tag`) for `folder`
/// using a logarithmic BTreeMap prefix scan so Explorer row rendering and background refreshes
/// avoid per-row path allocations.
pub(super) fn folder_tags(s: &AppState, folder: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if s.settings.file_tags.is_empty() || folder.is_empty() {
        return map;
    }
    let norm = tag_key(folder);
    let sep = std::path::MAIN_SEPARATOR;
    let prefix = if norm.ends_with(sep) || (cfg!(windows) && norm.ends_with('/')) {
        norm
    } else {
        format!("{norm}{sep}")
    };
    for (k, raw) in s.settings.file_tags.range(prefix.clone()..) {
        let Some(rest) = k.strip_prefix(&prefix) else {
            break;
        };
        if rest.is_empty() || rest.contains(sep) || (cfg!(windows) && rest.contains('/')) {
            continue;
        }
        map.insert(rest.to_owned(), tag_info(raw).map_or(raw.as_str(), |(tid, _, _)| tid).to_owned());
    }
    map
}

/// Looks up a child entry's color tag inside a precomputed [`folder_tags`] map.
pub(super) fn lookup_folder_tag<'a>(
    map: &'a HashMap<String, String>,
    entry_name: &str,
) -> Option<&'a str> {
    if map.is_empty() {
        return None;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        map.get(&entry_name.to_lowercase()).map(String::as_str)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        map.get(entry_name).map(String::as_str)
    }
}

/// Sets or clears a color tag on one or more local paths and saves preferences.
pub(super) fn set_tag(s: &mut AppState, paths: &[String], tag: Option<&str>) {
    let canonical = tag.map(|t| tag_info(t).map_or(t, |(tid, _, _)| tid));
    for path in paths {
        let key = tag_key(path);
        match canonical {
            Some(tid) => {
                if s.settings.file_tags.len() >= MAX_SAVED_TAGS
                    && !s.settings.file_tags.contains_key(&key)
                {
                    s.settings.file_tags.pop_first();
                }
                s.settings.file_tags.insert(key, tid.to_owned());
            }
            None => {
                s.settings.file_tags.remove(&key);
            }
        }
    }
    let filtered = parse_tag_filter(&s.explorer.query, &s.settings.storage_tools.tag_colors).0.is_some();
    let names: std::collections::HashSet<_> = s.settings.file_tags.values().collect();
    s.settings.storage_tools.tag_colors.retain(|name, _| names.contains(name));
    s.save_prefs();
    s.explorer.tags_revision = s.explorer.tags_revision.wrapping_add(1);
    s.explorer.revision += 1;
    if filtered {
        reorder(s);
    }
}

/// Extracts an optional `tag:<color>` (or `tag:any`) token from an Explorer filter string.
pub(super) fn parse_tag_filter(query: &str, colors: &BTreeMap<String, String>) -> (Option<String>, String) {
    let mut tag_filter = None;
    let mut rest = Vec::new();
    let mut words = query.split_whitespace();
    while let Some(token) = words.next() {
        let mut token = token.to_owned();
        if let Some(raw) = token.strip_prefix("tag:").or_else(|| token.strip_prefix("TAG:")) {
            if raw.starts_with('"') && !raw[1..].ends_with('"') {
                for part in words.by_ref() {
                    token.push(' ');
                    token.push_str(part);
                    if part.ends_with('"') {break;}
                }
            }
            let raw = token[4..].trim_matches('"');
            let lowered = raw.to_ascii_lowercase();
            if lowered == "any" || lowered == "*" || tag_info(&lowered).is_some()
                || colors.keys().any(|name| name.eq_ignore_ascii_case(raw)) {
                tag_filter = Some(lowered);
                continue;
            }
        }
        rest.push(token);
    }
    (tag_filter, rest.join(" "))
}

pub(super) fn tag_color(s: &AppState, name: &str) -> rune::Color {
    if let Some(hex) = s.settings.storage_tools.tag_colors.get(name) {
        return theme::hex_color(hex);
    }
    tag_info(name).map_or_else(|| theme::hex_color("#58a6ff"), |(_, _, color)| color)
}

/// Storage and Explorer use the same label store and invalidate the same row cache.
pub(crate) fn assign_label(s: &mut AppState, path: &str, name: &str, color: &str) -> Result<String, String> {
    let name = name.trim();
    if name.chars().count() > 64 || name.contains(['\r', '\n']) || name.eq_ignore_ascii_case("any") || name == "*" {
        return Err("Use a label up to 64 characters. The filters any and * are reserved.".into());
    }
    if !name.is_empty() && s.settings.file_tags.len() >= MAX_SAVED_TAGS && !s.settings.file_tags.contains_key(&tag_key(path)) {
        return Err("Tag limit reached.".into());
    }
    let colors = &mut s.settings.storage_tools.tag_colors;
    let name = tag_info(name).map_or(name, |(id, _, _)| id);
    let name = colors.keys().find(|t| t.eq_ignore_ascii_case(name)).map_or_else(|| name.to_owned(), Clone::clone);
    if !name.is_empty() && (!color.trim().is_empty() || tag_info(&name).is_none()) {
        let hex = if color.trim().is_empty() {
            colors.get(&name).cloned().unwrap_or_else(|| "#58a6ff".to_owned())
        } else {
            theme::normalize_hex(color.trim()).ok_or_else(|| "Enter a color such as #2f81f7.".to_owned())?
        };
        colors.insert(name.clone(), hex);
    }
    set_tag(s, &[path.to_owned()], (!name.is_empty()).then_some(name.as_str()));
    Ok(name)
}

/// Draws a crisp 8x8 dot representing a color tag.
pub(super) fn tag_dot(s: &AppState, tag_id: &str) -> El {
    let label = tag_info(tag_id).map_or(tag_id, |(_, label, _)| label);
    let color = tag_color(s, tag_id);
    el().size(8.0, 8.0)
        .radius(4.0)
        .fill(color)
        .help(format!("{label} tag"))
}

/// Toggles visibility of the Shelf bar in Explorer.
pub(crate) fn toggle(s: &mut AppState) {
    s.explorer.shelf.open = !s.explorer.shelf.open;
}

/// Stages the current Explorer selection onto the Shelf.
pub(super) fn stage_selected(s: &mut AppState) {
    if s.machine_tab != MachineTab::Local || s.explorer.selected.is_empty() {
        return;
    }
    let paths: Vec<PathBuf> = s
        .explorer
        .selected
        .iter()
        .map(|&i| PathBuf::from(s.explorer.full(i)))
        .collect();
    stage_paths(s, paths);
}

/// Adds paths to the Shelf (deduplicating normalized paths) and reveals the Shelf bar.
pub(super) fn stage_paths(s: &mut AppState, paths: Vec<PathBuf>) {
    let shelf = &mut s.explorer.shelf;
    let mut seen: std::collections::HashSet<PathBuf> = shelf
        .items
        .iter()
        .map(|p| normalize_local_path(p))
        .collect();
    let mut added = 0usize;
    for path in paths {
        let norm = normalize_local_path(&path);
        if seen.insert(norm) {
            shelf.items.push(path);
            added += 1;
        }
    }
    shelf.open = true;
    if added > 0 {
        storage::toast(
            s,
            format!(
                "Staged {added} item(s) on the Shelf ({} total).",
                s.explorer.shelf.items.len()
            ),
        );
    } else {
        storage::toast(s, "Selected item(s) are already on the Shelf.");
    }
}

/// Removes items on a disconnected removable drive from the Shelf.
pub(super) fn drives_removed(s: &mut AppState, removed: &dyn Fn(&Path) -> bool) {
    s.explorer.shelf.items.retain(|p| !removed(p));
}

fn transfer_shelf(s: &mut AppState, moving: bool) {
    let b = &s.explorer;
    if s.machine_tab != MachineTab::Local
        || b.loading
        || b.busy
        || b.error.is_some()
        || transfers::busy(b)
        || b.shelf.items.is_empty()
    {
        return;
    }
    let dest = PathBuf::from(b.path());
    let items = if moving {
        std::mem::take(&mut s.explorer.shelf.items)
    } else {
        s.explorer.shelf.items.clone()
    };
    transfers::enqueue(s, items, dest, moving, None);
}

fn compress_shelf(s: &mut AppState) {
    if s.machine_tab != MachineTab::Local
        || s.explorer.shelf.items.is_empty()
        || archive::busy(s)
    {
        return;
    }
    let items = s.explorer.shelf.items.clone();
    let dest = PathBuf::from(s.explorer.path());
    archive::open_create_dialog(s, items, dest);
}

/// Renders the staging Shelf bar when open or non-empty on a local Explorer view.
pub(super) fn bar(s: &AppState, p: Palette) -> Option<El> {
    if s.machine_tab != MachineTab::Local {
        return None;
    }
    let shelf = &s.explorer.shelf;
    if !shelf.open {
        return None;
    }
    let count = shelf.items.len();
    let ready = count > 0
        && !s.explorer.loading
        && !s.explorer.busy
        && s.explorer.error.is_none()
        && !transfers::busy(&s.explorer);

    let mut chips = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(5.0)
        .center_y()
        .scroll_x();
    if shelf.items.is_empty() {
        chips = chips.child(
            text("Shelf is empty — right-click files or click Stage to collect items across folders.")
                .font(fs(12.0))
                .color(p.text_muted)
                .truncate(),
        );
    } else {
        const MAX_VISIBLE_CHIPS: usize = 40;
        let visible = shelf.items.len().min(MAX_VISIBLE_CHIPS);
        for (idx, path) in shelf.items.iter().take(visible).enumerate() {
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            let full = path.to_string_lossy().into_owned();
            chips = chips.child(
                row()
                    .key(format!("shelf-item-{idx}"))
                    .h(24.0)
                    .pl(8.0)
                    .pr(4.0)
                    .gap(5.0)
                    .center_y()
                    .radius(5.0)
                    .fill(p.surface_raised)
                    .border(1.0, p.border)
                    .help(full)
                    .child(text(label).font(fs(11.5)).color(p.text).max_w(160.0).truncate())
                    .child(
                        row()
                            .key(format!("shelf-rm-{idx}"))
                            .role("button")
                            .label("Remove from Shelf")
                            .focusable(true)
                            .size(18.0, 18.0)
                            .center()
                            .radius(4.0)
                            .hover(p.hover)
                            .on_press(move |s: &mut AppState| {
                                if idx < s.explorer.shelf.items.len() {
                                    s.explorer.shelf.items.remove(idx);
                                }
                            })
                            .child(icons::close_x(10.0, p.text_muted)),
                    ),
            );
        }
        if shelf.items.len() > visible {
            let extra = shelf.items.len() - visible;
            chips = chips.child(
                row()
                    .key("shelf-item-overflow")
                    .h(24.0)
                    .px(8.0)
                    .center_y()
                    .radius(5.0)
                    .fill(p.surface_raised)
                    .border(1.0, p.border)
                    .child(
                        text(format!("+{extra} more"))
                            .font(fs_medium(11.5))
                            .color(p.text_muted),
                    ),
            );
        }
    }

    let mut bar = row()
        .key("browse-shelf-bar")
        .w_full()
        .h(38.0)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .fill(p.surface)
        .child(icons::tray(15.0, p.accent_text))
        .child(
            text(if count == 0 {
                "Shelf".to_owned()
            } else {
                format!("Shelf ({count})")
            })
            .font(fs_medium(12.0))
            .color(p.text),
        )
        .child(chips);

    if count > 0 {
        bar = bar
            .child(
                button("Copy here", p, |s| transfer_shelf(s, false))
                    .key("shelf-copy-here")
                    .disabled(!ready),
            )
            .child(
                button("Move here", p, |s| transfer_shelf(s, true))
                    .key("shelf-move-here")
                    .disabled(!ready),
            )
            .child(
                button("Compress…", p, compress_shelf)
                    .key("shelf-compress")
                    .disabled(archive::busy(s)),
            )
            .child(
                button("Clear", p, |s| s.explorer.shelf.items.clear())
                    .key("shelf-clear"),
            );
    }
    bar = bar.child(
        tool("Hide Shelf", icons::close_x(13.0, p.text_muted), p)
            .key("shelf-hide")
            .on_press(|s: &mut AppState| {
                s.explorer.shelf.open = false;
            })
            .help("Hide Shelf (keeps staged items)"),
    );

    Some(bar)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tag_filters_alongside_text_queries() {
        let parse_tag_filter = |q: &str| super::parse_tag_filter(q, &BTreeMap::new());
        assert_eq!(parse_tag_filter("tag:red"), (Some("red".into()), String::new()));
        assert_eq!(
            parse_tag_filter("invoice tag:BLUE 2026"),
            (Some("blue".into()), "invoice 2026".into())
        );
        assert_eq!(parse_tag_filter("tag:any"), (Some("any".into()), String::new()));
        assert_eq!(parse_tag_filter("tag:unknown foo"), (None, "tag:unknown foo".into()));
    }

    #[test]
    fn custom_labels_follow_folder_filters_and_reject_invalid_colors() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("readme");
        let path = path.to_str().unwrap();
        let mut s = AppState::default();
        assert!(assign_label(&mut s, path, "Project", "not-a-color").is_err());
        assert!(get_tag(&s, path).is_none());
        assign_label(&mut s, path, "Project", "#2f81f7").unwrap();
        assert_eq!(get_tag(&s, path), Some("Project"));
        let map = folder_tags(&s, folder.path().to_str().unwrap());
        assert_eq!(lookup_folder_tag(&map, "readme"), Some("Project"));
        assert_eq!(parse_tag_filter("tag:project a", &s.settings.storage_tools.tag_colors).0.as_deref(), Some("project"));
        assign_label(&mut s, path, "Project files", "").unwrap();
        assert_eq!(parse_tag_filter(r#"tag:"project files" notes"#, &s.settings.storage_tools.tag_colors),
            (Some("project files".into()), "notes".into()));
        assign_label(&mut s, path, "", "").unwrap();
        assert!(get_tag(&s,path).is_none());
        assert!(s.settings.storage_tools.tag_colors.is_empty());
    }

    #[test]
    fn shelf_stages_deduplicates_and_copies_to_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        std::fs::create_dir(&src_dir).unwrap();
        std::fs::create_dir(&dst_dir).unwrap();
        let file = src_dir.join("notes.txt");
        std::fs::write(&file, b"shelf-payload").unwrap();

        let mut s = AppState::default();
        browse_hit(&mut s, src_dir.to_str().unwrap(), true);
        s.explorer.select(0, false, false);
        stage_selected(&mut s);
        stage_selected(&mut s);
        assert_eq!(s.explorer.shelf.items.len(), 1);
        assert!(s.explorer.shelf.open);

        visit(&mut s, dst_dir.to_string_lossy().into_owned());
        transfer_shelf(&mut s, false);
        assert_eq!(std::fs::read(dst_dir.join("notes.txt")).unwrap(), b"shelf-payload");
        assert_eq!(s.explorer.shelf.items.len(), 1);
    }
}
