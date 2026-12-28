//! A deck lives for one clip (local file or network URL). Dropping it disconnects pending replies and cancels conversions/resolutions.
use super::*;
use rune::MediaSource;
use std::{
    cell::OnceCell,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Repeat {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Panel {
    Queue,
    Playback,
    Tracks,
}

#[derive(Clone, Copy)]
pub(super) struct Preferences {
    volume: f32,
    muted: bool,
    rate: f32,
    repeat: Repeat,
    fill: bool,
    panel: Option<Panel>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            volume: 1.,
            muted: false,
            rate: 1.,
            repeat: Repeat::Off,
            fill: false,
            panel: None,
        }
    }
}

impl Preferences {
    fn apply(self, p: &Player) {
        p.set_volume(self.volume);
        p.set_muted(self.muted);
        p.set_rate(self.rate);
        p.set_looping(self.repeat == Repeat::One);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DeckSource {
    File(PathBuf),
    Url {
        original: String,
        stream: String,
        title: String,
        audio_only: bool,
    },
}

impl DeckSource {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::File(_))
    }

    pub fn local_path(&self) -> Option<&PathBuf> {
        match self {
            Self::File(path) => Some(path),
            Self::Url { .. } => None,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Url { original, .. } => Some(original),
            Self::File(_) => None,
        }
    }

    pub fn title(&self) -> String {
        match self {
            Self::File(path) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            Self::Url { title, .. } => title.clone(),
        }
    }

    pub fn audio_stem(&self) -> String {
        match self {
            Self::File(path) => path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            Self::Url { title, .. } => title.clone(),
        }
    }

    pub fn audio_badge(&self) -> String {
        match self {
            Self::File(path) => path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("AUDIO")
                .to_ascii_uppercase(),
            Self::Url { original, .. } => {
                if let Some(ext) = url::url_extension(original) {
                    format!("{}  ·  {}", ext.to_ascii_uppercase(), url::url_host(original))
                } else {
                    url::url_host(original)
                }
            }
        }
    }

    pub fn identity(&self) -> String {
        match self {
            Self::File(path) => path.to_string_lossy().into_owned(),
            Self::Url { original, .. } => original.clone(),
        }
    }
}

pub(super) struct Deck {
    pub player: Option<Player>,
    pub source: DeckSource,
    pub repeat: Repeat,
    pub fill: bool,
    pub panel: Option<Panel>,
    pub a: Option<f64>,
    pub b: Option<f64>,
    pub tracks: Option<tracks::Tracks>,
    pub audio: Option<u32>,
    pub captions: captions::Captions,
    pub subtitle: Option<String>,
    pub delay_ms: i32,
    pub error: Option<String>,
    pub pending: Option<&'static str>,
    pub resolving: Option<&'static str>,
    pub resolve_error: Option<String>,
    pub hidden: bool,
    pub last_motion: Instant,
    pref: Preferences,
    queue: OnceCell<Vec<usize>>,
    waker: Waker,
    rx: Option<mpsc::Receiver<Reply>>,
    cancel: Arc<AtomicBool>,
    converted: Option<tempfile::TempDir>,
}

enum Reply {
    Metadata(Result<tracks::Tracks, String>),
    Captions(String, Result<captions::Captions, String>),
    Audio(u32, Result<tempfile::TempDir, String>),
    Resolved(Result<url::ResolvedStream, String>),
}

struct ResolveOutcome {
    title: Option<String>,
    extra_entries: Vec<url::UrlCandidate>,
}

impl Drop for Deck {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn build_url_player(stream_url: &str, audio_only: bool, headers: &[(String, String)]) -> Player {
    if !headers.is_empty() {
        let mut req = Player::request(stream_url);
        for (name, value) in headers {
            req = req.header(name, value);
        }
        if audio_only {
            req.audio()
        } else {
            req.video()
        }
    } else if audio_only {
        Player::audio(MediaSource::Url(stream_url.to_owned()))
    } else {
        Player::url(stream_url)
    }
}

impl Deck {
    pub fn set_waker(&mut self, waker: Waker) {
        if let Some(p) = &self.player {
            p.set_waker(waker.clone());
        }
        self.waker = waker;
    }

