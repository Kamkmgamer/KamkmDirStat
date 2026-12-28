//! Window-wide browser navigation. Keep only destinations, never commands,
//! form values, credentials, or references to old scan results.
use super::{
    explorer, preferences,
    server_state::profiles,
    state::{AppState, HistoryMetric, MachineTab, ViewTab},
    storage::insights,
    storage_state as storage,
};
use rune::{PointerButton, Tx};
use std::collections::VecDeque;

#[derive(PartialEq)]
enum Page {
    Settings(preferences::Page),
    Explorer,
    Activity,
    Storage,
    Search,
    Insights,
    Cleanup,
    Workflow,
    History(Option<String>, HistoryMetric, i64, Option<(i64, i64)>),
    Events(Option<String>),
}

#[derive(PartialEq)]
struct Location {
    machine: MachineTab,
    page: Page,
}

impl Location {
    fn current(s: &AppState) -> Self {
        let page = if s.appearance_open {
            Page::Settings(s.preferences.page)
        } else {
            match s.active_tab {
                ViewTab::Explorer => Page::Explorer,
                ViewTab::Activity => Page::Activity,
                ViewTab::Storage => {
                    let w = storage::sw(s);
                    if w.insights.open {
                        Page::Insights
                    } else if w.files_mode {
                        Page::Search
                    } else if w.clean_on() {
                        Page::Cleanup
                    } else {
                        Page::Storage
                    }
                }
                ViewTab::History if s.workflow.visible => Page::Workflow,
                ViewTab::History => Page::History(
                    s.history_machine.clone(),
                    s.history_metric,
                    s.history_range_secs,
                    s.hist.custom,
                ),
                ViewTab::Events => Page::Events(s.history_machine.clone()),
            }
        };
        Self {
            machine: s.machine_tab,
            page,
        }
    }

