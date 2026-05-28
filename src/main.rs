mod app;
mod collector;
mod config;
mod demo;
mod locale;
mod model;
mod theme;
mod ui;
mod zellij;

use app::App;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, MouseEvent,
    MouseEventKind,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::prelude::*;
use std::io::{self, stdout};
use std::time::Duration;

fn main() -> io::Result<()> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("ghtop {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if std::env::args().any(|a| a == "--update") {
        return run_update();
    }

    let cfg = config::load_config();

    let initial_theme = std::env::args()
        .position(|a| a == "--theme")
        .map(|pos| {
            let val = std::env::args().nth(pos + 1);
            match val {
                Some(name) if !name.starts_with('-') => name,
                _ => {
                    eprintln!("--theme requires a theme name");
                    eprintln!("available: {}", theme::THEME_NAMES.join(", "));
                    std::process::exit(1);
                }
            }
        })
        .map(|name| {
            theme::Theme::by_name(&name).unwrap_or_else(|| {
                eprintln!(
                    "unknown theme '{}'. available: {}",
                    name,
                    theme::THEME_NAMES.join(", ")
                );
                std::process::exit(1);
            })
        })
        .or_else(|| theme::Theme::by_name(&cfg.theme));

    let demo_mode = std::env::args().any(|a| a == "--demo");

    // --repo owner/name pins the collector to a single repo (skip discovery).
    let scope = std::env::args()
        .position(|a| a == "--repo")
        .and_then(|pos| std::env::args().nth(pos + 1))
        .map(collector::RepoScope::Single)
        .unwrap_or(collector::RepoScope::Auto);

    // Polling cadence/scope: config.toml defaults, then env overrides.
    let collector_cfg = with_env_overrides(cfg.collector.clone());

    // Auth gate: every non-demo path needs an authenticated `gh`. Fail
    // early with an actionable message instead of rendering an empty TUI.
    if !demo_mode && !collector::gh::gh_auth_status() {
        eprintln!("ghtop requires the `gh` CLI installed and authenticated.");
        eprintln!("Install:   https://cli.github.com/");
        eprintln!("Sign in:   gh auth login");
        std::process::exit(1);
    }

    if std::env::args().any(|a| a == "--once") {
        // `--once` stays fully synchronous: build a collector locally,
        // run two ticks (the second one picks up the selected run's jobs
        // and populates the cache), then print and exit.
        if demo_mode {
            let mut app = App::new_with_config(
                initial_theme.unwrap_or_default(),
                cfg.panels,
                None,
                cfg.org_limits.clone(),
            );
            demo::populate_demo(&mut app);
            print_snapshot(&app.gh_state, &app.org_limits);
        } else {
            let mut collector = collector::GhCollector::new(scope, collector_cfg);
            collector.collect(collector::TickScope::Fast, None);
            let selected = collector
                .state()
                .runs
                .first()
                .map(|r| (r.repo.clone(), r.run_id));
            collector.collect(collector::TickScope::Fast, selected);
            print_snapshot(collector.state(), &cfg.org_limits);
        }
        return Ok(());
    }

    enable_raw_mode()?;
    stdout().execute(EnterAlternateScreen)?;
    stdout().execute(EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;

    let gh_handle = if demo_mode {
        None
    } else {
        Some(collector::spawn_worker(scope, collector_cfg))
    };

    let app_result = run_app(
        &mut terminal,
        demo_mode,
        initial_theme,
        cfg.panels,
        gh_handle,
        cfg.org_limits,
    );

    let r1 = stdout().execute(DisableMouseCapture).map(|_| ());
    let r2 = disable_raw_mode();
    let r3 = stdout().execute(LeaveAlternateScreen).map(|_| ());

    app_result.and(r1).and(r2).and(r3)
}

