//! The listing holds small handles only for recently visible files. Rune reads and
//! decodes on its worker queues and wakes the window as pixels become available.
use super::{
    AppState, Entry, Key, KeyEvent, MachineTab, OpenAction, Palette, Tx, ViewTab, button, fs,
    fs_medium, icons, shell_open, toolbar,
};
use crate::backend::open::{FileKind, file_kind};
use rune::{
    Drag, El, Image, ImageCache, MediaKey, Phase, Pixels, Player, PlayerState, SurfaceFit,
    Thumbnails, Waker, col, el, text,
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

struct Viewer {
    index: usize,
    content: Content,
}

pub(super) struct Media {
    cache: ImageCache,
    waker: Waker,
    recent: RefCell<HashMap<usize, (u64, Thumb)>>,
    recent_tick: Cell<u64>,
    viewer: Option<Viewer>,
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

    fn new(waker: Waker) -> Self {
        Self {
            cache: ImageCache::new(waker.clone()),
            waker,
            recent: RefCell::default(),
            recent_tick: Cell::new(0),
            viewer: None,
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
        if let Some(Viewer {
            content: Content::Clip(player),
            ..
        }) = self.viewer.take()
        {
            player.player.pause();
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
        Some(&self.deck()?.player)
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
    if s.active_tab != ViewTab::Explorer || s.machine_tab != MachineTab::Local || s.shell.hidden {
        media.close();
    }
    if media.immersive && media.player().is_none() {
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
        kind => Content::Clip(Box::new(player::Deck::new(
            path,
            kind,
            previous,
            b.media.waker.clone(),
        ))),
    };
    b.media.viewer = Some(Viewer { index, content });
    true
}

pub(super) fn step(s: &mut AppState, forward: bool) {
    let b = &s.explorer;
    let Some(current) = &b.media.viewer else {
        return;
    };
    let len = b.order.len();
    let photo = matches!(current.content, Content::Photo { .. });
    if !photo {
        player::advance(s, forward, true);
        return;
    }
    for n in 1..len {
        let index = (current.index + if forward { n } else { len - n }) % len;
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
    if s.explorer.media.player().is_some() {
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
    let index = viewer.index;
    let entry = b.entry(index);
    if let Content::Clip(deck) = &viewer.content {
        return Some(controls::view(s, deck, index, width));
    }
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
        assert_eq!(media.viewer.as_ref().unwrap().index, 1);
        assert_eq!(media.player().unwrap().rate(), 1.5);
        assert!(media.player().unwrap().muted());
        assert!(media.deck().unwrap().repeat == player::Repeat::All);
        press(&mut rt, "media-tracks");
        assert!(rt.find("media-load-sub").is_some());
        press(&mut rt, "media-close");
        assert!(!rt.state.explorer.media.showing());
        assert!(!player.is_playing());
    }
}
