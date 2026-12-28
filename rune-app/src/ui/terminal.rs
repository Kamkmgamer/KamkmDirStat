//! High-end GPU-accelerated integrated terminal window toggled via Ctrl+J (⌘J on macOS).
//!
//! Built on Rune's native row-cached `rune::grid` + `GridRow` primitive, analytic spring
//! transitions (`Transition` + `Spring`), native detachable floating OS windows
//! (`SharedWindowSpec`), zero-rebuild `Live<f32>` caret blinking, smooth sub-pixel scrollback
//! damping, multi-tab local (ConPTY / Unix PTY) and SSH PTY shells, inline search,
//! selection/copy/paste, drag-to-resize, and Docked / Floating / Maximized window modes.

use crate::backend::terminal::{
    self, AbsPos, CellFlags, CursorStyle, MouseMode, SearchMatch, Selection, SessionKind,
    ShellProfile, TermColor, TermRow, TerminalSession,
};
use crate::theme::{self, AppearanceMode, Palette};
use crate::ui::state::{AppState, MachineTab};
use crate::ui::{fs, fs_medium, h_div, icons};
use rune::text::Span;
use rune::tok::Family;
use rune::{
    Anim, Color, ColorScheme, Cursor, Cx, Drag, El, GridRow, Ime, ImePurpose, Key, KeyEvent,
    LineCap, Live, Phase, Shadow, Shape, SharedWindowSpec, Spring, SpringPair, TextEdit,
    TextStyle, Titlebar, Transition, Tx, WakeKey, WheelEvent, WindowHandle, WindowPlacement, col,
    el, grid, row, text, text_input,
};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const HEADER_H: f32 = 40.0;
const PAD_X: f32 = 14.0;
const PAD_TOP: f32 = 8.0;
const PAD_BOTTOM: f32 = 10.0;
const MIN_DOCK_H: f32 = 190.0;
const DEFAULT_DOCK_H: f32 = 340.0;
const MIN_FLOAT_W: f32 = 460.0;
const MIN_FLOAT_H: f32 = 240.0;
const MIN_FONT_SIZE: f32 = 10.0;
const MAX_FONT_SIZE: f32 = 22.0;
const DEFAULT_FONT_SIZE: f32 = 13.0;
const CARET_WAKE_KEY: WakeKey = WakeKey::new(0x5445_524D_0001);
const BLINK_HALF_PERIOD_SECS: f64 = 0.55;
const BLINK_IDLE_STOP_SECS: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    #[default]
    Docked,
    Floating,
    Maximized,
}

impl LayoutMode {
    fn next(self) -> Self {
        match self {
            Self::Docked => Self::Floating,
            Self::Floating => Self::Maximized,
            Self::Maximized => Self::Docked,
        }
    }

    fn next_tooltip(self) -> &'static str {
        match self {
            Self::Docked => "Pop out floating terminal window",
            Self::Floating => "Maximize terminal (Ctrl+Shift+M)",
            Self::Maximized => "Dock terminal to bottom",
        }
    }
}

#[derive(Clone)]
struct CachedRow {
    cols: usize,
    palette_key: u64,
    font_bits: u32,
    sel: Option<(usize, usize)>,
    search_sig: u64,
    built: Rc<GridRow>,
}

struct TerminalTab {
    session: TerminalSession,
    started_at: Instant,
    /// Smoothly damped scroll offset in points above the bottom (0.0 = live bottom).
    scroll_px: f32,
    target_scroll_px: f32,
    selection: Option<Selection>,
    last_bell_seq: u64,
    bell_until: f64,
    /// Keyed by `TermRow::rev` so scrolling and vertical resizing achieve 100% cache hits
    /// with zero Parley re-shaping on unchanged lines.
    row_cache: RefCell<HashMap<u64, CachedRow>>,
    search_matches: Vec<SearchMatch>,
    search_index: usize,
    search_screen_rev: u64,
}

impl TerminalTab {
    fn new(session: TerminalSession) -> Self {
        Self {
            session,
            started_at: Instant::now(),
            scroll_px: 0.0,
            target_scroll_px: 0.0,
            selection: None,
            last_bell_seq: 0,
            bell_until: 0.0,
            row_cache: RefCell::new(HashMap::with_capacity(64)),
            search_matches: Vec::new(),
            search_index: 0,
            search_screen_rev: 0,
        }
    }

    fn max_scroll_px(&self, cell_h: f32) -> f32 {
        let sb = self
            .session
            .core
            .lock()
            .map(|c| c.grid.scrollback_len())
            .unwrap_or(0);
        sb as f32 * cell_h
    }

    fn snap_to_bottom(&mut self) {
        self.scroll_px = 0.0;
        self.target_scroll_px = 0.0;
    }

    fn scroll_by(&mut self, delta_px: f32, cell_h: f32, immediate: bool) {
        let max = self.max_scroll_px(cell_h);
        self.target_scroll_px = (self.target_scroll_px + delta_px).clamp(0.0, max);
        if immediate {
            self.scroll_px = self.target_scroll_px;
        }
    }
}

/// Persistent UI state for the integrated Ctrl+J terminal window.
pub struct TerminalState {
    pub open: bool,
    pub focused: bool,
    pub mode: LayoutMode,
    mode_before_max: LayoutMode,
    pub dock_height: f32,
    /// Floating window rectangle `[x, y, w, h]` in window points (initialized lazily on first float).
    pub float_rect: Option<[f32; 4]>,
    pub font_size: f32,
    pub shell_menu_open: bool,
    pub search_open: bool,
    pub search_edit: TextEdit,
    search_query_last: String,
    pub ime_preedit: String,
    pub error_banner: Option<String>,
    tabs: Vec<TerminalTab>,
    active: usize,
    shells: Vec<ShellProfile>,
    /// True while dragging resize/move handles so layout tracks pointer 1:1 without spring lag.
    dragging_frame: bool,
    /// Monotonic id bumped when a resize/move drag starts, used to memo-freeze the background workspace.
    drag_seq: u64,
    /// Cached monospace cell metrics `(font_size, font_epoch, cell_w, cell_h)`.
    metrics: StdCell<(u32, u64, f32, f32)>,
    /// Last measured terminal viewport size `(width, height)` and computed `(cols, rows)`.
    last_grid_size: StdCell<(u16, u16)>,
    last_window: StdCell<(f32, f32)>,
    /// Clock timestamp of last frame and last input/output (keeps cursor crisp while typing).
    clock: f64,
    last_activity_clock: f64,
    /// Live opacity channel for caret blink — repaints opacity only with zero view rebuilds or Taffy layout.
    caret_opacity: Live<f32>,
    /// Native secondary OS window handle while popped out in Floating mode.
    float_window: Option<WindowHandle>,
    float_window_key: Option<String>,
    float_window_seq: u64,
    /// Saved desktop placement (monitor, position, size, maximized) for the popped-out floating window.
    float_placement: Option<WindowPlacement>,
    /// OS focus state of the primary and floating windows so unfocused windows never schedule blink wakes.
    main_window_focused: bool,
    float_window_focused: bool,
    /// Cached `(theme_id, mode, system_dark, active_tab_id)` so `theme_rgb` updates only on real changes.
    last_theme_sync: Option<(String, AppearanceMode, bool, u64)>,
}

impl Default for TerminalState {
    fn default() -> Self {
        Self {
            open: false,
            focused: false,
            mode: LayoutMode::Docked,
            mode_before_max: LayoutMode::Docked,
            dock_height: DEFAULT_DOCK_H,
            float_rect: None,
            font_size: DEFAULT_FONT_SIZE,
            shell_menu_open: false,
            search_open: false,
            search_edit: TextEdit::default(),
            search_query_last: String::new(),
            ime_preedit: String::new(),
            error_banner: None,
            tabs: Vec::new(),
            active: 0,
            shells: Vec::new(),
            dragging_frame: false,
            drag_seq: 0,
            metrics: StdCell::new((0, 0, 7.8, 18.0)),
            last_grid_size: StdCell::new((100, 18)),
            last_window: StdCell::new((1320.0, 850.0)),
            clock: 0.0,
            last_activity_clock: 0.0,
            caret_opacity: Live::new(1.0),
            float_window: None,
            float_window_key: None,
            float_window_seq: 0,
            float_placement: None,
            main_window_focused: true,
            float_window_focused: false,
            last_theme_sync: None,
        }
    }
}

impl TerminalState {
    #[cfg(test)]
    pub fn active_tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// True while the terminal is hosted in its own movable native OS window outside the main window.
    pub fn is_popped_out(&self) -> bool {
        self.float_window.is_some()
    }

    /// True when the terminal is maximized inside the main window, covering the workspace underneath.
    pub fn covers_workspace(&self) -> bool {
        self.open && !self.is_popped_out() && self.mode == LayoutMode::Maximized
    }

    /// True while the user is actively dragging a terminal resize or floating-move handle.
    pub fn is_dragging(&self) -> bool {
        self.dragging_frame
    }

    pub fn drag_seq(&self) -> u64 {
        self.drag_seq
    }

    fn active_tab(&self) -> Option<&TerminalTab> {
        self.tabs.get(self.active)
    }

    fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        self.tabs.get_mut(self.active)
    }

    fn ensure_shells(&mut self) {
        if self.shells.is_empty() {
            self.shells = terminal::available_shells();
        }
    }

    fn cell_metrics(&self) -> (f32, f32) {
        let size_bits = self.font_size.to_bits();
        let epoch = rune::text::font_epoch();
        let (cached_bits, cached_epoch, cw, ch) = self.metrics.get();
        if cached_bits == size_bits && cached_epoch == epoch && cw > 1.0 && ch > 1.0 {
            return (cw, ch);
        }
        let cell_h = (self.font_size * 1.42).round().max(13.0);
        let style = mono_style(self.font_size, cell_h);
        let measured = rune::text::measure("MMMMMMMMMM", &[], style, None).0 / 10.0;
        let cell_w = if measured.is_finite() && measured >= 4.0 {
            // Keep subpixel accuracy to 1/16 pt so 120 columns align tightly with Parley glyphs.
            (measured * 16.0).round() / 16.0
        } else {
            (self.font_size * 0.6).max(6.0)
        };
        self.metrics.set((size_bits, epoch, cell_w, cell_h));
        (cell_w, cell_h)
    }

    /// Terminates every running shell cleanly and closes any popped-out floating window (on app quit).
    pub fn shutdown(&mut self) {
        if let Some(handle) = self.float_window.take() {
            handle.close();
        }
        self.float_window_key = None;
        self.float_window_focused = false;
        for tab in &self.tabs {
            tab.session.close();
        }
        self.tabs.clear();
        self.active = 0;
        self.open = false;
        self.focused = false;
    }
}

fn mono_style(font_size: f32, cell_h: f32) -> TextStyle {
    TextStyle::new(font_size, 400.0)
        .family(Family::SystemMono)
        .lh(cell_h)
}

fn make_wake(s: &AppState) -> Option<Arc<dyn Fn() + Send + Sync>> {
    let handle = s.handle.clone()?;
    Some(Arc::new(move || handle.wake()))
}

fn theme_rgb(p: Palette) -> ((u8, u8, u8), (u8, u8, u8)) {
    let to_u8 = |c: Color| {
        let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        (ch(c.r), ch(c.g), ch(c.b))
    };
    let bg = terminal_surface_color(p);
    (to_u8(p.text), to_u8(bg))
}

fn terminal_surface_color(p: Palette) -> Color {
    if p.dark {
        // Rich, slightly deeper dark terminal canvas harmonized with the active OKLCH theme.
        p.canvas.mix(Color::BLACK, 0.28)
    } else {
        // Crisp light terminal surface cleanly separated from the workspace.
        p.surface.mix(p.canvas, 0.35)
    }
}

fn terminal_header_color(p: Palette) -> Color {
    if p.dark {
        p.chrome.mix(p.canvas, 0.35)
    } else {
        p.chrome.mix(p.surface, 0.45)
    }
}

/// Curated 16-color ANSI palette harmonized with dark and light KamkmDirStat themes.
fn ansi_palette(p: Palette) -> [Color; 16] {
    if p.dark {
        [
            theme::hex_color("#21252e"), // 0 black
            theme::hex_color("#f07178"), // 1 red
            theme::hex_color("#98d17c"), // 2 green
            theme::hex_color("#ecc48d"), // 3 yellow
            theme::hex_color("#70b5ff"), // 4 blue
            theme::hex_color("#c792ea"), // 5 magenta
            theme::hex_color("#67d4dc"), // 6 cyan
            p.text.mix(p.text_muted, 0.12), // 7 white
            p.text_muted.mix(p.canvas, 0.18), // 8 bright black
            theme::hex_color("#ff8b94"), // 9 bright red
            theme::hex_color("#b5e898"), // 10 bright green
            theme::hex_color("#ffe0a6"), // 11 bright yellow
            p.accent_text.mix(theme::hex_color("#93c5fd"), 0.45), // 12 bright blue
            theme::hex_color("#ddb6ff"), // 13 bright magenta
            theme::hex_color("#89e8f0"), // 14 bright cyan
            theme::hex_color("#f8fafc"), // 15 bright white
        ]
    } else {
        [
            theme::hex_color("#1f2430"), // 0 black
            theme::hex_color("#c93842"), // 1 red
            theme::hex_color("#247a3f"), // 2 green
            theme::hex_color("#9c6500"), // 3 yellow
            theme::hex_color("#1f64c8"), // 4 blue
            theme::hex_color("#8a3ab9"), // 5 magenta
            theme::hex_color("#0e7b86"), // 6 cyan
            theme::hex_color("#5c6573"), // 7 white
            theme::hex_color("#6d7685"), // 8 bright black
            theme::hex_color("#e04752"), // 9 bright red
            theme::hex_color("#2e944e"), // 10 bright green
            theme::hex_color("#b57600"), // 11 bright yellow
            p.accent_text,               // 12 bright blue
            theme::hex_color("#a14ed4"), // 13 bright magenta
            theme::hex_color("#1393a0"), // 14 bright cyan
            theme::hex_color("#11161f"), // 15 bright white
        ]
    }
}

fn rgb_to_color(r: u8, g: u8, b: u8) -> Color {
    Color {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    }
}

fn resolve_color(c: TermColor, ansi: &[Color; 16], default: Color, bright_bold: bool) -> Color {
    match c {
        TermColor::Default => default,
        TermColor::Indexed(i) => {
            let idx = if bright_bold && i < 8 { i + 8 } else { i };
            if idx < 16 {
                ansi[idx as usize]
            } else {
                let (r, g, b) = terminal::vt::xterm_256_rgb(idx);
                rgb_to_color(r, g, b)
            }
        }
        TermColor::Rgb(r, g, b) => rgb_to_color(r, g, b),
    }
}

