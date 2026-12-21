//! A deck lives for one clip. Dropping it disconnects pending replies and cancels conversions.
use super::*;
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

pub(super) struct Deck {
    pub player: Player,
    pub path: PathBuf,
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
    pub hidden: bool,
    pub last_motion: Instant,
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
}

impl Drop for Deck {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Deck {
    pub fn set_waker(&mut self, waker: Waker) {
        self.player.set_waker(waker.clone());
        self.waker = waker;
    }

    pub fn new(path: PathBuf, kind: FileKind, previous: Option<Preferences>, waker: Waker) -> Self {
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
            player,
            path,
            waker,
            panel: pref.panel,
            repeat: pref.repeat,
            fill: pref.fill,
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
    pub fn preferences(&self) -> Preferences {
        Preferences {
            volume: self.player.volume(),
            muted: self.player.muted(),
            rate: self.player.rate(),
            repeat: self.repeat,
            fill: self.fill,
            panel: self.panel,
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
        self.player
            .set_looping(self.repeat == Repeat::One && self.b.is_none());
    }
    pub fn mark(&mut self) {
        let at = self.player.time();
        self.error = None;
        match (self.a, self.b) {
            (None, _) => self.a = Some(at),
            (Some(a), None) if at >= a + 0.2 => {
                self.b = Some(at);
                self.player.set_looping(false);
                self.player.seek(a);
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
        self.player.set_looping(self.repeat == Repeat::One);
    }
    pub fn speed(&self, delta: f32) {
        self.player
            .set_rate((self.player.rate() + delta).clamp(0.25, 3.0));
    }
    pub fn motion(&mut self) {
        self.last_motion = Instant::now();
        self.hidden = false;
    }
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.rx = None;
        self.pending = None;
    }
    fn start(
        &mut self,
        label: &'static str,
        task: impl FnOnce(PathBuf, &AtomicBool) -> Reply + Send + 'static,
    ) {
        self.cancel();
        self.cancel = Arc::default();
        let stop = self.cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.rx = Some(rx);
        self.pending = Some(label);
        self.error = None;
        let path = self.path.clone();
        let wake = self.waker.clone();
        std::thread::spawn(move || {
            if tx.send(task(path, &stop)).is_ok() {
                wake();
            }
        });
    }
    fn probe(&mut self) {
        if !self.player.is_audio() && self.tracks.is_none() && self.pending.is_none() {
            self.start("Reading tracks…", |path, stop| {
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
        self.start("Opening subtitles…", move |_, _| {
            Reply::Captions(name, captions::load(&path))
        });
    }
    pub fn extract(&mut self, index: u32, name: String) {
        self.start("Reading subtitles…", move |path, stop| {
            Reply::Captions(name, tracks::extract(&path, index, stop))
        });
    }
    pub fn clear_subtitles(&mut self) {
        self.captions = Default::default();
        self.subtitle = None;
        self.delay_ms = 0;
    }
    pub fn audio_track(&mut self, index: u32) {
        self.start("Preparing audio…", move |path, stop| {
            Reply::Audio(index, tracks::remux(&path, index, stop))
        });
    }
    pub fn switch(&mut self, track: Option<(u32, tempfile::TempDir)>) {
        let path = track.as_ref().map_or_else(
            || self.path.clone(),
            |(_, dir)| dir.path().join("track.mp4"),
        );
        let new = Player::file(path);
        new.set_waker(self.waker.clone());
        self.preferences().apply(&new);
        new.set_looping(self.repeat == Repeat::One && self.b.is_none());
        let playing = self.player.is_playing();
        self.player.pause();
        new.seek(self.player.time());
        if playing {
            new.play();
        }
        self.player = new;
        self.audio = track.as_ref().map(|(i, _)| *i);
        self.converted = track.map(|(_, dir)| dir);
    }
    fn receive(&mut self) -> bool {
        let Some(rx) = &self.rx else { return false };
        let reply = rx.try_recv();
        if matches!(&reply, Err(mpsc::TryRecvError::Empty)) {
            return false;
        }
        self.rx = None;
        self.pending = None;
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
            Err(_) => self.error = Some("Media tool stopped.".to_owned()),
        }
        true
    }
}

fn playable(e: &Entry) -> bool {
    !e.dir && matches!(file_kind(&e.name), FileKind::Video | FileKind::Audio)
}

pub(super) fn advance(s: &mut AppState, forward: bool, manual: bool) {
    let b = &s.explorer;
    let Some(v) = &b.media.viewer else { return };
    let Some(d) = b.media.deck() else { return };
    let len = b.order.len();
    let wrap = manual || d.repeat == Repeat::All;
    for offset in 1..=len {
        if !wrap && v.index + offset >= len {
            break;
        }
        let index = if forward {
            (v.index + offset) % len
        } else {
            (v.index + len - offset) % len
        };
        if playable(b.entry(index)) {
            if index == v.index {
                d.player.seek(0.);
                d.player.play();
            } else {
                open(s, index);
            }
            return;
        }
    }
}

pub(super) fn poll(s: &mut AppState, tx: &mut Tx) -> bool {
    let m = &mut s.explorer.media;
    let immersive = m.immersive;
    let Some(d) = m.deck_mut() else { return false };
    let mut changed = d.receive();
    let p = &d.player;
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
    let p = &d.player;
    match &event.key {
        Key::Text(k) if k == " " || k.eq_ignore_ascii_case("k") => toggle(p),
        Key::Media(MediaKey::PlayPause) => toggle(p),
        Key::Media(MediaKey::Play) => p.play(),
        Key::Media(MediaKey::Pause) => p.pause(),
        Key::Media(MediaKey::Stop) => {
            p.pause();
            p.seek(0.);
        }
        Key::Media(MediaKey::Next) => advance(s, true, true),
        Key::Media(MediaKey::Previous) => advance(s, false, true),
        Key::Left => skip(p, -5.),
        Key::Right => skip(p, 5.),
        Key::Up => volume(p, p.volume() + 0.05),
        Key::Down => volume(p, p.volume() - 0.05),
        Key::Text(k) => match k.to_ascii_lowercase().as_str() {
            "m" => p.set_muted(!p.muted()),
            "j" => skip(p, -10.),
            "l" => skip(p, 10.),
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
}