/// Apply env-var overrides (highest precedence) on top of the config-file
/// collector settings. Only the most-tuned knobs are exposed via env.
fn with_env_overrides(mut cfg: collector::CollectorConfig) -> collector::CollectorConfig {
    if let Some(v) = std::env::var("GHTOP_POLL_RUNS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        cfg.interval_runlist = v;
    }
    if let Some(v) = std::env::var("GHTOP_MAX_REPOS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        cfg.max_repos = v;
    }
    if let Some(v) = std::env::var("GHTOP_STALE_PUSH_DAYS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    {
        cfg.stale_push_secs = v * 24 * 3600;
    }
    cfg
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    demo_mode: bool,
    initial_theme: Option<theme::Theme>,
    panels: config::PanelVisibility,
    gh_handle: Option<collector::GhHandle>,
    org_limits: std::collections::HashMap<String, u64>,
) -> io::Result<()> {
    let mut app = App::new_with_config(
        initial_theme.unwrap_or_default(),
        panels,
        gh_handle,
        org_limits,
    );
    if demo_mode {
        demo::populate_demo(&mut app);
    } else {
        // Kick off the first tick now so the worker is already fetching
        // by the time the first frame renders.
        app.request_tick();
    }

    let mut last_tick = std::time::Instant::now();
    let tick_interval = Duration::from_secs(2);
    let render_interval = Duration::from_millis(500);

    loop {
        // Pull whatever the worker has produced before drawing. Cheap —
        // bounded to a single Vec swap when fresh data is available.
        app.drain_state();
        terminal.draw(|f| ui::draw(f, &app))?;
        // Paint OSC 8 hyperlinks on top of the cells ratatui just drew —
        // ratatui's per-cell rendering can't carry escape sequences itself.
        ui::flush_hyperlinks()?;

        let _had_input = if event::poll(render_interval)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if app.help_open {
                        app.help_open = false;
                    } else if app.jump_open {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('q') => app.jump_close(),
                            KeyCode::Down | KeyCode::Char('j') => app.jump_select_next(),
                            KeyCode::Up | KeyCode::Char('k') => app.jump_select_prev(),
                            KeyCode::Enter | KeyCode::Char(' ') => app.jump_confirm(),
                            _ => {}
                        }
                    } else if app.view_open {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('v') => app.view_open = false,
                            KeyCode::Char(c @ '1'..='2') => app.toggle_panel(c as u8 - b'0'),
                            KeyCode::Char('t') => app.cycle_theme(),
                            _ => {}
                        }
                    } else if app.config_open {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('c') => {
                                app.toggle_config()
                            }
                            KeyCode::Down | KeyCode::Char('j') => app.config_select_next(),
                            KeyCode::Up | KeyCode::Char('k') => app.config_select_prev(),
                            KeyCode::Enter | KeyCode::Char(' ') => app.config_toggle_selected(),
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') => app.quit(),
                            KeyCode::Char('r') if !demo_mode => app.request_tick(),
                            KeyCode::Down | KeyCode::Char('j') => app.select_next(),
                            KeyCode::Up | KeyCode::Char('k') => app.select_prev(),
                            KeyCode::Char('t') => app.cycle_theme(),
                            KeyCode::Char(c @ '1'..='2') => app.toggle_panel(c as u8 - b'0'),
                            KeyCode::Char('c') => app.toggle_config(),
                            KeyCode::Char('v') => app.toggle_view_menu(),
                            KeyCode::Char('o') => app.trigger_jump_to_pane(),
                            KeyCode::Char('?') => app.toggle_help(),
                            _ => {}
                        }
                    }
                }
                Event::Mouse(mouse) => {
                    handle_mouse_event(&mut app, mouse);
                }
                _ => {}
            }
            true
        } else {
            false
        };

        // Heartbeat: queue a background tick every `tick_interval`.
        // Input never inhibits this anymore — the tick is non-blocking,
        // so it can't compete with user actions for the main thread.
        if !demo_mode && last_tick.elapsed() >= tick_interval {
            app.request_tick();
            last_tick = std::time::Instant::now();
        }

        if app.should_quit {
            break;
        }
    }

    Ok(())
}

fn handle_mouse_event(app: &mut App, mouse: MouseEvent) {
    if app.help_open || app.view_open || app.config_open || app.jump_open {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollDown => app.select_next(),
        MouseEventKind::ScrollUp => app.select_prev(),
        _ => {}
    }
}