/// Resolves the best starting local directory from the user's current KamkmDirStat workspace.
fn workspace_local_dir(s: &AppState) -> Option<PathBuf> {
    if let Some(dir) = super::explorer::current_local_dir(s)
        && dir.is_dir()
    {
        return Some(dir);
    }
    let folder = s.local_folder_edit.text.trim();
    if !folder.is_empty() {
        let p = PathBuf::from(folder);
        if p.is_dir() {
            return Some(p);
        }
    }
    dirs::home_dir().or_else(|| std::env::current_dir().ok())
}

fn initial_grid_dims(s: &AppState) -> (u16, u16) {
    let (w, h) = s.terminal.last_window.get();
    let (cw, ch) = s.terminal.cell_metrics();
    let (_, _, box_w, box_h) = terminal_rect(&s.terminal, (w, h));
    let inner_w = (box_w - PAD_X * 2.0 - 10.0).max(cw * 20.0);
    let inner_h = (box_h - HEADER_H - PAD_TOP - PAD_BOTTOM).max(ch * 4.0);
    let cols = (inner_w / cw).floor().clamp(20.0, 400.0) as u16;
    let rows = (inner_h / ch).floor().clamp(4.0, 140.0) as u16;
    (cols, rows)
}

/// Computes `[left, top, width, height]` of the terminal window inside the app window.
fn terminal_rect(t: &TerminalState, (win_w, win_h): (f32, f32)) -> (f32, f32, f32, f32) {
    let win_w = win_w.max(320.0);
    let win_h = win_h.max(260.0);
    match t.mode {
        LayoutMode::Docked => {
            let margin_x = if win_w >= 860.0 { 10.0 } else { 0.0 };
            let margin_b = if win_w >= 860.0 { 10.0 } else { 0.0 };
            let max_h = (win_h - 62.0).max(MIN_DOCK_H);
            let h = t.dock_height.clamp(MIN_DOCK_H.min(max_h), max_h);
            let w = (win_w - margin_x * 2.0).max(260.0);
            let top = (win_h - h - margin_b).max(48.0);
            (margin_x, top, w, h)
        }
        LayoutMode::Floating => {
            let default_w = (win_w * 0.74).clamp(MIN_FLOAT_W.min(win_w - 24.0), 960.0);
            let default_h = (win_h * 0.58).clamp(MIN_FLOAT_H.min(win_h - 72.0), 560.0);
            let default_x = ((win_w - default_w) * 0.5).max(12.0);
            let default_y = ((win_h - default_h) * 0.5 + 16.0).clamp(52.0, (win_h - default_h - 12.0).max(52.0));
            let [x, y, w, h] = t.float_rect.unwrap_or([default_x, default_y, default_w, default_h]);
            let max_w = (win_w - 24.0).max(280.0);
            let max_h = (win_h - 64.0).max(200.0);
            let w = w.clamp(MIN_FLOAT_W.min(max_w), max_w);
            let h = h.clamp(MIN_FLOAT_H.min(max_h), max_h);
            let x = x.clamp(12.0, (win_w - w - 12.0).max(12.0));
            let y = y.clamp(50.0, (win_h - h - 12.0).max(50.0));
            (x, y, w, h)
        }
        LayoutMode::Maximized => {
            let margin = 10.0;
            let top = 50.0;
            let w = (win_w - margin * 2.0).max(280.0);
            let h = (win_h - top - margin).max(200.0);
            (margin, top, w, h)
        }
    }
}

/// Tracks OS focus transitions of the primary window so an unfocused window does zero blink wakes.
pub fn on_main_focus(s: &mut AppState, focused: bool) {
    s.terminal.main_window_focused = focused;
    if !focused {
        s.terminal.dragging_frame = false;
        if !s.terminal.is_popped_out() {
            s.terminal.caret_opacity.set(1.0);
        }
    }
}

/// True when running inside a real native desktop window host (not a `--snap` or unit-test `Runtime`).
fn can_pop_out_window(s: &AppState) -> bool {
    s.handle.is_some() && !rune::is_headless()
}

fn open_float_window(s: &mut AppState, tx: &mut Tx) {
    s.terminal.dragging_frame = false;
    if !can_pop_out_window(s) {
        return;
    }
    if let Some(handle) = &s.terminal.float_window {
        handle.open();
        handle.focus();
        s.terminal.float_window_focused = true;
        s.terminal.focused = true;
        return;
    }
    s.terminal.float_window_seq = s.terminal.float_window_seq.wrapping_add(1);
    let key = format!("terminal-float-{}", s.terminal.float_window_seq);
    let mut spec = SharedWindowSpec::new(
        key.clone(),
        "Terminal — KamkmDirStat",
        (920.0, 560.0),
        float_window_view,
    )
    .min_size((MIN_FLOAT_W, MIN_FLOAT_H))
    .titlebar(Titlebar::new(HEADER_H).controls(false))
    .color_scheme(ColorScheme::System)
    .poll(float_poll)
    .on_key_capture(float_key_capture)
    .on_ime(on_ime)
    .on_focus(float_focus)
    .on_placement(float_placement)
    .on_close(float_closed);

    if let Some(placement) = s.terminal.float_placement.clone() {
        spec = spec.window_placement(placement);
    } else {
        spec = spec.centered();
    }
    let handle = tx.open_shared_window(spec);
    s.terminal.float_window = Some(handle);
    s.terminal.float_window_key = Some(key);
    s.terminal.float_window_focused = true;
    s.terminal.focused = true;
}

fn close_float_window(s: &mut AppState, tx: &mut Tx) {
    let key = s.terminal.float_window_key.take();
    let handle = s.terminal.float_window.take();
    s.terminal.float_window_focused = false;
    if let Some(k) = key.as_deref()
        && tx.window_key() == Some(k)
    {
        tx.close_window();
    } else if let Some(h) = handle {
        h.close();
    }
}

fn dock_from_float(s: &mut AppState, tx: &mut Tx) {
    s.terminal.mode = LayoutMode::Docked;
    s.terminal.open = true;
    s.terminal.focused = true;
    s.terminal.dragging_frame = false;
    s.terminal.shell_menu_open = false;
    s.terminal.last_activity_clock = s.terminal.clock;
    s.terminal.caret_opacity.snap(1.0);
    close_float_window(s, tx);
    tx.focus_window("main");
    tx.animated();
}

fn float_focus(s: &mut AppState, focused: bool, tx: &mut Tx) {
    s.terminal.float_window_focused = focused;
    s.terminal.focused = focused;
    if focused {
        s.terminal.last_activity_clock = s.terminal.clock;
        s.terminal.caret_opacity.snap(1.0);
    } else {
        s.terminal.shell_menu_open = false;
        s.terminal.caret_opacity.set(1.0);
        tx.cancel_wake(CARET_WAKE_KEY);
    }
    tx.local_only();
}

fn float_placement(s: &mut AppState, placement: WindowPlacement, _tx: &mut Tx) -> bool {
    s.terminal.float_placement = Some(placement);
    false
}

fn float_closed(s: &mut AppState, tx: &mut Tx) {
    // Only hide the terminal when closed directly by the OS (Alt+F4 / close button);
    // programmatic Dock/Hide transitions already cleared `float_window`.
    if s.terminal.float_window_key.as_deref() == tx.window_key()
        && s.terminal.float_window.is_some()
    {
        s.terminal.float_window = None;
        s.terminal.float_window_key = None;
        s.terminal.float_window_focused = false;
        s.terminal.open = false;
        s.terminal.focused = false;
        s.terminal.shell_menu_open = false;
        s.terminal.search_open = false;
        s.terminal.ime_preedit.clear();
        s.terminal.caret_opacity.set(1.0);
    }
}

fn float_key_capture(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if super::commands::is_terminal_toggle(s, ev) {
        close(s, tx);
        return true;
    }
    s.terminal.focused = true;
    let was_open = s.terminal.open;
    let was_mode = s.terminal.mode;
    let was_popped = s.terminal.is_popped_out();
    let used = capture_key(s, ev, tx).unwrap_or(false);
    if used
        && s.terminal.open == was_open
        && s.terminal.mode == was_mode
        && s.terminal.is_popped_out() == was_popped
    {
        tx.local_only();
    }
    used
}

fn float_poll(s: &mut AppState, t: f64, tx: &mut Tx) -> bool {
    let was_open = s.terminal.open;
    let was_mode = s.terminal.mode;
    let was_popped = s.terminal.is_popped_out();
    let changed = poll_inner(s, t, tx, true);
    if changed
        && s.terminal.open == was_open
        && s.terminal.mode == was_mode
        && s.terminal.is_popped_out() == was_popped
    {
        tx.local_only();
    }
    changed
}

/// Toggles the Ctrl+J terminal window smoothly (spawning a shell on first open, keeping shells alive on close).
pub fn toggle(s: &mut AppState, tx: &mut Tx) {
    if s.terminal.open {
        close(s, tx);
    } else {
        open(s, tx);
    }
}

/// Opens and focuses the terminal window (with a smooth spring entrance, or reopening the popped-out OS window).
pub fn open(s: &mut AppState, tx: &mut Tx) {
    s.terminal.ensure_shells();
    s.terminal.open = true;
    s.terminal.focused = true;
    s.terminal.shell_menu_open = false;
    s.terminal.last_activity_clock = s.terminal.clock;
    s.terminal.caret_opacity.snap(1.0);
    if s.terminal.tabs.is_empty() {
        spawn_default_tab(s);
    }
    tx.blur();
    if s.terminal.mode == LayoutMode::Floating && can_pop_out_window(s) {
        open_float_window(s, tx);
    } else {
        tx.animated();
    }
}

/// Hides the terminal window smoothly while keeping active shell processes running in the background.
pub fn close(s: &mut AppState, tx: &mut Tx) {
    s.terminal.open = false;
    s.terminal.focused = false;
    s.terminal.dragging_frame = false;
    s.terminal.shell_menu_open = false;
    s.terminal.search_open = false;
    s.terminal.ime_preedit.clear();
    s.terminal.caret_opacity.set(1.0);
    tx.cancel_wake(CARET_WAKE_KEY);
    if s.terminal.is_popped_out() {
        close_float_window(s, tx);
    } else {
        tx.animated();
    }
}

/// Opens the terminal in headless demo mode (for the `"terminal"` snapshot scene and visual verification).
pub fn demo(s: &mut AppState) {
    s.terminal.ensure_shells();
    s.terminal.tabs.clear();
    s.terminal.tabs.push(TerminalTab::new(TerminalSession::demo(110, 16)));
    s.terminal.active = 0;
    s.terminal.open = true;
    s.terminal.focused = true;
    s.terminal.mode = LayoutMode::Docked;
    s.terminal.dock_height = 350.0;
    s.terminal.caret_opacity.snap(1.0);
}

/// Opens a new tab for the current machine context (SSH shell when on connected Remote tab, else local default shell).
pub fn spawn_default_tab(s: &mut AppState) {
    if s.machine_tab == MachineTab::Remote && s.server.connected {
        if spawn_ssh_tab(s) {
            return;
        }
    }
    s.terminal.ensure_shells();
    let profile = s
        .terminal
        .shells
        .first()
        .cloned()
        .unwrap_or_else(terminal::default_shell);
    spawn_local_tab(s, &profile);
}

fn spawn_local_tab(s: &mut AppState, profile: &ShellProfile) {
    let (cols, rows) = initial_grid_dims(s);
    let cwd = workspace_local_dir(s);
    let p = s.palette(s.last_system_dark.get());
    let rgb = theme_rgb(p);
    let wake = make_wake(s);

    // Avoid spawning real OS shells in headless unit tests (which have no native AppHandle).
    let session = if (cfg!(test) && s.handle.is_none()) || rune::is_headless() {
        Ok(TerminalSession::demo(cols, rows))
    } else {
        TerminalSession::spawn_local(profile, cwd.as_deref(), cols, rows, rgb, wake)
    };

    match session {
        Ok(sess) => {
            s.terminal.error_banner = None;
            s.terminal.tabs.push(TerminalTab::new(sess));
            s.terminal.active = s.terminal.tabs.len() - 1;
            s.terminal.focused = true;
            s.terminal.shell_menu_open = false;
            s.terminal.last_activity_clock = s.terminal.clock;
        }
        Err(err) => {
            s.terminal.error_banner = Some(err);
        }
    }
}

fn spawn_ssh_tab(s: &mut AppState) -> bool {
    let Some(ssh_session) = s.server.machine.as_ref().and_then(|m| m.session()) else {
        return false;
    };
    let label = if s.server.who.is_empty() {
        ssh_session.hostname().to_string()
    } else {
        s.server.who.clone()
    };
    let initial_dir = super::explorer::current_remote_dir(s);
    let (cols, rows) = initial_grid_dims(s);
    let p = s.palette(s.last_system_dark.get());
    let rgb = theme_rgb(p);
    let wake = make_wake(s);
    match TerminalSession::spawn_ssh(
        &ssh_session,
        label,
        initial_dir.as_deref(),
        cols,
        rows,
        rgb,
        wake,
    ) {
        Ok(sess) => {
            s.terminal.error_banner = None;
            s.terminal.tabs.push(TerminalTab::new(sess));
            s.terminal.active = s.terminal.tabs.len() - 1;
            s.terminal.focused = true;
            s.terminal.shell_menu_open = false;
            s.terminal.last_activity_clock = s.terminal.clock;
            true
        }
        Err(err) => {
            s.terminal.error_banner = Some(err);
            false
        }
    }
}

fn close_tab(s: &mut AppState, idx: usize, tx: &mut Tx) {
    if idx >= s.terminal.tabs.len() {
        return;
    }
    let removed = s.terminal.tabs.remove(idx);
    removed.session.close();
    if s.terminal.tabs.is_empty() {
        s.terminal.active = 0;
        close(s, tx);
    } else {
        if s.terminal.active >= s.terminal.tabs.len() {
            s.terminal.active = s.terminal.tabs.len() - 1;
        }
        s.terminal.focused = true;
    }
}

