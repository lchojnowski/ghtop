//! Application state for `ghtop` — GitHub Actions monitor.
//!
//! Single source of truth that the UI layer reads from each frame.
//! Workflow-run data lives in `gh_state` — a snapshot maintained by a
//! background worker thread (see `crate::collector::spawn_worker`). The
//! UI never blocks on `gh` calls; it only reads the latest snapshot the
//! worker has delivered.

use std::collections::HashMap;
use std::time::Instant;

use crate::collector::{GhHandle, GhState};
use crate::theme::Theme;
use crate::zellij::{self, RepoTab};

pub struct App {
    pub should_quit: bool,
    pub theme: Theme,

    /// Last snapshot delivered by the worker. Read by every UI panel.
    pub gh_state: GhState,
    /// Worker handle. `None` only in `--demo` / unit-test paths that
    /// seed `gh_state` directly without spawning a background thread.
    gh_handle: Option<GhHandle>,
    /// True between `request_tick()` and the next `drain_state()` that
    /// receives a snapshot. Drives the "refreshing…" footer hint.
    pub tick_pending: bool,
    /// Index into `gh_state.runs`. Clamped each `drain_state`.
    pub selected_run: usize,
    /// Scroll position of the runs table. Kept across frames so the
    /// selected row stays visible when the list is taller than the panel.
    /// `RefCell` because rendering only holds `&App`.
    pub runs_table_state: std::cell::RefCell<ratatui::widgets::TableState>,

    /// Transient status message shown in the footer (auto-clears after 3s).
    pub status_msg: Option<(String, Instant)>,

    pub show_quota: bool,
    pub show_runs: bool,

    /// User-supplied monthly Actions-minute caps per org. The billing
    /// API does not expose these; the user fills them in via
    /// `org_limits = "PhishSpot:3000,…"` in config.toml.
    pub org_limits: HashMap<String, u64>,

    pub config_open: bool,
    pub config_selected: usize,
    pub help_open: bool,
    pub view_open: bool,

    /// Overlay listing matching Zellij tabs when more than one was found.
    pub jump_open: bool,
    pub jump_candidates: Vec<RepoTab>,
    pub jump_selected: usize,
}

impl App {
    pub fn new_with_config(
        theme: Theme,
        panels: crate::config::PanelVisibility,
        gh_handle: Option<GhHandle>,
        org_limits: HashMap<String, u64>,
    ) -> Self {
        Self {
            should_quit: false,
            theme,
            gh_state: GhState::default(),
            gh_handle,
            tick_pending: false,
            selected_run: 0,
            runs_table_state: std::cell::RefCell::new(ratatui::widgets::TableState::default()),
            status_msg: None,
            show_quota: panels.quota,
            show_runs: panels.runs,
            org_limits,
            config_open: false,
            config_selected: 0,
            help_open: false,
            view_open: false,
            jump_open: false,
            jump_candidates: Vec::new(),
            jump_selected: 0,
        }
    }

    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    pub fn request_tick(&mut self) {
        let Some(handle) = self.gh_handle.as_ref() else {
            return;
        };
        let selected = self
            .gh_state
            .runs
            .get(self.selected_run)
            .map(|r| (r.account.clone(), r.repo.clone(), r.run_id));
        if handle.request_tick(selected) {
            self.tick_pending = true;
        }
    }

    pub fn drain_state(&mut self) {
        if let Some(handle) = self.gh_handle.as_ref() {
            if let Some(state) = handle.try_recv_state() {
                self.gh_state = state;
                self.tick_pending = false;
            }
        }
        let run_count = self.gh_state.runs.len();
        if run_count == 0 {
            self.selected_run = 0;
        } else if self.selected_run >= run_count {
            self.selected_run = run_count - 1;
        }
        if let Some((_, t)) = self.status_msg.as_ref() {
            if t.elapsed().as_secs() >= 3 {
                self.status_msg = None;
            }
        }
    }

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    // --- Selection -------------------------------------------------------

    pub fn select_next(&mut self) {
        let n = self.gh_state.runs.len();
        if n > 0 && self.selected_run + 1 < n {
            self.selected_run += 1;
            self.request_tick_for_selection();
        }
    }

    pub fn select_prev(&mut self) {
        if self.selected_run > 0 {
            self.selected_run -= 1;
            self.request_tick_for_selection();
        }
    }

    /// Fire a non-blocking tick targeted at the newly-selected run so
    /// its annotation fetch starts now rather than waiting up to the
    /// next 2-second heartbeat. No-op when no worker (demo mode).
    fn request_tick_for_selection(&mut self) {
        if self.gh_handle.is_some() {
            self.request_tick();
        }
    }