/// `--once` text snapshot: prints the current run list as a plain table.
fn print_snapshot(
    state: &collector::GhState,
    org_limits: &std::collections::HashMap<String, u64>,
) {
    let runs = &state.runs;
    let repo_count = runs
        .iter()
        .map(|r| r.repo.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();
    println!(
        "ghtop — {} runs across {} repos (api {}/{})",
        runs.len(),
        repo_count,
        state.quota.core_used,
        state.quota.core_limit,
    );
    if !state.quota.orgs.is_empty() {
        let period = if state.quota.orgs_period.is_empty() {
            "current month"
        } else {
            state.quota.orgs_period.as_str()
        };
        println!("  Actions minutes ({}):", period);
        for o in &state.quota.orgs {
            // User config overrides the auto-detected plan + budget cap.
            let cap = org_limits.get(&o.org).copied().or_else(|| o.available_minutes());
            match cap {
                Some(limit) => {
                    let pct = if limit == 0 {
                        0.0
                    } else {
                        (o.minutes_used as f64 / limit as f64) * 100.0
                    };
                    println!(
                        "    {:<22} {:>5} / {:>5} min  {:>3.0}%",
                        o.org, o.minutes_used, limit, pct
                    );
                }
                None => println!("    {:<22} {:>5} min", o.org, o.minutes_used),
            }
        }
    }
    if state.auth_failed {
        println!("  ! gh auth failed — run `gh auth login`");
    }
    if runs.is_empty() {
        if state.last_refresh_at == 0 {
            println!("  (no data yet — first poll still running)");
        } else {
            println!("  (no runs in any active repo)");
        }
        return;
    }

    println!(
        "{:<3} {:<30} {:<22} {:<22} {:<10} {:<8}",
        "S", "REPO", "WORKFLOW", "BRANCH", "AGE", "DUR"
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for run in runs {
        let status = run_status_label(run);
        let age = now.saturating_sub(run.created_at);
        let dur = run.duration().as_secs();
        println!(
            "{:<3} {:<30} {:<22} {:<22} {:<10} {:<8}",
            status,
            truncate(&run.repo, 30),
            truncate(&run.workflow_name, 22),
            truncate(&run.branch, 22),
            fmt_age(age),
            fmt_dur(dur),
        );
    }
}

fn run_status_label(run: &model::workflow::WorkflowRun) -> &'static str {
    use model::workflow::{Conclusion, RunStatus};
    match run.status {
        RunStatus::Queued => "?",
        RunStatus::InProgress => "*",
        RunStatus::Completed => match run.conclusion {
            Some(Conclusion::Success) => "v",
            Some(Conclusion::Failure) | Some(Conclusion::StartupFailure) => "x",
            Some(Conclusion::TimedOut) => "T",
            Some(Conclusion::Cancelled) => "-",
            _ => "?",
        },
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let take = max.saturating_sub(1);
        let head: String = s.chars().take(take).collect();
        format!("{head}…")
    }
}

fn fmt_age(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn fmt_dur(secs: u64) -> String {
    if secs == 0 {
        "—".into()
    } else if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn run_update() -> io::Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    println!("ghtop v{current} — checking for updates...\n");

    let tmp = tempfile::Builder::new()
        .prefix("ghtop-installer-")
        .suffix(".sh")
        .tempfile()?;
    let installer_path = tmp.path().to_path_buf();

    let dl_status = std::process::Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "-LsSf",
            "https://github.com/graykode/ghtop/releases/latest/download/ghtop-installer.sh",
            "-o",
        ])
        .arg(&installer_path)
        .status()?;

    if !dl_status.success() {
        eprintln!("\nDownload failed. You can also update manually:");
        eprintln!("  cargo install ghtop --force");
        std::process::exit(1);
    }

    let status = std::process::Command::new("sh").arg(&installer_path).status()?;
    drop(tmp);

    if !status.success() {
        eprintln!("\nUpdate failed. You can also update manually:");
        eprintln!("  cargo install ghtop --force");
        std::process::exit(1);
    }
    Ok(())
}