fn restart_active_tab(s: &mut AppState) {
    let Some(idx) = (s.terminal.active < s.terminal.tabs.len()).then_some(s.terminal.active) else {
        spawn_default_tab(s);
        return;
    };
    let kind = s.terminal.tabs[idx].session.kind.clone();
    let cwd = s.terminal.tabs[idx].session.cwd();
    let (cols, rows) = initial_grid_dims(s);
    let p = s.palette(s.last_system_dark.get());
    let rgb = theme_rgb(p);
    let wake = make_wake(s);

    let replacement = match kind {
        SessionKind::Ssh { target } => s
            .server
            .machine
            .as_ref()
            .and_then(|m| m.session())
            .ok_or_else(|| "SSH server is no longer connected.".to_string())
            .and_then(|sess| {
                TerminalSession::spawn_ssh(&sess, target, cwd.as_deref(), cols, rows, rgb, wake)
            }),
        SessionKind::Local { shell_id, .. } => {
            s.terminal.ensure_shells();
            let profile = s
                .terminal
                .shells
                .iter()
                .find(|sh| sh.id == shell_id)
                .or_else(|| s.terminal.shells.first())
                .cloned()
                .unwrap_or_else(terminal::default_shell);
            let dir = cwd.as_deref().map(Path::new).filter(|p| p.is_dir());
            TerminalSession::spawn_local(&profile, dir, cols, rows, rgb, wake)
        }
        SessionKind::Demo => Ok(TerminalSession::demo(cols, rows)),
    };

    match replacement {
        Ok(sess) => {
            let old = std::mem::replace(&mut s.terminal.tabs[idx], TerminalTab::new(sess));
            old.session.close();
            s.terminal.error_banner = None;
            s.terminal.focused = true;
            s.terminal.last_activity_clock = s.terminal.clock;
        }
        Err(err) => {
            s.terminal.error_banner = Some(err);
        }
    }
}

fn toggle_maximize(s: &mut AppState, tx: &mut Tx) {
    s.terminal.dragging_frame = false;
    if s.terminal.is_popped_out() {
        tx.toggle_maximized();
        tx.local_only();
        return;
    }
    if s.terminal.mode == LayoutMode::Maximized {
        s.terminal.mode = s.terminal.mode_before_max;
        if s.terminal.mode == LayoutMode::Floating && can_pop_out_window(s) {
            open_float_window(s, tx);
            return;
        }
    } else {
        s.terminal.mode_before_max = s.terminal.mode;
        s.terminal.mode = LayoutMode::Maximized;
    }
    tx.animated();
}

fn cycle_mode(s: &mut AppState, tx: &mut Tx) {
    s.terminal.dragging_frame = false;
    if s.terminal.is_popped_out() {
        dock_from_float(s, tx);
        return;
    }
    let next = s.terminal.mode.next();
    if next == LayoutMode::Maximized {
        s.terminal.mode_before_max = s.terminal.mode;
    }
    s.terminal.mode = next;
    if next == LayoutMode::Floating && can_pop_out_window(s) {
        open_float_window(s, tx);
    } else {
        tx.animated();
    }
}

fn zoom_font(s: &mut AppState, delta: f32) {
    let next = if delta == 0.0 {
        DEFAULT_FONT_SIZE
    } else {
        (s.terminal.font_size + delta).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    };
    if (next - s.terminal.font_size).abs() > 0.01 {
        s.terminal.font_size = next;
        for tab in &mut s.terminal.tabs {
            tab.row_cache.borrow_mut().clear();
        }
    }
}

fn refresh_search_matches(s: &mut AppState, jump_latest: bool) {
    let query = s.terminal.search_edit.text.clone();
    s.terminal.search_query_last = query.clone();
    let cell_h = s.terminal.cell_metrics().1;
    let Some(tab) = s.terminal.active_tab_mut() else {
        return;
    };
    let scroll_target = if let Ok(core) = tab.session.core.lock() {
        tab.search_matches = core.grid.search(&query);
        tab.search_screen_rev = core.grid.screen_rev();
        if tab.search_matches.is_empty() {
            tab.search_index = 0;
            None
        } else if jump_latest {
            tab.search_index = tab.search_matches.len() - 1;
            compute_match_scroll(
                tab.search_matches[tab.search_index],
                tab.target_scroll_px,
                &core.grid,
                cell_h,
            )
        } else {
            tab.search_index = tab.search_index.min(tab.search_matches.len() - 1);
            None
        }
    } else {
        None
    };
    if let Some(target) = scroll_target {
        tab.target_scroll_px = target;
    }
}

fn step_search(s: &mut AppState, forward: bool) {
    let cell_h = s.terminal.cell_metrics().1;
    let Some(tab) = s.terminal.active_tab_mut() else {
        return;
    };
    let n = tab.search_matches.len();
    if n == 0 {
        return;
    }
    tab.search_index = if forward {
        (tab.search_index + 1) % n
    } else {
        (tab.search_index + n - 1) % n
    };
    let matched = tab.search_matches[tab.search_index];
    let scroll_target = tab
        .session
        .core
        .lock()
        .ok()
        .and_then(|core| compute_match_scroll(matched, tab.target_scroll_px, &core.grid, cell_h));
    if let Some(target) = scroll_target {
        tab.target_scroll_px = target;
    }
}

fn compute_match_scroll(
    m: SearchMatch,
    cur_target_px: f32,
    grid: &terminal::TerminalGrid,
    cell_h: f32,
) -> Option<f32> {
    let total = grid.total_lines();
    let rows = grid.rows();
    if total <= rows {
        return Some(0.0);
    }
    let bottom_top = total - rows;
    let cur_top = bottom_top.saturating_sub((cur_target_px / cell_h).round() as usize);
    if m.abs_row >= cur_top && m.abs_row < cur_top + rows {
        return None;
    }
    let desired_top = m.abs_row.saturating_sub(rows / 3).min(bottom_top);
    let lines_up = bottom_top.saturating_sub(desired_top);
    Some((lines_up as f32 * cell_h).clamp(0.0, grid.scrollback_len() as f32 * cell_h))
}

fn copy_selection(s: &mut AppState, tx: &mut Tx) -> bool {
    let Some(tab) = s.terminal.active_tab() else {
        return false;
    };
    let Some(sel) = tab.selection.filter(|sel| !sel.is_empty()) else {
        return false;
    };
    let text = tab
        .session
        .core
        .lock()
        .map(|c| c.grid.selected_text(sel))
        .unwrap_or_default();
    if text.is_empty() {
        return false;
    }
    tx.copy(text);
    true
}

fn paste_clipboard(tx: &mut Tx) {
    tx.read_clipboard(|s: &mut AppState, content, _| {
        let txt = content.text();
        if txt.is_empty() {
            return;
        }
        if let Some(tab) = s.terminal.active_tab_mut() {
            tab.snap_to_bottom();
            tab.selection = None;
            tab.session.paste_text(txt);
            s.terminal.last_activity_clock = s.terminal.clock;
        }
    });
}

/// Handles IME preedit/commit when the terminal is open and focused in the active host window.
pub fn on_ime(s: &mut AppState, ime: &Ime, tx: &mut Tx) -> bool {
    if !s.terminal.open || !s.terminal.focused || s.terminal.search_open {
        return false;
    }
    let in_float = s.terminal.is_popped_out()
        && s.terminal.float_window_key.as_deref() == tx.window_key();
    if s.terminal.is_popped_out() && !in_float {
        return false;
    }
    let used = match ime {
        Ime::Preedit(text, _, _) => {
            s.terminal.ime_preedit = text.clone();
            true
        }
        Ime::Commit(text) => {
            s.terminal.ime_preedit.clear();
            if !text.is_empty()
                && let Some(tab) = s.terminal.active_tab_mut()
            {
                tab.snap_to_bottom();
                tab.selection = None;
                tab.session.write_bytes(text.as_bytes());
                s.terminal.last_activity_clock = s.terminal.clock;
                s.terminal.caret_opacity.snap(1.0);
            }
            true
        }
        Ime::Disabled => {
            s.terminal.ime_preedit.clear();
            false
        }
        _ => false,
    };
    if used && in_float {
        tx.local_only();
    }
    used
}

