//! Custom themes in the Appearance dialog: the New/Edit theme editor, Import and Export panes,
//! and saving and deleting custom themes, as ui/appearance.js and Theme.save/remove in theme.js.

use crate::theme::{self, ThemeDef};
use crate::ui::state::{AppState, ConfirmAction};
use crate::ui::reveal;
use rune::{TextEdit, Tx};
use std::collections::BTreeMap;

/// The pane open under the theme grid.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ThemePane {
    #[default]
    None,
    /// The theme editor; `editing` is the custom theme being changed, None for a new one.
    Editor { editing: Option<String> },
    Import,
    /// Exporting the theme with this id.
    Export(String),
}

/// The three colours the editor asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorField {
    Accent,
    Light,
    Dark,
}

impl ColorField {
    pub const ALL: [ColorField; 3] = [ColorField::Accent, ColorField::Light, ColorField::Dark];

    pub fn label(self) -> &'static str {
        match self {
            ColorField::Accent => "Accent",
            ColorField::Light => "Light background",
            ColorField::Dark => "Dark background",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            ColorField::Accent => "accent",
            ColorField::Light => "light",
            ColorField::Dark => "dark",
        }
    }
}

/// The editor's fields.
#[derive(Default)]
pub struct ThemeDraft {
    pub name: TextEdit,
    pub accent: TextEdit,
    pub light: TextEdit,
    pub dark: TextEdit,
    /// The colour whose picker is open.
    pub picker: Option<ColorField>,
    pub msg: Option<String>,
}

impl ThemeDraft {
    pub fn field(&self, f: ColorField) -> &TextEdit {
        match f {
            ColorField::Accent => &self.accent,
            ColorField::Light => &self.light,
            ColorField::Dark => &self.dark,
        }
    }

    pub fn field_mut(&mut self, f: ColorField) -> &mut TextEdit {
        match f {
            ColorField::Accent => &mut self.accent,
            ColorField::Light => &mut self.light,
            ColorField::Dark => &mut self.dark,
        }
    }

    /// The field's colour as `#rrggbb`, when it holds a colour.
    pub fn hex(&self, f: ColorField) -> Option<String> {
        theme::normalize_hex(&self.field(f).text)
    }
}

/// A message under the Import or Export text, and whether it reports an error.
#[derive(Clone, Debug)]
pub struct PaneMsg {
    pub text: String,
    pub error: bool,
}

impl AppState {
    pub fn is_custom_theme(&self, id: &str) -> bool {
        self.settings.custom_themes.iter().any(|t| t.id == id)
    }

    fn current_theme_def(&self) -> ThemeDef {
        self.current_theme().clone()
    }

    fn current_theme(&self) -> &ThemeDef {
        self.themes.iter().find(|t| t.id == self.settings.theme).unwrap_or(&self.themes[0])
    }

    pub fn close_theme_panes(&mut self) {
        self.theme_pane = ThemePane::None;
        self.theme_draft.picker = None;
        self.theme_draft.msg = None;
        self.theme_file_msg = None;
    }

    pub fn close_appearance(&mut self) {
        self.commands.recording = None;
        let draft = self.theme_pane != ThemePane::None;
        self.close_theme_panes();
        self.appearance_open = false;
        if draft { self.after_theme_change(); }
    }

    /// Opens the editor on the current theme: a copy of it, or the theme itself when it is a
    /// custom theme being edited.
    pub fn open_theme_editor(&mut self, edit_existing: bool) {
        let base = self.current_theme_def();
        let existing = edit_existing && self.is_custom_theme(&base.id);
        let dark_now = self.is_dark(self.last_system_dark.get());
        let (light_canvas, light_accent) = theme::seed_hexes(&base, false);
        let (dark_canvas, dark_accent) = theme::seed_hexes(&base, true);
        let name = if existing {
            base.label.clone()
        } else if base.id == "graphite" {
            "My theme".to_string()
        } else {
            format!("{} copy", base.label)
        };
        self.close_theme_panes();
        self.theme_draft.name = TextEdit::new(name);
        self.theme_draft.accent = TextEdit::new(if dark_now { dark_accent } else { light_accent });
        self.theme_draft.light = TextEdit::new(light_canvas);
        self.theme_draft.dark = TextEdit::new(dark_canvas);
        self.theme_pane = ThemePane::Editor { editing: existing.then(|| base.id.clone()) };
        self.after_theme_change();
    }

