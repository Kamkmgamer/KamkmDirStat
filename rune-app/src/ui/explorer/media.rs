//! The listing holds small handles only for recently visible files. Rune reads and
//! decodes on its worker queues and wakes the window as pixels become available.
use super::{
    AppState, Entry, Key, KeyEvent, MachineTab, OpenAction, Palette, Tx, ViewTab, button, fs,
    fs_medium, h_div, icons, shell_open, toolbar,
};
use crate::backend::open::{FileKind, file_kind};
use crate::theme::with_alpha;
use crate::ui::fs_bold;
use rune::{
    ClipboardContent, Color, Drag, El, Image, ImageCache, MediaKey, Phase, Pixels, Player,
    PlayerState, ScrollSpec, SurfaceFit, TextEdit, Thumbnails, Waker, col, el, row, text,
    text_input,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

mod captions;
mod controls;
mod player;
mod tracks;
mod url;

enum Thumb {
    Image(Image),
    Video(Thumbnails),
}

impl Thumb {
    fn pixels(&self) -> Option<&Pixels> {
        match self {
            Self::Image(i) if i.error().is_none() => Some(i.pixels()),
            Self::Video(v) => v
                .frame(0)
                .filter(|f| f.error().is_none())
                .map(|f| f.pixels()),
            _ => None,
        }
    }
}

enum Content {
    Photo { image: Image, zoom: Option<f32> },
    Clip(Box<player::Deck>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ViewerSource {
    Local(usize),
    Url(usize),
    LocalExternal,
}

#[derive(Clone, Debug)]
pub(super) struct UrlEntry {
    pub url: String,
    pub title: String,
}

pub(super) struct UrlDialog {
    pub input: TextEdit,
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DropOverlay {
    Url,
    MediaFile,
    Subtitles,
}

struct Viewer {
    source: ViewerSource,
    /// Tab and machine where a URL or external media clip was opened; None for Explorer local files.
    origin: Option<(ViewTab, MachineTab)>,
    content: Content,
}

pub(super) struct Media {
    cache: ImageCache,
    waker: Waker,
    recent: RefCell<HashMap<usize, (u64, Thumb)>>,
    recent_tick: Cell<u64>,
    viewer: Option<Viewer>,
    pub(super) url_queue: Vec<UrlEntry>,
    pub(super) url_dialog: Option<UrlDialog>,
    pub(super) drop_overlay: Option<DropOverlay>,
    pub(super) revision: u64,
    last_time: u64,
    last_player_state: Option<PlayerState>,
    image_ready: bool,
    photo_area: [f32; 2],
    pub(super) immersive: bool,
}

impl Default for Media {
    fn default() -> Self {
        Self::new(Arc::new(|| {}))
    }
}

impl Media {
    pub(super) fn showing(&self) -> bool {
        self.viewer.is_some()
    }

    pub(super) fn has_clip(&self) -> bool {
        self.deck().is_some()
    }

    pub(super) fn showing_external(&self) -> bool {
        self.viewer.as_ref().is_some_and(|v| v.origin.is_some())
    }

    pub(super) fn url_dialog_open(&self) -> bool {
        self.url_dialog.is_some()
    }

    fn new(waker: Waker) -> Self {
        Self {
            cache: ImageCache::new(waker.clone()),
            waker,
            recent: RefCell::default(),
            recent_tick: Cell::new(0),
            viewer: None,
            url_queue: Vec::new(),
            url_dialog: None,
            drop_overlay: None,
            revision: 0,
            last_time: 0,
            last_player_state: None,
            image_ready: false,
            photo_area: [0.0; 2],
            immersive: false,
        }
    }

    pub(super) fn clear_thumbnails(&mut self) {
        self.recent.get_mut().clear();
        self.recent_tick.set(0);
    }

    pub(super) fn load_bytes(&self, bytes: Vec<u8>) -> Image {
        self.cache.load(bytes)
    }

    pub(super) fn video_thumb_ready(&self, entry: &Entry, id: usize) -> bool {
        if entry.dir || file_kind(&entry.name) != FileKind::Video {
            return false;
        }
        self.recent
            .borrow()
            .get(&id)
            .is_some_and(|(_, thumb)| thumb.pixels().is_some())
    }

    pub(super) fn close(&mut self) {
        self.last_player_state = None;
        self.image_ready = false;
        self.revision = self.revision.wrapping_add(1);
        if let Some(Viewer {
            content: Content::Clip(deck),
            ..
        }) = self.viewer.take()
            && let Some(player) = &deck.player
        {
            player.pause();
        }
    }

    fn deck(&self) -> Option<&player::Deck> {
        match &self.viewer.as_ref()?.content {
            Content::Clip(deck) => Some(deck),
            _ => None,
        }
    }

    fn deck_mut(&mut self) -> Option<&mut player::Deck> {
        match &mut self.viewer.as_mut()?.content {
            Content::Clip(deck) => Some(deck),
            _ => None,
        }
    }

    pub(super) fn player(&self) -> Option<&Player> {
        self.deck()?.player.as_ref()
    }

    fn next_tick(&self) -> u64 {
        let tick = self.recent_tick.get().wrapping_add(1);
        self.recent_tick.set(tick);
        tick
    }

    fn thumbnail(&self, id: usize, path: impl FnOnce() -> PathBuf, video: bool) -> Option<Pixels> {
        const CAPACITY: usize = 192;
        let tick = self.next_tick();
        let mut recent = self.recent.borrow_mut();
        if let Some((last_used, thumb)) = recent.get_mut(&id) {
            *last_used = tick;
            return thumb.pixels().cloned();
        }
        let thumb = if video {
            Thumb::Video(
                Thumbnails::request(path())
                    .at(0.0)
                    .max_size(256)
                    .waker(self.waker.clone())
                    .start(),
            )
        } else {
            Thumb::Image(self.cache.file_scaled(path(), 256.0, 1.0))
        };
        let pixels = thumb.pixels().cloned();
        if recent.len() >= CAPACITY {
            let evict_id = recent
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(&k, _)| k);
            if let Some(evict_id) = evict_id {
                recent.remove(&evict_id);
            }
        }
        recent.insert(id, (tick, thumb));
        pixels
    }
}

pub fn setup(s: &mut AppState, waker: Waker) {
    // The initial scene can open a file before the window supplies its waker.
    let media = &mut s.explorer.media;
    media.waker = waker.clone();
    media.cache = ImageCache::new(waker.clone());
    media.clear_thumbnails();
    if let Some(deck) = media.deck_mut() {
        deck.set_waker(waker);
    }
}

pub fn poll_media(s: &mut AppState, tx: &mut Tx) -> bool {
    let media = &mut s.explorer.media;
    let should_close = match media.viewer.as_ref() {
        None => false,
        Some(_) if s.shell.hidden => true,
        Some(v) => match v.origin {
            None => s.active_tab != ViewTab::Explorer || s.machine_tab != MachineTab::Local,
            Some((tab, machine)) => s.active_tab != tab || s.machine_tab != machine,
        },
    };
    if should_close {
        media.close();
    }
    if media.immersive && media.deck().is_none() {
        media.immersive = false;
        tx.set_full_screen(false);
        return true;
    }
    if let Some(Viewer {
        content: Content::Photo { image, .. },
        ..
    }) = &media.viewer
    {
        let ready = image.is_ready();
        return std::mem::replace(&mut media.image_ready, ready) != ready;
    }
    player::poll(s, tx)
}

pub(super) fn supports(entry: &Entry) -> bool {
    if entry.dir {
        return false;
    }
    match file_kind(&entry.name) {
        FileKind::Image => matches!(
            entry.extension().to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "bmp" | "webp" | "gif" | "ico" | "svg"
        ),
        // Rune's native AV backends are Media Foundation and AVFoundation.
        FileKind::Audio | FileKind::Video => cfg!(any(windows, target_os = "macos")),
        _ => false,
    }
}

pub(super) fn icon(s: &AppState, index: usize, p: Palette, w: f32, h: f32) -> El {
    let b = &s.explorer;
    let item = b.entry(index);
    let frame = el().size(w, h).center();
    let size = h.min(w) * 0.78;
    if item.dir {
        return frame.child(icons::directory(size));
    }
    if crate::backend::archive::is_archive_path(std::path::Path::new(item.name.as_ref())) {
        return frame.child(icons::archive(size, p.accent_text));
    }
    let kind = file_kind(&item.name);
    if s.settings.thumbnails
        && s.machine_tab == MachineTab::Local
        && supports(item)
        && matches!(kind, FileKind::Image | FileKind::Video)
        && let Some(pixels) = b.media.thumbnail(
            b.order[index],
            || b.full(index).into(),
            kind == FileKind::Video,
        )
    {
        return frame
            .key(format!("thumbnail-{index}"))
            .pixels_fit(&pixels, SurfaceFit::Fit);
    }
    let symbol = match kind {
        FileKind::Image => icons::camera(size, p.accent_text),
        FileKind::Audio => icons::pulse(size, p.accent_text),
        FileKind::Video => icons::preview(size, p.accent_text),
        _ => icons::document(
            size,
            match item.extension().to_ascii_lowercase().as_str() {
                "pdf" => p.error_fg,
                "txt" | "doc" | "docx" => p.accent_text,
                _ => p.text_muted,
            },
        ),
    };
    frame.child(symbol)
}

pub(super) fn open(s: &mut AppState, index: usize) -> bool {
    let b = &mut s.explorer;
    if s.machine_tab != MachineTab::Local || index >= b.order.len() || !supports(b.entry(index)) {
        return false;
    }
    let previous = b.media.deck().map(|d| d.preferences());
    b.select(index, false, false);
    let path = PathBuf::from(b.full(index));
    let content = match file_kind(&b.entry(index).name) {
        FileKind::Image => Content::Photo {
            image: b.media.cache.file(path, 2048.0, 1.0),
            zoom: None,
        },
        kind => Content::Clip(Box::new(player::Deck::new_local(
            path,
            kind,
            previous,
            b.media.waker.clone(),
        ))),
    };
    b.media.viewer = Some(Viewer {
        source: ViewerSource::Local(index),
        origin: None,
        content,
    });
    b.media.revision = b.media.revision.wrapping_add(1);
    true
}

/// Opens a local audio/video file dropped from outside Explorer (e.g. onto Activity/Storage or an open player).
pub(super) fn open_local_path(s: &mut AppState, path: PathBuf) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let kind = file_kind(name);
    if !matches!(kind, FileKind::Video | FileKind::Audio)
        || !cfg!(any(windows, target_os = "macos"))
        || !path.is_file()
    {
        return false;
    }
    reveal_workspace_for_player(s);
    let origin = s
        .explorer
        .media
        .viewer
        .as_ref()
        .and_then(|v| v.origin)
        .or(Some((s.active_tab, s.machine_tab)));
    let previous = s.explorer.media.deck().map(|d| d.preferences());
    let waker = s.explorer.media.waker.clone();
    s.explorer.media.url_dialog = None;
    s.explorer.media.viewer = Some(Viewer {
        source: ViewerSource::LocalExternal,
        origin,
        content: Content::Clip(Box::new(player::Deck::new_local(
            path, kind, previous, waker,
        ))),
    });
    s.explorer.media.revision = s.explorer.media.revision.wrapping_add(1);
    true
}

fn reveal_workspace_for_player(s: &mut AppState) {
    if s.terminal.covers_workspace() {
        s.terminal.open = false;
        s.terminal.focused = false;
    }
    if s.commands.open {
        s.commands.open = false;
    }
}

/// Adds one or more URL candidates to the URL playlist and optionally plays the first one immediately.
fn open_urls(
    s: &mut AppState,
    candidates: Vec<url::UrlCandidate>,
    play_immediately: bool,
) -> bool {
    if candidates.is_empty() {
        return false;
    }
    let mut first_idx: Option<usize> = None;
    let mut added_count = 0usize;
    let mut local_fallback: Option<PathBuf> = None;

    for candidate in candidates {
        if url::is_file_url(&candidate.url) {
            if let Some(path) = url::parse_local_file_url(&candidate.url)
                && local_fallback.is_none()
            {
                local_fallback = Some(path);
            }
            continue;
        }
        let media = &mut s.explorer.media;
        let idx = if let Some(existing) = media
            .url_queue
            .iter()
            .position(|entry| entry.url == candidate.url)
        {
            if let Some(title) = candidate.title.filter(|t| !t.trim().is_empty()) {
                media.url_queue[existing].title = title;
            }
            existing
        } else {
            if media.url_queue.len() >= 250 {
                media.url_queue.remove(0);
                if let Some(Viewer {
                    source: ViewerSource::Url(active),
                    ..
                }) = media.viewer.as_mut()
                {
                    *active = active.saturating_sub(1);
                }
            }
            let title = candidate
                .title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| url::display_title(&candidate.url));
            media.url_queue.push(UrlEntry {
                url: candidate.url,
                title,
            });
            added_count += 1;
            media.url_queue.len() - 1
        };
        if first_idx.is_none() {
            first_idx = Some(idx);
        }
    }

    if let Some(idx) = first_idx {
        s.explorer.media.url_dialog = None;
        s.explorer.media.drop_overlay = None;
        if play_immediately || !s.explorer.media.showing() {
            return open_url_at(s, idx);
        }
        s.explorer.media.revision = s.explorer.media.revision.wrapping_add(1);
        if added_count > 0 {
            crate::ui::storage_state::toast(
                s,
                if added_count == 1 {
                    "Added URL to playback queue.".into()
                } else {
                    format!("Added {added_count} URLs to playback queue.")
                },
            );
        }
        return true;
    }

    if let Some(path) = local_fallback {
        return open_local_path(s, path);
    }

    false
}

/// Plays item `idx` from the URL playlist inside the media player.
pub(super) fn open_url_at(s: &mut AppState, idx: usize) -> bool {
    let Some(entry) = s.explorer.media.url_queue.get(idx).cloned() else {
        return false;
    };
    reveal_workspace_for_player(s);
    let origin = s
        .explorer
        .media
        .viewer
        .as_ref()
        .and_then(|v| v.origin)
        .or(Some((s.active_tab, s.machine_tab)));
    let previous = s.explorer.media.deck().map(|d| d.preferences());
    let waker = s.explorer.media.waker.clone();
    let deck = player::Deck::new_url(entry.url, Some(entry.title), previous, waker);
    s.explorer.media.last_player_state = None;
    s.explorer.media.viewer = Some(Viewer {
        source: ViewerSource::Url(idx),
        origin,
        content: Content::Clip(Box::new(deck)),
    });
    s.explorer.media.revision = s.explorer.media.revision.wrapping_add(1);
    true
}

pub(super) fn clear_url_queue_except_current(s: &mut AppState) {
    let media = &mut s.explorer.media;
    let Some(Viewer {
        source: ViewerSource::Url(active_idx),
        ..
    }) = media.viewer.as_mut()
    else {
        media.url_queue.clear();
        return;
    };
    if let Some(current) = media.url_queue.get(*active_idx).cloned() {
        media.url_queue.clear();
        media.url_queue.push(current);
        *active_idx = 0;
        media.revision = media.revision.wrapping_add(1);
    }
}

pub(super) fn open_url_dialog(s: &mut AppState, tx: &mut Tx) {
    s.explorer.media.url_dialog = Some(UrlDialog {
        input: TextEdit::default(),
        error: None,
    });
    s.explorer.media.revision = s.explorer.media.revision.wrapping_add(1);
    tx.focus_when_shown("media-url-input", true);
    tx.instant();
}

pub(super) fn close_url_dialog(s: &mut AppState, tx: &mut Tx) {
    if s.explorer.media.url_dialog.take().is_some() {
        s.explorer.media.revision = s.explorer.media.revision.wrapping_add(1);
        tx.blur();
        tx.instant();
    }
}

pub(super) fn submit_url_dialog(s: &mut AppState, queue_only: bool, tx: &mut Tx) {
    let raw = match &s.explorer.media.url_dialog {
        Some(dialog) => dialog.input.text.clone(),
        None => return,
    };
    let candidates = url::extract_urls_from_text(&raw);
    if candidates.is_empty() {
        if let Some(dialog) = &mut s.explorer.media.url_dialog {
            dialog.error =
                Some("Enter a valid http:// or https:// media URL (or one URL per line).".into());
        }
        return;
    }
    tx.blur();
    open_urls(s, candidates, !queue_only);
}

fn modal_blocking_global_url(s: &AppState) -> bool {
    s.appearance_open
        || s.commands.open
        || s.confirm.is_some()
        || s.act.confirm.is_some()
        || s.storage_ui.confirm.is_some()
        || s.server.trust.is_some()
        || s.popup_request.is_some()
        || s.ports.open
        || super::archive::dialog_open(s)
        || s.explorer.tools.dialog_open()
}

/// Handles a global `Ctrl+V` / `Cmd+V` paste anywhere in the app when no text input is focused.
pub(super) fn handle_paste(s: &mut AppState, content: &ClipboardContent, _tx: &mut Tx) -> bool {
    if modal_blocking_global_url(s) || s.explorer.media.url_dialog.is_some() {
        return false;
    }
    let plain = content.text();
    let mut candidates = url::extract_urls_from_text(plain);
    if candidates.is_empty()
        && let Some(html) = content.html()
        && let Some(link) = url::extract_url_from_html(html, plain)
    {
        candidates.push(link);
    }
    if candidates.is_empty() {
        return false;
    }
    open_urls(s, candidates, true)
}

/// Handles a plain-text / URL drag-and-drop anywhere on the app window.
pub(super) fn handle_drop_text(s: &mut AppState, dropped: &str, tx: &mut Tx) -> bool {
    s.explorer.media.drop_overlay = None;
    if modal_blocking_global_url(s) {
        return false;
    }
    let candidates = url::extract_urls_from_text(dropped);
    if candidates.is_empty() {
        if s.explorer.media.url_dialog.is_some() {
            if let Some(dialog) = &mut s.explorer.media.url_dialog {
                dialog.error = Some("Dropped text is not a valid media URL.".into());
            }
        } else {
            crate::ui::storage_state::toast(
                s,
                "Drop a valid http:// or https:// URL to play it in the media player.",
            );
        }
        return false;
    }
    tx.blur();
    open_urls(s, candidates, true)
}

/// Whether the window-wide root drop handler accepts a file drag (shortcuts, playlists, subtitles, or media files).
pub(super) fn accepts_root_drop_files(s: &AppState, paths: &[PathBuf]) -> bool {
    if modal_blocking_global_url(s) || paths.is_empty() {
        return false;
    }
    let has_deck = s.explorer.media.has_clip();
    paths.iter().any(|path| {
        url::is_url_container_file(path)
            || (has_deck && url::is_subtitle_file(path))
            || (cfg!(any(windows, target_os = "macos")) && url::is_local_media_file(path))
    })
}

/// Handles files dropped onto the root window (when no inner Explorer/Terminal/Server target claimed them).
pub(super) fn handle_drop_files(s: &mut AppState, paths: &[PathBuf], tx: &mut Tx) -> bool {
    s.explorer.media.drop_overlay = None;
    if modal_blocking_global_url(s) || paths.is_empty() {
        return false;
    }
    // 1. Subtitle drop onto an open clip deck (just like VLC).
    if let Some(deck) = s.explorer.media.deck_mut()
        && let Some(sub) = paths.iter().find(|p| url::is_subtitle_file(p))
    {
        deck.load(sub.clone());
        crate::ui::storage_state::toast(s, "Loading subtitles…");
        return true;
    }
    // 2. Dropped URL shortcut or playlist file (.url, .webloc, .m3u, .m3u8, .pls).
    let mut extracted = Vec::new();
    for path in paths.iter().filter(|p| url::is_url_container_file(p)) {
        match url::extract_urls_from_file(path) {
            Ok(items) => extracted.extend(items),
            Err(err) => crate::ui::storage_state::toast_error(s, err),
        }
    }
    if !extracted.is_empty() {
        tx.blur();
        return open_urls(s, extracted, true);
    }
    // 3. Dropped local audio/video file onto the app or open player.
    if let Some(media_file) = paths.iter().find(|p| url::is_local_media_file(p)) {
        tx.blur();
        return open_local_path(s, media_file.clone());
    }
    false
}

/// Updates the visual drop banner while an external drag hovers over the root window.
pub(super) fn set_drop_hover(s: &mut AppState, over: bool, paths: Option<&[PathBuf]>) {
    let next = if !over || modal_blocking_global_url(s) {
        None
    } else if let Some(paths) = paths {
        if s.explorer.media.has_clip() && paths.iter().any(|p| url::is_subtitle_file(p)) {
            Some(DropOverlay::Subtitles)
        } else if paths.iter().any(|p| url::is_url_container_file(p)) {
            Some(DropOverlay::Url)
        } else if paths.iter().any(|p| url::is_local_media_file(p)) {
            Some(DropOverlay::MediaFile)
        } else {
            None
        }
    } else {
        Some(DropOverlay::Url)
    };
    if s.explorer.media.drop_overlay != next {
        s.explorer.media.drop_overlay = next;
        s.explorer.media.revision = s.explorer.media.revision.wrapping_add(1);
    }
}

pub(super) fn step(s: &mut AppState, forward: bool) {
    let b = &s.explorer;
    let Some(current) = &b.media.viewer else {
        return;
    };
    let photo = matches!(current.content, Content::Photo { .. });
    if !photo {
        player::advance(s, forward, true);
        return;
    }
    let ViewerSource::Local(current_idx) = current.source else {
        return;
    };
    let len = b.order.len();
    for n in 1..len {
        let index = (current_idx + if forward { n } else { len - n }) % len;
        let entry = b.entry(index);
        if supports(entry) && (file_kind(&entry.name) == FileKind::Image) == photo {
            open(s, index);
            break;
        }
    }
}

fn zoom(s: &mut AppState, factor: f32) {
    let [width, height] = s.explorer.media.photo_area;
    if let Some(Viewer {
        content: Content::Photo { zoom, image },
        ..
    }) = &mut s.explorer.media.viewer
    {
        let Some([w, h]) = image.size() else { return };
        // Zoom from the scale currently on screen, including when a large photo is fitted.
        let fit = (width / w as f32).min(height / h as f32);
        *zoom = if factor == 0.0 {
            None
        } else {
            Some((zoom.unwrap_or(fit) * factor).clamp(fit.min(0.05), fit.max(8.0)))
        };
    }
}

fn toggle(player: &Player) {
    if player.is_playing() {
        player.pause();
    } else {
        player.play();
    }
}

fn skip(player: &Player, seconds: f64) {
    player.seek(
        (player.time() + seconds)
            .max(0.0)
            .min(player.duration().unwrap_or(f64::MAX)),
    );
}

pub(super) fn key(s: &mut AppState, event: &KeyEvent) -> bool {
    if s.explorer.media.viewer.is_none() {
        return false;
    }
    if event.key == Key::Escape || event.is_command('w') {
        s.explorer.media.close();
        return true;
    }
    if event.mods.cmd || event.mods.ctrl || event.mods.alt {
        return false;
    }
    if s.explorer.media.deck().is_some() {
        return player::key(s, event);
    } else {
        match &event.key {
            Key::Left => step(s, false),
            Key::Right => step(s, true),
            Key::Text(k) if k == "+" || k == "=" => zoom(s, 1.25),
            Key::Text(k) if k == "-" => zoom(s, 0.8),
            Key::Text(k) if k == "0" => zoom(s, 0.0),
            Key::Text(k) if k == " " => s.explorer.media.close(),
            _ => return false,
        }
    }
    true
}

fn time_label(time: f64) -> String {
    let seconds = time.max(0.0) as u64;
    if seconds < 3600 {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    }
}

pub(super) fn window_key(s: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if s.explorer.media.url_dialog.is_some() {
        if event.key == Key::Escape {
            close_url_dialog(s, tx);
            return true;
        }
        return false;
    }
    if event.is_command('n') && !event.mods.shift && !event.mods.alt {
        open_url_dialog(s, tx);
        return true;
    }
    if s.explorer.media.deck().is_some() && !event.mods.ctrl && !event.mods.cmd && !event.mods.alt {
        if event.key == Key::Escape && player::dismiss(s) {
            return true;
        }
        if (event.key == Key::Escape && s.explorer.media.immersive)
            || matches!(&event.key, Key::Text(k) if k.eq_ignore_ascii_case("f"))
        {
            player::fullscreen(s, tx);
            return true;
        }
    }
    key(s, event)
}

pub(super) fn viewer(s: &AppState, p: Palette, width: f32) -> Option<El> {
    let b = &s.explorer;
    let viewer = b.media.viewer.as_ref()?;
    if let Content::Clip(deck) = &viewer.content {
        return Some(controls::view(s, deck, viewer.source, width));
    }
    let ViewerSource::Local(index) = viewer.source else {
        return None;
    };
    let entry = b.entry(index);
    let header = toolbar(p)
        .h(42.0)
        .child(
            button("Back", p, |s| s.explorer.media.close())
                .key("media-close")
                .help("Back to folder (Esc)"),
        )
        .child(
            text(entry.name.to_string())
                .font(fs_medium(13.0))
                .color(p.text)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(button("Open externally", p, move |s| {
            let path = s.explorer.full(index);
            s.explorer.media.close();
            shell_open(s, path, OpenAction::Open);
        }))
        .child(button("Previous", p, |s| step(s, false)))
        .child(button("Next", p, |s| step(s, true)));
    let mut panel = col()
        .key("media-viewer")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_center()
        .child(header);
    let mut surface = el().w_full().grow(1.0).min_h(0.0).center().fill(p.canvas);
    let mut controls = toolbar(p).h(44.0);
    let label = |value: String| {
        text(value)
            .font(fs(12.5))
            .color(p.text_muted)
            .min_w(0.0)
            .truncate()
    };
    match &viewer.content {
        Content::Photo { image, zoom: level } => {
            if image.error().is_some() {
                surface = surface.child(label(
                    "Could not decode this image. Try Open externally.".into(),
                ));
            } else if let Some([w, h]) = image.size() {
                surface = if let Some(scale) = level {
                    col().grow(1.0).min_h(0.0).w_full().scroll_xy().child(
                        el().size(w as f32 * scale, h as f32 * scale)
                            .pixels_fit(image.pixels(), SurfaceFit::Fit),
                    )
                } else {
                    surface.pixels_fit(image.pixels(), SurfaceFit::Fit)
                };
                controls = controls
                    .child(label(format!("{w} × {h}")).grow(1.0))
                    .child(button("−", p, |s| zoom(s, 0.8)).key("media-zoom-out"))
                    .child(label(
                        level.map_or("Fit".into(), |z| format!("{:.0}%", z * 100.0)),
                    ))
                    .child(button("+", p, |s| zoom(s, 1.25)).key("media-zoom-in"))
                    .child(button("Fit", p, |s| zoom(s, 0.0)));
            } else {
                surface = surface.child(label("Loading image…".into()));
            }
            panel = panel.child(surface.key("media-photo").on_layout_tx(
                |s: &mut AppState, [_, _, w, h], tx| {
                    s.explorer.media.photo_area = [w, h];
                    tx.live_only();
                },
            ));
        }
        Content::Clip(_) => unreachable!(),
    }
    Some(panel.child(controls))
}

/// VLC-style "Open Media URL" modal dialog (`Ctrl+N` / Command Palette / Player header).
pub(super) fn url_dialog_view(s: &AppState, p: Palette, (w, h): (f32, f32)) -> Option<El> {
    let dialog = s.explorer.media.url_dialog.as_ref()?;
    let mut dim = Color::BLACK;
    dim.a = 0.42;
    let paste_hint = if cfg!(target_os = "macos") {
        "Tip: You can also press ⌘V or drag any video/audio URL anywhere onto the window to play it right away."
    } else {
        "Tip: You can also press Ctrl+V or drag any video/audio URL anywhere onto the window to play it right away."
    };
    let mut body = col()
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .child(
            text("Enter a direct video/audio URL, playlist (.m3u / .pls), or stream link.")
                .font(fs(12.5))
                .color(p.text_muted)
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .h(38.0)
                .px(10.0)
                .gap(8.0)
                .center_y()
                .radius(7.0)
                .fill(p.canvas)
                .border(1.0, p.border_strong)
                .child(
                    text_input(&dialog.input, fs(13.0))
                        .key("media-url-input")
                        .label("Media URL")
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .placeholder("https://example.com/video.mp4", p.text_muted)
                        .color(p.text)
                        .on_edit(|s: &mut AppState| {
                            let d = s.explorer.media.url_dialog.as_mut().unwrap();
                            d.error = None;
                            &mut d.input
                        })
                        .on_submit(|s: &mut AppState, tx| {
                            submit_url_dialog(s, false, tx);
                        }),
                )
                .child(
                    row()
                        .key("media-url-paste")
                        .role("button")
                        .label("Paste from clipboard")
                        .focusable(true)
                        .h(26.0)
                        .px(9.0)
                        .center()
                        .radius(5.0)
                        .fill(p.surface_raised)
                        .hover(p.hover)
                        .child(text("Paste").font(fs_medium(12.0)).color(p.text))
                        .on_press_tx(|_: &mut AppState, tx| {
                            tx.read_clipboard(|s: &mut AppState, content, _| {
                                let trimmed = content.text().trim();
                                if let Some(d) = s.explorer.media.url_dialog.as_mut() {
                                    d.input = TextEdit::new(trimmed.to_owned());
                                    d.error = None;
                                }
                            });
                        }),
                ),
        );
    if let Some(err) = &dialog.error {
        body = body.child(text(err.clone()).font(fs(12.0)).color(p.error_fg).wrap());
    }
    if !s.explorer.media.url_queue.is_empty() {
        let mut recent = col()
            .w_full()
            .max_h((h * 0.25).clamp(60.0, 180.0))
            .gap(3.0)
            .scroll(ScrollSpec::default());
        for (idx, entry) in s.explorer.media.url_queue.iter().enumerate().rev().take(8) {
            let url_copy = entry.url.clone();
            recent = recent.child(
                row()
                    .key(format!("media-url-recent-{idx}"))
                    .w_full()
                    .h(34.0)
                    .px(9.0)
                    .gap(8.0)
                    .center_y()
                    .radius(6.0)
                    .hover(p.hover)
                    .role("button")
                    .focusable(true)
                    .label(&entry.title)
                    .help(&entry.url)
                    .child(icons::preview(14.0, p.accent_text))
                    .child(
                        text(entry.title.clone())
                            .font(fs_medium(12.0))
                            .color(p.text)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(
                        text(url::url_host(&url_copy))
                            .font(fs(11.5))
                            .color(p.text_muted),
                    )
                    .on_press_tx(move |s: &mut AppState, tx| {
                        s.explorer.media.url_dialog = None;
                        tx.blur();
                        open_url_at(s, idx);
                    }),
            );
        }
        body = body
            .child(
                text("Recent URLs")
                    .font(fs_medium(12.0))
                    .color(p.text_muted)
                    .pt(2.0),
            )
            .child(recent);
    }
    body = body.child(text(paste_hint).font(fs(11.5)).color(p.text_muted).wrap());

    let mut footer = row().w_full().px(16.0).py(12.0).gap(8.0).justify_end();
    if s.explorer.media.showing() {
        footer = footer.child(
            row()
                .key("media-url-enqueue")
                .role("button")
                .label("Add to queue")
                .focusable(true)
                .h(32.0)
                .px(12.0)
                .center()
                .radius(6.0)
                .border(1.0, p.border)
                .hover(p.hover)
                .child(text("Add to queue").font(fs_medium(12.5)).color(p.text))
                .on_press_tx(|s: &mut AppState, tx| submit_url_dialog(s, true, tx)),
        );
    }
    footer = footer
        .child(
            row()
                .key("media-url-cancel")
                .role("button")
                .label("Cancel")
                .focusable(true)
                .h(32.0)
                .px(12.0)
                .center()
                .radius(6.0)
                .border(1.0, p.border)
                .hover(p.hover)
                .child(text("Cancel").font(fs_medium(12.5)).color(p.text))
                .on_press_tx(close_url_dialog),
        )
        .child(
            row()
                .key("media-url-play")
                .role("button")
                .label("Play")
                .focusable(true)
                .h(32.0)
                .px(16.0)
                .center()
                .radius(6.0)
                .fill(p.accent)
                .child(text("Play").font(fs_medium(12.5)).color(Color::WHITE))
                .on_press_tx(|s: &mut AppState, tx| submit_url_dialog(s, false, tx)),
        );

    Some(
        col()
            .key("media-url-backdrop")
            .w_full()
            .h_full()
            .absolute(0.0, 0.0)
            .items_center()
            .pt((h * 0.14).min(96.0))
            .fill(dim)
            .on_press_tx(close_url_dialog)
            .child(
                col()
                    .key("media-url-dialog")
                    .role("dialog")
                    .label("Open Media URL")
                    .w((w - 32.0).clamp(1.0, 560.0))
                    .fill(p.surface_overlay)
                    .radius(12.0)
                    .border(1.0, p.border_strong)
                    .clip_rounded(12.0)
                    .on_press(|_: &mut AppState| {})
                    .child(
                        row()
                            .h(48.0)
                            .w_full()
                            .px(16.0)
                            .gap(10.0)
                            .center_y()
                            .child(icons::preview(17.0, p.accent_text))
                            .child(
                                text("Open Media URL")
                                    .font(fs_bold(14.5))
                                    .color(p.text)
                                    .grow(1.0),
                            )
                            .child(
                                super::tool("Close", icons::x(14.0, p.text_muted), p)
                                    .on_press_tx(close_url_dialog),
                            ),
                    )
                    .child(h_div(p.border))
                    .child(body)
                    .child(h_div(p.border))
                    .child(footer),
            ),
    )
}

/// Translucent drop banner shown when dragging a URL, media file, or subtitle file over the window.
pub(super) fn drop_overlay_view(s: &AppState, p: Palette) -> Option<El> {
    let kind = s.explorer.media.drop_overlay?;
    let (title, subtitle) = match kind {
        DropOverlay::Url => (
            "Drop URL to play in media player",
            "Supports direct video/audio links, playlists (.m3u, .pls), and stream URLs",
        ),
        DropOverlay::MediaFile => (
            "Drop media file to play",
            "Plays audio and video files directly inside KamkmDirStat",
        ),
        DropOverlay::Subtitles => (
            "Drop subtitles to load",
            "Loads .srt or .vtt captions into the active player",
        ),
    };
    Some(
        col()
            .key("media-drop-overlay")
            .w_full()
            .h_full()
            .absolute(0.0, 0.0)
            .center()
            .fill(with_alpha(Color::BLACK, 0.52))
            .child(
                col()
                    .px(28.0)
                    .py(22.0)
                    .gap(8.0)
                    .items_center()
                    .radius(14.0)
                    .fill(p.surface_overlay)
                    .border(2.0, p.accent)
                    .child(icons::preview(30.0, p.accent_text))
                    .child(text(title).font(fs_bold(16.0)).color(p.text))
                    .child(text(subtitle).font(fs(12.5)).color(p.text_muted)),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_codes_work_for_music_and_long_movies() {
        assert_eq!(time_label(-1.), "0:00");
        assert_eq!(time_label(59.9), "0:59");
        assert_eq!(time_label(3607.), "1:00:07");
    }

    #[test]
    fn recent_thumbnail_cache_promotes_hits_and_evicts_lru() {
        let mut media = Media::default();
        for id in 0..192 {
            let tick = media.next_tick();
            let img = media.load_bytes(Vec::new());
            media.recent.borrow_mut().insert(id, (tick, Thumb::Image(img)));
        }
        assert_eq!(media.recent.borrow().len(), 192);
        // Touch entry 0 so entry 1 becomes the least recently used.
        let _ = media.thumbnail(0, || unreachable!("cache hit must not build path"), false);
        // Insert entry 192, evicting entry 1 while keeping entry 0 and 192.
        let _ = media.thumbnail(192, PathBuf::new, false);
        let recent = media.recent.borrow();
        assert_eq!(recent.len(), 192);
        assert!(recent.contains_key(&0));
        assert!(!recent.contains_key(&1));
        assert!(recent.contains_key(&192));
        drop(recent);
        media.clear_thumbnails();
        assert!(media.recent.borrow().is_empty());
        assert_eq!(media.recent_tick.get(), 0);
    }

    #[test]
    fn thumbnails_and_viewer_use_the_local_file_and_preserve_selection() {
        let mut state = AppState::default();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../packaging/linux/kamkmdirstat.png");
        super::super::browse_hit(&mut state, path.to_str().unwrap(), false);
        let index = (0..state.explorer.order.len())
            .find(|&i| state.explorer.entry(i).name.as_ref() == "kamkmdirstat.png")
            .unwrap();
        state.settings.explorer_view = crate::settings::ExplorerView {
            layout: crate::settings::ExplorerLayout::Grid,
            zoom: 175,
        };
        let mut rt = rune::Runtime::new(
            state,
            crate::ui::view,
            (1120.0, 720.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find(&format!("thumbnail-{index}")).is_some());
        rt.update(|s, _| assert!(open(s, index)));
        let Content::Photo { image, .. } =
            &rt.state.explorer.media.viewer.as_ref().unwrap().content
        else {
            panic!()
        };
        let dimensions = image.wait().unwrap();
        assert!(dimensions[0] > 0 && dimensions[1] > 0);
        rt.frame(0.016);
        assert!(rt.find("media-viewer").is_some());
        assert!(rt.find("media-zoom-in").is_some());
        rt.update(|s, _| zoom(s, 1.25));
        rt.frame(0.016);
        assert!(key(
            &mut rt.state,
            &KeyEvent {
                key: Key::Escape,
                mods: Default::default()
            }
        ));
        assert!(rt.state.explorer.selected.contains(&index));
        rt.update(|s, _| super::super::set_thumbnails(s, false));
        rt.frame(0.016);
        assert!(rt.find("media-viewer").is_none());
        assert!(rt.find(&format!("thumbnail-{index}")).is_none());
        assert!(rt.state.explorer.media.recent.borrow().is_empty());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn audio_opens_in_the_player_and_stops_when_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("silence.wav");
        let mut wav = b"RIFF".to_vec();
        wav.extend(8036_u32.to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(8000_u32.to_le_bytes().repeat(2));
        wav.extend(b"\x01\0\x08\0data");
        wav.extend(8000_u32.to_le_bytes());
        wav.resize(8044, 128);
        std::fs::write(&path, &wav).unwrap();
        std::fs::write(dir.path().join("track.wav"), &wav).unwrap();
        std::fs::write(dir.path().join("unrelated.txt"), "text").unwrap();
        let mut state = AppState::default();
        super::super::browse_hit(&mut state, path.to_str().unwrap(), false);
        assert!(open(&mut state, 0));
        let player = state.explorer.media.player().unwrap().clone();
        setup(&mut state, Arc::new(|| {}));
        assert!(state.explorer.media.showing());
        assert!(player.is_audio());
        assert!(key(
            &mut state,
            &KeyEvent {
                key: Key::Text("m".into()),
                mods: Default::default()
            }
        ));
        assert!(player.muted());
        let mut rt = rune::Runtime::new(
            state,
            crate::ui::view,
            (860., 540.),
            rune::Env::new(true, 1.),
        );
        rt.frame(0.);
        assert!(rt.find("media-play").is_some());
        assert!(rt.find("media-seek").is_some());
        assert!(rt.find("statusbar").is_none());
        let press = |rt: &mut rune::Runtime<AppState>, key: &str| {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.016);
        };
        press(&mut rt, "media-options");
        press(&mut rt, "rate-1.5");
        press(&mut rt, "media-repeat");
        assert_eq!(player.rate(), 1.5);
        press(&mut rt, "media-queue");
        assert_eq!(
            rt.state.explorer.media.deck().unwrap().queue(&rt.state),
            &[0, 1]
        );
        press(&mut rt, "media-next");
        let media = &rt.state.explorer.media;
        assert_eq!(media.viewer.as_ref().unwrap().source, ViewerSource::Local(1));
        assert_eq!(media.player().unwrap().rate(), 1.5);
        assert!(media.player().unwrap().muted());
        assert!(media.deck().unwrap().repeat == player::Repeat::All);
        press(&mut rt, "media-tracks");
        assert!(rt.find("media-load-sub").is_some());
        press(&mut rt, "media-close");
        assert!(!rt.state.explorer.media.showing());
        assert!(!player.is_playing());
    }

    #[test]
    fn paste_and_drag_url_anywhere_plays_in_media_player_and_returns_to_origin_tab() {
        let mut rt = crate::build_app()
            .init(|| {
                let mut s = AppState::default();
                s.active_tab = ViewTab::Activity;
                s
            })
            .headless_runtime((1120.0, 720.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);

        // Plain non-URL paste on Activity must not open the media player.
        rt.paste("just some notes");
        rt.frame(0.016);
        assert!(!rt.state.explorer.media.showing());

        // Pasting a direct media URL on Activity opens the player while remembering the tab.
        rt.paste("https://example.com/videos/demo.mp4");
        rt.frame(0.016);
        assert!(rt.state.explorer.media.showing());
        assert!(rt.find("media-viewer").is_some());
        assert!(rt.find("media-copy-url").is_some());
        assert!(rt.find("media-open-url").is_some());
        assert!(rt.find("statusbar").is_none());
        assert_eq!(rt.state.active_tab, ViewTab::Activity);

        // Escape closes the player and returns directly to Activity.
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Default::default(),
        });
        rt.frame(0.016);
        assert!(!rt.state.explorer.media.showing());
        assert_eq!(rt.state.active_tab, ViewTab::Activity);

        // Dragging text over Storage shows the drop overlay, and dropping multi-line URLs builds a playlist.
        rt.state.active_tab = ViewTab::Storage;
        rt.frame(0.016);
        rt.drag_text(Some((400.0, 300.0)));
        rt.frame(0.016);
        assert!(rt.find("media-drop-overlay").is_some());

        rt.drop_text(
            "https://example.com/ep1.mp4\nhttps://example.com/ep2.mp3",
            Some((400.0, 300.0)),
        );
        rt.frame(0.016);
        assert!(rt.find("media-drop-overlay").is_none());
        assert!(rt.state.explorer.media.showing());
        assert_eq!(rt.state.explorer.media.url_queue.len(), 3);
        let (qx, qy) = rt.find("media-queue").unwrap();
        rt.pointer_down(qx, qy);
        rt.pointer_up(qx, qy);
        rt.frame(0.016);
        assert!(rt.find("media-url-item-1").is_some());
        assert!(rt.find("media-url-item-2").is_some());

        // Next advances through the URL queue.
        let (nx, ny) = rt.find("media-next").unwrap();
        rt.pointer_down(nx, ny);
        rt.pointer_up(nx, ny);
        rt.frame(0.016);
        assert_eq!(
            rt.state.explorer.media.viewer.as_ref().unwrap().source,
            ViewerSource::Url(2)
        );

        // Switching to another tab closes the URL player cleanly.
        rt.state.set_tab(ViewTab::History);
        rt.frame(0.016);
        assert!(!rt.state.explorer.media.showing());
    }

    #[test]
    fn open_url_dialog_and_shortcut_file_drop_work() {
        let mut rt = crate::build_app()
            .init(|| {
                let mut s = AppState::default();
                s.active_tab = ViewTab::Events;
                s
            })
            .headless_runtime((1120.0, 720.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);

        // Ctrl+N opens the Open Media URL dialog.
        rt.key(KeyEvent {
            key: Key::Command('n'),
            mods: rune::Mods {
                cmd: true,
                ctrl: !cfg!(target_os = "macos"),
                ..Default::default()
            },
        });
        rt.frame(0.016);
        assert!(rt.find("media-url-dialog").is_some());
        assert!(rt.find("media-url-input").is_some());

        // Submitting an invalid URL displays an inline error and keeps the dialog open.
        rt.state.explorer.media.url_dialog.as_mut().unwrap().input =
            TextEdit::new("not a url");
        rt.frame(0.016);
        let (px, py) = rt.find("media-url-play").unwrap();
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.016);
        assert!(rt.state.explorer.media.url_dialog.as_ref().unwrap().error.is_some());
        assert!(!rt.state.explorer.media.showing());

        // Submitting a valid URL closes the dialog and opens the player.
        rt.state.explorer.media.url_dialog.as_mut().unwrap().input =
            TextEdit::new("https://example.com/movie.mp4");
        rt.frame(0.016);
        let (px, py) = rt.find("media-url-play").unwrap();
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.016);
        assert!(rt.state.explorer.media.url_dialog.is_none());
        assert!(rt.state.explorer.media.showing());

        // Dropping a .url Windows Internet Shortcut file plays its target URL.
        let dir = tempfile::tempdir().unwrap();
        let shortcut = dir.path().join("Stream.url");
        std::fs::write(
            &shortcut,
            "[InternetShortcut]\r\nURL=https://example.com/shortcut.mp4\r\n",
        )
        .unwrap();
        rt.drop_files(vec![shortcut], Some((500.0, 350.0)));
        rt.frame(0.016);
        rt.frame(0.016);
        assert_eq!(
            rt.state.explorer.media.deck().unwrap().source.url(),
            Some("https://example.com/shortcut.mp4")
        );
    }
}