    pub fn new_local(
        path: PathBuf,
        kind: FileKind,
        previous: Option<Preferences>,
        waker: Waker,
    ) -> Self {
        let player = if kind == FileKind::Audio {
            Player::audio(path.clone())
        } else {
            Player::file(path.clone())
        };
        player.set_waker(waker.clone());
        let pref = previous.unwrap_or_default();
        pref.apply(&player);
        player.play();
        let mut deck = Self {
            player: Some(player),
            source: DeckSource::File(path),
            waker,
            panel: pref.panel,
            repeat: pref.repeat,
            fill: pref.fill,
            pref,
            a: None,
            b: None,
            queue: OnceCell::new(),
            tracks: None,
            audio: None,
            captions: Default::default(),
            subtitle: None,
            delay_ms: 0,
            error: None,
            rx: None,
            pending: None,
            resolving: None,
            resolve_error: None,
            cancel: Default::default(),
            converted: None,
            hidden: false,
            last_motion: Instant::now(),
        };
        if deck.panel == Some(Panel::Tracks) {
            deck.probe();
        }
        deck
    }

    pub fn new_url(
        raw_url: String,
        title_hint: Option<String>,
        previous: Option<Preferences>,
        waker: Waker,
    ) -> Self {
        let pref = previous.unwrap_or_default();
        let title = title_hint
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| url::display_title(&raw_url));
        let kind = url::classify(&raw_url);
        let direct = match kind {
            url::UrlKind::DirectVideo => Some(false),
            url::UrlKind::DirectAudio => Some(true),
            _ => None,
        };
        let player = direct.map(|audio_only| {
            let p = build_url_player(&raw_url, audio_only, &[]);
            p.set_waker(waker.clone());
            pref.apply(&p);
            p.play();
            p
        });
        let mut deck = Self {
            player,
            source: DeckSource::Url {
                original: raw_url.clone(),
                stream: raw_url,
                title,
                audio_only: direct.unwrap_or(false),
            },
            waker,
            panel: pref.panel,
            repeat: pref.repeat,
            fill: pref.fill,
            pref,
            a: None,
            b: None,
            queue: OnceCell::new(),
            tracks: None,
            audio: None,
            captions: Default::default(),
            subtitle: None,
            delay_ms: 0,
            error: None,
            rx: None,
            pending: None,
            resolving: None,
            resolve_error: None,
            cancel: Default::default(),
            converted: None,
            hidden: false,
            last_motion: Instant::now(),
        };
        if direct.is_none() {
            deck.start_resolve();
        }
        deck
    }

    pub fn retry(&mut self) {
        let DeckSource::Url { original, .. } = self.source.clone() else {
            return;
        };
        self.resolve_error = None;
        self.error = None;
        self.pref = self.preferences();
        if let Some(old) = self.player.take() {
            old.pause();
        }
        match url::classify(&original) {
            url::UrlKind::DirectVideo => {
                let p = build_url_player(&original, false, &[]);
                p.set_waker(self.waker.clone());
                self.pref.apply(&p);
                p.set_looping(self.repeat == Repeat::One && self.b.is_none());
                p.play();
                self.player = Some(p);
            }
            url::UrlKind::DirectAudio => {
                let p = build_url_player(&original, true, &[]);
                p.set_waker(self.waker.clone());
                self.pref.apply(&p);
                p.set_looping(self.repeat == Repeat::One && self.b.is_none());
                p.play();
                self.player = Some(p);
            }
            _ => self.start_resolve(),
        }
    }

    fn start_resolve(&mut self) {
        let Some(target_url) = self.source.url().map(str::to_owned) else {
            return;
        };
        self.cancel();
        self.cancel = Arc::default();
        let stop = self.cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.rx = Some(rx);
        self.resolving = Some("Resolving stream…");
        self.resolve_error = None;
        let wake = self.waker.clone();
        std::thread::Builder::new()
            .name("media-url-resolve".into())
            .spawn(move || {
                let result = url::resolve(&target_url, &stop);
                if tx.send(Reply::Resolved(result)).is_ok() {
                    wake();
                }
            })
            .ok();
    }

    pub fn preferences(&self) -> Preferences {
        if let Some(p) = &self.player {
            Preferences {
                volume: p.volume(),
                muted: p.muted(),
                rate: p.rate(),
                repeat: self.repeat,
                fill: self.fill,
                panel: self.panel,
            }
        } else {
            Preferences {
                repeat: self.repeat,
                fill: self.fill,
                panel: self.panel,
                ..self.pref
            }
        }
    }

    pub fn queue(&self, s: &AppState) -> &[usize] {
        let b = &s.explorer;
        self.queue.get_or_init(|| {
            (0..b.order.len())
                .filter(|&i| playable(b.entry(i)))
                .collect()
        })
    }

    pub fn cycle_repeat(&mut self) {
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        if let Some(p) = &self.player {
            p.set_looping(self.repeat == Repeat::One && self.b.is_none());
        }
    }

