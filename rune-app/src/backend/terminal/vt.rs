//! VT100 / VT220 / xterm-256color / 24-bit TrueColor terminal emulator.
//!
//! Designed for zero-flicker, row-cached GPU rendering via `rune::grid`:
//! - Every row carries a monotonic `rev: u64` bumped only when its cells or wrap flag change.
//! - Deferred right-margin wrap (VT100 `xenl`) so full-width lines and TUIs never spuriously scroll.
//! - Primary + alternate screen buffers, scrollback ring (5,000 lines), scroll regions (`DECSTBM`),
//!   UTF-8 streaming decoder, wide-char & combining-mark handling, synchronized output (`?2026`),
//!   OSC 0/2 titles, OSC 7 & OSC 9;9 working directory tracking, OSC 52 clipboard, DA1/DSR replies,
//!   search across scrollback + screen, and character/word/line selection extraction.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

pub const MAX_SCROLLBACK: usize = 5_000;
const MAX_OSC_BYTES: usize = 65_536;
const MAX_SYNC_HOLD: Duration = Duration::from_millis(120);

/// Foreground / background color attached to a terminal cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TermColor {
    #[default]
    Default,
    /// Standard 0..15 ANSI, 16..231 6x6x6 cube, 232..255 grayscale ramp.
    Indexed(u8),
    /// 24-bit TrueColor sRGB.
    Rgb(u8, u8, u8),
}

/// Bitflags for cell text attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellFlags(pub u16);

impl CellFlags {
    pub const EMPTY: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const DIM: Self = Self(1 << 1);
    pub const ITALIC: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);
    pub const DOUBLE_UNDERLINE: Self = Self(1 << 4);
    pub const CURLY_UNDERLINE: Self = Self(1 << 5);
    pub const STRIKE: Self = Self(1 << 6);
    pub const INVERSE: Self = Self(1 << 7);
    pub const HIDDEN: Self = Self(1 << 8);
    pub const WIDE: Self = Self(1 << 9);
    pub const WIDE_CONT: Self = Self(1 << 10);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

/// Visual cursor style controlled by `DECSCUSR` (`CSI Ps SP q`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorStyle {
    #[default]
    Bar,
    Block,
    Underline,
}

/// One cell on the terminal grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: TermColor,
    pub bg: TermColor,
    pub flags: CellFlags,
}

impl Default for Cell {
    #[inline]
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: TermColor::Default,
            bg: TermColor::Default,
            flags: CellFlags::EMPTY,
        }
    }
}

impl Cell {
    #[inline]
    fn blank_with_bg(bg: TermColor) -> Self {
        Self {
            ch: ' ',
            fg: TermColor::Default,
            bg,
            flags: CellFlags::EMPTY,
        }
    }
}

/// One row of cells with a monotonic revision counter for GPU row caching.
#[derive(Debug, Clone)]
pub struct TermRow {
    pub cells: Vec<Cell>,
    /// Combining characters attached to a cell column (empty for virtually all rows).
    pub combining: Option<Box<HashMap<u16, String>>>,
    /// True when the line soft-wrapped onto the following row.
    pub wraps: bool,
    /// Bumped whenever any cell or wrap flag in this row changes.
    pub rev: u64,
}

impl TermRow {
    fn blank(cols: usize, rev: u64, bg: TermColor) -> Self {
        Self {
            cells: vec![Cell::blank_with_bg(bg); cols],
            combining: None,
            wraps: false,
            rev,
        }
    }

    fn reset(&mut self, cols: usize, rev: u64, bg: TermColor) {
        self.cells.clear();
        self.cells.resize(cols, Cell::blank_with_bg(bg));
        self.combining = None;
        self.wraps = false;
        self.rev = rev;
    }

    pub fn combining_at(&self, col: usize) -> Option<&str> {
        self.combining
            .as_deref()
            .and_then(|m| m.get(&(col as u16)))
            .map(String::as_str)
    }

    fn clear_combining_at(&mut self, col: usize) {
        if let Some(map) = self.combining.as_deref_mut() {
            map.remove(&(col as u16));
            if map.is_empty() {
                self.combining = None;
            }
        }
    }

    fn push_combining(&mut self, col: usize, ch: char) {
        let map = self.combining.get_or_insert_with(|| Box::new(HashMap::new()));
        let entry = map.entry(col as u16).or_default();
        if entry.len() < 16 {
            entry.push(ch);
        }
    }

    /// Extracts plain trimmed text for this row (used by tests).
    #[cfg(test)]
    pub fn plain_text(&self) -> String {
        let mut out = String::with_capacity(self.cells.len());
        for (col, cell) in self.cells.iter().enumerate() {
            if cell.flags.contains(CellFlags::WIDE_CONT) {
                continue;
            }
            out.push(cell.ch);
            if let Some(extra) = self.combining_at(col) {
                out.push_str(extra);
            }
        }
        let trimmed_len = out.trim_end_matches(' ').len();
        out.truncate(trimmed_len);
        out
    }

    /// Extracts plain text across `col_start..col_end` (exclusive).
    pub fn slice_text(&self, col_start: usize, col_end: usize, trim_right: bool) -> String {
        let start = col_start.min(self.cells.len());
        let end = col_end.min(self.cells.len());
        if start >= end {
            return String::new();
        }
        let mut out = String::with_capacity(end - start);
        for col in start..end {
            let cell = &self.cells[col];
            if cell.flags.contains(CellFlags::WIDE_CONT) {
                continue;
            }
            out.push(cell.ch);
            if let Some(extra) = self.combining_at(col) {
                out.push_str(extra);
            }
        }
        if trim_right {
            let trimmed_len = out.trim_end_matches(' ').len();
            out.truncate(trimmed_len);
        }
        out
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Cursor {
    col: usize,
    row: usize,
    fg: TermColor,
    bg: TermColor,
    flags: CellFlags,
    wrap_pending: bool,
    origin_mode: bool,
    g0_dec_graphics: bool,
    g1_dec_graphics: bool,
    use_g1: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    OscString,
    OscEsc,
    DcsPassthrough,
    DcsEsc,
    SosPmApc,
    SosPmApcEsc,
}

/// Active mouse reporting mode requested by the running TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseMode {
    #[default]
    None,
    Press,
    ButtonMotion,
    AnyMotion,
}

/// A search hit in absolute line coordinates (`0..scrollback.len() + rows`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub abs_row: usize,
    pub col_start: usize,
    pub col_end: usize,
}

/// A cell coordinate in absolute line coordinates (`0..scrollback.len() + rows`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AbsPos {
    pub row: usize,
    pub col: usize,
}

/// Active text selection in absolute line coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: AbsPos,
    pub head: AbsPos,
}

impl Selection {
    pub fn ordered(self) -> (AbsPos, AbsPos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(self) -> bool {
        self.anchor == self.head
    }

    /// Selected column range `[start, end)` on absolute row `abs_row`, if any.
    pub fn row_range(self, abs_row: usize, cols: usize) -> Option<(usize, usize)> {
        let (start, end) = self.ordered();
        if abs_row < start.row || abs_row > end.row {
            return None;
        }
        let c0 = if abs_row == start.row { start.col } else { 0 };
        let c1 = if abs_row == end.row { end.col } else { cols };
        (c1 > c0).then_some((c0.min(cols), c1.min(cols)))
    }
}

/// Complete terminal screen state + VT parser.
pub struct TerminalGrid {
    cols: usize,
    rows: usize,
    grid: Vec<TermRow>,
    scrollback: VecDeque<TermRow>,
    alt_grid: Option<Vec<TermRow>>,
    alt_saved_cursor: Option<Cursor>,
    cursor: Cursor,
    saved_cursor: Cursor,
    scroll_top: usize,
    scroll_bottom: usize,
    tab_stops: Vec<bool>,
    rev_counter: u64,
    screen_rev: u64,

    // Terminal modes
    pub alt_screen: bool,
    pub cursor_visible: bool,
    pub cursor_blink: bool,
    pub cursor_style: CursorStyle,
    pub auto_wrap: bool,
    pub app_cursor_keys: bool,
    pub bracketed_paste: bool,
    pub focus_reporting: bool,
    pub mouse_mode: MouseMode,
    pub sgr_mouse: bool,
    pub insert_mode: bool,
    pub newline_mode: bool,

    // Synchronized output (?2026)
    sync_output: bool,
    sync_started: Option<Instant>,

    // Metadata & side effects
    pub title: String,
    pub cwd: Option<String>,
    pub bell_seq: u64,
    pub pending_clipboard: Option<String>,
    pending_replies: Vec<u8>,
    /// Theme RGB hints `(fg, bg)` used to answer OSC 10/11 queries accurately.
    pub theme_fg_rgb: (u8, u8, u8),
    pub theme_bg_rgb: (u8, u8, u8),