/// Captures keyboard input while the terminal is open & focused (returns `Some(used)` when handled).
pub fn capture_key(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> Option<bool> {
    if !s.terminal.open || !s.terminal.focused {
        return None;
    }

    // If the inline find bar is open, let it handle Escape / Enter and normal typing.
    if s.terminal.search_open {
        match ev.key {
            Key::Escape => {
                s.terminal.search_open = false;
                tx.blur();
                return Some(true);
            }
            Key::Enter => {
                refresh_search_matches(s, false);
                step_search(s, !ev.mods.shift);
                return Some(true);
            }
            _ => {
                if ev.is_command('f') && ev.mods.shift {
                    s.terminal.search_open = false;
                    tx.blur();
                    return Some(true);
                }
                return Some(false);
            }
        }
    }

    let m = ev.mods;
    let is_mac = cfg!(target_os = "macos");

    // Escape closes the shell picker dropdown if open; otherwise forwards ESC to the running shell.
    if ev.key == Key::Escape && s.terminal.shell_menu_open {
        s.terminal.shell_menu_open = false;
        return Some(true);
    }

    // Terminal chrome shortcuts
    if m.cmd && m.shift && !m.alt {
        if ev.is_command('t') {
            spawn_default_tab(s);
            return Some(true);
        }
        if ev.is_command('w') {
            let idx = s.terminal.active;
            close_tab(s, idx, tx);
            return Some(true);
        }
        if ev.is_command('f') {
            s.terminal.search_open = true;
            refresh_search_matches(s, true);
            tx.focus_when_shown("term-search-input", true);
            return Some(true);
        }
        if ev.is_command('k') {
            if let Some(tab) = s.terminal.active_tab_mut() {
                tab.session.clear();
                tab.snap_to_bottom();
                tab.selection = None;
            }
            return Some(true);
        }
        if ev.is_command('m') {
            toggle_maximize(s, tx);
            return Some(true);
        }
        if ev.is_command('c') {
            let _ = copy_selection(s, tx);
            return Some(true);
        }
        if ev.is_command('v') {
            paste_clipboard(tx);
            return Some(true);
        }
    }

    // Tab switching: Ctrl+Tab / Ctrl+Shift+Tab
    if ev.key == Key::Tab && m.ctrl && !m.alt && s.terminal.tabs.len() > 1 {
        let n = s.terminal.tabs.len();
        s.terminal.active = if m.shift {
            (s.terminal.active + n - 1) % n
        } else {
            (s.terminal.active + 1) % n
        };
        s.terminal.last_activity_clock = s.terminal.clock;
        return Some(true);
    }

    // Font zoom: Ctrl+= / Ctrl+- / Ctrl+0 (⌘ on macOS)
    if m.cmd && !m.alt && !m.shift {
        if ev.is_command('=') || ev.is_command('+') {
            zoom_font(s, 1.0);
            return Some(true);
        }
        if ev.is_command('-') {
            zoom_font(s, -1.0);
            return Some(true);
        }
        if ev.is_command('0') {
            zoom_font(s, 0.0);
            return Some(true);
        }
    }

    // Smart Copy / Paste
    if ev.is_command('c') && !m.alt && !m.shift {
        if is_mac || copy_selection(s, tx) {
            if let Some(tab) = s.terminal.active_tab_mut() {
                tab.selection = None;
            }
            return Some(true);
        }
        // No selection on Windows/Linux: fall through to send SIGINT (0x03) to the shell!
    }
    if (ev.is_command('v') && !m.alt && !m.shift)
        || (ev.key == Key::Insert && m.shift && !m.ctrl && !m.alt && !m.cmd)
    {
        paste_clipboard(tx);
        return Some(true);
    }

    // Shift+PageUp / Shift+PageDown scroll history smoothly
    if m.shift && !m.ctrl && !m.alt && !m.cmd {
        let (_, ch) = s.terminal.cell_metrics();
        let rows = s.terminal.last_grid_size.get().1.max(4) as f32;
        if ev.key == Key::PageUp {
            if let Some(tab) = s.terminal.active_tab_mut() {
                tab.scroll_by((rows - 2.0).max(1.0) * ch, ch, false);
                tx.wake_after(Duration::ZERO);
            }
            return Some(true);
        }
        if ev.key == Key::PageDown {
            if let Some(tab) = s.terminal.active_tab_mut() {
                tab.scroll_by(-(rows - 2.0).max(1.0) * ch, ch, false);
                tx.wake_after(Duration::ZERO);
            }
            return Some(true);
        }
    }

    // Forward keystroke to active PTY
    let Some(tab) = s.terminal.active_tab_mut() else {
        return Some(true);
    };
    let app_cursor = tab
        .session
        .core
        .lock()
        .map(|c| c.grid.app_cursor_keys)
        .unwrap_or(false);

    if !tab.session.is_alive() {
        if ev.key == Key::Enter {
            restart_active_tab(s);
        }
        return Some(true);
    }

    if let Some(bytes) = terminal::vt::encode_key(ev, app_cursor) {
        tab.snap_to_bottom();
        tab.selection = None;
        tab.session.write_bytes(&bytes);
        s.terminal.last_activity_clock = s.terminal.clock;
        s.terminal.caret_opacity.snap(1.0);
        tx.instant();
    }
    Some(true)
}

/// Primary-window frame poll hook: drains PTY dirty flags, handles OSC 52 clipboard and
/// shell-exit auto-close, and drives scrollback damping + zero-rebuild caret blink while
/// hosted in the main window.
pub fn poll(s: &mut AppState, t: f64, tx: &mut Tx) -> bool {
    poll_inner(s, t, tx, false)
}

fn poll_inner(s: &mut AppState, t: f64, tx: &mut Tx, in_float: bool) -> bool {
    let popped_out = s.terminal.is_popped_out();
    let is_owner = in_float == popped_out;

    let dt = if is_owner && s.terminal.clock > 0.0 {
        (t - s.terminal.clock).clamp(0.0, 0.05) as f32
    } else {
        1.0 / 60.0
    };
    if is_owner {
        s.terminal.clock = t;
    }

    let mut changed = false;
    let mut osc_clipboard: Option<String> = None;
    let (_, cell_h) = s.terminal.cell_metrics();

    for (idx, tab) in s.terminal.tabs.iter_mut().enumerate() {
        if tab.session.take_dirty() {
            if idx == s.terminal.active {
                s.terminal.last_activity_clock = s.terminal.clock;
                s.terminal.caret_opacity.snap(1.0);
            }
            if let Ok(mut core) = tab.session.core.lock() {
                if core.grid.bell_seq != tab.last_bell_seq {
                    tab.last_bell_seq = core.grid.bell_seq;
                    tab.bell_until = s.terminal.clock + 0.22;
                }
                if let Some(clip) = core.grid.pending_clipboard.take() {
                    osc_clipboard = Some(clip);
                }
                // Keep scrollback offset valid if scrollback grew or alt-screen switched.
                let max = core.grid.scrollback_len() as f32 * cell_h;
                tab.target_scroll_px = tab.target_scroll_px.clamp(0.0, max);
                tab.scroll_px = tab.scroll_px.clamp(0.0, max);
            }
            changed = true;
        }
    }

    if let Some(clip) = osc_clipboard {
        tx.copy(clip);
    }

    // Auto-close tabs whose shell exited normally (e.g. user typed `exit` or Ctrl+D).
    // Only keep a tab open with the Restart/Close bar if it crashed immediately on launch
    // with a non-zero exit code so startup errors remain readable.
    let mut exited_indices = Vec::new();
    for (idx, tab) in s.terminal.tabs.iter().enumerate() {
        if !tab.session.is_alive() {
            let crashed_on_start = matches!(tab.session.exit_code(), Some(code) if code != 0)
                && tab.started_at.elapsed() < Duration::from_millis(400);
            if !crashed_on_start {
                exited_indices.push(idx);
            }
        }
    }
    if !exited_indices.is_empty() {
        for idx in exited_indices.into_iter().rev() {
            let removed = s.terminal.tabs.remove(idx);
            removed.session.close();
            if idx < s.terminal.active {
                s.terminal.active = s.terminal.active.saturating_sub(1);
            }
        }
        if s.terminal.tabs.is_empty() {
            s.terminal.active = 0;
            if s.terminal.open {
                close(s, tx);
            }
        } else if s.terminal.active >= s.terminal.tabs.len() {
            s.terminal.active = s.terminal.tabs.len() - 1;
        }
        changed = true;
    }

    // If this window does not currently display the terminal (e.g. main window while popped out),
    // skip all visual animations, palette syncing, and caret wakes so it stays idle.
    if !s.terminal.open || !is_owner {
        tx.cancel_wake(CARET_WAKE_KEY);
        return changed;
    }

    // Update theme RGB hints on active session ONLY when the theme or active tab changed
    // (avoids running OKLCH palette math and mutex locking on every poll tick).
    if let Some(tab_id) = s.terminal.active_tab().map(|tab| tab.session.id) {
        let sys_dark = s.last_system_dark.get();
        let needs_sync = s.terminal.last_theme_sync.as_ref().is_none_or(|(id, mode, dk, tid)| {
            *tid != tab_id
                || *dk != sys_dark
                || *mode != s.settings.mode
                || *id != s.settings.theme
        });
        if needs_sync {
            let p = s.palette(sys_dark);
            let (fg_rgb, bg_rgb) = theme_rgb(p);
            if let Some(tab) = s.terminal.active_tab() {
                tab.session.set_theme_rgb(fg_rgb, bg_rgb);
            }
            s.terminal.last_theme_sync =
                Some((s.settings.theme.clone(), s.settings.mode, sys_dark, tab_id));
        }
    }

    // Refresh active search matches whenever the query changed or new terminal output arrived.
    if s.terminal.search_open {
        let query_changed = s.terminal.search_edit.text != s.terminal.search_query_last;
        let rev_changed = s
            .terminal
            .active_tab()
            .and_then(|tab| tab.session.core.lock().ok().map(|c| c.grid.screen_rev() != tab.search_screen_rev))
            .unwrap_or(false);
        if query_changed || rev_changed {
            refresh_search_matches(s, query_changed);
            changed = true;
        }
    }

    let mut keep_animating = false;

    if let Some(tab) = s.terminal.active_tab_mut() {
        // Sub-pixel smooth scroll damping (exponential decay at display refresh rate).
        let diff = tab.target_scroll_px - tab.scroll_px;
        if diff.abs() > 0.25 {
            let factor = 1.0 - (-22.0 * dt).exp();
            tab.scroll_px += diff * factor;
            changed = true;
            keep_animating = true;
        } else if diff.abs() > 0.0 {
            tab.scroll_px = tab.target_scroll_px;
            changed = true;
        }

        // Visual bell decay
        if tab.bell_until > t {
            changed = true;
            keep_animating = true;
        }

        // Keep polling briefly if synchronized output (?2026) is currently paused.
        let sync_paused = tab
            .session
            .core
            .lock()
            .map(|c| c.grid.is_sync_paused())
            .unwrap_or(false);
        if sync_paused {
            keep_animating = true;
        }
    }

    // Power-efficient zero-rebuild caret blink via `Live<f32>` + keyed wake:
    // - Never rebuilds `ui::view` or runs Taffy layout (`changed` stays `false`).
    // - Toggles discretely every 550ms (~1.8 Hz) only while focused & visible.
    // - Auto-rests solid at 1.0 after 10s idle -> 0 wakes/sec and ~0% idle CPU.
    let host_focused = if in_float {
        s.terminal.float_window_focused
    } else {
        s.terminal.main_window_focused
    };
    let (cursor_visible, cursor_blink, scrolled_to_bottom) = s
        .terminal
        .active_tab()
        .map(|tab| {
            let (vis, blink) = tab
                .session
                .core
                .lock()
                .map(|c| (c.grid.cursor_visible && c.alive, c.grid.cursor_blink))
                .unwrap_or((false, false));
            (vis, blink, tab.scroll_px < 0.5)
        })
        .unwrap_or((false, false, false));

    let should_blink = s.terminal.focused
        && host_focused
        && tx.window_visible()
        && cursor_visible
        && cursor_blink
        && scrolled_to_bottom
        && !s.terminal.search_open
        && !rune::is_headless();

    if should_blink {
        let idle = (t - s.terminal.last_activity_clock).max(0.0);
        if idle < BLINK_HALF_PERIOD_SECS {
            s.terminal.caret_opacity.set(1.0);
            let wait = (BLINK_HALF_PERIOD_SECS - idle).max(0.05);
            tx.wake_after_key(CARET_WAKE_KEY, Duration::from_secs_f64(wait));
        } else if idle < BLINK_IDLE_STOP_SECS {
            let step = ((idle - BLINK_HALF_PERIOD_SECS) / BLINK_HALF_PERIOD_SECS).floor() as u64;
            let target = if step % 2 == 0 { 0.18 } else { 1.0 };
            s.terminal.caret_opacity.set(target);
            let next_edge = (BLINK_HALF_PERIOD_SECS + (step + 1) as f64 * BLINK_HALF_PERIOD_SECS)
                .min(BLINK_IDLE_STOP_SECS);
            let wait = (next_edge - idle).max(0.05);
            tx.wake_after_key(CARET_WAKE_KEY, Duration::from_secs_f64(wait));
        } else {
            s.terminal.caret_opacity.set(1.0);
            tx.cancel_wake(CARET_WAKE_KEY);
        }
    } else {
        s.terminal.caret_opacity.set(1.0);
        tx.cancel_wake(CARET_WAKE_KEY);
    }

    if keep_animating {
        tx.wake_after(Duration::ZERO);
    }

    changed
}

/// Builds a single `Rc<GridRow>` for terminal row `row` with merged spans, background/selection/search
/// fills, pinned wide/combining cells, and vector decorations (strikethrough, double/curly underline).
#[allow(clippy::too_many_arguments)]
fn build_grid_row(
    row: &TermRow,
    abs_row: usize,
    cols: usize,
    cell_w: f32,
    cell_h: f32,
    font_size: f32,
    p: Palette,
    ansi: &[Color; 16],
    sel_range: Option<(usize, usize)>,
    search_hits: &[SearchMatch],
    active_match_idx: usize,
) -> Rc<GridRow> {
    let base_fg = p.text;
    let base_bg = terminal_surface_color(p);
    let style = mono_style(font_size, cell_h);

    let mut line_text = String::with_capacity(cols + 16);
    let mut spans: Vec<Span> = Vec::new();
    let mut fills: Vec<(u16, u16, Color)> = Vec::new();
    let mut pinned: Vec<(u16, u16, String, TextStyle, Color)> = Vec::new();
    let mut shape = Shape::new();

    // Run-length tracking for contiguous text spans & background fills
    struct RunKey {
        fg: Color,
        bold: bool,
        italic: bool,
        underline: bool,
    }
    impl PartialEq for RunKey {
        fn eq(&self, o: &Self) -> bool {
            self.fg.r.to_bits() == o.fg.r.to_bits()
                && self.fg.g.to_bits() == o.fg.g.to_bits()
                && self.fg.b.to_bits() == o.fg.b.to_bits()
                && self.fg.a.to_bits() == o.fg.a.to_bits()
                && self.bold == o.bold
                && self.italic == o.italic
                && self.underline == o.underline
        }
    }

    let mut cur_span: Option<(usize, RunKey)> = None;
    let mut cur_fill: Option<(u16, u16, Color)> = None;

    let flush_span = |spans: &mut Vec<Span>, cur: &mut Option<(usize, RunKey)>, end_byte: usize| {
        if let Some((start, key)) = cur.take()
            && end_byte > start
        {
            let mut sp = Span::new(start, end_byte).color(key.fg);
            if key.bold {
                sp = sp.weight(650.0);
            }
            if key.italic {
                sp = sp.italic();
            }
            if key.underline {
                sp = sp.underline(key.fg);
            }
            spans.push(sp);
        }
    };

    let push_fill = |fills: &mut Vec<(u16, u16, Color)>,
                     cur: &mut Option<(u16, u16, Color)>,
                     col: u16,
                     color: Option<Color>| {
        match (cur.as_mut(), color) {
            (Some((_, end, c)), Some(new_c))
                if *end == col
                    && c.r.to_bits() == new_c.r.to_bits()
                    && c.g.to_bits() == new_c.g.to_bits()
                    && c.b.to_bits() == new_c.b.to_bits()
                    && c.a.to_bits() == new_c.a.to_bits() =>
            {
                *end = col + 1;
            }
            (_, new_c) => {
                if let Some(done) = cur.take() {
                    fills.push(done);
                }
                if let Some(c) = new_c {
                    *cur = Some((col, col + 1, c));
                }
            }
        }
    };

    let limit = cols.min(row.cells.len());
    for col in 0..limit {
        let cell = row.cells[col];
        let inverse = cell.flags.contains(CellFlags::INVERSE);
        let bold = cell.flags.contains(CellFlags::BOLD);
        let dim = cell.flags.contains(CellFlags::DIM);
        let italic = cell.flags.contains(CellFlags::ITALIC);
        let hidden = cell.flags.contains(CellFlags::HIDDEN);

        let raw_fg = resolve_color(cell.fg, ansi, base_fg, bold && !p.dark);
        let raw_bg = match cell.bg {
            TermColor::Default => None,
            other => Some(resolve_color(other, ansi, base_bg, false)),
        };

        let (mut fg, bg) = if inverse {
            (raw_bg.unwrap_or(base_bg), Some(raw_fg))
        } else {
            (raw_fg, raw_bg)
        };
        if dim {
            fg = fg.alpha(0.58);
        }
        if hidden {
            fg = Color::TRANSPARENT;
        }

        push_fill(&mut fills, &mut cur_fill, col as u16, bg);

        let is_wide = cell.flags.contains(CellFlags::WIDE);
        let is_cont = cell.flags.contains(CellFlags::WIDE_CONT);
        let combining = row.combining_at(col);
        // Pin only wide glyphs (CJK, emoji) and combining-mark clusters so single-width
        // box drawing, prompts, and Unicode text share the exact baseline of the row's line.
        let needs_pin = is_wide || combining.is_some();

        if is_cont {
            flush_span(&mut spans, &mut cur_span, line_text.len());
            line_text.push(' ');
            continue;
        }

        if needs_pin {
            flush_span(&mut spans, &mut cur_span, line_text.len());
            line_text.push(' ');
            let mut s = String::with_capacity(8);
            s.push(cell.ch);
            if let Some(extra) = combining {
                s.push_str(extra);
            }
            let mut cstyle = style;
            if bold {
                cstyle.weight = 650.0;
            }
            if italic {
                cstyle.italic = true;
            }
            pinned.push((
                col as u16,
                if is_wide { 2 } else { 1 },
                s,
                cstyle,
                fg,
            ));
        } else {
            let start_byte = line_text.len();
            line_text.push(cell.ch);
            let is_space_no_deco = cell.ch == ' ' && !cell.flags.contains(CellFlags::UNDERLINE);
            if is_space_no_deco {
                flush_span(&mut spans, &mut cur_span, start_byte);
            } else {
                let key = RunKey {
                    fg,
                    bold,
                    italic,
                    underline: cell.flags.contains(CellFlags::UNDERLINE),
                };
                match &cur_span {
                    Some((_, existing)) if *existing == key => {}
                    _ => {
                        flush_span(&mut spans, &mut cur_span, start_byte);
                        cur_span = Some((start_byte, key));
                    }
                }
            }
        }

        // Vector decorations (strikethrough, double underline, curly underline)
        let x0 = col as f32 * cell_w;
        let x1 = x0 + cell_w * if is_wide { 2.0 } else { 1.0 };
        if cell.flags.contains(CellFlags::STRIKE) {
            let y = (cell_h * 0.54).round() + 0.5;
            shape = shape.line([x0, y], [x1, y], 1.0, LineCap::Butt, fg);
        }
        if cell.flags.contains(CellFlags::DOUBLE_UNDERLINE) {
            let y1 = (cell_h - 3.5).max(2.0);
            let y2 = (cell_h - 1.5).max(3.0);
            shape = shape
                .line([x0, y1], [x1, y1], 1.0, LineCap::Butt, fg)
                .line([x0, y2], [x1, y2], 1.0, LineCap::Butt, fg);
        } else if cell.flags.contains(CellFlags::CURLY_UNDERLINE) {
            let y = (cell_h - 2.2).max(2.0);
            let mid = (x0 + x1) * 0.5;
            shape = shape.stroke(
                vec![[x0, y], [(x0 + mid) * 0.5, y - 1.4], [mid, y], [(mid + x1) * 0.5, y + 1.4], [x1, y]],
                1.1,
                fg,
            );
        }
    }

    flush_span(&mut spans, &mut cur_span, line_text.len());
    if let Some(done) = cur_fill.take() {
        fills.push(done);
    }

    let mut gr = GridRow::new(line_text, spans, style).wraps(row.wraps);
    for (s, e, color) in fills {
        gr = gr.fill(s, e, color);
    }

    // Search match highlights
    let match_bg = p.warning.alpha(if p.dark { 0.28 } else { 0.24 });
    let active_match_bg = p.accent.alpha(if p.dark { 0.45 } else { 0.34 });
    for (idx, m) in search_hits.iter().enumerate() {
        if m.abs_row == abs_row {
            gr = gr.fill(
                m.col_start as u16,
                m.col_end as u16,
                if idx == active_match_idx {
                    active_match_bg
                } else {
                    match_bg
                },
            );
        }
    }

    // Selection highlight
    if let Some((s, e)) = sel_range {
        let sel_color = p.accent.alpha(if p.dark { 0.34 } else { 0.24 });
        gr = gr.fill(s as u16, e as u16, sel_color);
    }

    for (col, w, txt, cstyle, color) in pinned {
        gr = gr.cell(col, w, txt, cstyle, color);
    }
    if !shape.is_empty() {
        gr = gr.shape(shape);
    }
    Rc::new(gr)
}

fn search_sig_for_row(abs_row: usize, hits: &[SearchMatch], active_idx: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut any = false;
    for (idx, m) in hits.iter().enumerate() {
        if m.abs_row == abs_row {
            any = true;
            m.col_start.hash(&mut h);
            m.col_end.hash(&mut h);
            (idx == active_idx).hash(&mut h);
        }
    }
    if any { h.finish().max(1) } else { 0 }
}

/// Renders the popped-out native OS floating terminal window (movable across monitors,
/// native edge/corner resizing, Aero Snap, zero background workspace overhead).
fn float_window_view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    s.last_system_dark.set(cx.system_dark());
    let p = s.palette(cx.system_dark());
    let (win_w, win_h) = cx.window_size();
    let (cell_w, cell_h) = s.terminal.cell_metrics();

    let viewport_w = (win_w - PAD_X * 2.0 - 10.0).max(cell_w * 8.0);
    let viewport_h = (win_h - HEADER_H - PAD_TOP - PAD_BOTTOM).max(cell_h * 2.0);
    let cols = (viewport_w / cell_w).floor().clamp(8.0, 400.0) as u16;
    let rows = (viewport_h / cell_h).floor().clamp(2.0, 140.0) as u16;
    s.terminal.last_grid_size.set((cols, rows));

    if let Some(tab) = s.terminal.active_tab() {
        tab.session.resize(cols, rows);
    }

    let base_surface = terminal_surface_color(p);
    let header_bg = terminal_header_color(p);
    let header = header_bar(s, p, header_bg, [0.0; 4], true);
    let body = terminal_viewport(s, p, cols, rows, cell_w, cell_h, viewport_w, viewport_h, true);

    let mut root = col()
        .key("terminal-float-window")
        .role("region")
        .label("Floating Terminal")
        .w_full()
        .h_full()
        .fill(base_surface)
        .on_background_press_tx(|s: &mut AppState, tx| {
            s.terminal.focused = true;
            s.terminal.shell_menu_open = false;
            s.terminal.last_activity_clock = s.terminal.clock;
            s.terminal.caret_opacity.snap(1.0);
            tx.blur();
            tx.local_only();
        })
        .on_drop_files(|s: &mut AppState, paths, tx| {
            if paths.is_empty() {
                return;
            }
            if let Some(tab) = s.terminal.active_tab_mut() {
                let quoted = terminal::quote_dropped_paths(paths, &tab.session.kind);
                tab.snap_to_bottom();
                tab.session.paste_text(&quoted);
                s.terminal.focused = true;
                s.terminal.last_activity_clock = s.terminal.clock;
                s.terminal.caret_opacity.snap(1.0);
                tx.local_only();
            }
        })
        .child(header)
        .child(h_div(p.border.alpha(if p.dark { 0.85 } else { 0.7 })))
        .child(body);

    if s.terminal.shell_menu_open {
        root = root.child(shell_picker_menu(s, p, true));
    }

    root
}