    fn show(self, s: &mut AppState) {
        let in_settings = s.appearance_open;
        if s.appearance_open {
            profiles::cancel(s);
            s.close_appearance();
        }
        if s.machine_tab != self.machine {
            super::sidebar::select_machine(s, self.machine);
        }
        match self.page {
            Page::Settings(page) => {
                if in_settings {
                    s.appearance_open = true;
                } else {
                    preferences::open(s);
                }
                s.preferences.page = page;
            }
            Page::Explorer => s.set_tab(ViewTab::Explorer),
            Page::Activity => s.set_tab(ViewTab::Activity),
            Page::Workflow => {
                s.workflow.visible = true;
                s.set_tab(ViewTab::History);
            }
            Page::Events(source) => {
                s.set_history_source(source);
                s.set_tab(ViewTab::Events);
            }
            Page::History(source, metric, seconds, custom) => {
                s.set_history_source(source);
                s.workflow.visible = false;
                s.set_tab(ViewTab::History);
                let reloading = s.history_range_secs != seconds || s.hist.custom != custom;
                s.history_metric = if !reloading
                    && metric == HistoryMetric::Gpu
                    && s.hist.data.as_ref().is_some_and(|d| !d.has_gpu)
                {
                    HistoryMetric::Cpu
                } else {
                    metric
                };
                if reloading {
                    s.history_range_secs = seconds;
                    s.hist.custom = custom;
                    s.hist.hover = None;
                    s.hist.cursor = None;
                    s.hist.pinned = false;
                    s.hist.selected_event = None;
                    s.load_history();
                }
            }
            page => {
                s.set_tab(ViewTab::Storage);
                if storage::sw(s).clean.as_ref().is_some_and(|c| c.busy()) {
                    return;
                }
                match page {
                    Page::Storage => {
                        insights::exit(s);
                        storage::exit_files(s);
                        storage::clean_exit(s);
                    }
                    Page::Search => {
                        insights::exit(s);
                        storage::clean_exit(s);
                        storage::enter_files(s);
                    }
                    Page::Insights => {
                        storage::exit_files(s);
                        storage::clean_exit(s);
                        if !storage::sw(s).insights.open && insights::available(s) {
                            insights::toggle(s);
                        } else if !insights::available(s) {
                            insights::exit(s);
                        }
                    }
                    Page::Cleanup => {
                        insights::exit(s);
                        storage::exit_files(s);
                        if !storage::sw(s).clean_on() {
                            storage::clean_enter(s);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Navigation {
    back: VecDeque<Location>,
    current: Option<Location>,
    forward: Vec<Location>,
}

// Observe the displayed page, including changes made by shortcuts, links and
// automatic tab switches. Repaints and changes to field values add no entries.
pub(super) fn observe(s: &AppState) {
    let here = Location::current(s);
    let mut nav = s.navigation.borrow_mut();
    if nav.current.as_ref() == Some(&here) {
        return;
    }
    if let Some(previous) = nav.current.replace(here) {
        if nav.back.len() >= 100 {
            nav.back.pop_front();
        }
        nav.back.push_back(previous);
        nav.forward.clear();
    }
}

pub(super) fn button(s: &mut AppState, button: PointerButton, tx: &mut Tx) -> bool {
    match button {
        PointerButton::Back => travel(s, true, tx),
        PointerButton::Forward => travel(s, false, tx),
        _ => false,
    }
}

pub(super) fn travel(s: &mut AppState, back: bool, tx: &mut Tx) -> bool {
    if s.confirm.is_some()
        || s.act.confirm.is_some()
        || s.storage_ui.confirm.is_some()
        || s.server.trust.is_some()
        || s.commands.open
        || s.popup_request.is_some()
    {
        return true;
    }
    if s.appearance_open {
        if s.server.profiles.draft.is_some() {
            if back {
                profiles::cancel(s);
            }
            return true;
        }
        if s.theme_pane != super::theme_edit::ThemePane::None {
            if back {
                s.close_theme_panes();
                s.after_theme_change();
            }
            return true;
        }
    } else if s.explorer.media_showing() && explorer::side_button(s, back) {
        return true;
    } else if s.active_tab == ViewTab::Explorer && explorer::side_button(s, back) {
        return true;
    } else if s.active_tab == ViewTab::Storage {
        let w = storage::sw(s);
        if w.clean.as_ref().is_some_and(|c| c.busy()) {
            return true;
        }
        if !w.files_mode
            && !w.clean_on()
            && !w.insights.open
            && w.view.is_some()
            && !(if back { &w.back } else { &w.fwd }).is_empty()
        {
            if back {
                storage::go_back(s);
            } else {
                storage::go_forward(s);
            }
            storage::flush_scroll(s, tx);
            return true;
        }
    }
    let previous = s
        .navigation
        .get_mut()
        .current
        .take()
        .unwrap_or_else(|| Location::current(s));
    loop {
        let destination = {
            let nav = s.navigation.get_mut();
            if back {
                nav.back.pop_back()
            } else {
                nav.forward.pop()
            }
        };
        let Some(destination) = destination else {
            if back && s.appearance_open {
                tx.blur();
                profiles::cancel(s);
                s.close_appearance();
                let here = Location::current(s);
                let nav = s.navigation.get_mut();
                if previous != here {
                    nav.forward.push(previous);
                }
                nav.current = Some(here);
            } else {
                s.navigation.get_mut().current = Some(previous);
            }
            return true;
        };
        tx.blur();
        destination.show(s);
        // A scan or monitor can disappear while visiting a different page.
        let here = Location::current(s);
        if here != previous {
            let nav = s.navigation.get_mut();
            if back {
                nav.forward.push(previous);
            } else {
                nav.back.push_back(previous);
            }
            nav.current = Some(here);
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PointerButton::{Back, Forward};
    use rune::{Env, Runtime};

    fn app(s: AppState) -> Runtime<AppState> {
        let mut rt = Runtime::new(s, crate::ui::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        rt
    }

    fn click(rt: &mut Runtime<AppState>, key: &str, button: PointerButton) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
        rt.button_down(x, y, button);
        rt.button_up(x, y, button);
        rt.frame(0.016);
    }

    #[test]
    fn visits_tabs_settings_and_machines_and_discards_abandoned_forward_entries() {
        let mut rt = app(AppState::default());
        click(&mut rt, "tab-Events", PointerButton::Primary);
        assert_eq!(rt.state.active_tab, ViewTab::Events);
        click(&mut rt, "tab-Activity", Back);
        assert_eq!(rt.state.active_tab, ViewTab::Activity);
        click(&mut rt, "act-empty", Forward);
        assert_eq!(rt.state.active_tab, ViewTab::Events);
        rt.update(|s, _| preferences::open(s));
        rt.frame(0.016);
        click(&mut rt, "settings-SSH", PointerButton::Primary);
        assert_eq!(rt.state.preferences.page, preferences::Page::Ssh);
        click(&mut rt, "settings-SSH", Back);
        assert_eq!(rt.state.preferences.page, preferences::Page::General);
        click(&mut rt, "settings-General", Back);
        assert!(!rt.state.appearance_open);
        click(&mut rt, "tab-Events", Forward);
        assert!(rt.state.appearance_open);
        click(&mut rt, "settings-General", Back);
        click(&mut rt, "machine-SSH server", PointerButton::Primary);
        assert_eq!(rt.state.machine_tab, MachineTab::Remote);
        click(&mut rt, "tab-Events", Forward);
        assert!(!rt.state.appearance_open);
        click(&mut rt, "tab-Events", Back);
        assert_eq!(rt.state.machine_tab, MachineTab::Local);
        click(&mut rt, "tab-Events", Forward);
        assert_eq!(rt.state.machine_tab, MachineTab::Remote);
    }

    #[test]
    fn history_workflow_and_dialogs_respect_browser_buttons() {
        let mut s = AppState::default();
        s.active_tab = ViewTab::History;
        let mut rt = app(s);
        rt.update(|s, _| s.workflow.visible = true);
        rt.frame(0.016);
        click(&mut rt, "tab-History", Back);
        assert!(!rt.state.workflow.visible);
        click(&mut rt, "tab-History", Forward);
        assert!(rt.state.workflow.visible);
        rt.update(|s, tx| {
            s.commands.open = true;
            assert!(travel(s, true, tx));
            assert!(s.workflow.visible);
            s.commands.open = false;
            let key = rune::KeyEvent {
                key: rune::Key::BrowserBack,
                mods: Default::default(),
            };
            assert!(crate::ui::shortcuts::on_key_capture(s, &key, tx));
            assert!(!s.workflow.visible);
        });
    }

    #[test]
    fn storage_navigates_one_folder_per_press_then_returns_to_previous_tab() {
        let mut s = AppState::default();
        s.load_demo_data(true);
        s.active_tab = ViewTab::Activity;
        let mut rt = app(s);
        click(&mut rt, "tab-Storage", PointerButton::Primary);
        let root = storage::sw(&rt.state).view_id;
        let child = storage::sw(&rt.state)
            .sorted_entries()
            .iter()
            .find(|e| e.directory)
            .unwrap()
            .id;
        rt.update(|s, _| storage::go(s, child));
        rt.frame(0.016);
        click(&mut rt, "view-storage", Back);
        assert_eq!(storage::sw(&rt.state).view_id, root);
        assert_eq!(rt.state.active_tab, ViewTab::Storage);
        click(&mut rt, "tab-Storage", Forward);
        assert_eq!(storage::sw(&rt.state).view_id, child);
        click(&mut rt, "tab-Storage", Back);
        click(&mut rt, "tab-Storage", Back);
        assert_eq!(rt.state.active_tab, ViewTab::Activity);
    }
}