    // Parser state
    state: ParseState,
    params: Vec<Vec<u16>>,
    cur_param: u16,
    has_cur_param: bool,
    private_prefix: Option<u8>,
    intermediate: Option<u8>,
    osc_buf: Vec<u8>,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_expected: usize,
    last_char: char,
}

impl TerminalGrid {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let mut rev_counter = 1u64;
        let mut grid = Vec::with_capacity(rows);
        for _ in 0..rows {
            grid.push(TermRow::blank(cols, rev_counter, TermColor::Default));
            rev_counter += 1;
        }
        let tab_stops = default_tab_stops(cols);
        Self {
            cols,
            rows,
            grid,
            scrollback: VecDeque::with_capacity(256),
            alt_grid: None,
            alt_saved_cursor: None,
            cursor: Cursor::default(),
            saved_cursor: Cursor::default(),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            tab_stops,
            rev_counter,
            screen_rev: 1,
            alt_screen: false,
            cursor_visible: true,
            cursor_blink: true,
            cursor_style: CursorStyle::Bar,
            auto_wrap: true,
            app_cursor_keys: false,
            bracketed_paste: false,
            focus_reporting: false,
            mouse_mode: MouseMode::None,
            sgr_mouse: false,
            insert_mode: false,
            newline_mode: false,
            sync_output: false,
            sync_started: None,
            title: String::new(),
            cwd: None,
            bell_seq: 0,
            pending_clipboard: None,
            pending_replies: Vec::new(),
            theme_fg_rgb: (0xe6, 0xe8, 0xee),
            theme_bg_rgb: (0x11, 0x13, 0x18),
            state: ParseState::Ground,
            params: Vec::with_capacity(16),
            cur_param: 0,
            has_cur_param: false,
            private_prefix: None,
            intermediate: None,
            osc_buf: Vec::with_capacity(256),
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            last_char: ' ',
        }
    }

    #[inline]
    pub fn cols(&self) -> usize {
        self.cols
    }

    #[inline]
    pub fn rows(&self) -> usize {
        self.rows
    }

    #[inline]
    pub fn scrollback_len(&self) -> usize {
        if self.alt_screen {
            0
        } else {
            self.scrollback.len()
        }
    }

    #[inline]
    pub fn total_lines(&self) -> usize {
        self.scrollback_len() + self.rows
    }

    #[inline]
    pub fn cursor_col(&self) -> usize {
        self.cursor.col.min(self.cols.saturating_sub(1))
    }

    #[inline]
    pub fn cursor_row(&self) -> usize {
        self.cursor.row.min(self.rows.saturating_sub(1))
    }

    #[inline]
    pub fn screen_rev(&self) -> u64 {
        self.screen_rev
    }

    /// True while a TUI holds `?2026` synchronized output active (bounded to 120ms).
    pub fn is_sync_paused(&self) -> bool {
        self.sync_output
            && self
                .sync_started
                .is_some_and(|t| t.elapsed() < MAX_SYNC_HOLD)
    }