/// Renders the smooth integrated Ctrl+J terminal window overlay inside the main window.
pub fn overlay(s: &AppState, p: Palette, cx: &Cx<AppState>, window: (f32, f32)) -> Option<El> {
    if !s.terminal.open || s.terminal.is_popped_out() {
        return None;
    }

    s.terminal.last_window.set(window);
    let (left, top, win_w, win_h) = terminal_rect(&s.terminal, window);
    let (cell_w, cell_h) = s.terminal.cell_metrics();

    let viewport_w = (win_w - PAD_X * 2.0 - 10.0).max(cell_w * 8.0);
    let viewport_h = (win_h - HEADER_H - PAD_TOP - PAD_BOTTOM).max(cell_h * 2.0);
    let cols = (viewport_w / cell_w).floor().clamp(8.0, 400.0) as u16;
    let rows = (viewport_h / cell_h).floor().clamp(2.0, 140.0) as u16;
    s.terminal.last_grid_size.set((cols, rows));

    // Synchronize active tab PTY dimensions when not mid-drag; during live pointer drag we
    // keep the grid buffer stable for 120 FPS zero-stutter resizing and commit the exact new
    // PTY dimensions on release (`Phase::Up`) via the non-blocking background resize worker.
    if !s.terminal.dragging_frame
        && let Some(tab) = s.terminal.active_tab()
    {
        tab.session.resize(cols, rows);
    }

    let is_cpu = cx.renderer_kind().is_cpu();
    // Use crisp opaque elevated surfaces (no per-frame full-panel backdrop_blur render pass)
    // so typing, scrolling, and background monitoring stay ultra-lightweight on CPU & GPU.
    let bg_fill = terminal_surface_color(p);
    let header_bg = terminal_header_color(p);

    let bell_active = s
        .terminal
        .active_tab()
        .is_some_and(|tab| tab.bell_until > s.terminal.clock);

    let border_top = if bell_active {
        p.warning
    } else if s.terminal.focused {
        p.accent.mix(p.border_strong, 0.42)
    } else {
        p.border_strong
    };
    let border_bottom = if bell_active {
        p.warning.alpha(0.65)
    } else if s.terminal.focused {
        p.border_strong.mix(p.accent, 0.18)
    } else {
        p.border
    };

    let corners = match s.terminal.mode {
        LayoutMode::Docked if window.0 < 860.0 => [14.0, 14.0, 0.0, 0.0],
        _ => [14.0; 4],
    };

    let header = header_bar(s, p, header_bg, [corners[0], corners[1], 0.0, 0.0], false);
    let body = terminal_viewport(s, p, cols, rows, cell_w, cell_h, viewport_w, viewport_h, false);

    let enter_transition = match s.terminal.mode {
        LayoutMode::Docked => Transition::offset(0.0, 42.0)
            .combined(Transition::opacity())
            .springs(SpringPair::new(Spring::new(0.27, 0.04), Spring::new(0.19, 0.0))),
        LayoutMode::Floating | LayoutMode::Maximized => Transition::offset(0.0, 22.0)
            .combined(Transition::scale(0.975))
            .combined(Transition::opacity())
            .springs(SpringPair::new(Spring::new(0.28, 0.05), Spring::new(0.20, 0.0))),
    };

    let mut panel = col()
        .key("terminal-window")
        .role("region")
        .label("Integrated Terminal")
        .absolute(left, top)
        .size(win_w, win_h)
        .corners(corners)
        .continuous_corners()
        .fill(bg_fill)
        .border_gradient(1.0, border_top, border_bottom)
        .transition(enter_transition)
        .frame_motion(if s.terminal.dragging_frame {
            Anim::INSTANT
        } else {
            Anim::from(Spring::new(0.28, 0.0))
        })
        // Clicking outside the terminal blurs it while keeping docked terminal open for reference.
        .on_any_press(|s: &mut AppState, _btn, ev, _| {
            if ev.x < 0.0 || ev.y < 0.0 || ev.x > ev.w || ev.y > ev.h {
                s.terminal.focused = false;
                s.terminal.shell_menu_open = false;
            }
        })
        .on_background_press_tx(|s: &mut AppState, tx| {
            s.terminal.focused = true;
            s.terminal.shell_menu_open = false;
            s.terminal.last_activity_clock = s.terminal.clock;
            s.terminal.caret_opacity.snap(1.0);
            tx.blur();
        })
        .on_drop_files(|s: &mut AppState, paths, _| {
            if paths.is_empty() {
                return;
            }
            if let Some(tab) = s.terminal.active_tab_mut() {
                let quoted = terminal::quote_dropped_paths(paths, &tab.session.kind);
                tab.snap_to_bottom();
                tab.session.paste_text(&quoted);
                s.terminal.focused = true;
                s.terminal.last_activity_clock = s.terminal.clock;
                s.terminal.caret_opacity.snap(1.0);
            }
        })
        .child(header)
        .child(h_div(p.border.alpha(if p.dark { 0.85 } else { 0.7 })))
        .child(body);

    // Single analytical elevation shadow on GPU; skip heavy blur shadow mid-drag on CPU renderer.
    if !is_cpu || !s.terminal.dragging_frame {
        let shadow_blur = if is_cpu {
            14.0
        } else if s.terminal.mode == LayoutMode::Docked {
            28.0
        } else {
            36.0
        };
        panel = panel.box_shadow(Shadow {
            x: 0.0,
            y: if s.terminal.mode == LayoutMode::Docked { -4.0 } else { 12.0 },
            blur: shadow_blur,
            spread: 0.0,
            color: Color::BLACK.alpha(if p.dark { 0.45 } else { 0.16 }),
            inset: false,
        });
    }

    // Top drag-to-resize handle in Docked mode
    if s.terminal.mode == LayoutMode::Docked {
        let grip = row()
            .key("term-dock-resize")
            .pin(Some(0.0), Some(0.0), Some(0.0), None)
            .h(10.0)
            .pt(3.0)
            .justify_center()
            .cursor(Cursor::ResizeNs)
            .on_drag(|s: &mut AppState, d: &mut Drag, tx| match d.phase {
                Phase::Down => {
                    d.data = s.terminal.dock_height;
                    s.terminal.dragging_frame = true;
                    s.terminal.drag_seq = s.terminal.drag_seq.wrapping_add(1);
                    s.terminal.focused = true;
                    tx.instant();
                }
                Phase::Move => {
                    let (_, win_h) = s.terminal.last_window.get();
                    let max_h = (win_h - 62.0).max(MIN_DOCK_H);
                    let next_h = (d.data - d.dy).clamp(MIN_DOCK_H.min(max_h), max_h).round();
                    if (next_h - s.terminal.dock_height).abs() >= 0.5 {
                        s.terminal.dock_height = next_h;
                    }
                    tx.instant();
                }
                Phase::Up => {
                    if d.cancelled() {
                        s.terminal.dock_height = d.data;
                    }
                    s.terminal.dragging_frame = false;
                    let (cols, rows) = initial_grid_dims(s);
                    if let Some(tab) = s.terminal.active_tab() {
                        tab.session.resize(cols, rows);
                    }
                    tx.instant();
                }
            })
            .on_double_press_tx(|s: &mut AppState, tx| {
                let (_, win_h) = s.terminal.last_window.get();
                let tall = (win_h * 0.68).clamp(MIN_DOCK_H, (win_h - 68.0).max(MIN_DOCK_H));
                if (s.terminal.dock_height - tall).abs() < 40.0 {
                    s.terminal.dock_height = DEFAULT_DOCK_H.min(tall);
                } else {
                    s.terminal.dock_height = tall;
                }
                tx.animated();
            })
            .child(
                el().size(40.0, 3.0)
                    .radius(1.5)
                    .fill(if bell_active {
                        p.warning
                    } else if s.terminal.focused {
                        p.accent.alpha(0.65)
                    } else {
                        p.text_faint.alpha(0.45)
                    }),
            );
        panel = panel.child(grip);
    }

    // Bottom-right corner resize grip in Floating mode
    if s.terminal.mode == LayoutMode::Floating {
        let corner_resize = el()
            .key("term-float-resize")
            .pin(None, None, Some(0.0), Some(0.0))
            .size(16.0, 16.0)
            .cursor(Cursor::ResizeNwse)
            .on_drag(|s: &mut AppState, d: &mut Drag, tx| match d.phase {
                Phase::Down => {
                    let win = s.terminal.last_window.get();
                    let (x, y, w, h) = terminal_rect(&s.terminal, win);
                    d.set_data_rect([x, y, w, h]);
                    s.terminal.dragging_frame = true;
                    s.terminal.drag_seq = s.terminal.drag_seq.wrapping_add(1);
                    s.terminal.focused = true;
                    tx.instant();
                }
                Phase::Move => {
                    let [x, y, w, h] = d.data_rect();
                    let (win_w, win_h) = s.terminal.last_window.get();
                    let nw = (w + d.dx).clamp(MIN_FLOAT_W, (win_w - x - 12.0).max(MIN_FLOAT_W)).round();
                    let nh = (h + d.dy).clamp(MIN_FLOAT_H, (win_h - y - 12.0).max(MIN_FLOAT_H)).round();
                    s.terminal.float_rect = Some([x, y, nw, nh]);
                    tx.instant();
                }
                Phase::Up => {
                    if d.cancelled() {
                        s.terminal.float_rect = Some(d.data_rect());
                    }
                    s.terminal.dragging_frame = false;
                    let (cols, rows) = initial_grid_dims(s);
                    if let Some(tab) = s.terminal.active_tab() {
                        tab.session.resize(cols, rows);
                    }
                    tx.instant();
                }
            });
        panel = panel.child(corner_resize);
    }

    // Shell profile selector dropdown
    if s.terminal.shell_menu_open {
        panel = panel.child(shell_picker_menu(s, p, false));
    }

    Some(panel)
}

