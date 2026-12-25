//! The context menu of a file or folder in the folder list, the map and the search
//! results, as `itemMenu` in the Go page's `ui/open.js`.
//!
//! The menu is a native pop-up menu where the platform has one, and drawn in the window
//! elsewhere (see `ui::popup_fallback`).

use crate::backend::delete::bin_name;
use crate::backend::open::{CAN_OPEN_WITH, OpenAction, file_manager_name};
use crate::ui::state::AppState;
use crate::ui::storage_state::{self as st, ItemRef};
use crate::ui::treemap::{LeafKind, TreemapLeaf};
use rune::{PointerPress, PopupItem, PopupMenu, Tx};

/// The menu's entries for `t`, as (id, label), with "-" for a separator.
pub fn item_entries(s: &AppState, t: &ItemRef) -> Vec<(&'static str, String)> {
    if st::sw(s).meta.archive_path.is_some() {
        let mut items: Vec<(&'static str, String)> = Vec::new();
        if t.dir {
            items.push(("open", "Open".into()));
        }
        if t.nav {
            items.push(("show-folder", "Show in its folder".into()));
        }
        items.push(("browse-archive-explorer", "Browse archive in Explorer".into()));
        items.push(("-", String::new()));
        items.push(("copy-path", "Copy path".into()));
        return items;
    }
    let local = st::sw(s).is_local();
    let fm = file_manager_name();
    let mut items: Vec<(&'static str, String)> = Vec::new();
    if t.dir {
        items.push(("open", "Open".into()));
        if local {
            items.push(("open-fm", format!("Open in {fm}")));
        }
    } else if local {
        items.push(("open", "Open".into()));
    } else {
        // A server file is copied to this computer first (pictures, videos and music).
        items.push(("open", format!("Copy to {} and open", st::local_name_lower())));
    }
    if t.nav {
        items.push(("show-folder", "Show in its folder".into()));
    }
    if local && !t.dir && CAN_OPEN_WITH {
        items.push(("open-with", "Open with…".into()));
    }
    if local {
        items.push(("reveal", format!("Show in {fm}")));
        if !st::sw(s).meta.demo {
            items.push(("browse", "Browse in KamkmDirStat".into()));
            if !t.dir && crate::backend::archive::is_archive_path(std::path::Path::new(&t.name)) {
                items.push(("-", String::new()));
                items.push(("open-archive", "Open archive".into()));
                items.push(("inspect-archive-storage", "Inspect archive in Storage".into()));
                items.push(("extract-here", "Extract here".into()));
                items.push(("extract-folder", "Extract to folder".into()));
                items.push(("verify-archive", "Test archive".into()));
            }
            if !t.name.is_empty() {
                items.push(("compress", "Compress…".into()));
                if !t.dir
                    && !crate::backend::convert::available_targets(std::path::Path::new(&t.name))
                        .is_empty()
                {
                    items.push(("convert", "Convert to…".into()));
                }
                items.push(("locks", "Who is using this?".into()));
            }
        }
    }
    items.push(("-", String::new()));
    items.push(("copy-path", "Copy path".into()));
    if st::can_delete(s) && !t.name.is_empty() {
        items.push(("-", String::new()));
        items.push(("trash", format!("Move to {}", bin_name())));
        items.push(("delete", "Delete permanently".into()));
    }
    items
}

pub(super) fn build(entries: &[(&'static str, String)]) -> PopupMenu {
    let mut m = PopupMenu::new();
    for (id, label) in entries {
        m = if *id == "-" { m.separator() } else { m.item(PopupItem::new(*id, label.clone())) };
    }
    m
}

/// Runs a menu entry.
pub fn run_entry(s: &mut AppState, t: &ItemRef, id: &str, tx: &mut Tx) {
    match id {
        "open" if t.dir => {
            st::exit_files(s);
            st::go(s, t.id);
        }
        "open" => st::open_item(s, t, OpenAction::Open, false),
        "open-fm" => st::open_item(s, t, OpenAction::Open, true),
        "show-folder" => st::show_in_folder(s, t),
        "open-with" => st::open_item(s, t, OpenAction::OpenWith, false),
        "reveal" => st::open_item(s, t, OpenAction::Reveal, false),
        "browse" if st::sw(s).is_local() && !st::sw(s).meta.demo => {
            let Some(results) = st::sw(s).results.as_ref() else { return };
            match st::item_path(results, t, true) {
                Ok(path) => super::explorer::browse_hit(s, &path, t.dir),
                Err(error) => st::toast_error(s, error),
            }
        }
        "browse-archive-explorer" => {
            if let Some(arch) = st::sw(s).meta.archive_path.clone() {
                super::explorer::open_archive(s, arch);
            }
        }
        "open-archive" | "inspect-archive-storage" | "extract-here" | "extract-folder"
        | "verify-archive" | "compress" | "convert" | "locks"
            if st::sw(s).is_local() && !st::sw(s).meta.demo =>
        {
            let Some(results) = st::sw(s).results.as_ref() else { return };
            match st::item_path(results, t, true) {
                Ok(path) => {
                    let pb = std::path::PathBuf::from(&path);
                    match id {
                        "open-archive" => super::explorer::open_archive(s, pb),
                        "inspect-archive-storage" => {
                            super::explorer::inspect_archive_in_storage(s, pb, None);
                        }
                        "extract-here" => super::explorer::start_extract(
                            s,
                            pb,
                            crate::backend::archive::ExtractDestination::Here,
                            Vec::new(),
                            None,
                            false,
                        ),
                        "extract-folder" => super::explorer::start_extract(
                            s,
                            pb,
                            crate::backend::archive::ExtractDestination::Subfolder,
                            Vec::new(),
                            None,
                            false,
                        ),
                        "verify-archive" => super::explorer::start_verify(s, pb, None),
                        "compress" => {
                            let dest = pb
                                .parent()
                                .map(std::path::Path::to_path_buf)
                                .unwrap_or_else(|| pb.clone());
                            super::explorer::open_create_dialog(s, vec![pb], dest);
                        }
                        "convert" => super::explorer::open_convert_dialog(s, vec![pb]),
                        "locks" => super::explorer::open_file_locks(s, pb),
                        _ => {}
                    }
                }
                Err(error) => st::toast_error(s, error),
            }
        }
        "copy-path" => st::copy_path(s, t, tx),
        "trash" => st::ask_delete(s, t, false),
        "delete" => st::ask_delete(s, t, true),
        _ => {}
    }
    st::flush_scroll(s, tx);
}

/// Opens the menu of `t` at the pointer.
pub fn show_item_menu(s: &mut AppState, t: ItemRef, at: PointerPress, tx: &mut Tx) {
    let entries = item_entries(s, &t);
    tx.popup_menu(build(&entries), at, move |s: &mut AppState, picked, tx| {
        if let Some(id) = picked {
            run_entry(s, &t, id, tx);
        }
    });
}

/// The menu target of a map block, or `None` for the smaller items, which have no menu.
pub fn leaf_ref(view_id: usize, l: &TreemapLeaf) -> Option<ItemRef> {
    match l.kind {
        LeafKind::Other => None,
        LeafKind::Dir => Some(ItemRef {
            parent: l.parent,
            name: l.name.clone(),
            dir: true,
            id: l.dir_id,
            size: l.size,
            nav: l.parent != view_id,
        }),
        LeafKind::File => Some(ItemRef {
            parent: l.dir_id,
            name: l.name.clone(),
            dir: false,
            id: 0,
            size: l.size,
            nav: l.dir_id != view_id,
        }),
    }
}