    pub fn mark(&mut self) {
        let Some(p) = &self.player else { return };
        let at = p.time();
        self.error = None;
        match (self.a, self.b) {
            (None, _) => self.a = Some(at),
            (Some(a), None) if at >= a + 0.2 => {
                self.b = Some(at);
                p.set_looping(false);
                p.seek(a);
            }
            (Some(_), None) => {
                self.error = Some("Choose an end at least 0.2 seconds after the start.".into())
            }
            _ => self.clear_marks(),
        }
    }

    pub fn clear_marks(&mut self) {
        self.a = None;
        self.b = None;
        self.error = None;
        if let Some(p) = &self.player {
            p.set_looping(self.repeat == Repeat::One);
        }
    }

    pub fn speed(&self, delta: f32) {
        if let Some(p) = &self.player {
            p.set_rate((p.rate() + delta).clamp(0.25, 3.0));
        }
    }

    pub fn motion(&mut self) {
        self.last_motion = Instant::now();
        self.hidden = false;
    }

    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.rx = None;
        self.pending = None;
        if self.resolving.take().is_some() && self.player.is_none() {
            self.resolve_error = Some("Stream loading cancelled.".into());
        }
    }

    fn start_local(
        &mut self,
        label: &'static str,
        task: impl FnOnce(PathBuf, &AtomicBool) -> Reply + Send + 'static,
    ) {
        let Some(path) = self.source.local_path().cloned() else {
            return;
        };
        self.cancel();
        self.cancel = Arc::default();
        let stop = self.cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.rx = Some(rx);
        self.pending = Some(label);
        self.error = None;
        let wake = self.waker.clone();
        std::thread::spawn(move || {
            if tx.send(task(path, &stop)).is_ok() {
                wake();
            }
        });
    }

    fn probe(&mut self) {
        if self.source.is_local()
            && self.player.as_ref().is_some_and(|p| !p.is_audio())
            && self.tracks.is_none()
            && self.pending.is_none()
        {
            self.start_local("Reading tracks…", |path, stop| {
                Reply::Metadata(tracks::probe(&path, stop))
            });
        }
    }

    pub fn load(&mut self, path: PathBuf) {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.cancel();
        self.cancel = Arc::default();
        let (tx, rx) = mpsc::sync_channel(1);
        self.rx = Some(rx);
        self.pending = Some("Opening subtitles…");
        self.error = None;
        let wake = self.waker.clone();
        std::thread::spawn(move || {
            if tx.send(Reply::Captions(name, captions::load(&path))).is_ok() {
                wake();
            }
        });
    }

    pub fn extract(&mut self, index: u32, name: String) {
        self.start_local("Reading subtitles…", move |path, stop| {
            Reply::Captions(name, tracks::extract(&path, index, stop))
        });
    }

    pub fn clear_subtitles(&mut self) {
        self.captions = Default::default();
        self.subtitle = None;
        self.delay_ms = 0;
    }

    pub fn audio_track(&mut self, index: u32) {
        self.start_local("Preparing audio…", move |path, stop| {
            Reply::Audio(index, tracks::remux(&path, index, stop))
        });
    }

    pub fn switch(&mut self, track: Option<(u32, tempfile::TempDir)>) {
        let Some(local) = self.source.local_path().cloned() else {
            return;
        };
        let path = track.as_ref().map_or_else(
            || local.clone(),
            |(_, dir)| dir.path().join("track.mp4"),
        );
        let new = Player::file(path);
        new.set_waker(self.waker.clone());
        self.preferences().apply(&new);
        new.set_looping(self.repeat == Repeat::One && self.b.is_none());
        if let Some(old) = &self.player {
            let playing = old.is_playing();
            old.pause();
            new.seek(old.time());
            if playing {
                new.play();
            }
        }
        self.player = Some(new);
        self.audio = track.as_ref().map(|(i, _)| *i);
        self.converted = track.map(|(_, dir)| dir);
    }

    fn receive(&mut self) -> (bool, Option<ResolveOutcome>) {
        let Some(rx) = &self.rx else {
            return (false, None);
        };
        let reply = rx.try_recv();
        if matches!(&reply, Err(mpsc::TryRecvError::Empty)) {
            return (false, None);
        }
        self.rx = None;
        self.pending = None;
        let was_resolving = self.resolving.take().is_some();
        let mut resolved_outcome = None;
        match reply {
            Ok(Reply::Metadata(Ok(data))) => self.tracks = Some(data),
            Ok(Reply::Metadata(Err(e))) => {
                self.tracks = Some(Default::default());
                self.error = Some(e);
            }
            Ok(Reply::Captions(name, Ok(cues))) => {
                self.captions = cues;
                self.subtitle = Some(name);
                self.delay_ms = 0;
            }
            Ok(Reply::Audio(i, Ok(temp))) => self.switch(Some((i, temp))),
            Ok(Reply::Audio(_, Err(e)) | Reply::Captions(_, Err(e))) => self.error = Some(e),
            Ok(Reply::Resolved(Ok(resolved))) => {
                if let DeckSource::Url {
                    stream,
                    title,
                    audio_only,
                    ..
                } = &mut self.source
                {
                    *stream = resolved.stream_url.clone();
                    if let Some(new_title) = &resolved.title {
                        *title = new_title.clone();
                    }
                    *audio_only = resolved.audio_only;
                }
                let p = build_url_player(
                    &resolved.stream_url,
                    resolved.audio_only,
                    &resolved.headers,
                );
                p.set_waker(self.waker.clone());
                self.pref.apply(&p);
                p.set_looping(self.repeat == Repeat::One && self.b.is_none());
                p.play();
                self.player = Some(p);
                self.resolve_error = None;
                resolved_outcome = Some(ResolveOutcome {
                    title: resolved.title,
                    extra_entries: resolved.extra_entries,
                });
            }
            Ok(Reply::Resolved(Err(e))) => {
                self.resolve_error = Some(e);
            }
            Err(_) => {
                if was_resolving {
                    self.resolve_error = Some("Stream resolver stopped unexpectedly.".to_owned());
                } else {
                    self.error = Some("Media tool stopped.".to_owned());
                }
            }
        }
        (true, resolved_outcome)
    }
}