fn header_bar(
    s: &AppState,
    p: Palette,
    header_bg: Color,
    top_corners: [f32; 4],
    in_float: bool,
) -> El {
    let mut tabs_row = row().gap(4.0).center_y().min_w(0.0).shrink();

    for (idx, tab) in s.terminal.tabs.iter().enumerate() {
        let active = idx == s.terminal.active;
        let alive = tab.session.is_alive();
        let exit_code = tab.session.exit_code();
        let is_ssh = tab.session.is_ssh();
        let title = tab.session.tab_title();

        let dot_color = if alive {
            if is_ssh {
                p.chart1
            } else if active && s.terminal.focused {
                p.accent
            } else {
                p.success
            }
        } else if exit_code == Some(0) {
            p.text_faint
        } else {
            p.error
        };

        let mut pill = row()
            .key(format!("term-tab-{}", tab.session.id))
            .role("tab")
            .label(title.clone())
            .checked(active)
            .h(26.0)
            .max_w(210.0)
            .px(8.0)
            .gap(6.0)
            .center_y()
            .radius(7.0)
            .cursor(Cursor::Pointer)
            .fill(if active {
                if p.dark {
                    p.surface_raised
                } else {
                    p.surface
                }
            } else {
                Color::TRANSPARENT
            })
            .border(
                1.0,
                if active {
                    p.border_strong.alpha(0.9)
                } else {
                    Color::TRANSPARENT
                },
            )
            .hover(p.hover)
            .on_press_tx(move |s: &mut AppState, tx| {
                s.terminal.active = idx;
                s.terminal.focused = true;
                s.terminal.shell_menu_open = false;
                s.terminal.last_activity_clock = s.terminal.clock;
                s.terminal.caret_opacity.snap(1.0);
                tx.blur();
                if in_float {
                    tx.local_only();
                }
            })
            .on_middle_press(move |s: &mut AppState, tx| {
                let was_open = s.terminal.open;
                close_tab(s, idx, tx);
                if in_float && s.terminal.open == was_open {
                    tx.local_only();
                }
            })
            .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
            .child(if is_ssh {
                icons::server(12.5, if active { p.accent_text } else { p.text_muted })
            } else {
                icons::terminal(12.5, if active { p.accent_text } else { p.text_muted })
            })
            .child(
                text(title)
                    .font(if active { fs_medium(12.0) } else { fs(12.0) })
                    .color(if active { p.text } else { p.text_muted })
                    .min_w(0.0)
                    .truncate(),
            );

        // Close button inside each tab
        pill = pill.child(
            row()
                .key(format!("term-tab-close-{}", tab.session.id))
                .role("button")
                .label("Close terminal tab")
                .size(16.0, 16.0)
                .center()
                .radius(4.0)
                .cursor(Cursor::Pointer)
                .hover(p.hover)
                .on_press_tx(move |s: &mut AppState, tx| {
                    let was_open = s.terminal.open;
                    close_tab(s, idx, tx);
                    if in_float && s.terminal.open == was_open {
                        tx.local_only();
                    }
                })
                .child(icons::close_x(9.5, p.text_muted)),
        );

        tabs_row = tabs_row.child(pill);
    }

    // New tab + Shell picker split button
    let new_tab_group = row()
        .gap(1.0)
        .center_y()
        .radius(6.0)
        .border(1.0, p.border.alpha(0.75))
        .fill(p.surface.alpha(0.45))
        .child(
            row()
                .key("term-new-tab")
                .role("button")
                .label("New terminal tab")
                .help("New terminal tab (Ctrl+Shift+T)")
                .size(24.0, 24.0)
                .center()
                .corners([5.0, 0.0, 0.0, 5.0])
                .cursor(Cursor::Pointer)
                .hover(p.hover)
                .on_press_tx(move |s: &mut AppState, tx| {
                    spawn_default_tab(s);
                    tx.blur();
                    if in_float {
                        tx.local_only();
                    }
                })
                .child(icons::plus(12.5, p.text_muted)),
        )
        .child(el().w(1.0).h(14.0).fill(p.border.alpha(0.7)))
        .child(
            row()
                .key("term-shell-menu-btn")
                .role("button")
                .label("Choose shell")
                .help("Choose shell profile or SSH session")
                .size(20.0, 24.0)
                .center()
                .corners([0.0, 5.0, 5.0, 0.0])
                .cursor(Cursor::Pointer)
                .fill(if s.terminal.shell_menu_open {
                    p.hover
                } else {
                    Color::TRANSPARENT
                })
                .hover(p.hover)
                .on_press_tx(move |s: &mut AppState, tx| {
                    s.terminal.ensure_shells();
                    s.terminal.shell_menu_open = !s.terminal.shell_menu_open;
                    if in_float {
                        tx.local_only();
                    }
                })
                .child(icons::chev_down(11.0, p.text_muted)),
        );

    // Draggable middle spacer (native OS window drag when popped out; in-window drag fallback when headless)
    let mut spacer = el().grow(1.0).h_full().min_w(12.0);
    if !in_float && s.terminal.mode == LayoutMode::Floating {
        spacer = spacer
            .cursor(Cursor::Grab)
            .on_drag(|s: &mut AppState, d: &mut Drag, tx| match d.phase {
                Phase::Down => {
                    let win = s.terminal.last_window.get();
                    let (x, y, w, h) = terminal_rect(&s.terminal, win);
                    d.set_data_rect([x, y, w, h]);
                    s.terminal.dragging_frame = true;
                    s.terminal.drag_seq = s.terminal.drag_seq.wrapping_add(1);
                    s.terminal.focused = true;
                    tx.instant();
                }
                Phase::Move => {
                    let [x, y, w, h] = d.data_rect();
                    let (win_w, win_h) = s.terminal.last_window.get();
                    let nx = (x + d.dx).clamp(12.0, (win_w - w - 12.0).max(12.0));
                    let ny = (y + d.dy).clamp(50.0, (win_h - h - 12.0).max(50.0));
                    s.terminal.float_rect = Some([nx, ny, w, h]);
                    tx.instant();
                }
                Phase::Up => {
                    if d.cancelled() {
                        s.terminal.float_rect = Some(d.data_rect());
                    }
                    s.terminal.dragging_frame = false;
                    tx.instant();
                }
            })
            .on_double_press_tx(toggle_maximize);
    }

    // Right-side utility bar: CWD badge + optional Explorer sync + Search + Clear + Layout + Hide
    let mut right = row().gap(3.0).center_y();

    if let Some(tab) = s.terminal.active_tab() {
        let is_local = matches!(tab.session.kind, SessionKind::Local { .. });
        if let Some(cwd) = tab.session.cwd() {
            let short_cwd = shorten_path(&cwd, 30);
            let copy_cwd = cwd.clone();
            right = right.child(
                row()
                    .key("term-cwd-chip")
                    .role("button")
                    .label("Copy working directory")
                    .help(format!("{cwd} — click to copy"))
                    .h(24.0)
                    .px(7.0)
                    .gap(5.0)
                    .center_y()
                    .radius(6.0)
                    .cursor(Cursor::Pointer)
                    .fill(p.surface.alpha(0.55))
                    .border(1.0, p.border.alpha(0.65))
                    .hover(p.hover)
                    .on_press_tx(move |_: &mut AppState, tx| {
                        tx.copy(copy_cwd.clone());
                        if in_float {
                            tx.local_only();
                        }
                    })
                    .child(icons::folder(11.5, p.text_muted))
                    .child(text(short_cwd).font(fs(11.0)).color(p.text_muted)),
            );

            // If local shell cwd differs from Explorer's current local folder, offer 1-click cd sync!
            if is_local
                && tab.session.is_alive()
                && let Some(exp_dir) = super::explorer::current_local_dir(s)
                && exp_dir.is_dir()
                && !paths_match(&cwd, &exp_dir)
            {
                let target_dir = exp_dir.clone();
                let leaf = exp_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| exp_dir.to_string_lossy().into_owned());
                right = right.child(
                    row()
                        .key("term-sync-explorer")
                        .role("button")
                        .label("Sync folder with Explorer")
                        .help(format!("cd into Explorer folder ({})", exp_dir.display()))
                        .h(24.0)
                        .px(7.0)
                        .gap(4.0)
                        .center_y()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .fill(p.accent_surface)
                        .border(1.0, p.accent.alpha(0.35))
                        .hover(p.hover)
                        .on_press_tx(move |s: &mut AppState, tx| {
                            if let Some(tab) = s.terminal.active_tab_mut() {
                                tab.snap_to_bottom();
                                tab.session.cd_to(&target_dir);
                                s.terminal.focused = true;
                            }
                            tx.blur();
                            if in_float {
                                tx.local_only();
                            }
                        })
                        .child(text(format!("cd {leaf}")).font(fs_medium(11.0)).color(p.accent_text)),
                );
            }
        }
    }

    right = right
        .child(
            header_icon_btn(
                "term-btn-search",
                "Find in terminal",
                "Find in terminal (Ctrl+Shift+F)",
                s.terminal.search_open,
                icons::search(14.0, if s.terminal.search_open { p.accent_text } else { p.text_muted }),
                p,
            )
            .on_press_tx(move |s: &mut AppState, tx| {
                s.terminal.search_open = !s.terminal.search_open;
                if s.terminal.search_open {
                    refresh_search_matches(s, true);
                    tx.focus_when_shown("term-search-input", true);
                } else {
                    tx.blur();
                }
                if in_float {
                    tx.local_only();
                }
            }),
        )
        .child(
            header_icon_btn(
                "term-btn-clear",
                "Clear terminal",
                "Clear screen & scrollback (Ctrl+Shift+K)",
                false,
                icons::broom(14.0, p.text_muted),
                p,
            )
            .on_press_tx(move |s: &mut AppState, tx| {
                if let Some(tab) = s.terminal.active_tab_mut() {
                    tab.session.clear();
                    tab.snap_to_bottom();
                    tab.selection = None;
                }
                s.terminal.focused = true;
                tx.blur();
                if in_float {
                    tx.local_only();
                }
            }),
        );

    if in_float {
        right = right
            .child(
                header_icon_btn(
                    "term-btn-dock",
                    "Dock terminal",
                    "Dock terminal back into main window",
                    false,
                    icons::dock_bottom(14.0, p.text_muted),
                    p,
                )
                .on_press_tx(dock_from_float),
            )
            .child(
                header_icon_btn(
                    "term-btn-os-max",
                    "Maximize floating window",
                    "Maximize / restore floating window (Ctrl+Shift+M)",
                    false,
                    icons::maximize(14.0, p.text_muted),
                    p,
                )
                .on_press_tx(|_: &mut AppState, tx| {
                    tx.toggle_maximized();
                    tx.local_only();
                }),
            );
    } else {
        let mode_icon = match s.terminal.mode {
            LayoutMode::Docked => icons::float_panel(14.0, p.text_muted),
            LayoutMode::Floating => icons::maximize(14.0, p.text_muted),
            LayoutMode::Maximized => icons::dock_bottom(14.0, p.text_muted),
        };
        right = right.child(
            header_icon_btn(
                "term-btn-mode",
                "Switch terminal layout",
                s.terminal.mode.next_tooltip(),
                s.terminal.mode != LayoutMode::Docked,
                mode_icon,
                p,
            )
            .on_press_tx(cycle_mode),
        );
    }

    right = right.child(
        header_icon_btn(
            "term-btn-hide",
            "Hide terminal",
            if cfg!(target_os = "macos") {
                "Hide terminal (⌘J) — shells keep running"
            } else {
                "Hide terminal (Ctrl+J) — shells keep running"
            },
            false,
            icons::close_x(13.5, p.text_muted),
            p,
        )
        .on_press_tx(close),
    );

    let mut bar = row()
        .key("term-header")
        .w_full()
        .h(HEADER_H)
        .pt(if !in_float && s.terminal.mode == LayoutMode::Docked { 4.0 } else { 0.0 })
        .px(12.0)
        .gap(8.0)
        .center_y()
        .corners(top_corners)
        .continuous_corners()
        .fill(header_bg)
        .child(tabs_row)
        .child(new_tab_group)
        .child(spacer)
        .child(right);
    if in_float {
        bar = bar.window_drag();
    }
    bar
}

fn header_icon_btn(
    key: &'static str,
    label: &'static str,
    help: &'static str,
    active: bool,
    icon: El,
    p: Palette,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .help(help)
        .size(26.0, 26.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active { p.accent_surface } else { Color::TRANSPARENT })
        .hover(p.hover)
        .child(icon)
}

fn shell_picker_menu(s: &AppState, p: Palette, in_float: bool) -> El {
    let mut list = col()
        .key("term-shell-menu")
        .absolute(14.0, HEADER_H + 4.0)
        .w(240.0)
        .padding(5.0)
        .gap(2.0)
        .radius(10.0)
        .continuous_corners()
        .cursor(Cursor::Default)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .box_shadow(Shadow {
            x: 0.0,
            y: 10.0,
            blur: 28.0,
            spread: 0.0,
            color: Color::BLACK.alpha(if p.dark { 0.45 } else { 0.16 }),
            inset: false,
        })
        .transition(
            Transition::offset(0.0, -6.0)
                .combined(Transition::scale(0.97))
                .combined(Transition::opacity())
                .springs(SpringPair::new(Spring::new(0.18, 0.0), Spring::new(0.14, 0.0))),
        )
        .on_press_tx(move |_: &mut AppState, tx| {
            if in_float {
                tx.local_only();
            }
        });

    for sh in &s.terminal.shells {
        let profile = sh.clone();
        list = list.child(
            row()
                .key(format!("term-pick-{}", sh.id))
                .role("menuitem")
                .label(sh.label.clone())
                .w_full()
                .h(30.0)
                .px(9.0)
                .gap(8.0)
                .center_y()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .hover(p.hover)
                .on_press_tx(move |s: &mut AppState, tx| {
                    spawn_local_tab(s, &profile);
                    tx.blur();
                    if in_float {
                        tx.local_only();
                    }
                })
                .child(icons::terminal(13.5, p.accent_text))
                .child(
                    text(sh.label.clone())
                        .font(fs_medium(12.5))
                        .color(p.text)
                        .grow(1.0)
                        .truncate(),
                )
                .child(text(sh.short_label.clone()).font(fs(11.0)).color(p.text_faint)),
        );
    }

    // If an SSH server is currently connected, offer a 1-click native SSH shell tab!
    if s.server.connected {
        let who = if s.server.who.is_empty() {
            "Remote server".to_string()
        } else {
            s.server.who.clone()
        };
        list = list.child(h_div(p.border).my(3.0)).child(
            row()
                .key("term-pick-ssh")
                .role("menuitem")
                .label(format!("SSH: {who}"))
                .w_full()
                .h(30.0)
                .px(9.0)
                .gap(8.0)
                .center_y()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .hover(p.hover)
                .on_press_tx(move |s: &mut AppState, tx| {
                    spawn_ssh_tab(s);
                    tx.blur();
                    if in_float {
                        tx.local_only();
                    }
                })
                .child(icons::server(13.5, p.chart1))
                .child(
                    text(format!("SSH · {who}"))
                        .font(fs_medium(12.5))
                        .color(p.text)
                        .grow(1.0)
                        .truncate(),
                ),
        );
    }

    list
}