    /// The theme the editor describes. Fields that are not colours yet are left out, so the
    /// preview keeps the last good look while one is being typed.
    pub fn draft_theme(&self) -> ThemeDef {
        let d = &self.theme_draft;
        let id = match &self.theme_pane {
            ThemePane::Editor { editing: Some(id) } => id.clone(),
            _ => "draft".to_string(),
        };
        let label = d.name.text.trim();
        let mut light = BTreeMap::new();
        let mut dark = BTreeMap::new();
        if let Some(c) = d.hex(ColorField::Light) {
            light.insert("canvas".to_string(), c);
        }
        if let Some(c) = d.hex(ColorField::Dark) {
            dark.insert("canvas".to_string(), c);
        }
        if let Some(a) = d.hex(ColorField::Accent) {
            light.insert("accent".to_string(), theme::accent_for(&a, false));
            dark.insert("accent".to_string(), theme::accent_for(&a, true));
        }
        ThemeDef {
            id,
            label: if label.is_empty() { "Untitled".into() } else { label.to_string() },
            light,
            dark,
        }
    }

    /// The theme on screen: the editor's draft while it is open, else the chosen theme.
    pub(super) fn shown_palette(&self, dark: bool) -> theme::Palette {
        if matches!(self.theme_pane, ThemePane::Editor { .. }) {
            theme::resolve_palette(&self.draft_theme(), dark)
        } else {
            theme::resolve_palette(self.current_theme(), dark)
        }
    }

    /// Sets an editor colour from the picker.
    pub fn set_draft_color(&mut self, f: ColorField, hex: String) {
        *self.theme_draft.field_mut(f) = TextEdit::new(hex);
        self.theme_draft.msg = None;
        self.after_theme_change();
    }

    /// Saves the editor's theme and switches to it, the new look opening from the press.
    pub fn save_draft_theme(&mut self, tx: &mut Tx) {
        if self.reveal.waiting() {
            return; // Saved already; the switch waits for its picture of the old look.
        }
        let bad = ColorField::ALL.into_iter().find(|f| self.theme_draft.hex(*f).is_none());
        if let Some(f) = bad {
            self.theme_draft.msg = Some(format!(
                "Enter the {} as hex, such as #3b82f6, or another CSS colour.",
                f.label().to_lowercase()
            ));
            return;
        }
        if self.theme_draft.name.text.trim().is_empty() {
            self.theme_draft.msg = Some("Give the theme a name.".into());
            return;
        }
        let replace = match &self.theme_pane {
            ThemePane::Editor { editing } => editing.clone(),
            _ => None,
        };
        let draft = self.draft_theme();
        match self.save_custom_theme(draft, replace) {
            Ok(id) => reveal::change(self, tx, move |s| s.switch_to_saved_theme(id)),
            Err(e) => self.theme_draft.msg = Some(e),
        }
    }

    /// Switches to a theme just saved or imported, closing the pane it came from.
    fn switch_to_saved_theme(&mut self, id: String) {
        self.settings.theme = id;
        self.save_prefs();
        self.close_theme_panes();
        self.after_theme_change();
    }

    fn unique_theme_id(&self, id: &str) -> String {
        let taken = |c: &str| theme::RESERVED.contains(&c) || self.themes.iter().any(|t| t.id == c);
        let mut out = id.to_string();
        let mut n = 1;
        while taken(&out) {
            n += 1;
            let stem: String = id.chars().take(44).collect();
            out = format!("{stem}-{n}");
        }
        out
    }