fn playable(e: &Entry) -> bool {
    !e.dir && matches!(file_kind(&e.name), FileKind::Video | FileKind::Audio)
}

pub(super) fn advance(s: &mut AppState, forward: bool, manual: bool) {
    let b = &s.explorer;
    let Some(v) = &b.media.viewer else { return };
    let Some(d) = b.media.deck() else { return };
    let repeat = d.repeat;
    let wrap = manual || repeat == Repeat::All;
    match v.source {
        ViewerSource::Local(current_idx) => {
            let len = b.order.len();
            if len == 0 {
                return;
            }
            for offset in 1..=len {
                if !wrap && current_idx + offset >= len {
                    break;
                }
                let index = if forward {
                    (current_idx + offset) % len
                } else {
                    (current_idx + len - offset) % len
                };
                if playable(b.entry(index)) {
                    if index == current_idx {
                        if let Some(p) = &d.player {
                            p.seek(0.);
                            p.play();
                        }
                    } else {
                        open(s, index);
                    }
                    return;
                }
            }
        }
        ViewerSource::Url(current_idx) => {
            let len = b.media.url_queue.len();
            if len == 0 {
                return;
            }
            if len == 1 {
                if wrap && let Some(p) = &d.player {
                    p.seek(0.);
                    p.play();
                }
                return;
            }
            let next = if forward {
                if !wrap && current_idx + 1 >= len {
                    return;
                }
                (current_idx + 1) % len
            } else {
                if !wrap && current_idx == 0 {
                    return;
                }
                (current_idx + len - 1) % len
            };
            open_url_at(s, next);
        }
        ViewerSource::LocalExternal => {
            if wrap && let Some(p) = &d.player {
                p.seek(0.);
                p.play();
            }
        }
    }
}