#[allow(clippy::too_many_arguments)]
fn terminal_viewport(
    s: &AppState,
    p: Palette,
    cols: u16,
    rows: u16,
    cell_w: f32,
    cell_h: f32,
    viewport_w: f32,
    viewport_h: f32,
    in_float: bool,
) -> El {
    // Keep `Cursor::Default` on the outer viewport so floating overlays (find popup, scrollbar,
    // jump-to-bottom pill, exited bar) never inherit the text I-beam cursor from the grid.
    let mut container = el()
        .key("term-viewport")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .pl(PAD_X)
        .pr(PAD_X + 8.0)
        .pt(PAD_TOP)
        .pb(PAD_BOTTOM)
        .cursor(Cursor::Default);

    if let Some(err) = &s.terminal.error_banner {
        return container.child(
            col()
                .w_full()
                .h_full()
                .center()
                .gap(10.0)
                .child(text(err.clone()).font(fs_medium(13.0)).color(p.error_fg))
                .child(
                    row()
                        .key("term-retry-spawn")
                        .role("button")
                        .label("Retry")
                        .h(30.0)
                        .px(14.0)
                        .center()
                        .radius(7.0)
                        .cursor(Cursor::Pointer)
                        .fill(p.accent)
                        .on_press_tx(move |s: &mut AppState, tx| {
                            s.terminal.error_banner = None;
                            spawn_default_tab(s);
                            if in_float {
                                tx.local_only();
                            }
                        })
                        .child(text("Start shell").font(fs_medium(12.5)).color(p.accent_fg)),
                ),
        );
    }

    let Some(tab) = s.terminal.active_tab() else {
        return container;
    };

    let ansi = ansi_palette(p);
    let palette_key = p.cache_key();
    let font_size = s.terminal.font_size;
    let font_bits = font_size.to_bits();

    let (
        built_rows,
        grid_cols,
        sub_px,
        has_extra_top_row,
        scrollback_len,
        cursor_pos,
        cursor_style,
        cursor_visible,
        alive,
        exit_code,
    ) = {
        let Ok(core) = tab.session.core.lock() else {
            return container;
        };
        let total = core.grid.total_lines();
        let sb_len = core.grid.scrollback_len();
        let vis_rows = rows as usize;
        let max_scroll = sb_len as f32 * cell_h;
        let scroll_px = tab.scroll_px.clamp(0.0, max_scroll);
        let whole_up = (scroll_px / cell_h).floor() as usize;
        let sub_px = scroll_px - (whole_up as f32 * cell_h);

        // Anchor the bottom edge smoothly: during a live drag resize before the PTY reflows,
        // keep the active cursor line in view instead of scrolling past empty bottom rows.
        let effective_end = if s.terminal.dragging_frame {
            (sb_len + core.grid.cursor_row() + 1).max(vis_rows).min(total)
        } else {
            total
        };
        let bottom_start = effective_end.saturating_sub(vis_rows);
        let top_row = bottom_start.saturating_sub(whole_up);
        let extra_top = sub_px > 0.25 && top_row > 0;
        let start_row = if extra_top { top_row - 1 } else { top_row };
        let count = vis_rows + usize::from(extra_top);

        let mut cache = tab.row_cache.borrow_mut();
        // Keep the existing grid column count stable during live horizontal drag so every
        // row hits `row_cache` with zero Parley re-shaping until `Phase::Up` commits resize.
        let row_cols = if s.terminal.dragging_frame {
            core.grid.cols()
        } else {
            cols as usize
        };
        let mut out_rows = Vec::with_capacity(count);
        for i in 0..count {
            let abs_row = start_row + i;
            let Some(term_row) = core.grid.abs_row(abs_row) else {
                continue;
            };
            let sel_range = tab
                .selection
                .and_then(|sel| sel.row_range(abs_row, row_cols));
            let s_sig = if s.terminal.search_open && !tab.search_matches.is_empty() {
                search_sig_for_row(abs_row, &tab.search_matches, tab.search_index)
            } else {
                0
            };

            let hit = cache.get(&term_row.rev).filter(|c| {
                c.cols == row_cols
                    && c.palette_key == palette_key
                    && c.font_bits == font_bits
                    && c.sel == sel_range
                    && c.search_sig == s_sig
            });
            if let Some(cached) = hit {
                out_rows.push(cached.built.clone());
            } else {
                let built = build_grid_row(
                    term_row,
                    abs_row,
                    row_cols,
                    cell_w,
                    cell_h,
                    font_size,
                    p,
                    &ansi,
                    sel_range,
                    if s.terminal.search_open {
                        &tab.search_matches
                    } else {
                        &[]
                    },
                    tab.search_index,
                );
                cache.insert(
                    term_row.rev,
                    CachedRow {
                        cols: row_cols,
                        palette_key,
                        font_bits,
                        sel: sel_range,
                        search_sig: s_sig,
                        built: built.clone(),
                    },
                );
                out_rows.push(built);
            }
        }
        if cache.len() > count * 3 + 64 {
            let keep: std::collections::HashSet<u64> = (0..count)
                .filter_map(|i| core.grid.abs_row(start_row + i).map(|r| r.rev))
                .collect();
            cache.retain(|rev, _| keep.contains(rev));
        }

        let cursor_abs = sb_len + core.grid.cursor_row();
        let cur_vis_row = cursor_abs.saturating_sub(top_row);
        let cur = (core.grid.cursor_col(), cur_vis_row);
        (
            out_rows,
            row_cols as u16,
            sub_px,
            extra_top,
            sb_len,
            cur,
            core.grid.cursor_style,
            core.grid.cursor_visible,
            core.alive,
            core.exit_code,
        )
    };

    let grid_w = f32::from(grid_cols) * cell_w;
    let grid_h = built_rows.len() as f32 * cell_h;
    let offset_y = if has_extra_top_row {
        sub_px - cell_h
    } else {
        sub_px
    };

    let scrolled_up = tab.scroll_px > 1.0;

    let mut grid_el = grid(grid_cols, cell_w, cell_h, built_rows)
        .key("term-grid")
        .size(grid_w, grid_h)
        .offset(0.0, offset_y)
        .offset_motion(Anim::INSTANT);

    if cursor_visible && !scrolled_up && alive {
        grid_el = grid_el.grid_caret(cursor_pos.0 as u16, cursor_pos.1 as u16);
    }

    // Smoothly animated cursor overlay + native IME anchor
    let cursor_x = cursor_pos.0 as f32 * cell_w;
    let cursor_y = cursor_pos.1 as f32 * cell_h + offset_y;
    let mut screen_stage = el()
        .key("term-screen-stage")
        .w(viewport_w)
        .h(viewport_h)
        .clip_soft(0.0)
        .cursor(Cursor::Text)
        // Mouse wheel: smooth scrollback OR SGR mouse wheel / arrows in alt-screen TUIs
        .on_wheel(move |s: &mut AppState, ev: WheelEvent, tx| {
            let (_, ch) = s.terminal.cell_metrics();
            let Some(tab) = s.terminal.active_tab_mut() else {
                return true;
            };
            let (alt_screen, mouse_mode, sgr_mouse) = tab
                .session
                .core
                .lock()
                .map(|c| (c.grid.alt_screen, c.grid.mouse_mode, c.grid.sgr_mouse))
                .unwrap_or((false, MouseMode::None, false));

            let dy = ev.unrouted_dy.unwrap_or(ev.dy);
            if dy.abs() < 0.01 {
                return true;
            }

            if alt_screen && !ev.mods.shift {
                let up = dy > 0.0;
                if mouse_mode != MouseMode::None && sgr_mouse {
                    let col = ((ev.x / cell_w).floor().max(0.0) as usize) + 1;
                    let row = ((ev.y / ch).floor().max(0.0) as usize) + 1;
                    let btn = if up { 64 } else { 65 };
                    let seq = format!("\x1b[<{btn};{col};{row}M");
                    tab.session.write_bytes(seq.as_bytes());
                } else {
                    // Forward arrow keys for pagers like `less` / `man` / `git log`.
                    let steps = if ev.precise {
                        (dy.abs() / ch).round().clamp(1.0, 5.0) as usize
                    } else {
                        3
                    };
                    let seq = if up { b"\x1b[A" } else { b"\x1b[B" };
                    for _ in 0..steps {
                        tab.session.write_bytes(seq);
                    }
                }
                if in_float {
                    tx.local_only();
                }
                return true;
            }

            let delta_px = if ev.precise {
                dy
            } else if let Some(ticks) = ev.ticks {
                ticks * ch * 3.0
            } else {
                dy.signum() * ch * 3.0
            };
            tab.scroll_by(delta_px, ch, ev.precise);
            if !ev.precise {
                tx.wake_after(Duration::ZERO);
            }
            if in_float {
                tx.local_only();
            }
            true
        })
        // Click / double-click / triple-click / drag selection
        .on_drag(move |s: &mut AppState, d: &mut Drag, tx| {
            let (cw, ch) = s.terminal.cell_metrics();
            if d.phase == Phase::Down {
                s.terminal.focused = true;
                s.terminal.shell_menu_open = false;
                s.terminal.last_activity_clock = s.terminal.clock;
                s.terminal.caret_opacity.snap(1.0);
                tx.blur();
            }
            if in_float {
                tx.local_only();
            }
            let Some(tab) = s.terminal.active_tab_mut() else {
                return;
            };
            let pos = {
                let Ok(core) = tab.session.core.lock() else {
                    return;
                };
                let total = core.grid.total_lines();
                let vis_rows = core.grid.rows();
                let whole_up = (tab.scroll_px / ch).floor() as usize;
                let top_row = total.saturating_sub(vis_rows).saturating_sub(whole_up);
                let rel_row = (d.y / ch).floor().max(0.0) as usize;
                let abs_row = (top_row + rel_row).min(total.saturating_sub(1));
                let col = (d.x / cw).round().clamp(0.0, core.grid.cols() as f32) as usize;
                (abs_row, col, core.grid.cols())
            };
            match d.phase {
                Phase::Down => {
                    if d.clicks >= 3 {
                        tab.selection = Some(Selection {
                            anchor: AbsPos { row: pos.0, col: 0 },
                            head: AbsPos { row: pos.0, col: pos.2 },
                        });
                    } else if d.clicks == 2 {
                        let bounds = tab
                            .session
                            .core
                            .lock()
                            .ok()
                            .and_then(|c| c.grid.word_bounds_at(pos.0, pos.1));
                        if let Some((c0, c1)) = bounds {
                            tab.selection = Some(Selection {
                                anchor: AbsPos { row: pos.0, col: c0 },
                                head: AbsPos { row: pos.0, col: c1 },
                            });
                        }
                    } else {
                        let p = AbsPos { row: pos.0, col: pos.1 };
                        tab.selection = Some(Selection { anchor: p, head: p });
                    }
                    tx.instant();
                }
                Phase::Move => {
                    if let Some(sel) = tab.selection.as_mut() {
                        sel.head = AbsPos { row: pos.0, col: pos.1 };
                    }
                    tx.instant();
                }
                Phase::Up => {
                    if let Some(sel) = tab.selection
                        && sel.is_empty()
                    {
                        tab.selection = None;
                    }
                    tx.instant();
                }
            }
        })
        // Right-click: copy selection if non-empty, otherwise paste clipboard (standard fast terminal UX!)
        .on_secondary_press(move |s: &mut AppState, _pt, tx| {
            s.terminal.focused = true;
            s.terminal.shell_menu_open = false;
            if copy_selection(s, tx) {
                if let Some(tab) = s.terminal.active_tab_mut() {
                    tab.selection = None;
                }
            } else {
                paste_clipboard(tx);
            }
            if in_float {
                tx.local_only();
            }
        })
        .child(grid_el);

    // Animated cursor overlay driven by `Live<f32>` opacity (zero view rebuilds while blinking)
    if cursor_visible && !scrolled_up && alive {
        let cursor_color = p.accent;
        let mut caret_el = match cursor_style {
            CursorStyle::Bar => el()
                .key("term-caret")
                .absolute(cursor_x, cursor_y + 1.5)
                .size(2.0, (cell_h - 3.0).max(8.0))
                .radius(1.0)
                .fill(cursor_color),
            CursorStyle::Underline => el()
                .key("term-caret")
                .absolute(cursor_x, cursor_y + cell_h - 2.5)
                .size(cell_w, 2.5)
                .radius(1.0)
                .fill(cursor_color),
            CursorStyle::Block => {
                if s.terminal.focused {
                    el().key("term-caret")
                        .absolute(cursor_x, cursor_y + 0.5)
                        .size(cell_w, (cell_h - 1.0).max(8.0))
                        .radius(2.5)
                        .fill(cursor_color.alpha(0.36))
                        .border(1.2, cursor_color.alpha(0.9))
                } else {
                    el().key("term-caret")
                        .absolute(cursor_x, cursor_y + 0.5)
                        .size(cell_w, (cell_h - 1.0).max(8.0))
                        .radius(2.5)
                        .border(1.2, cursor_color.alpha(0.65))
                }
            }
        };
        caret_el = if s.terminal.focused {
            caret_el.live_opacity(&s.terminal.caret_opacity)
        } else {
            caret_el.opacity(0.55)
        };
        caret_el = caret_el.frame_motion(if s.terminal.dragging_frame {
            Anim::INSTANT
        } else {
            Anim::from(Spring::new(0.085, 0.0))
        });
        if s.terminal.focused && !s.terminal.search_open {
            caret_el = caret_el
                .ime_cursor()
                .ime_purpose(ImePurpose::Terminal)
                .ime_option_as_alt(true);
        }
        screen_stage = screen_stage.child(caret_el);

        // Live IME composition pill floating right over the caret
        if !s.terminal.ime_preedit.is_empty() {
            screen_stage = screen_stage.child(
                row()
                    .key("term-ime-preedit")
                    .absolute(cursor_x, cursor_y)
                    .h(cell_h)
                    .px(4.0)
                    .center_y()
                    .radius(4.0)
                    .fill(p.surface_overlay)
                    .border(1.0, p.accent)
                    .child(
                        text(s.terminal.ime_preedit.clone())
                            .font(mono_style(font_size, cell_h))
                            .color(p.text),
                    ),
            );
        }
    }

    container = container.child(screen_stage);

    // Sleek vertical scrollback track & draggable thumb on right edge
    if scrollback_len > 0 {
        let max_scroll = scrollback_len as f32 * cell_h;
        let total_lines = (scrollback_len + rows as usize) as f32;
        let track_h = (viewport_h - 4.0).max(32.0);
        let thumb_h = ((rows as f32 / total_lines) * track_h).clamp(24.0, track_h);
        let frac_from_top = 1.0 - (tab.scroll_px / max_scroll.max(1.0)).clamp(0.0, 1.0);
        let thumb_y = frac_from_top * (track_h - thumb_h);

        let scrollbar = el()
            .key("term-scrollbar")
            .pin(None, Some(PAD_TOP + 2.0), Some(5.0), Some(PAD_BOTTOM + 2.0))
            .w(8.0)
            .cursor(Cursor::Default)
            .on_drag(move |s: &mut AppState, d: &mut Drag, tx| {
                let (_, ch) = s.terminal.cell_metrics();
                let Some(tab) = s.terminal.active_tab_mut() else {
                    return;
                };
                let max_s = tab.max_scroll_px(ch);
                if max_s <= 0.0 {
                    return;
                }
                let usable = (d.h - thumb_h).max(1.0);
                let frac_top = ((d.y - thumb_h * 0.5) / usable).clamp(0.0, 1.0);
                let target = (1.0 - frac_top) * max_s;
                tab.target_scroll_px = target;
                tab.scroll_px = target;
                tx.instant();
                if in_float {
                    tx.local_only();
                }
            })
            .child(
                el().key("term-scrollbar-thumb")
                    .absolute(1.5, thumb_y)
                    .size(5.0, thumb_h)
                    .radius(2.5)
                    .fill(if scrolled_up {
                        p.accent.alpha(0.55)
                    } else {
                        p.text_faint.alpha(0.35)
                    })
                    .frame_motion(Anim::INSTANT),
            );
        container = container.child(scrollbar);
    }

    // Floating "Jump to bottom" pill when scrolled up into scrollback
    if scrolled_up {
        let lines_up = (tab.scroll_px / cell_h).round() as usize;
        container = container.child(
            row()
                .key("term-jump-bottom")
                .role("button")
                .label("Jump to latest output")
                .pin(None, None, Some(22.0), Some(14.0))
                .h(28.0)
                .px(11.0)
                .gap(6.0)
                .center_y()
                .radius(14.0)
                .cursor(Cursor::Pointer)
                .fill(p.surface_overlay)
                .border(1.0, p.border_strong)
                .hover(p.hover)
                .box_shadow(Shadow {
                    x: 0.0,
                    y: 4.0,
                    blur: 14.0,
                    spread: 0.0,
                    color: Color::BLACK.alpha(if p.dark { 0.35 } else { 0.14 }),
                    inset: false,
                })
                .transition(
                    Transition::offset(0.0, 10.0)
                        .combined(Transition::opacity())
                        .springs(SpringPair::new(Spring::new(0.2, 0.0), Spring::new(0.15, 0.0))),
                )
                .on_press_tx(move |s: &mut AppState, tx| {
                    if let Some(tab) = s.terminal.active_tab_mut() {
                        tab.target_scroll_px = 0.0;
                    }
                    s.terminal.focused = true;
                    tx.wake_after(Duration::ZERO);
                    if in_float {
                        tx.local_only();
                    }
                })
                .child(icons::down(12.5, p.accent_text))
                .child(
                    text(if lines_up > 0 {
                        format!("{lines_up} lines up")
                    } else {
                        "Bottom".into()
                    })
                    .font(fs_medium(11.5))
                    .color(p.text),
                ),
        );
    }

    // Exited shell banner with 1-click Restart / Close
    if !alive {
        let status = match exit_code {
            Some(0) => "Shell exited (0)".to_string(),
            Some(c) => format!("Shell exited ({c})"),
            None => "Session ended".to_string(),
        };
        let active_idx = s.terminal.active;
        container = container.child(
            row()
                .key("term-exited-bar")
                .pin(None, None, Some(22.0), Some(14.0))
                .h(32.0)
                .px(12.0)
                .gap(10.0)
                .center_y()
                .radius(9.0)
                .cursor(Cursor::Default)
                .fill(p.surface_overlay)
                .border(1.0, p.border_strong)
                .child(text(status).font(fs(12.0)).color(p.text_muted))
                .child(
                    row()
                        .key("term-restart-btn")
                        .role("button")
                        .label("Restart shell")
                        .h(22.0)
                        .px(9.0)
                        .center()
                        .radius(5.0)
                        .cursor(Cursor::Pointer)
                        .fill(p.accent)
                        .on_press_tx(move |s: &mut AppState, tx| {
                            restart_active_tab(s);
                            if in_float {
                                tx.local_only();
                            }
                        })
                        .child(text("Restart").font(fs_medium(11.5)).color(p.accent_fg)),
                )
                .child(
                    row()
                        .key("term-close-exited-btn")
                        .role("button")
                        .label("Close tab")
                        .h(22.0)
                        .px(8.0)
                        .center()
                        .radius(5.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.hover)
                        .on_press_tx(move |s: &mut AppState, tx| {
                            let was_open = s.terminal.open;
                            close_tab(s, active_idx, tx);
                            if in_float && s.terminal.open == was_open {
                                tx.local_only();
                            }
                        })
                        .child(text("Close").font(fs(11.5)).color(p.text_muted)),
                ),
        );
    }

    // Inline Find bar overlay (Ctrl+Shift+F)
    if s.terminal.search_open {
        let match_label = if s.terminal.search_edit.text.trim().is_empty() {
            String::new()
        } else if tab.search_matches.is_empty() {
            "0/0".to_string()
        } else {
            format!("{}/{}", tab.search_index + 1, tab.search_matches.len())
        };
        container = container.child(
            row()
                .key("term-find-bar")
                .pin(None, Some(8.0), Some(20.0), None)
                .h(34.0)
                .w(290.0)
                .px(10.0)
                .gap(6.0)
                .center_y()
                .radius(9.0)
                .continuous_corners()
                .cursor(Cursor::Default)
                .fill(p.surface_overlay)
                .border(1.0, p.border_strong)
                .box_shadow(Shadow {
                    x: 0.0,
                    y: 6.0,
                    blur: 20.0,
                    spread: 0.0,
                    color: Color::BLACK.alpha(if p.dark { 0.42 } else { 0.14 }),
                    inset: false,
                })
                .transition(
                    Transition::offset(0.0, -8.0)
                        .combined(Transition::opacity())
                        .springs(SpringPair::new(Spring::new(0.18, 0.0), Spring::new(0.14, 0.0))),
                )
                .on_press_tx(move |_: &mut AppState, tx| {
                    if in_float {
                        tx.local_only();
                    }
                })
                .child(icons::search(13.5, p.text_muted))
                .child(
                    text_input(&s.terminal.search_edit, fs(12.5))
                        .key("term-search-input")
                        .label("Find in terminal")
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .placeholder("Find in terminal…", p.text_faint)
                        .color(p.text)
                        .local_only(in_float)
                        .on_edit(|s: &mut AppState| &mut s.terminal.search_edit),
                )
                .children((!match_label.is_empty()).then(|| {
                    text(match_label)
                        .font(fs(11.0))
                        .color(if tab.search_matches.is_empty() {
                            p.error_fg
                        } else {
                            p.text_muted
                        })
                }))
                .child(
                    row()
                        .key("term-find-prev")
                        .role("button")
                        .label("Previous match")
                        .size(22.0, 22.0)
                        .center()
                        .radius(5.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.hover)
                        .on_press_tx(move |s: &mut AppState, tx| {
                            step_search(s, false);
                            if in_float {
                                tx.local_only();
                            }
                        })
                        .child(icons::up(12.0, p.text_muted)),
                )
                .child(
                    row()
                        .key("term-find-next")
                        .role("button")
                        .label("Next match")
                        .size(22.0, 22.0)
                        .center()
                        .radius(5.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.hover)
                        .on_press_tx(move |s: &mut AppState, tx| {
                            step_search(s, true);
                            if in_float {
                                tx.local_only();
                            }
                        })
                        .child(icons::down(12.0, p.text_muted)),
                )
                .child(
                    row()
                        .key("term-find-close")
                        .role("button")
                        .label("Close find")
                        .size(22.0, 22.0)
                        .center()
                        .radius(5.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.hover)
                        .on_press_tx(move |s: &mut AppState, tx| {
                            s.terminal.search_open = false;
                            tx.blur();
                            if in_float {
                                tx.local_only();
                            }
                        })
                        .child(icons::close_x(11.5, p.text_muted)),
                ),
        );
    }

    container
}