    /// Drains any terminal query replies (DA1, DSR, OSC 10/11) to be written back to the PTY.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_replies)
    }

    /// Returns a row by absolute index (`0..total_lines()`).
    pub fn abs_row(&self, abs_idx: usize) -> Option<&TermRow> {
        let sb = self.scrollback_len();
        if abs_idx < sb {
            self.scrollback.get(abs_idx)
        } else {
            self.grid.get(abs_idx - sb)
        }
    }

    #[inline]
    fn next_rev(&mut self) -> u64 {
        self.rev_counter = self.rev_counter.wrapping_add(1).max(1);
        self.rev_counter
    }

    #[inline]
    fn bump_row(&mut self, row: usize) {
        let rev = self.next_rev();
        if let Some(r) = self.grid.get_mut(row) {
            r.rev = rev;
        }
    }

    /// Clears the screen and scrollback history (e.g. Ctrl+Shift+K).
    pub fn clear_all(&mut self) {
        self.scrollback.clear();
        let bg = self.cursor.bg;
        for row in 0..self.rows {
            let rev = self.next_rev();
            self.grid[row].reset(self.cols, rev, bg);
        }
        self.cursor.col = 0;
        self.cursor.row = 0;
        self.cursor.wrap_pending = false;
        self.screen_rev = self.screen_rev.wrapping_add(1);
    }

    /// Resizes the terminal grid, preserving scrollback and keeping the cursor in bounds.
    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.clamp(2, 500);
        let new_rows = new_rows.clamp(1, 200);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }

        // Resize visible rows horizontally.
        for r in 0..self.grid.len() {
            let rev = self.next_rev();
            resize_row(&mut self.grid[r], new_cols, rev);
        }
        if let Some(alt) = self.alt_grid.as_mut() {
            for r in alt.iter_mut() {
                self.rev_counter = self.rev_counter.wrapping_add(1).max(1);
                resize_row(r, new_cols, self.rev_counter);
            }
        }

        // Adjust vertical height on the active screen.
        if new_rows < self.rows {
            let shrink = self.rows - new_rows;
            // Push top lines into scrollback only if cursor would fall below the new bottom.
            let overflow = (self.cursor.row + 1).saturating_sub(new_rows);
            let push_top = overflow.min(shrink);
            for _ in 0..push_top {
                if !self.grid.is_empty() {
                    let top = self.grid.remove(0);
                    if !self.alt_screen {
                        self.push_scrollback(top);
                    }
                }
            }
            self.cursor.row = self.cursor.row.saturating_sub(push_top);
            self.grid.truncate(new_rows);
        } else if new_rows > self.rows {
            let grow = new_rows - self.rows;
            let mut pulled = 0usize;
            if !self.alt_screen {
                // Pull recent scrollback lines back into view so growing the drawer reveals history naturally.
                while pulled < grow {
                    if let Some(mut line) = self.scrollback.pop_back() {
                        let rev = self.next_rev();
                        resize_row(&mut line, new_cols, rev);
                        self.grid.insert(0, line);
                        self.cursor.row += 1;
                        pulled += 1;
                    } else {
                        break;
                    }
                }
            }
            while self.grid.len() < new_rows {
                let rev = self.next_rev();
                self.grid.push(TermRow::blank(new_cols, rev, TermColor::Default));
            }
        }

        self.cols = new_cols;
        self.rows = new_rows;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.tab_stops = default_tab_stops(new_cols);
        self.cursor.col = self.cursor.col.min(new_cols - 1);
        self.cursor.row = self.cursor.row.min(new_rows - 1);
        self.cursor.wrap_pending = false;
        self.screen_rev = self.screen_rev.wrapping_add(1);
    }

    fn push_scrollback(&mut self, row: TermRow) {
        if self.scrollback.len() >= MAX_SCROLLBACK {
            self.scrollback.pop_front();
        }
        self.scrollback.push_back(row);
    }

    /// Feeds raw PTY output bytes into the emulator.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        for &b in bytes {
            self.process_byte(b);
        }
        self.screen_rev = self.screen_rev.wrapping_add(1);
    }

    #[inline]
    fn process_byte(&mut self, b: u8) {
        // Complete any in-progress multi-byte UTF-8 sequence when in Ground state.
        if self.utf8_expected > 0 {
            if self.state == ParseState::Ground && (b & 0xC0) == 0x80 {
                self.utf8_buf[self.utf8_len] = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_expected {
                    let len = self.utf8_len;
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    let ch = std::str::from_utf8(&self.utf8_buf[..len])
                        .ok()
                        .and_then(|s| s.chars().next())
                        .unwrap_or('\u{FFFD}');
                    self.put_char(ch);
                }
                return;
            } else {
                // Invalid continuation: emit replacement and re-process `b`.
                self.utf8_len = 0;
                self.utf8_expected = 0;
                if self.state == ParseState::Ground {
                    self.put_char('\u{FFFD}');
                }
            }
        }

        // Global ESC / CAN / SUB handling across states (except inside OSC/DCS/APC where ESC \ is ST).
        match self.state {
            ParseState::OscString => {
                match b {
                    0x07 => {
                        self.dispatch_osc();
                        self.state = ParseState::Ground;
                    }
                    0x1B => {
                        self.state = ParseState::OscEsc;
                    }
                    0x18 | 0x1A => {
                        self.osc_buf.clear();
                        self.state = ParseState::Ground;
                    }
                    _ => {
                        if self.osc_buf.len() < MAX_OSC_BYTES {
                            self.osc_buf.push(b);
                        }
                    }
                }
                return;
            }
            ParseState::OscEsc => {
                if b == b'\\' {
                    self.dispatch_osc();
                    self.state = ParseState::Ground;
                } else {
                    self.osc_buf.clear();
                    self.state = ParseState::Escape;
                    self.handle_escape(b);
                }
                return;
            }
            ParseState::DcsPassthrough => {
                if b == 0x1B {
                    self.state = ParseState::DcsEsc;
                } else if b == 0x18 || b == 0x1A {
                    self.state = ParseState::Ground;
                }
                return;
            }
            ParseState::DcsEsc => {
                if b == b'\\' {
                    self.state = ParseState::Ground;
                } else {
                    self.state = ParseState::Escape;
                    self.handle_escape(b);
                }
                return;
            }
            ParseState::SosPmApc => {
                if b == 0x1B {
                    self.state = ParseState::SosPmApcEsc;
                } else if b == 0x18 || b == 0x1A {
                    self.state = ParseState::Ground;
                }
                return;
            }
            ParseState::SosPmApcEsc => {
                if b == b'\\' {
                    self.state = ParseState::Ground;
                } else {
                    self.state = ParseState::Escape;
                    self.handle_escape(b);
                }
                return;
            }
            _ => {}
        }

        // C0 controls execute immediately in Ground, Escape, and CSI states.
        if b < 0x20 {
            match b {
                0x1B => {
                    self.state = ParseState::Escape;
                    self.intermediate = None;
                    self.private_prefix = None;
                }
                0x18 | 0x1A => {
                    self.state = ParseState::Ground;
                }
                _ => self.execute_c0(b),
            }
            return;
        }
        if b == 0x7F {
            // DEL is ignored in VT streams.
            return;
        }

        match self.state {
            ParseState::Ground => self.handle_ground(b),
            ParseState::Escape => self.handle_escape(b),
            ParseState::EscapeIntermediate => self.handle_escape_intermediate(b),
            ParseState::CsiEntry | ParseState::CsiParam => self.handle_csi_param(b),
            ParseState::CsiIntermediate => self.handle_csi_intermediate(b),
            ParseState::CsiIgnore => {
                if (0x40..=0x7E).contains(&b) {
                    self.state = ParseState::Ground;
                }
            }
            ParseState::OscString
            | ParseState::OscEsc
            | ParseState::DcsPassthrough
            | ParseState::DcsEsc
            | ParseState::SosPmApc
            | ParseState::SosPmApcEsc => unreachable!(),
        }
    }

    #[inline]
    fn handle_ground(&mut self, b: u8) {
        if b < 0x80 {
            let ch = self.map_charset(b as char);
            self.put_char(ch);
        } else if (b & 0xE0) == 0xC0 {
            self.utf8_buf[0] = b;
            self.utf8_len = 1;
            self.utf8_expected = 2;
        } else if (b & 0xF0) == 0xE0 {
            self.utf8_buf[0] = b;
            self.utf8_len = 1;
            self.utf8_expected = 3;
        } else if (b & 0xF8) == 0xF0 {
            self.utf8_buf[0] = b;
            self.utf8_len = 1;
            self.utf8_expected = 4;
        } else {
            self.put_char('\u{FFFD}');
        }
    }

    fn execute_c0(&mut self, b: u8) {
        match b {
            0x07 => {
                self.bell_seq = self.bell_seq.wrapping_add(1);
            }
            0x08 => {
                // BS
                self.cursor.wrap_pending = false;
                if self.cursor.col > 0 {
                    self.cursor.col -= 1;
                }
            }
            0x09 => {
                // HT
                self.cursor.wrap_pending = false;
                let mut col = self.cursor.col + 1;
                while col < self.cols {
                    if self.tab_stops.get(col).copied().unwrap_or(false) {
                        break;
                    }
                    col += 1;
                }
                self.cursor.col = col.min(self.cols - 1);
            }
            0x0A | 0x0B | 0x0C => {
                // LF, VT, FF
                self.line_feed();
                if self.newline_mode {
                    self.cursor.col = 0;
                }
            }
            0x0D => {
                // CR
                self.cursor.col = 0;
                self.cursor.wrap_pending = false;
            }
            0x0E => {
                // SO: invoke G1
                self.cursor.use_g1 = true;
            }
            0x0F => {
                // SI: invoke G0
                self.cursor.use_g1 = false;
            }
            _ => {}
        }
    }

    fn handle_escape(&mut self, b: u8) {
        match b {
            b'[' => {
                self.state = ParseState::CsiEntry;
                self.params.clear();
                self.cur_param = 0;
                self.has_cur_param = false;
                self.private_prefix = None;
                self.intermediate = None;
            }
            b']' => {
                self.state = ParseState::OscString;
                self.osc_buf.clear();
            }
            b'P' => {
                self.state = ParseState::DcsPassthrough;
            }
            b'X' | b'^' | b'_' => {
                self.state = ParseState::SosPmApc;
            }
            b' ' | b'#' | b'%' | b'(' | b')' | b'*' | b'+' => {
                self.intermediate = Some(b);
                self.state = ParseState::EscapeIntermediate;
            }
            b'7' => {
                // DECSC
                self.saved_cursor = self.cursor;
                self.state = ParseState::Ground;
            }
            b'8' => {
                // DECRC
                self.restore_cursor();
                self.state = ParseState::Ground;
            }
            b'D' => {
                // IND
                self.line_feed();
                self.state = ParseState::Ground;
            }
            b'E' => {
                // NEL
                self.cursor.col = 0;
                self.line_feed();
                self.state = ParseState::Ground;
            }
            b'H' => {
                // HTS
                if self.cursor.col < self.tab_stops.len() {
                    self.tab_stops[self.cursor.col] = true;
                }
                self.state = ParseState::Ground;
            }
            b'M' => {
                // RI
                self.reverse_index();
                self.state = ParseState::Ground;
            }
            b'c' => {
                // RIS (Full Reset)
                let (cols, rows) = (self.cols, self.rows);
                let (fg, bg) = (self.theme_fg_rgb, self.theme_bg_rgb);
                *self = Self::new(cols, rows);
                self.theme_fg_rgb = fg;
                self.theme_bg_rgb = bg;
            }
            b'=' | b'>' | b'\\' => {
                self.state = ParseState::Ground;
            }
            _ => {
                self.state = ParseState::Ground;
            }
        }
    }

    fn handle_escape_intermediate(&mut self, b: u8) {
        if (0x20..=0x2F).contains(&b) {
            return;
        }
        match (self.intermediate, b) {
            (Some(b'('), b'0') => self.cursor.g0_dec_graphics = true,
            (Some(b'('), _) => self.cursor.g0_dec_graphics = false,
            (Some(b')'), b'0') => self.cursor.g1_dec_graphics = true,
            (Some(b')'), _) => self.cursor.g1_dec_graphics = false,
            (Some(b'#'), b'8') => {
                // DECALN: fill screen with 'E'
                for r in 0..self.rows {
                    let rev = self.next_rev();
                    for c in &mut self.grid[r].cells {
                        *c = Cell {
                            ch: 'E',
                            fg: TermColor::Default,
                            bg: TermColor::Default,
                            flags: CellFlags::EMPTY,
                        };
                    }
                    self.grid[r].rev = rev;
                }
            }
            _ => {}
        }
        self.state = ParseState::Ground;
    }

    fn handle_csi_param(&mut self, b: u8) {
        match b {
            b'0'..=b'9' => {
                self.state = ParseState::CsiParam;
                self.cur_param = self.cur_param.saturating_mul(10).saturating_add((b - b'0') as u16);
                self.has_cur_param = true;
            }
            b';' => {
                self.state = ParseState::CsiParam;
                self.push_param_group(true);
            }
            b':' => {
                self.state = ParseState::CsiParam;
                self.push_param_group(false);
            }
            b'?' | b'>' | b'=' | b'<' => {
                if self.state == ParseState::CsiEntry && self.private_prefix.is_none() {
                    self.private_prefix = Some(b);
                    self.state = ParseState::CsiParam;
                } else {
                    self.state = ParseState::CsiIgnore;
                }
            }
            0x20..=0x2F => {
                self.intermediate = Some(b);
                self.state = ParseState::CsiIntermediate;
            }
            0x40..=0x7E => {
                if self.has_cur_param || !self.params.is_empty() {
                    self.finalize_cur_param();
                }
                self.dispatch_csi(b);
                self.state = ParseState::Ground;
            }
            _ => {
                self.state = ParseState::CsiIgnore;
            }
        }
    }

    fn handle_csi_intermediate(&mut self, b: u8) {
        match b {
            0x20..=0x2F => {
                self.intermediate = Some(b);
            }
            0x40..=0x7E => {
                if self.has_cur_param || !self.params.is_empty() {
                    self.finalize_cur_param();
                }
                self.dispatch_csi(b);
                self.state = ParseState::Ground;
            }
            _ => {
                self.state = ParseState::CsiIgnore;
            }
        }
    }

    fn push_param_group(&mut self, new_group: bool) {
        if self.params.len() >= 32 {
            self.cur_param = 0;
            self.has_cur_param = false;
            return;
        }
        let val = if self.has_cur_param { self.cur_param } else { 0 };
        if self.params.is_empty() {
            self.params.push(vec![val]);
        } else if let Some(last) = self.params.last_mut() {
            last.push(val);
        }
        if new_group && self.params.len() < 32 {
            self.params.push(Vec::new());
        }
        self.cur_param = 0;
        self.has_cur_param = false;
    }

    fn finalize_cur_param(&mut self) {
        let val = if self.has_cur_param { self.cur_param } else { 0 };
        if self.params.is_empty() {
            self.params.push(vec![val]);
        } else if let Some(last) = self.params.last_mut() {
            last.push(val);
        }
        self.cur_param = 0;
        self.has_cur_param = false;
    }

    #[inline]
    fn param(&self, idx: usize, default: usize) -> usize {
        self.params
            .get(idx)
            .and_then(|g| g.first().copied())
            .map(|v| if v == 0 { default } else { v as usize })
            .unwrap_or(default)
    }

    #[inline]
    fn param_raw(&self, idx: usize) -> u16 {
        self.params
            .get(idx)
            .and_then(|g| g.first().copied())
            .unwrap_or(0)
    }

    fn dispatch_csi(&mut self, final_byte: u8) {
        match (self.private_prefix, self.intermediate, final_byte) {
            (None, None, b'A') => {
                // CUU
                let n = self.param(0, 1);
                let top = if self.cursor.row >= self.scroll_top {
                    self.scroll_top
                } else {
                    0
                };
                self.cursor.row = self.cursor.row.saturating_sub(n).max(top);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'B' | b'e') => {
                // CUD / VPR
                let n = self.param(0, 1);
                let bot = if self.cursor.row <= self.scroll_bottom {
                    self.scroll_bottom
                } else {
                    self.rows - 1
                };
                self.cursor.row = (self.cursor.row + n).min(bot);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'C' | b'a') => {
                // CUF / HPR
                let n = self.param(0, 1);
                self.cursor.col = (self.cursor.col + n).min(self.cols - 1);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'D') => {
                // CUB
                let n = self.param(0, 1);
                self.cursor.col = self.cursor.col.saturating_sub(n);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'E') => {
                // CNL
                let n = self.param(0, 1);
                self.cursor.col = 0;
                self.cursor.row = (self.cursor.row + n).min(self.rows - 1);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'F') => {
                // CPL
                let n = self.param(0, 1);
                self.cursor.col = 0;
                self.cursor.row = self.cursor.row.saturating_sub(n);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'G' | b'`') => {
                // CHA / HPA
                let col = self.param(0, 1).saturating_sub(1);
                self.cursor.col = col.min(self.cols - 1);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'H' | b'f') => {
                // CUP / HVP
                let row = self.param(0, 1).saturating_sub(1);
                let col = self.param(1, 1).saturating_sub(1);
                let target_row = if self.cursor.origin_mode {
                    (self.scroll_top + row).min(self.scroll_bottom)
                } else {
                    row.min(self.rows - 1)
                };
                self.cursor.row = target_row;
                self.cursor.col = col.min(self.cols - 1);
                self.cursor.wrap_pending = false;
            }
            (None, None, b'I') => {
                // CHT
                let n = self.param(0, 1);
                for _ in 0..n {
                    self.execute_c0(0x09);
                }
            }
            (None, None, b'Z') => {
                // CBT
                let n = self.param(0, 1);
                self.cursor.wrap_pending = false;
                for _ in 0..n {
                    let mut col = self.cursor.col;
                    while col > 0 {
                        col -= 1;
                        if self.tab_stops.get(col).copied().unwrap_or(false) {
                            break;
                        }
                    }
                    self.cursor.col = col;
                }
            }
            (None, None, b'd') => {
                // VPA
                let row = self.param(0, 1).saturating_sub(1);
                let target_row = if self.cursor.origin_mode {
                    (self.scroll_top + row).min(self.scroll_bottom)
                } else {
                    row.min(self.rows - 1)
                };
                self.cursor.row = target_row;
                self.cursor.wrap_pending = false;
            }
            (None, None, b'J') => {
                // ED (Erase Display)
                match self.param_raw(0) {
                    0 => self.erase_below(),
                    1 => self.erase_above(),
                    2 => self.erase_screen(),
                    3 => {
                        self.scrollback.clear();
                        self.erase_screen();
                    }
                    _ => {}
                }
            }
            (None, None, b'K') => {
                // EL (Erase Line)
                match self.param_raw(0) {
                    0 => self.erase_line_range(self.cursor.col, self.cols),
                    1 => self.erase_line_range(0, (self.cursor.col + 1).min(self.cols)),
                    2 => self.erase_line_range(0, self.cols),
                    _ => {}
                }
            }
            (None, None, b'X') => {
                // ECH (Erase Characters)
                let n = self.param(0, 1);
                let end = (self.cursor.col + n).min(self.cols);
                self.erase_line_range(self.cursor.col, end);
            }
            (None, None, b'L') => {
                // IL (Insert Lines)
                if self.cursor.row >= self.scroll_top && self.cursor.row <= self.scroll_bottom {
                    let n = self.param(0, 1).min(self.scroll_bottom - self.cursor.row + 1);
                    self.scroll_region_down(self.cursor.row, self.scroll_bottom, n);
                    self.cursor.col = 0;
                    self.cursor.wrap_pending = false;
                }
            }
            (None, None, b'M') => {
                // DL (Delete Lines)
                if self.cursor.row >= self.scroll_top && self.cursor.row <= self.scroll_bottom {
                    let n = self.param(0, 1).min(self.scroll_bottom - self.cursor.row + 1);
                    self.scroll_region_up(self.cursor.row, self.scroll_bottom, n, false);
                    self.cursor.col = 0;
                    self.cursor.wrap_pending = false;
                }
            }
            (None, None, b'@') => {
                // ICH (Insert Blank Characters)
                let n = self.param(0, 1);
                self.insert_blank_chars(n);
            }
            (None, None, b'P') => {
                // DCH (Delete Characters)
                let n = self.param(0, 1);
                self.delete_chars(n);
            }
            (None, None, b'S') => {
                // SU (Scroll Up)
                let n = self.param(0, 1);
                let top = self.scroll_top;
                let bot = self.scroll_bottom;
                self.scroll_region_up(top, bot, n, top == 0 && !self.alt_screen);
            }
            (None, None, b'T') => {
                // SD (Scroll Down)
                let n = self.param(0, 1);
                let top = self.scroll_top;
                let bot = self.scroll_bottom;
                self.scroll_region_down(top, bot, n);
            }
            (None, None, b'b') => {
                // REP (Repeat previous graphic character)
                let n = self.param(0, 1).min(self.cols * self.rows);
                let ch = self.last_char;
                for _ in 0..n {
                    self.put_char(ch);
                }
            }
            (None, None, b'g') => {
                // TBC (Tab Clear)
                match self.param_raw(0) {
                    0 => {
                        if self.cursor.col < self.tab_stops.len() {
                            self.tab_stops[self.cursor.col] = false;
                        }
                    }
                    3 => {
                        self.tab_stops.fill(false);
                    }
                    _ => {}
                }
            }
            (None, None, b'm') => {
                self.dispatch_sgr();
            }
            (None, None, b'r') => {
                // DECSTBM
                let top = self.param(0, 1).saturating_sub(1);
                let bot = self.param(1, self.rows).saturating_sub(1).min(self.rows - 1);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                }
                self.cursor.row = if self.cursor.origin_mode {
                    self.scroll_top
                } else {
                    0
                };
                self.cursor.col = 0;
                self.cursor.wrap_pending = false;
            }
            (None, None, b's') => {
                self.saved_cursor = self.cursor;
            }
            (None, None, b'u') => {
                self.restore_cursor();
            }
            (None, None, b'h') => {
                self.set_ansi_modes(true);
            }
            (None, None, b'l') => {
                self.set_ansi_modes(false);
            }
            (Some(b'?'), None, b'h') => {
                self.set_dec_modes(true);
            }
            (Some(b'?'), None, b'l') => {
                self.set_dec_modes(false);
            }
            (None, Some(b' '), b'q') => {
                // DECSCUSR cursor shape
                match self.param_raw(0) {
                    0 | 1 => {
                        self.cursor_style = CursorStyle::Block;
                        self.cursor_blink = true;
                    }
                    2 => {
                        self.cursor_style = CursorStyle::Block;
                        self.cursor_blink = false;
                    }
                    3 => {
                        self.cursor_style = CursorStyle::Underline;
                        self.cursor_blink = true;
                    }
                    4 => {
                        self.cursor_style = CursorStyle::Underline;
                        self.cursor_blink = false;
                    }
                    5 => {
                        self.cursor_style = CursorStyle::Bar;
                        self.cursor_blink = true;
                    }
                    6 => {
                        self.cursor_style = CursorStyle::Bar;
                        self.cursor_blink = false;
                    }
                    _ => {}
                }
            }
            (None, None, b'c') if self.param_raw(0) == 0 => {
                // DA1: report VT220 with ANSI color
                self.pending_replies.extend_from_slice(b"\x1b[?62;22c");
            }
            (Some(b'>'), None, b'c') => {
                // DA2: xterm version
                self.pending_replies.extend_from_slice(b"\x1b[>0;10;1c");
            }
            (None, None, b'n') => {
                match self.param_raw(0) {
                    5 => self.pending_replies.extend_from_slice(b"\x1b[0n"),
                    6 => {
                        // CPR: 1-based cursor position
                        let row = if self.cursor.origin_mode {
                            self.cursor.row.saturating_sub(self.scroll_top) + 1
                        } else {
                            self.cursor.row + 1
                        };
                        let col = self.cursor.col + 1;
                        let reply = format!("\x1b[{row};{col}R");
                        self.pending_replies.extend_from_slice(reply.as_bytes());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn set_ansi_modes(&mut self, enable: bool) {
        for group in &self.params {
            let Some(&mode) = group.first() else { continue };
            match mode {
                4 => self.insert_mode = enable,
                20 => self.newline_mode = enable,
                _ => {}
            }
        }
    }

    fn set_dec_modes(&mut self, enable: bool) {
        let modes: Vec<u16> = self
            .params
            .iter()
            .filter_map(|g| g.first().copied())
            .collect();
        for mode in modes {
            match mode {
                1 => self.app_cursor_keys = enable,
                6 => {
                    self.cursor.origin_mode = enable;
                    self.cursor.row = if enable { self.scroll_top } else { 0 };
                    self.cursor.col = 0;
                    self.cursor.wrap_pending = false;
                }
                7 => self.auto_wrap = enable,
                12 => self.cursor_blink = enable,
                25 => self.cursor_visible = enable,
                47 | 1047 => self.switch_alt_screen(enable, false),
                1000 => {
                    self.mouse_mode = if enable {
                        MouseMode::Press
                    } else {
                        MouseMode::None
                    }
                }
                1002 => {
                    self.mouse_mode = if enable {
                        MouseMode::ButtonMotion
                    } else {
                        MouseMode::None
                    }
                }
                1003 => {
                    self.mouse_mode = if enable {
                        MouseMode::AnyMotion
                    } else {
                        MouseMode::None
                    }
                }
                1004 => self.focus_reporting = enable,
                1006 => self.sgr_mouse = enable,
                1048 => {
                    if enable {
                        self.saved_cursor = self.cursor;
                    } else {
                        self.restore_cursor();
                    }
                }
                1049 => self.switch_alt_screen(enable, true),
                2004 => self.bracketed_paste = enable,
                2026 => {
                    self.sync_output = enable;
                    self.sync_started = enable.then(Instant::now);
                }
                _ => {}
            }
        }
    }

    fn switch_alt_screen(&mut self, enable: bool, save_cursor: bool) {
        if enable == self.alt_screen {
            return;
        }
        if enable {
            if save_cursor {
                self.alt_saved_cursor = Some(self.cursor);
            }
            let mut blank = Vec::with_capacity(self.rows);
            for _ in 0..self.rows {
                let rev = self.next_rev();
                blank.push(TermRow::blank(self.cols, rev, TermColor::Default));
            }
            let prev = std::mem::replace(&mut self.grid, blank);
            self.alt_grid = Some(prev);
            self.alt_screen = true;
            self.scroll_top = 0;
            self.scroll_bottom = self.rows - 1;
            self.cursor.col = 0;
            self.cursor.row = 0;
            self.cursor.wrap_pending = false;
        } else {
            if let Some(mut primary) = self.alt_grid.take() {
                for r in &mut primary {
                    let rev = self.next_rev();
                    resize_row(r, self.cols, rev);
                }
                while primary.len() < self.rows {
                    let rev = self.next_rev();
                    primary.push(TermRow::blank(self.cols, rev, TermColor::Default));
                }
                primary.truncate(self.rows);
                self.grid = primary;
            }
            self.alt_screen = false;
            self.scroll_top = 0;
            self.scroll_bottom = self.rows - 1;
            if save_cursor && let Some(saved) = self.alt_saved_cursor.take() {
                self.cursor = saved;
                self.cursor.col = self.cursor.col.min(self.cols - 1);
                self.cursor.row = self.cursor.row.min(self.rows - 1);
                self.cursor.wrap_pending = false;
            }
        }
    }

    fn restore_cursor(&mut self) {
        self.cursor = self.saved_cursor;
        self.cursor.col = self.cursor.col.min(self.cols - 1);
        self.cursor.row = self.cursor.row.min(self.rows - 1);
        self.cursor.wrap_pending = false;
    }

    fn dispatch_sgr(&mut self) {
        if self.params.is_empty() {
            self.reset_sgr();
            return;
        }
        let mut i = 0usize;
        while i < self.params.len() {
            let group = &self.params[i];
            let code = group.first().copied().unwrap_or(0);
            match code {
                0 => self.reset_sgr(),
                1 => self.cursor.flags.insert(CellFlags::BOLD),
                2 => self.cursor.flags.insert(CellFlags::DIM),
                3 => self.cursor.flags.insert(CellFlags::ITALIC),
                4 => {
                    self.cursor.flags.remove(
                        CellFlags(
                            CellFlags::UNDERLINE.0
                                | CellFlags::DOUBLE_UNDERLINE.0
                                | CellFlags::CURLY_UNDERLINE.0,
                        ),
                    );
                    match group.get(1).copied().unwrap_or(1) {
                        0 => {}
                        2 => self.cursor.flags.insert(CellFlags::DOUBLE_UNDERLINE),
                        3 => self.cursor.flags.insert(CellFlags::CURLY_UNDERLINE),
                        _ => self.cursor.flags.insert(CellFlags::UNDERLINE),
                    }
                }
                7 => self.cursor.flags.insert(CellFlags::INVERSE),
                8 => self.cursor.flags.insert(CellFlags::HIDDEN),
                9 => self.cursor.flags.insert(CellFlags::STRIKE),
                21 => self.cursor.flags.insert(CellFlags::DOUBLE_UNDERLINE),
                22 => {
                    self.cursor.flags.remove(CellFlags::BOLD);
                    self.cursor.flags.remove(CellFlags::DIM);
                }
                23 => self.cursor.flags.remove(CellFlags::ITALIC),
                24 => {
                    self.cursor.flags.remove(CellFlags(
                        CellFlags::UNDERLINE.0
                            | CellFlags::DOUBLE_UNDERLINE.0
                            | CellFlags::CURLY_UNDERLINE.0,
                    ));
                }
                27 => self.cursor.flags.remove(CellFlags::INVERSE),
                28 => self.cursor.flags.remove(CellFlags::HIDDEN),
                29 => self.cursor.flags.remove(CellFlags::STRIKE),
                30..=37 => self.cursor.fg = TermColor::Indexed((code - 30) as u8),
                38 => {
                    if let Some((color, consumed)) = parse_extended_color(&self.params, i) {
                        self.cursor.fg = color;
                        i += consumed;
                    }
                }
                39 => self.cursor.fg = TermColor::Default,
                40..=47 => self.cursor.bg = TermColor::Indexed((code - 40) as u8),
                48 => {
                    if let Some((color, consumed)) = parse_extended_color(&self.params, i) {
                        self.cursor.bg = color;
                        i += consumed;
                    }
                }
                49 => self.cursor.bg = TermColor::Default,
                90..=97 => self.cursor.fg = TermColor::Indexed((code - 90 + 8) as u8),
                100..=107 => self.cursor.bg = TermColor::Indexed((code - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
    }

    fn reset_sgr(&mut self) {
        self.cursor.fg = TermColor::Default;
        self.cursor.bg = TermColor::Default;
        self.cursor.flags = CellFlags::EMPTY;
    }

    fn dispatch_osc(&mut self) {
        let raw = std::mem::take(&mut self.osc_buf);
        let Ok(text) = std::str::from_utf8(&raw) else {
            return;
        };
        let Some((cmd, rest)) = text.split_once(';') else {
            return;
        };
        match cmd {
            "0" | "2" => {
                self.title = rest.trim().to_string();
            }
            "7" => {
                if let Some(dir) = parse_osc7_cwd(rest) {
                    self.cwd = Some(dir);
                }
            }
            "9" => {
                // Windows Terminal / ConPTY CWD notification: `OSC 9;9;C:\path`
                if let Some(path) = rest.strip_prefix("9;") {
                    let path = path.trim();
                    if !path.is_empty() {
                        self.cwd = Some(path.to_string());
                    }
                }
            }
            "10" if rest == "?" => {
                let (r, g, b) = self.theme_fg_rgb;
                let reply = format!(
                    "\x1b]10;rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\"
                );
                self.pending_replies.extend_from_slice(reply.as_bytes());
            }
            "11" if rest == "?" => {
                let (r, g, b) = self.theme_bg_rgb;
                let reply = format!(
                    "\x1b]11;rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\"
                );
                self.pending_replies.extend_from_slice(reply.as_bytes());
            }
            "52" => {
                // OSC 52;c;<base64>
                if let Some((_, payload)) = rest.split_once(';')
                    && payload != "?"
                    && let Ok(decoded) = data_encoding::BASE64.decode(payload.trim().as_bytes())
                    && let Ok(clip) = String::from_utf8(decoded)
                {
                    self.pending_clipboard = Some(clip);
                }
            }
            _ => {}
        }
    }

    fn map_charset(&self, ch: char) -> char {
        let dec = if self.cursor.use_g1 {
            self.cursor.g1_dec_graphics
        } else {
            self.cursor.g0_dec_graphics
        };
        if !dec {
            return ch;
        }
        match ch {
            '`' => '◆',
            'a' => '▒',
            'f' => '°',
            'g' => '±',
            'j' => '┘',
            'k' => '┐',
            'l' => '┌',
            'm' => '└',
            'n' => '┼',
            'o' => '⎺',
            'p' => '⎻',
            'q' => '─',
            'r' => '⎼',
            's' => '⎽',
            't' => '├',
            'u' => '┤',
            'v' => '┴',
            'w' => '┬',
            'x' => '│',
            'y' => '≤',
            'z' => '≥',
            '{' => 'π',
            '|' => '≠',
            '}' => '£',
            '~' => '·',
            _ => ch,
        }
    }

    fn put_char(&mut self, ch: char) {
        let width = char_display_width(ch);
        if width == 0 {
            // Combining / zero-width mark: attach to the previous cell.
            if ch != '\u{200B}' && ch != '\u{FEFF}' {
                let row = self.cursor.row;
                let col = if self.cursor.wrap_pending {
                    self.cursor.col
                } else {
                    self.cursor.col.saturating_sub(1)
                };
                if row < self.rows && col < self.cols {
                    let target_col = if self.grid[row].cells[col].flags.contains(CellFlags::WIDE_CONT) && col > 0 {
                        col - 1
                    } else {
                        col
                    };
                    self.grid[row].push_combining(target_col, ch);
                    self.bump_row(row);
                }
            }
            return;
        }

        self.last_char = ch;

        if self.cursor.wrap_pending {
            if self.auto_wrap {
                self.grid[self.cursor.row].wraps = true;
                self.bump_row(self.cursor.row);
                self.cursor.col = 0;
                self.line_feed();
            }
            self.cursor.wrap_pending = false;
        }

        if width == 2 && self.cursor.col + 1 >= self.cols {
            if self.auto_wrap {
                // Clear trailing dangling cell and wrap wide char to next row.
                let r = self.cursor.row;
                let c = self.cursor.col;
                self.grid[r].cells[c] = Cell::blank_with_bg(self.cursor.bg);
                self.grid[r].clear_combining_at(c);
                self.grid[r].wraps = true;
                self.bump_row(r);
                self.cursor.col = 0;
                self.line_feed();
            } else {
                return;
            }
        }

        if self.insert_mode {
            self.insert_blank_chars(width);
        }

        let row = self.cursor.row;
        let col = self.cursor.col;

        // If overwriting half of an existing wide character, blank its sibling cell cleanly.
        self.clear_wide_overlap(row, col);
        if width == 2 && col + 1 < self.cols {
            self.clear_wide_overlap(row, col + 1);
        }

        let mut flags = self.cursor.flags;
        flags.remove(CellFlags(CellFlags::WIDE.0 | CellFlags::WIDE_CONT.0));
        if width == 2 {
            flags.insert(CellFlags::WIDE);
        }

        self.grid[row].cells[col] = Cell {
            ch,
            fg: self.cursor.fg,
            bg: self.cursor.bg,
            flags,
        };
        self.grid[row].clear_combining_at(col);

        if width == 2 && col + 1 < self.cols {
            let mut cont_flags = self.cursor.flags;
            cont_flags.remove(CellFlags::WIDE);
            cont_flags.insert(CellFlags::WIDE_CONT);
            self.grid[row].cells[col + 1] = Cell {
                ch: ' ',
                fg: self.cursor.fg,
                bg: self.cursor.bg,
                flags: cont_flags,
            };
            self.grid[row].clear_combining_at(col + 1);
        }
        self.bump_row(row);

        if col + width >= self.cols {
            self.cursor.col = self.cols - 1;
            self.cursor.wrap_pending = true;
        } else {
            self.cursor.col = col + width;
        }
    }

    fn clear_wide_overlap(&mut self, row: usize, col: usize) {
        let cell = self.grid[row].cells[col];
        if cell.flags.contains(CellFlags::WIDE) && col + 1 < self.cols {
            self.grid[row].cells[col + 1] = Cell::blank_with_bg(cell.bg);
            self.grid[row].clear_combining_at(col + 1);
        } else if cell.flags.contains(CellFlags::WIDE_CONT) && col > 0 {
            self.grid[row].cells[col - 1] = Cell::blank_with_bg(cell.bg);
            self.grid[row].clear_combining_at(col - 1);
        }
    }

    fn line_feed(&mut self) {
        self.cursor.wrap_pending = false;
        if self.cursor.row == self.scroll_bottom {
            let top = self.scroll_top;
            let bot = self.scroll_bottom;
            self.scroll_region_up(top, bot, 1, top == 0 && !self.alt_screen);
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.cursor.wrap_pending = false;
        if self.cursor.row == self.scroll_top {
            let top = self.scroll_top;
            let bot = self.scroll_bottom;
            self.scroll_region_down(top, bot, 1);
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
        }
    }

    fn scroll_region_up(&mut self, top: usize, bottom: usize, count: usize, record_scrollback: bool) {
        if top > bottom || bottom >= self.rows || count == 0 {
            return;
        }
        let region_len = bottom - top + 1;
        let count = count.min(region_len);
        let bg = self.cursor.bg;
        for _ in 0..count {
            let removed = self.grid.remove(top);
            if record_scrollback {
                self.push_scrollback(removed);
            }
            let rev = self.next_rev();
            self.grid.insert(bottom, TermRow::blank(self.cols, rev, bg));
        }
    }

    fn scroll_region_down(&mut self, top: usize, bottom: usize, count: usize) {
        if top > bottom || bottom >= self.rows || count == 0 {
            return;
        }
        let region_len = bottom - top + 1;
        let count = count.min(region_len);
        let bg = self.cursor.bg;
        for _ in 0..count {
            self.grid.remove(bottom);
            let rev = self.next_rev();
            self.grid.insert(top, TermRow::blank(self.cols, rev, bg));
        }
    }

    fn erase_below(&mut self) {
        self.erase_line_range(self.cursor.col, self.cols);
        let bg = self.cursor.bg;
        for r in (self.cursor.row + 1)..self.rows {
            let rev = self.next_rev();
            self.grid[r].reset(self.cols, rev, bg);
        }
    }

    fn erase_above(&mut self) {
        let bg = self.cursor.bg;
        for r in 0..self.cursor.row {
            let rev = self.next_rev();
            self.grid[r].reset(self.cols, rev, bg);
        }
        self.erase_line_range(0, (self.cursor.col + 1).min(self.cols));
    }

    fn erase_screen(&mut self) {
        let bg = self.cursor.bg;
        for r in 0..self.rows {
            let rev = self.next_rev();
            self.grid[r].reset(self.cols, rev, bg);
        }
    }

    fn erase_line_range(&mut self, start: usize, end: usize) {
        let row = self.cursor.row;
        let start = start.min(self.cols);
        let end = end.min(self.cols);
        if start >= end || row >= self.rows {
            return;
        }
        self.clear_wide_overlap(row, start);
        if end < self.cols {
            self.clear_wide_overlap(row, end - 1);
        }
        let blank = Cell::blank_with_bg(self.cursor.bg);
        for c in start..end {
            self.grid[row].cells[c] = blank;
            self.grid[row].clear_combining_at(c);
        }
        if end == self.cols {
            self.grid[row].wraps = false;
        }
        self.bump_row(row);
    }

    fn insert_blank_chars(&mut self, n: usize) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        if row >= self.rows || col >= self.cols || n == 0 {
            return;
        }
        let n = n.min(self.cols - col);
        let blank = Cell::blank_with_bg(self.cursor.bg);
        self.clear_wide_overlap(row, col);
        let cells = &mut self.grid[row].cells;
        cells.copy_within(col..self.cols - n, col + n);
        for c in col..col + n {
            cells[c] = blank;
        }
        // Keep combining map aligned by clearing shifted marks in the affected suffix.
        if let Some(map) = self.grid[row].combining.as_deref_mut() {
            let mut next = HashMap::new();
            for (&k, v) in map.iter() {
                let ku = k as usize;
                if ku < col {
                    next.insert(k, v.clone());
                } else if ku + n < self.cols {
                    next.insert((ku + n) as u16, v.clone());
                }
            }
            *map = next;
        }
        self.bump_row(row);
    }

    fn delete_chars(&mut self, n: usize) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        if row >= self.rows || col >= self.cols || n == 0 {
            return;
        }
        let n = n.min(self.cols - col);
        let blank = Cell::blank_with_bg(self.cursor.bg);
        self.clear_wide_overlap(row, col);
        if col + n < self.cols {
            self.clear_wide_overlap(row, col + n);
        }
        let cells = &mut self.grid[row].cells;
        cells.copy_within(col + n..self.cols, col);
        for c in self.cols - n..self.cols {
            cells[c] = blank;
        }
        if let Some(map) = self.grid[row].combining.as_deref_mut() {
            let mut next = HashMap::new();
            for (&k, v) in map.iter() {
                let ku = k as usize;
                if ku < col {
                    next.insert(k, v.clone());
                } else if ku >= col + n {
                    next.insert((ku - n) as u16, v.clone());
                }
            }
            *map = next;
        }
        self.grid[row].wraps = false;
        self.bump_row(row);
    }

    /// Extracts selected text across scrollback + screen, joining soft-wrapped lines cleanly.
    pub fn selected_text(&self, sel: Selection) -> String {
        if sel.is_empty() {
            return String::new();
        }
        let (start, end) = sel.ordered();
        let total = self.total_lines();
        let last_row = end.row.min(total.saturating_sub(1));
        let mut out = String::new();
        for abs_row in start.row..=last_row {
            let Some(row) = self.abs_row(abs_row) else {
                continue;
            };
            let c0 = if abs_row == start.row { start.col } else { 0 };
            let c1 = if abs_row == end.row { end.col } else { row.cells.len() };
            let trim_right = !row.wraps || abs_row == last_row;
            out.push_str(&row.slice_text(c0, c1, trim_right));
            if abs_row < last_row && !row.wraps {
                out.push('\n');
            }
        }
        out
    }

    /// Word boundaries `(start_col, end_col_exclusive)` around `(abs_row, col)` for double-click.
    pub fn word_bounds_at(&self, abs_row: usize, col: usize) -> Option<(usize, usize)> {
        let row = self.abs_row(abs_row)?;
        if row.cells.is_empty() {
            return None;
        }
        let col = col.min(row.cells.len() - 1);
        let class = word_class(row.cells[col].ch);
        let mut start = col;
        while start > 0 && word_class(row.cells[start - 1].ch) == class {
            start -= 1;
        }
        let mut end = col + 1;
        while end < row.cells.len() && word_class(row.cells[end].ch) == class {
            end += 1;
        }
        Some((start, end))
    }

    /// Case-insensitive substring search across scrollback and visible screen.
    pub fn search(&self, query: &str) -> Vec<SearchMatch> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let needle_chars: Vec<char> = needle.chars().collect();
        let mut matches = Vec::new();
        let total = self.total_lines();
        for abs_row in 0..total {
            let Some(row) = self.abs_row(abs_row) else {
                continue;
            };
            let mut row_chars: Vec<(usize, char)> = Vec::with_capacity(row.cells.len());
            for (c, cell) in row.cells.iter().enumerate() {
                if cell.flags.contains(CellFlags::WIDE_CONT) {
                    continue;
                }
                for lc in cell.ch.to_lowercase() {
                    row_chars.push((c, lc));
                }
            }
            if row_chars.len() < needle_chars.len() {
                continue;
            }
            let mut i = 0;
            while i + needle_chars.len() <= row_chars.len() {
                if row_chars[i..i + needle_chars.len()]
                    .iter()
                    .zip(needle_chars.iter())
                    .all(|((_, a), b)| a == b)
                {
                    let col_start = row_chars[i].0;
                    let last_col = row_chars[i + needle_chars.len() - 1].0;
                    let last_w = if row
                        .cells
                        .get(last_col)
                        .is_some_and(|c| c.flags.contains(CellFlags::WIDE))
                    {
                        2
                    } else {
                        1
                    };
                    matches.push(SearchMatch {
                        abs_row,
                        col_start,
                        col_end: (last_col + last_w).min(row.cells.len()),
                    });
                    i += needle_chars.len();
                } else {
                    i += 1;
                }
            }
        }
        matches
    }
}

fn default_tab_stops(cols: usize) -> Vec<bool> {
    (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
}

fn resize_row(row: &mut TermRow, new_cols: usize, rev: u64) {
    if row.cells.len() == new_cols {
        return;
    }
    if new_cols < row.cells.len() {
        row.cells.truncate(new_cols);
        if let Some(last) = row.cells.last_mut()
            && last.flags.contains(CellFlags::WIDE)
        {
            *last = Cell::default();
        }
        if let Some(map) = row.combining.as_deref_mut() {
            map.retain(|&k, _| (k as usize) < new_cols);
            if map.is_empty() {
                row.combining = None;
            }
        }
    } else {
        row.cells.resize(new_cols, Cell::default());
    }
    row.rev = rev;
}

fn parse_extended_color(params: &[Vec<u16>], idx: usize) -> Option<(TermColor, usize)> {
    let group = params.get(idx)?;
    // Colon subparameter form: `38:5:N` or `38:2:cs:R:G:B` or `38:2:R:G:B`
    if group.len() >= 3 {
        match group[1] {
            5 => return Some((TermColor::Indexed(group[2].min(255) as u8), 0)),
            2 => {
                if group.len() >= 6 {
                    return Some((
                        TermColor::Rgb(
                            group[3].min(255) as u8,
                            group[4].min(255) as u8,
                            group[5].min(255) as u8,
                        ),
                        0,
                    ));
                }
                if group.len() >= 5 {
                    return Some((
                        TermColor::Rgb(
                            group[2].min(255) as u8,
                            group[3].min(255) as u8,
                            group[4].min(255) as u8,
                        ),
                        0,
                    ));
                }
            }
            _ => return None,
        }
    }
    // Semicolon form: `38;5;N` or `38;2;R;G;B`
    let mode = params.get(idx + 1).and_then(|g| g.first().copied())?;
    match mode {
        5 => {
            let n = params.get(idx + 2).and_then(|g| g.first().copied())?;
            Some((TermColor::Indexed(n.min(255) as u8), 2))
        }
        2 => {
            let r = params.get(idx + 2).and_then(|g| g.first().copied())?;
            let g = params.get(idx + 3).and_then(|g| g.first().copied())?;
            let b = params.get(idx + 4).and_then(|g| g.first().copied())?;
            Some((
                TermColor::Rgb(r.min(255) as u8, g.min(255) as u8, b.min(255) as u8),
                4,
            ))
        }
        _ => None,
    }
}

fn parse_osc7_cwd(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let raw_path = &rest[slash..];
    let decoded = percent_decode(raw_path);
    if decoded.is_empty() {
        return None;
    }
    #[cfg(windows)]
    {
        // `/C:/Users/foo` -> `C:\Users\foo`
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
            return Some(decoded[1..].replace('/', "\\"));
        }
    }
    Some(decoded)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn word_class(ch: char) -> u8 {
    if ch.is_whitespace() {
        0
    } else if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '\\' | ':' | '~') {
        1
    } else {
        2
    }
}

/// Fast Unicode display width (`0`, `1`, or `2` terminal columns) covering ASCII, combining marks,
/// CJK ideographs, Hangul, fullwidth forms, and common emoji blocks.
pub fn char_display_width(ch: char) -> usize {
    let u = ch as u32;
    if u < 0x20 || (0x7F..0xA0).contains(&u) {
        return 0;
    }
    if u < 0x7F {
        return 1;
    }
    // Combining & zero-width characters
    if matches!(
        u,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
            | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    // Wide East Asian & Emoji blocks
    if matches!(
        u,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xA960..=0xA97C
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6B
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F900..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

/// Encodes a Rune `KeyEvent` into VT/xterm input bytes for the PTY.
pub fn encode_key(ev: &rune::KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    use rune::Key;
    let m = ev.mods;
    // xterm modifier code: 1 + (shift?1:0) + (alt?2:0) + (ctrl?4:0)
    let xterm_mod = |shift: bool, alt: bool, ctrl: bool| -> u8 {
        1 + u8::from(shift) + (u8::from(alt) << 1) + (u8::from(ctrl) << 2)
    };
    let ctrl_only = m.ctrl && !m.logo;

    match &ev.key {
        Key::Enter => {
            if m.alt {
                Some(b"\x1b\r".to_vec())
            } else {
                Some(b"\r".to_vec())
            }
        }
        Key::Backspace => {
            if ctrl_only {
                Some(vec![0x08])
            } else if m.alt {
                Some(vec![0x1b, 0x7f])
            } else {
                Some(vec![0x7f])
            }
        }
        Key::Tab => {
            if m.shift {
                Some(b"\x1b[Z".to_vec())
            } else {
                Some(b"\t".to_vec())
            }
        }
        Key::Escape => Some(vec![0x1b]),
        Key::Up => Some(encode_arrow(b'A', app_cursor, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::Down => Some(encode_arrow(b'B', app_cursor, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::Right => Some(encode_arrow(b'C', app_cursor, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::Left => Some(encode_arrow(b'D', app_cursor, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::Home => Some(encode_arrow(b'H', app_cursor, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::End => Some(encode_arrow(b'F', app_cursor, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::Insert => Some(encode_tilde(2, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::Delete => Some(encode_tilde(3, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::PageUp => Some(encode_tilde(5, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::PageDown => Some(encode_tilde(6, xterm_mod(m.shift, m.alt, m.ctrl))),
        Key::Function(n) => encode_function(*n, xterm_mod(m.shift, m.alt, m.ctrl)),
        Key::Command(c) => {
            // Off macOS, Ctrl+<key> arrives as Key::Command(c) with m.ctrl = true.
            // On macOS, Cmd+<key> has m.logo = true and should NOT send Ctrl codes unless m.ctrl is set.
            if !m.ctrl {
                return None;
            }
            let code = ctrl_byte(*c)?;
            if m.alt {
                Some(vec![0x1b, code])
            } else {
                Some(vec![code])
            }
        }
        Key::Text(s) => {
            if s.is_empty() {
                return None;
            }
            if m.ctrl && !m.alt && s.chars().count() == 1 {
                let c = s.chars().next().unwrap();
                if let Some(code) = ctrl_byte(c) {
                    return Some(vec![code]);
                }
            }
            // AltGr on Windows sets both ctrl and alt; treat that as literal text, not ESC-prefixed.
            if m.alt && !m.ctrl && !m.logo {
                let mut out = Vec::with_capacity(1 + s.len());
                out.push(0x1b);
                out.extend_from_slice(s.as_bytes());
                return Some(out);
            }
            if m.logo && !m.ctrl {
                return None;
            }
            Some(s.as_bytes().to_vec())
        }
        _ => None,
    }
}

fn ctrl_byte(c: char) -> Option<u8> {
    let lower = c.to_ascii_lowercase();
    match lower {
        'a'..='z' => Some((lower as u8) - b'a' + 1),
        ' ' | '@' | '2' => Some(0x00),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '/' | '7' => Some(0x1f),
        '8' => Some(0x7f),
        _ => None,
    }
}

fn encode_arrow(code: u8, app_cursor: bool, xmod: u8) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[1;{xmod}{}", code as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', code]
    } else {
        vec![0x1b, b'[', code]
    }
}

fn encode_tilde(num: u8, xmod: u8) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[{num};{xmod}~").into_bytes()
    } else {
        format!("\x1b[{num}~").into_bytes()
    }
}

fn encode_function(n: u8, xmod: u8) -> Option<Vec<u8>> {
    match n {
        1 => Some(if xmod > 1 { format!("\x1b[1;{xmod}P").into_bytes() } else { b"\x1bOP".to_vec() }),
        2 => Some(if xmod > 1 { format!("\x1b[1;{xmod}Q").into_bytes() } else { b"\x1bOQ".to_vec() }),
        3 => Some(if xmod > 1 { format!("\x1b[1;{xmod}R").into_bytes() } else { b"\x1bOR".to_vec() }),
        4 => Some(if xmod > 1 { format!("\x1b[1;{xmod}S").into_bytes() } else { b"\x1bOS".to_vec() }),
        5 => Some(encode_tilde(15, xmod)),
        6 => Some(encode_tilde(17, xmod)),
        7 => Some(encode_tilde(18, xmod)),
        8 => Some(encode_tilde(19, xmod)),
        9 => Some(encode_tilde(20, xmod)),
        10 => Some(encode_tilde(21, xmod)),
        11 => Some(encode_tilde(23, xmod)),
        12 => Some(encode_tilde(24, xmod)),
        _ => None,
    }
}

/// Resolves an xterm-256 index (`16..=255`) to sRGB `(r, g, b)`.
pub fn xterm_256_rgb(idx: u8) -> (u8, u8, u8) {
    if idx < 16 {
        // Fallback standard ANSI values (the UI theme overrides 0..15 with theme-harmonized inks).
        const ANSI: [(u8, u8, u8); 16] = [
            (0x1e, 0x20, 0x28),
            (0xe0, 0x6c, 0x75),
            (0x98, 0xc3, 0x79),
            (0xe5, 0xc0, 0x7b),
            (0x61, 0xaf, 0xef),
            (0xc6, 0x78, 0xdd),
            (0x56, 0xb6, 0xc2),
            (0xd8, 0xde, 0xe9),
            (0x5c, 0x63, 0x70),
            (0xf0, 0x71, 0x78),
            (0xa9, 0xd8, 0x89),
            (0xf6, 0xd2, 0x8b),
            (0x79, 0xc0, 0xff),
            (0xd2, 0xa8, 0xff),
            (0x76, 0xd9, 0xe6),
            (0xf8, 0xfa, 0xfc),
        ];
        return ANSI[idx as usize];
    }
    if idx < 232 {
        let n = idx - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let to_byte = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
        (to_byte(r), to_byte(g), to_byte(b))
    } else {
        let v = 8 + (idx - 232) * 10;
        (v, v, v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Key, KeyEvent, Mods};

    #[test]
    fn parses_sgr_truecolor_256_and_attributes() {
        let mut t = TerminalGrid::new(40, 10);
        t.feed(b"\x1b[1;3;38;2;250;120;60;48;5;24mHi\x1b[0m!");
        let row = t.abs_row(0).unwrap();
        assert_eq!(row.cells[0].ch, 'H');
        assert_eq!(row.cells[0].fg, TermColor::Rgb(250, 120, 60));
        assert_eq!(row.cells[0].bg, TermColor::Indexed(24));
        assert!(row.cells[0].flags.contains(CellFlags::BOLD));
        assert!(row.cells[0].flags.contains(CellFlags::ITALIC));
        assert_eq!(row.cells[2].ch, '!');
        assert_eq!(row.cells[2].fg, TermColor::Default);
        assert_eq!(row.cells[2].flags, CellFlags::EMPTY);
    }

    #[test]
    fn handles_split_utf8_and_wide_chars() {
        let mut t = TerminalGrid::new(10, 4);
        let bytes = "a日本z".as_bytes();
        // Feed 1 byte at a time to verify streaming UTF-8 assembly.
        for b in bytes {
            t.feed(&[*b]);
        }
        let row = t.abs_row(0).unwrap();
        assert_eq!(row.cells[0].ch, 'a');
        assert_eq!(row.cells[1].ch, '日');
        assert!(row.cells[1].flags.contains(CellFlags::WIDE));
        assert!(row.cells[2].flags.contains(CellFlags::WIDE_CONT));
        assert_eq!(row.cells[3].ch, '本');
        assert!(row.cells[3].flags.contains(CellFlags::WIDE));
        assert_eq!(row.cells[5].ch, 'z');
        assert_eq!(row.plain_text(), "a日本z");
    }

    #[test]
    fn tracks_scrollback_and_alt_screen() {
        let mut t = TerminalGrid::new(20, 3);
        t.feed(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        assert_eq!(t.scrollback_len(), 2);
        assert_eq!(t.abs_row(0).unwrap().plain_text(), "one");
        assert_eq!(t.abs_row(4).unwrap().plain_text(), "five");

        t.feed(b"\x1b[?1049hALT");
        assert!(t.alt_screen);
        assert_eq!(t.scrollback_len(), 0);
        assert_eq!(t.abs_row(0).unwrap().plain_text(), "ALT");

        t.feed(b"\x1b[?1049l");
        assert!(!t.alt_screen);
        assert_eq!(t.scrollback_len(), 2);
        assert_eq!(t.abs_row(4).unwrap().plain_text(), "five");
    }

    #[test]
    fn handles_osc_title_cwd_and_dsr_reply() {
        let mut t = TerminalGrid::new(40, 10);
        t.feed(b"\x1b]0;PowerShell 7\x07\x1b]9;9;D:\\projects\\KamkmDirStat\x1b\\\x1b[3;5H\x1b[6n");
        assert_eq!(t.title, "PowerShell 7");
        assert_eq!(t.cwd.as_deref(), Some("D:\\projects\\KamkmDirStat"));
        assert_eq!(t.take_replies(), b"\x1b[3;5R");
    }

    #[test]
    fn search_and_selection_work_across_scrollback() {
        let mut t = TerminalGrid::new(20, 3);
        t.feed(b"hello world\r\nrust terminal\r\nHELLO again\r\nbottom");
        let hits = t.search("hello");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0], SearchMatch { abs_row: 0, col_start: 0, col_end: 5 });
        assert_eq!(hits[1], SearchMatch { abs_row: 2, col_start: 0, col_end: 5 });

        let sel = Selection {
            anchor: AbsPos { row: 0, col: 6 },
            head: AbsPos { row: 1, col: 4 },
        };
        assert_eq!(t.selected_text(sel), "world\nrust");
    }

    #[test]
    fn encodes_terminal_keys_correctly() {
        let ctrl_c = KeyEvent {
            key: Key::Command('c'),
            mods: Mods { ctrl: true, cmd: true, ..Default::default() },
        };
        assert_eq!(encode_key(&ctrl_c, false), Some(vec![0x03]));
        let up = KeyEvent::from(Key::Up);
        assert_eq!(encode_key(&up, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(encode_key(&up, true), Some(b"\x1bOA".to_vec()));
        let shift_tab = KeyEvent {
            key: Key::Tab,
            mods: Mods { shift: true, ..Default::default() },
        };
        assert_eq!(encode_key(&shift_tab, false), Some(b"\x1b[Z".to_vec()));
    }
}