    // --- Theme -----------------------------------------------------------

    pub fn cycle_theme(&mut self) {
        let names = crate::theme::THEME_NAMES;
        let cur = self.theme.name;
        let idx = names.iter().position(|&n| n == cur).unwrap_or(0);
        let next_name = names[(idx + 1) % names.len()];
        if let Some(t) = Theme::by_name(next_name) {
            self.theme = t;
            if let Err(e) = crate::config::save_theme(next_name) {
                self.set_status(format!("theme save failed: {}", e));
            }
        }
    }

    // --- Panel visibility -----------------------------------------------

    pub fn toggle_panel(&mut self, panel: u8) {
        match panel {
            1 => self.show_quota = !self.show_quota,
            2 => self.show_runs = !self.show_runs,
            _ => return,
        }
        self.persist_panel_visibility();
    }

    fn persist_panel_visibility(&mut self) {
        let panels = crate::config::PanelVisibility {
            quota: self.show_quota,
            runs: self.show_runs,
        };
        if let Err(e) = crate::config::save_panel_visibility(&panels) {
            self.set_status(format!("panels save failed: {}", e));
        }
    }

    // --- Config overlay -------------------------------------------------

    pub fn toggle_config(&mut self) {
        self.config_open = !self.config_open;
        if self.config_open {
            self.config_selected = 0;
        }
    }

    pub fn config_item_count(&self) -> usize {
        3 // theme + 2 panel toggles
    }

    pub fn config_select_next(&mut self) {
        if self.config_selected + 1 < self.config_item_count() {
            self.config_selected += 1;
        }
    }

    pub fn config_select_prev(&mut self) {
        self.config_selected = self.config_selected.saturating_sub(1);
    }

    pub fn config_toggle_selected(&mut self) {
        match self.config_selected {
            0 => {
                self.cycle_theme();
                return;
            }
            1 => self.show_quota = !self.show_quota,
            2 => self.show_runs = !self.show_runs,
            _ => return,
        }
        self.persist_panel_visibility();
    }

    // --- Help / view overlays ------------------------------------------

    pub fn toggle_help(&mut self) {
        self.help_open = !self.help_open;
        if self.help_open {
            self.view_open = false;
        }
    }

    pub fn toggle_view_menu(&mut self) {
        self.view_open = !self.view_open;
        if self.view_open {
            self.help_open = false;
        }
    }

    // --- Zellij jump ----------------------------------------------------

    /// Resolve the selected run's repo to a Zellij tab and either focus it
    /// (single match), open the picker (multiple), or surface a toast (none
    /// / not inside Zellij). Runs `zellij` and `git` subprocesses on the
    /// UI thread — bounded by tab count, typically <50ms.
    pub fn trigger_jump_to_pane(&mut self) {
        if !zellij::is_inside_zellij() {
            self.set_status("not inside zellij");
            return;
        }
        let Some(run) = self.gh_state.runs.get(self.selected_run) else {
            self.set_status("no run selected");
            return;
        };
        let repo = run.repo.clone();

        let all = match zellij::discover_repo_tabs() {
            Ok(t) => t,
            Err(e) => {
                self.set_status(format!("zellij: {e}"));
                return;
            }
        };
        let matches = zellij::filter_for_repo(&all, &repo);

        match matches.len() {
            0 => self.set_status(format!("no zellij tab for {repo}")),
            1 => {
                if let Err(e) = zellij::focus_tab_by_name(&matches[0].tab_name) {
                    self.set_status(format!("zellij: {e}"));
                }
            }
            _ => {
                self.jump_candidates = matches;
                self.jump_selected = 0;
                self.jump_open = true;
                self.help_open = false;
                self.view_open = false;
                self.config_open = false;
            }
        }
    }

    pub fn jump_select_next(&mut self) {
        if self.jump_selected + 1 < self.jump_candidates.len() {
            self.jump_selected += 1;
        }
    }

    pub fn jump_select_prev(&mut self) {
        self.jump_selected = self.jump_selected.saturating_sub(1);
    }

    pub fn jump_confirm(&mut self) {
        if let Some(c) = self.jump_candidates.get(self.jump_selected).cloned() {
            if let Err(e) = zellij::focus_tab_by_name(&c.tab_name) {
                self.set_status(format!("zellij: {e}"));
            }
        }
        self.jump_close();
    }

    pub fn jump_close(&mut self) {
        self.jump_open = false;
        self.jump_candidates.clear();
        self.jump_selected = 0;
    }
}