fn shorten_path(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars {
        return path.to_string();
    }
    let sep = if path.contains('\\') { '\\' } else { '/' };
    let parts: Vec<&str> = path.split(sep).filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        let tail = format!("…{sep}{}{sep}{}", parts[parts.len() - 2], parts[parts.len() - 1]);
        if tail.chars().count() <= max_chars + 6 {
            return tail;
        }
    }
    let keep: String = path.chars().skip(count.saturating_sub(max_chars.saturating_sub(1))).collect();
    format!("…{keep}")
}

fn paths_match(a: &str, b: &Path) -> bool {
    let b_str = b.to_string_lossy();
    let norm = |s: &str| {
        s.trim()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
    };
    #[cfg(windows)]
    {
        norm(a).eq_ignore_ascii_case(&norm(&b_str))
    }
    #[cfg(not(windows))]
    {
        norm(a) == norm(&b_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::state::ViewTab;
    use rune::{Env, Mods};

    fn cmd(c: char) -> KeyEvent {
        KeyEvent {
            key: Key::Command(c),
            mods: Mods {
                ctrl: !cfg!(target_os = "macos"),
                cmd: true,
                ..Default::default()
            },
        }
    }

    fn cmd_shift(c: char) -> KeyEvent {
        KeyEvent {
            key: Key::Command(c),
            mods: Mods {
                ctrl: !cfg!(target_os = "macos"),
                cmd: true,
                shift: true,
                ..Default::default()
            },
        }
    }

    #[test]
    fn ctrl_j_toggles_terminal_and_preserves_sessions_across_hide() {
        let mut rt = crate::build_app()
            .init(AppState::default)
            .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(!rt.state.terminal.open);
        assert!(rt.find("terminal-window").is_none());

        // Press Ctrl+J: opens smoothly and creates initial session.
        rt.key(cmd('j'));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminal.open);
        assert!(rt.state.terminal.focused);
        assert_eq!(rt.state.terminal.active_tab_count(), 1);
        assert!(rt.find("terminal-window").is_some());
        assert!(rt.find("term-grid").is_some());

        // While terminal is focused, app tab shortcuts (e.g. Ctrl+1) stay isolated inside terminal.
        let prev_tab = rt.state.active_tab;
        rt.key(cmd('1'));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active_tab, prev_tab);

        // Ctrl+Shift+T spawns a second tab; Ctrl+Shift+M maximizes; Ctrl+J hides while keeping tabs alive.
        rt.key(cmd_shift('t'));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.terminal.active_tab_count(), 2);

        rt.key(cmd_shift('m'));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.terminal.mode, LayoutMode::Maximized);

        rt.key(cmd('j'));
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert!(!rt.state.terminal.open);
        assert_eq!(rt.state.terminal.active_tab_count(), 2, "hiding keeps live sessions alive");

        // Reopen with Ctrl+J restores the exact same 2 tabs.
        rt.key(cmd('j'));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminal.open);
        assert_eq!(rt.state.terminal.active_tab_count(), 2);
    }

    #[test]
    fn terminal_find_zoom_and_mode_cycle_work_in_headless_runtime() {
        let mut state = AppState::default();
        demo(&mut state);
        let mut rt = crate::build_app()
            .init(move || state)
            .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("term-grid").is_some());

        // Zoom in, out, reset
        let base_font = rt.state.terminal.font_size;
        rt.key(cmd('='));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminal.font_size > base_font);
        rt.key(cmd('0'));
        rt.frame(1.0 / 60.0);
        assert!((rt.state.terminal.font_size - DEFAULT_FONT_SIZE).abs() < 0.01);

        // Open find bar with Ctrl+Shift+F and search demo output
        rt.key(cmd_shift('f'));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminal.search_open);
        assert!(rt.find("term-find-bar").is_some());
        rt.key(KeyEvent::from(Key::Text("cargo".into())));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.terminal.active_tab().unwrap().search_matches.is_empty());

        // Escape closes find bar without closing terminal
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.terminal.search_open);
        assert!(rt.state.terminal.open);

        // Clicking layout mode button cycles Docked -> Floating -> Maximized -> Docked
        let (x, y) = rt.find("term-btn-mode").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.terminal.mode, LayoutMode::Floating);

        let (x, y) = rt.find("term-btn-mode").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.terminal.mode, LayoutMode::Maximized);

        let (x, y) = rt.find("term-btn-mode").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.terminal.mode, LayoutMode::Docked);

        // Clicking titlebar terminal button hides it, and normal shortcuts work again
        let (tx_x, tx_y) = rt.find("btn-terminal").unwrap();
        rt.pointer_down(tx_x, tx_y);
        rt.pointer_up(tx_x, tx_y);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.terminal.open);

        rt.key(cmd('3'));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active_tab, ViewTab::History);
    }

    #[test]
    fn shell_exit_auto_closes_tab_and_last_tab_closes_window() {
        let mut rt = crate::build_app()
            .init(AppState::default)
            .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // Open terminal with two tabs.
        rt.key(cmd('j'));
        rt.frame(1.0 / 60.0);
        rt.key(cmd_shift('t'));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.terminal.active_tab_count(), 2);

        // First tab exits cleanly -> removes only that tab, keeps terminal open on remaining tab.
        {
            let mut core = rt.state.terminal.tabs[1].session.core.lock().unwrap();
            core.alive = false;
            core.exit_code = Some(0);
        }
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminal.open);
        assert_eq!(rt.state.terminal.active_tab_count(), 1);

        // Last tab exits cleanly -> smoothly auto-closes the terminal window.
        {
            let mut core = rt.state.terminal.tabs[0].session.core.lock().unwrap();
            core.alive = false;
            core.exit_code = Some(0);
        }
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.terminal.open);
        assert_eq!(rt.state.terminal.active_tab_count(), 0);
    }

    #[test]
    fn idle_terminal_poll_triggers_zero_view_rebuilds() {
        let mut state = AppState::default();
        demo(&mut state);
        let mut tx = Tx::default();
        // First poll settles theme sync.
        let _ = poll(&mut state, 1.0, &mut tx);
        // Subsequent idle polls must return false (never forcing full UI view rebuilds).
        for step in 1..20 {
            let mut tx = Tx::default();
            let changed = poll(&mut state, 1.0 + step as f64 * 0.6, &mut tx);
            assert!(!changed, "idle terminal poll should not trigger full view rebuilds");
        }
    }

    #[test]
    fn activity_continues_refreshing_while_dragging_terminal_resize() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        state.active_tab = ViewTab::Activity;
        demo(&mut state);
        let mut rt = crate::build_app()
            .init(move || state)
            .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // Start dragging the docked terminal's top resize handle (and keep mouse held down).
        let (gx, gy) = rt.find("term-dock-resize").expect("dock resize grip");
        rt.pointer_down(gx, gy);
        rt.pointer_move(gx, gy - 40.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminal.is_dragging());

        // While the resize drag is STILL held down, push a fresh Activity monitor sample
        // with a distinctive CPU value and verify the rendered Activity view updates live.
        let mut sample = rt
            .state
            .local
            .monitor_sample
            .as_deref()
            .cloned()
            .expect("demo sample");
        sample.cpu_pct = 91.0;
        let hello = rt.state.local.mon.hello.clone().unwrap_or_default();
        rt.state
            .show_demo_sample(MachineTab::Local, sample, hello, "WORKSTATION");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminal.is_dragging());

        let all_text = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.text)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            all_text.contains("91%"),
            "expected Activity view to refresh to 91% while resizing terminal, got: {all_text}"
        );

        rt.pointer_up(gx, gy - 40.0);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.terminal.is_dragging());
    }
}