pub(super) fn poll(s: &mut AppState, tx: &mut Tx) -> bool {
    let m = &mut s.explorer.media;
    let immersive = m.immersive;
    let viewer_source = m.viewer.as_ref().map(|v| v.source);
    let Some(d) = m.deck_mut() else { return false };
    let (mut changed, outcome) = d.receive();
    if let Some(outcome) = outcome {
        if let Some(ViewerSource::Url(idx)) = viewer_source {
            if let Some(new_title) = outcome.title
                && let Some(entry) = m.url_queue.get_mut(idx)
            {
                entry.title = new_title;
            }
            if !outcome.extra_entries.is_empty() {
                for extra in outcome.extra_entries {
                    if !m.url_queue.iter().any(|e| e.url == extra.url)
                        && m.url_queue.len() < 250
                    {
                        let title = extra
                            .title
                            .unwrap_or_else(|| url::display_title(&extra.url));
                        m.url_queue.push(UrlEntry {
                            url: extra.url,
                            title,
                        });
                    }
                }
            }
        }
        m.revision = m.revision.wrapping_add(1);
    }
    let Some(d) = m.deck_mut() else { return changed };
    let Some(p) = d.player.as_ref() else {
        let hide = false;
        changed |= std::mem::replace(&mut d.hidden, hide) != hide;
        return changed;
    };
    let state = p.state();
    let hide = immersive
        && p.is_playing()
        && d.panel.is_none()
        && d.last_motion.elapsed() >= Duration::from_secs(3);
    changed |= std::mem::replace(&mut d.hidden, hide) != hide;
    let at = p.time();
    if p.is_playing() || p.is_seeking() {
        tx.wake_after(Duration::from_millis(
            if d.b.is_some() || d.subtitle.is_some() {
                33
            } else {
                100
            },
        ));
    }
    if let (Some(a), Some(b)) = (d.a, d.b) {
        if !p.is_seeking() && ((p.is_playing() && at >= b) || state == PlayerState::Ended) {
            p.seek(a);
            p.play();
        }
    } else if state == PlayerState::Ended && m.last_player_state != Some(PlayerState::Ended) {
        m.last_player_state = Some(state);
        advance(s, true, false);
        return true;
    }
    let time = (at * 30.) as u64;
    changed |= m.last_player_state.as_ref() != Some(&state);
    m.last_player_state = Some(state);
    std::mem::replace(&mut m.last_time, time) != time || changed
}

pub(super) fn dismiss(s: &mut AppState) -> bool {
    s.explorer
        .media
        .deck_mut()
        .is_some_and(|d| d.panel.take().is_some())
}

pub(super) fn panel(s: &mut AppState, panel: Panel) {
    if let Some(d) = s.explorer.media.deck_mut() {
        d.motion();
        d.panel = (d.panel != Some(panel)).then_some(panel);
        if d.panel == Some(Panel::Tracks) {
            d.probe();
        }
    }
}

pub(super) fn fullscreen(s: &mut AppState, tx: &mut Tx) {
    let m = &mut s.explorer.media;
    m.immersive = !m.immersive;
    if let Some(d) = m.deck_mut() {
        d.motion();
    }
    tx.set_full_screen(m.immersive);
}

pub(super) fn volume(p: &Player, value: f32) {
    p.set_volume(value.clamp(0., 1.));
    p.set_muted(false);
}

pub(super) fn key(s: &mut AppState, event: &KeyEvent) -> bool {
    let Some(d) = s.explorer.media.deck_mut() else {
        return false;
    };
    d.motion();
    if let Some(p) = d.player.clone() {
        match &event.key {
            Key::Text(k) if k == " " || k.eq_ignore_ascii_case("k") => toggle(&p),
            Key::Media(MediaKey::PlayPause) => toggle(&p),
            Key::Media(MediaKey::Play) => p.play(),
            Key::Media(MediaKey::Pause) => p.pause(),
            Key::Media(MediaKey::Stop) => {
                p.pause();
                p.seek(0.);
            }
            Key::Media(MediaKey::Next) => advance(s, true, true),
            Key::Media(MediaKey::Previous) => advance(s, false, true),
            Key::Left => skip(&p, -5.),
            Key::Right => skip(&p, 5.),
            Key::Up => volume(&p, p.volume() + 0.05),
            Key::Down => volume(&p, p.volume() - 0.05),
            Key::Text(k) => match k.to_ascii_lowercase().as_str() {
                "m" => p.set_muted(!p.muted()),
                "j" => skip(&p, -10.),
                "l" => skip(&p, 10.),
                "n" => advance(s, true, true),
                "p" => advance(s, false, true),
                "," => p.step(-1),
                "." => p.step(1),
                "[" => d.speed(-0.25),
                "]" => d.speed(0.25),
                "=" => p.set_rate(1.),
                "r" => d.cycle_repeat(),
                "b" => d.mark(),
                "q" => panel(s, Panel::Queue),
                "v" => panel(s, Panel::Tracks),
                key if key.len() == 1 && key.as_bytes()[0].is_ascii_digit() => {
                    if let Some(end) = p.duration() {
                        p.seek(end * f64::from(key.as_bytes()[0] - b'0') / 10.);
                    }
                }
                _ => return false,
            },
            _ => return false,
        }
        true
    } else {
        match &event.key {
            Key::Text(k) if k.eq_ignore_ascii_case("q") => panel(s, Panel::Queue),
            Key::Text(k) if k.eq_ignore_ascii_case("n") => advance(s, true, true),
            Key::Text(k) if k.eq_ignore_ascii_case("p") => advance(s, false, true),
            Key::Text(k) if k.eq_ignore_ascii_case("r") => d.retry(),
            _ => return false,
        }
        true
    }
}