    /// Adds or replaces a custom theme and returns its id.
    pub fn save_custom_theme(&mut self, mut t: ThemeDef, replace: Option<String>) -> Result<String, String> {
        t.id = match replace {
            Some(id) => id,
            None => {
                let base = if t.id.is_empty() || t.id == "draft" { theme::id_from_name(&t.label) } else { t.id.clone() };
                self.unique_theme_id(&base)
            }
        };
        let clean = theme::stored_theme(&t).ok_or("That theme could not be saved.")?;
        let id = clean.id.clone();
        match self.settings.custom_themes.iter_mut().find(|c| c.id == id) {
            Some(slot) => *slot = clean.clone(),
            None => self.settings.custom_themes.push(clean.clone()),
        }
        match self.themes.iter_mut().find(|c| c.id == id) {
            Some(slot) => *slot = clean,
            None => self.themes.push(clean),
        }
        self.save_prefs();
        Ok(id)
    }

    pub fn ask_delete_theme(&mut self) {
        let t = self.current_theme_def();
        if self.is_custom_theme(&t.id) {
            self.close_theme_panes();
            self.confirm = Some(ConfirmAction::DeleteTheme { id: t.id, label: t.label });
        }
    }

    pub fn delete_custom_theme(&mut self, id: &str) {
        self.settings.custom_themes.retain(|t| t.id != id);
        self.themes.retain(|t| t.id != id);
        if self.settings.theme == id {
            self.settings.theme = "graphite".into();
        }
        self.save_prefs();
        self.after_theme_change();
    }

    pub fn open_theme_file_pane(&mut self, export: bool) {
        self.close_theme_panes();
        if export {
            let t = self.current_theme_def();
            self.theme_file_edit = TextEdit::new(theme::theme_to_file(&t));
            self.theme_pane = ThemePane::Export(t.id);
        } else {
            self.theme_file_edit = TextEdit::new(String::new());
            self.theme_pane = ThemePane::Import;
        }
        self.after_theme_change();
    }

    pub fn theme_file_message(&mut self, text: impl Into<String>, error: bool) {
        self.theme_file_msg = Some(PaneMsg { text: text.into(), error });
    }

    /// Imports the pasted or opened theme file and switches to it, the new look opening from
    /// the press.
    pub fn import_theme_text(&mut self, tx: &mut Tx) {
        if self.reveal.waiting() {
            return; // Imported already; the switch waits for its picture of the old look.
        }
        match theme::parse_theme_file(&self.theme_file_edit.text) {
            Ok(t) => match self.save_custom_theme(t, None) {
                Ok(id) => reveal::change(self, tx, move |s| s.switch_to_saved_theme(id)),
                Err(e) => self.theme_file_message(e, true),
            },
            Err(e) => self.theme_file_message(e, true),
        }
    }

    /// Loads a theme file from disk into the Import text.
    pub fn load_theme_file(&mut self, path: &std::path::Path) {
        match std::fs::metadata(path) {
            Ok(m) if m.len() > 262_144 => {
                self.theme_file_message("That file is too large to be a theme.", true);
                return;
            }
            Err(e) => {
                self.theme_file_message(e.to_string(), true);
                return;
            }
            _ => {}
        }
        match std::fs::read_to_string(path) {
            Ok(text) => {
                self.theme_file_edit = TextEdit::new(text);
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.theme_file_message(name, false);
            }
            Err(e) => self.theme_file_message(e.to_string(), true),
        }
    }

    /// Writes the exported theme to `path`.
    pub fn write_theme_file(&mut self, path: &std::path::Path) {
        match std::fs::write(path, &self.theme_file_edit.text) {
            Ok(()) => self.theme_file_message(format!("Saved to {}", path.display()), false),
            Err(e) => self.theme_file_message(e.to_string(), true),
        }
    }

    /// Redraws what depends on the theme (the treemaps' colours).
    pub fn after_theme_change(&mut self) {
        let d = self.last_system_dark.get();
        self.rerender_treemaps(d);
    }
}
