//! GitHub Actions runs panel.
//!
//! Mirrors the public surface of `sessions.rs` so `ui/mod.rs` can swap one
//! call for the other. Top half is a scrollable run table; bottom half is
//! a detail pane for the currently-selected run.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table};
use ratatui::Frame;

use crate::app::App;
use crate::model::workflow::{Annotation, Conclusion, JobInfo, RunStatus, WorkflowRun};
use crate::theme::Theme;

use super::{btop_block_active, fmt_age, truncate_str};

pub(crate) fn draw_runs_panel(f: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    draw_runs_panel_active(f, app, area, theme, false);
}

pub(crate) fn draw_runs_panel_active(
    f: &mut Frame,
    app: &App,
    area: Rect,
    theme: &Theme,
    active: bool,
) {
    let block = btop_block_active("runs", "⁶", theme.proc_box, theme, active);
    f.render_widget(block, area);

    let inner = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let runs = &app.gh_state.runs;
    let auth_failed = &app.gh_state.auth_failed;
    let loading = app.gh_state.last_refresh_at == 0;

    let detail_reserve: u16 = if inner.height <= 10 {
        4.min(inner.height.saturating_sub(2))
    } else {
        7.min(inner.height / 2)
    };
    let max_table = inner.height.saturating_sub(detail_reserve);
    // +1 for the header row; one run row per WorkflowRun, plus extra rows
    // for jobs/steps under any expanded (selected or in-progress) run.
    let total_rows = total_expanded_rows(runs, app.selected_run);
    let table_h = (1 + total_rows as u16).min(max_table);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(table_h.max(1)),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(inner);

    // Separator between table and detail.
    {
        let sep = chunks[1];
        let line = "─".repeat(sep.width as usize);
        f.render_widget(
            Paragraph::new(Span::styled(line, Style::default().fg(theme.proc_box))),
            sep,
        );
    }

    if !auth_failed.is_empty() {
        let banner = Paragraph::new(Span::styled(
            format!(
                "auth failed: {} — run gh auth login / check config tokens",
                auth_failed.join(", ")
            ),
            Style::default().fg(theme.status_fg),
        ));
        f.render_widget(banner.clone(), chunks[0]);
        f.render_widget(banner, chunks[2]);
        return;
    }
    if runs.is_empty() {
        let msg = if loading { "loading…" } else { "no runs" };
        let placeholder = Paragraph::new(Span::styled(
            msg,
            Style::default().fg(theme.inactive_fg),
        ));
        // Render in both halves so the panel doesn't look half-drawn
        // while we're waiting for the worker's first reply.
        f.render_widget(placeholder.clone(), chunks[0]);
        f.render_widget(placeholder, chunks[2]);
        return;
    }

    draw_table(f, app, chunks[0], theme, runs);
    draw_detail(f, app, chunks[2], theme, runs);
}

fn draw_table(f: &mut Frame, app: &App, area: Rect, theme: &Theme, runs: &[WorkflowRun]) {
    let w = area.width;
    let cols = TableColumns {
        event: w >= 80,
        branch: w >= 70,
        duration: w >= 90,
        // Account badge column — only when the merged view mixes accounts.
        account_w: account_column_width(runs),
    };

    let mut header_cells: Vec<Cell> = vec![
        Cell::from(" "),
        Cell::from(Span::styled("S", header_style(theme))),
    ];
    if cols.account_w > 0 {
        header_cells.push(Cell::from(Span::styled("ACCOUNT", header_style(theme))));
    }
    header_cells.push(Cell::from(Span::styled("REPO", header_style(theme))));
    header_cells.push(Cell::from(Span::styled("WORKFLOW", header_style(theme))));
    if cols.branch {
        header_cells.push(Cell::from(Span::styled("BRANCH", header_style(theme))));
    }
    if cols.event {
        header_cells.push(Cell::from(Span::styled("EVENT", header_style(theme))));
    }
    header_cells.push(Cell::from(Span::styled("AGE", header_style(theme))));
    if cols.duration {
        header_cells.push(Cell::from(Span::styled("DUR", header_style(theme))));
    }

    let mut rows: Vec<Row> = Vec::with_capacity(runs.len() * 2);
    let selected = app.selected_run.min(runs.len().saturating_sub(1));
    let now = now_secs();
    // Row index of the selected run inside `rows` (job rows shift it).
    let mut selected_row = 0;

    for (i, run) in runs.iter().enumerate() {
        let is_selected = i == selected;
        if is_selected {
            selected_row = rows.len();
        }
        rows.push(build_run_row(run, is_selected, now, theme, &cols));

        if !should_expand(run, is_selected) {
            continue;
        }
        for (j_idx, job) in run.jobs.iter().enumerate() {
            let last_job = j_idx + 1 == run.jobs.len();
            rows.push(build_job_row(job, last_job, theme, &cols));
        }
    }

    let mut widths: Vec<Constraint> = vec![
        Constraint::Length(1), // marker
        Constraint::Length(1), // status
    ];
    if cols.account_w > 0 {
        widths.push(Constraint::Length(cols.account_w as u16)); // account badge
    }
    widths.push(Constraint::Length(24)); // repo
    widths.push(Constraint::Min(10)); // workflow / tree label
    if cols.branch {
        widths.push(Constraint::Length(16));
    }
    if cols.event {
        widths.push(Constraint::Length(10));
    }
    widths.push(Constraint::Length(8)); // age
    if cols.duration {
        widths.push(Constraint::Length(6));
    }

    let table = Table::new(rows, widths).header(Row::new(header_cells));
    // Stateful render: ratatui scrolls the body so the selected row stays
    // visible when the list is taller than the panel.
    let mut state = app.runs_table_state.borrow_mut();
    state.select(Some(selected_row));
    f.render_stateful_widget(table, area, &mut state);
}

/// Which optional columns the runs table shows, derived from the panel
/// width and the account mix.
struct TableColumns {
    account_w: usize,
    branch: bool,
    event: bool,
    duration: bool,
}

/// Width of the ACCOUNT badge column, or 0 when every visible run comes
/// from the same account — single-account users keep the legacy layout
/// byte-identical.
fn account_column_width(runs: &[WorkflowRun]) -> usize {
    const MAX_ACCOUNT_WIDTH: usize = 12;
    let mut accounts: Vec<&str> = runs.iter().map(|r| r.account.as_str()).collect();
    accounts.sort_unstable();
    accounts.dedup();
    if accounts.len() < 2 {
        return 0;
    }
    accounts
        .iter()
        .map(|a| a.chars().count())
        .max()
        .unwrap_or(0)
        .max("ACCOUNT".len())
        .min(MAX_ACCOUNT_WIDTH)
}

fn build_run_row<'a>(
    run: &'a WorkflowRun,
    is_selected: bool,
    now: u64,
    theme: &Theme,
    cols: &TableColumns,
) -> Row<'a> {
    let marker = if is_selected { "►" } else { " " };
    let (icon, icon_color) = status_glyph_for(run.status, run.conclusion, theme);

    let row_style = if is_selected {
        Style::default()
            .bg(theme.selected_bg)
            .fg(theme.selected_fg)
            .add_modifier(Modifier::BOLD)
    } else if run.status == RunStatus::Completed {
        if let Some(c) = run.conclusion {
            if c.is_failure() {
                Style::default().fg(theme.status_fg)
            } else {
                Style::default().fg(theme.inactive_fg)
            }
        } else {
            Style::default().fg(theme.inactive_fg)
        }
    } else {
        Style::default()
    };

    let age = now.saturating_sub(run.created_at);
    let dur = run.duration().as_secs();

    let mut cells: Vec<Cell> = vec![
        Cell::from(Span::styled(marker, Style::default().fg(theme.hi_fg))),
        Cell::from(Span::styled(icon, Style::default().fg(icon_color))),
    ];
    if cols.account_w > 0 {
        cells.push(Cell::from(truncate_str(&run.account, cols.account_w)));
    }
    cells.push(Cell::from(truncate_str(&run.repo, 24)));
    cells.push(Cell::from(truncate_str(&run.workflow_name, 24)));
    if cols.branch {
        cells.push(Cell::from(truncate_str(&run.branch, 16)));
    }
    if cols.event {
        cells.push(Cell::from(truncate_str(&run.event, 10)));
    }
    cells.push(Cell::from(fmt_age(age)));
    if cols.duration {
        cells.push(Cell::from(fmt_duration_short(dur)));
    }

    Row::new(cells).style(row_style)
}

fn build_job_row<'a>(
    job: &'a JobInfo,
    last: bool,
    theme: &Theme,
    cols: &TableColumns,
) -> Row<'a> {
    let connector = if last { "└─" } else { "├─" };
    let (glyph, color) = status_glyph_for(job.status.unwrap_or(RunStatus::Queued), job.conclusion, theme);
    let label = format!("{connector} {}", job.name);
    let mut cells: Vec<Cell> = vec![
        Cell::from(" "),
        Cell::from(Span::styled(glyph, Style::default().fg(color))),
    ];
    if cols.account_w > 0 {
        cells.push(Cell::from("")); // no account badge on child rows
    }
    cells.push(Cell::from("")); // no repo on child rows
    cells.push(Cell::from(Span::styled(
        label,
        Style::default().fg(theme.main_fg),
    )));
    if cols.branch {
        cells.push(Cell::from(""));
    }
    if cols.event {
        cells.push(Cell::from(""));
    }
    cells.push(Cell::from(""));
    if cols.duration {
        cells.push(Cell::from(job_duration_text(job)));
    }
    Row::new(cells).style(Style::default().fg(theme.graph_text))
}

fn job_duration_text(job: &JobInfo) -> String {
    let end = job.completed_at.unwrap_or_else(now_secs);
    let started = job.started_at;
    if started == 0 || end < started {
        return String::new();
    }
    fmt_duration_short(end - started)
}

fn total_expanded_rows(runs: &[WorkflowRun], selected_idx: usize) -> usize {
    let mut total = 0usize;
    for (i, run) in runs.iter().enumerate() {
        total += 1;
        if should_expand(run, i == selected_idx) {
            total += run.jobs.len();
        }
    }
    total
}

fn should_expand(run: &WorkflowRun, is_selected: bool) -> bool {
    (is_selected || run.status.is_active()) && !run.jobs.is_empty()
}

fn draw_detail(f: &mut Frame, app: &App, area: Rect, theme: &Theme, runs: &[WorkflowRun]) {
    if area.height == 0 || runs.is_empty() {
        return;
    }
    let idx = app.selected_run.min(runs.len() - 1);
    let run = &runs[idx];

    let label_style = Style::default().fg(theme.inactive_fg);
    let inner_w = area.width as usize;
    let url_label = "url ";
    let url_label_w = url_label.chars().count();

    // ── Line 1: URL ────────────────────────────────────────────────────
    // Rendered as plain text by ratatui, then overlaid with an OSC 8
    // hyperlink wrapper post-draw so terminals that support it can
    // Cmd+click. Visible text width is preserved so the overlay lines up
    // with the cells ratatui drew.
    let url_text = truncate_str(&run.html_url, inner_w.saturating_sub(url_label_w).max(4));
    let url_line = Line::from(vec![
        Span::styled(url_label, label_style),
        Span::raw(url_text.clone()),
    ]);
    super::hyperlink::push(
        area.x + url_label_w as u16,
        area.y,
        run.html_url.clone(),
        url_text,
    );

    // ── Line 2: commit ─────────────────────────────────────────────────
    let sha_short = if run.commit_sha.len() >= 7 {
        &run.commit_sha[..7]
    } else {
        &run.commit_sha
    };
    let commit_msg = truncate_str(
        run.commit_message.lines().next().unwrap_or(""),
        inner_w.saturating_sub("commit ".len() + sha_short.len() + 2),
    );
    let commit = Line::from(vec![
        Span::styled("commit ", label_style),
        Span::styled(sha_short, Style::default().fg(theme.hi_fg)),
        Span::raw("  "),
        Span::raw(commit_msg),
    ]);

    // ── Empty spacer + failure detail ──────────────────────────────────
    // The header (URL + commit) is two lines. Then a blank line, then
    // the content. Priority order:
    //   1. real annotations (linter findings, ::error:: commands)
    //   2. "loading…" while the job tree for this run hasn't arrived yet
    //      (newly-selected run we've never drilled into)
    //   3. "loading annotations…" while jobs are here but the annotation
    //      fetch for at least one failed job is still in flight
    //   4. fallback: ✗ job-name / └─ step-name from cached job tree
    let mut lines: Vec<Line> = vec![url_line, commit];
    let after_header = area.height.saturating_sub(2) as usize;
    if after_header > 1 {
        lines.push(Line::raw(""));
        let budget = after_header - 1;
        let detail = collect_annotations(run, budget, inner_w, theme);
        let loading_style = Style::default()
            .fg(theme.hi_fg)
            .add_modifier(Modifier::BOLD);
        if !detail.is_empty() {
            lines.extend(detail);
        } else if run.jobs.is_empty() {
            lines.push(Line::from(Span::styled(loading_text("loading"), loading_style)));
        } else if has_pending_annotation_fetch(run) {
            lines.push(Line::from(Span::styled(
                loading_text("loading annotations"),
                loading_style,
            )));
        } else {
            lines.extend(collect_failures(run, budget, inner_w, theme));
        }
    }

    f.render_widget(Paragraph::new(lines), area);
}

/// Time-based dot animation so the placeholder feels alive between the
/// 500 ms render ticks. Cycles `prefix.` → `prefix..` → `prefix...` every
/// 400 ms regardless of which render this is invoked from.
fn loading_text(prefix: &str) -> String {
    let phase = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_millis() / 400) as usize)
        .unwrap_or(0);
    let dots = ".".repeat((phase % 3) + 1);
    format!("{prefix}{dots}")
}

/// `true` when the run has at least one failed job whose annotations
/// we haven't tried to fetch yet — i.e. the UI should show "loading…"
/// instead of the step-list fallback because real annotation rows may
/// arrive on the next tick.
fn has_pending_annotation_fetch(run: &WorkflowRun) -> bool {
    run.jobs.iter().any(|j| {
        !j.annotations_fetched
            && matches!(
                j.conclusion,
                Some(Conclusion::Failure)
                    | Some(Conclusion::StartupFailure)
                    | Some(Conclusion::TimedOut)
            )
    })
}

/// Render annotations across all failed jobs as `<job>: <path>#L<line>`
/// + `<message>` pairs. Returns empty when no failed job has any
///   annotations attached yet (caller falls back to the step list).
fn collect_annotations(
    run: &WorkflowRun,
    max_lines: usize,
    max_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    if max_lines == 0 {
        return out;
    }
    for job in &run.jobs {
        if job.annotations.is_empty() {
            continue;
        }
        for ann in &job.annotations {
            if out.len() + 2 > max_lines {
                break;
            }
            out.push(annotation_location_line(&job.name, ann, max_width, theme));
            out.push(annotation_message_line(ann, max_width));
        }
        if out.len() >= max_lines {
            break;
        }
    }
    out
}

fn annotation_location_line(
    job_name: &str,
    ann: &Annotation,
    max_width: usize,
    theme: &Theme,
) -> Line<'static> {
    // Generic annotations (e.g. "Process completed with exit code 1.")
    // are pinned to the workflow file under `.github/` (or `.forgejo/` /
    // `.gitea/` on Forgejo); GitHub's own UI hides the path for these and
    // just shows the job name. Mirror that so the panel doesn't read like
    // noise.
    let combined = if is_generic_annotation_path(&ann.path) {
        job_name.to_string()
    } else {
        let loc = if ann.start_line > 0 {
            format!("{}#L{}", ann.path, ann.start_line)
        } else {
            ann.path.clone()
        };
        format!("{job_name}: {loc}")
    };
    let trimmed = truncate_str(&combined, max_width);
    Line::from(vec![Span::styled(
        trimmed,
        annotation_level_style(&ann.level, theme),
    )])
}

fn is_generic_annotation_path(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    [".github", ".forgejo", ".gitea"]
        .iter()
        .any(|dir| path == *dir || path.starts_with(&format!("{dir}/")))
}

fn annotation_message_line(ann: &Annotation, max_width: usize) -> Line<'static> {
    let body = if !ann.title.is_empty()
        && !ann.message.starts_with(&format!("{}:", ann.title))
    {
        format!("{}: {}", ann.title, ann.message)
    } else {
        ann.message.replace('\n', " ")
    };
    let trimmed = truncate_str(&body, max_width);
    Line::from(vec![Span::raw(trimmed)])
}

fn annotation_level_style(level: &str, theme: &Theme) -> Style {
    let color = match level {
        "warning" => theme.warning_fg,
        "notice" => Color::Blue,
        // "failure" and anything unexpected fall back to the error color.
        _ => theme.status_fg,
    };
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

/// Fallback when annotations haven't been (or can't be) fetched: emit
/// `✗ job-name` per failed job + indented `└─ step-name` per failed step.
fn collect_failures(
    run: &WorkflowRun,
    max_lines: usize,
    max_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    if max_lines == 0 {
        return out;
    }
    for job in &run.jobs {
        let job_failed = matches!(
            job.conclusion,
            Some(Conclusion::Failure) | Some(Conclusion::StartupFailure) | Some(Conclusion::TimedOut)
        );
        let failed_steps: Vec<&str> = job
            .steps
            .iter()
            .filter(|s| {
                matches!(
                    s.conclusion,
                    Some(Conclusion::Failure)
                        | Some(Conclusion::StartupFailure)
                        | Some(Conclusion::TimedOut)
                )
            })
            .map(|s| s.name.as_str())
            .collect();
        if !job_failed && failed_steps.is_empty() {
            continue;
        }
        if out.len() >= max_lines {
            break;
        }
        let head = truncate_str(&job.name, max_width.saturating_sub(2));
        out.push(Line::from(vec![
            Span::styled("✗ ", Style::default().fg(theme.status_fg)),
            Span::styled(head, Style::default().add_modifier(Modifier::BOLD)),
        ]));
        for step in failed_steps {
            if out.len() >= max_lines {
                break;
            }
            let s = truncate_str(step, max_width.saturating_sub(6));
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("└─ ", Style::default().fg(theme.status_fg)),
                Span::raw(s),
            ]));
        }
    }
    out
}

fn header_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.title)
        .add_modifier(Modifier::BOLD)
}

/// One-character status icon + colour. Shared by run, job, and step rows
/// so the tree reads consistently.
fn status_glyph_for(
    status: RunStatus,
    conclusion: Option<Conclusion>,
    theme: &Theme,
) -> (&'static str, Color) {
    match status {
        RunStatus::Queued => ("⏸", theme.inactive_fg),
        RunStatus::InProgress => ("●", theme.hi_fg),
        RunStatus::Completed => match conclusion {
            Some(Conclusion::Success) => ("✓", theme.proc_misc),
            Some(Conclusion::Failure) | Some(Conclusion::StartupFailure) => ("✗", theme.status_fg),
            Some(Conclusion::TimedOut) => ("⏱", theme.status_fg),
            Some(Conclusion::Cancelled) => ("⊘", theme.inactive_fg),
            Some(Conclusion::Skipped) => ("⤼", theme.inactive_fg),
            Some(Conclusion::ActionRequired) => ("!", theme.status_fg),
            Some(Conclusion::Neutral) => ("◌", theme.inactive_fg),
            None => ("?", theme.inactive_fg),
        },
    }
}

fn fmt_duration_short(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_run(status: RunStatus, conclusion: Option<Conclusion>) -> WorkflowRun {
        WorkflowRun {
            run_id: 1,
            run_number: 42,
            account: "github".into(),
            repo: "owner/repo".into(),
            workflow_name: "CI".into(),
            branch: "main".into(),
            event: "push".into(),
            status,
            conclusion,
            actor: String::new(),
            commit_sha: "abcdef1234567890".into(),
            commit_message: "fix something".into(),
            created_at: 1_700_000_000,
            updated_at: 1_700_000_100,
            html_url: "https://github.com/owner/repo/actions/runs/1".into(),
            jobs: Vec::new(),
        }
    }

    #[test]
    fn status_glyph_picks_failure_red_for_failed() {
        let run = sample_run(RunStatus::Completed, Some(Conclusion::Failure));
        let theme = crate::theme::Theme::default();
        let (glyph, color) = status_glyph_for(run.status, run.conclusion, &theme);
        assert_eq!(glyph, "✗");
        assert_eq!(color, theme.status_fg);
    }

    #[test]
    fn status_glyph_picks_dot_for_in_progress() {
        let run = sample_run(RunStatus::InProgress, None);
        let theme = crate::theme::Theme::default();
        let (glyph, _) = status_glyph_for(run.status, run.conclusion, &theme);
        assert_eq!(glyph, "●");
    }

    #[test]
    fn fmt_duration_short_buckets() {
        assert_eq!(fmt_duration_short(0), "0s");
        assert_eq!(fmt_duration_short(45), "45s");
        assert_eq!(fmt_duration_short(125), "2m05s");
        assert_eq!(fmt_duration_short(7320), "2h02m");
    }

    #[test]
    fn collect_failures_skips_passed_jobs() {
        use crate::model::workflow::JobInfo;
        let mut run = sample_run(RunStatus::Completed, Some(Conclusion::Success));
        run.jobs = vec![JobInfo {
            name: "build".into(),
            status: Some(RunStatus::Completed),
            conclusion: Some(Conclusion::Success),
            ..Default::default()
        }];
        assert!(collect_failures(&run, 10, 80, &Theme::default()).is_empty());
    }

    #[test]
    fn collect_failures_lists_failed_job_and_step() {
        use crate::model::workflow::{JobInfo, StepInfo};
        let mut run = sample_run(RunStatus::Completed, Some(Conclusion::Failure));
        run.jobs = vec![JobInfo {
            name: "test".into(),
            status: Some(RunStatus::Completed),
            conclusion: Some(Conclusion::Failure),
            steps: vec![
                StepInfo {
                    number: 1,
                    name: "checkout".into(),
                    status: Some(RunStatus::Completed),
                    conclusion: Some(Conclusion::Success),
                },
                StepInfo {
                    number: 2,
                    name: "pytest".into(),
                    status: Some(RunStatus::Completed),
                    conclusion: Some(Conclusion::Failure),
                },
            ],
            ..Default::default()
        }];
        let lines = collect_failures(&run, 10, 80, &Theme::default());
        // Expect: one line for the job, one indented line for the failed step.
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>())
            .collect();
        assert_eq!(rendered.len(), 2, "{rendered:?}");
        assert!(rendered[0].contains("test"), "{rendered:?}");
        assert!(rendered[1].contains("pytest"), "{rendered:?}");
        // Successful step must not appear.
        assert!(!rendered.iter().any(|l| l.contains("checkout")), "{rendered:?}");
    }

    #[test]
    fn collect_annotations_renders_location_and_message() {
        use crate::model::workflow::{Annotation, JobInfo};
        let mut run = sample_run(RunStatus::Completed, Some(Conclusion::Failure));
        run.jobs = vec![JobInfo {
            id: 42,
            name: "lint".into(),
            status: Some(RunStatus::Completed),
            conclusion: Some(Conclusion::Failure),
            annotations: vec![Annotation {
                level: "failure".into(),
                path: "app/helpers/tender_registry_helper.rb".into(),
                start_line: 674,
                title: String::new(),
                message: "Layout/HashAlignment: Align the keys of a hash literal.".into(),
            }],
            ..Default::default()
        }];
        let lines = collect_annotations(&run, 10, 120, &Theme::default());
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>())
            .collect();
        assert_eq!(rendered.len(), 2, "{rendered:?}");
        assert_eq!(
            rendered[0],
            "lint: app/helpers/tender_registry_helper.rb#L674"
        );
        assert_eq!(
            rendered[1],
            "Layout/HashAlignment: Align the keys of a hash literal."
        );
    }

    #[test]
    fn collect_annotations_hides_path_for_generic_dotgithub() {
        use crate::model::workflow::{Annotation, JobInfo};
        let mut run = sample_run(RunStatus::Completed, Some(Conclusion::Failure));
        run.jobs = vec![JobInfo {
            id: 7,
            name: "scan_ruby".into(),
            conclusion: Some(Conclusion::Failure),
            annotations: vec![Annotation {
                level: "failure".into(),
                path: ".github".into(),
                start_line: 13,
                title: String::new(),
                message: "Process completed with exit code 3.".into(),
            }],
            ..Default::default()
        }];
        let lines = collect_annotations(&run, 4, 120, &Theme::default());
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>())
            .collect();
        assert_eq!(rendered, vec![
            "scan_ruby".to_string(),
            "Process completed with exit code 3.".to_string(),
        ]);
    }

    #[test]
    fn collect_annotations_empty_when_no_annotations() {
        use crate::model::workflow::JobInfo;
        let mut run = sample_run(RunStatus::Completed, Some(Conclusion::Failure));
        run.jobs = vec![JobInfo {
            id: 1,
            name: "lint".into(),
            conclusion: Some(Conclusion::Failure),
            annotations: Vec::new(),
            ..Default::default()
        }];
        assert!(collect_annotations(&run, 10, 80, &Theme::default()).is_empty());
    }

    #[test]
    fn collect_failures_respects_max_lines() {
        use crate::model::workflow::{JobInfo, StepInfo};
        let mut run = sample_run(RunStatus::Completed, Some(Conclusion::Failure));
        let steps: Vec<StepInfo> = (0..5)
            .map(|i| StepInfo {
                number: i,
                name: format!("step{}", i),
                status: Some(RunStatus::Completed),
                conclusion: Some(Conclusion::Failure),
            })
            .collect();
        run.jobs = vec![JobInfo {
            name: "test".into(),
            status: Some(RunStatus::Completed),
            conclusion: Some(Conclusion::Failure),
            steps,
            ..Default::default()
        }];
        assert_eq!(collect_failures(&run, 3, 80, &Theme::default()).len(), 3);
    }

    /// Render the runs panel into a TestBackend and return the visible text.
    fn render_panel(width: u16, height: u16, runs: Vec<WorkflowRun>) -> String {
        use crate::config::PanelVisibility;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = App::new_with_config(
            Theme::default(),
            PanelVisibility::default(),
            None,
            std::collections::HashMap::new(),
        );
        app.gh_state.runs = runs;
        app.gh_state.last_refresh_at = 1;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_runs_panel(f, &app, f.area(), &app.theme))
            .unwrap();
        format!("{}", terminal.backend())
    }

    #[test]
    fn account_column_hidden_for_single_account() {
        // All runs share one account → legacy layout, no badge column.
        let runs = vec![
            sample_run(RunStatus::InProgress, None),
            sample_run(RunStatus::Completed, Some(Conclusion::Success)),
        ];
        let text = render_panel(120, 20, runs);
        assert!(
            !text.contains("ACCOUNT"),
            "badge column must be hidden for one account\n{text}"
        );
        // Header keeps the legacy column order: S then REPO.
        assert!(text.contains("S REPO"), "legacy header layout\n{text}");
    }

    #[test]
    fn account_column_shown_for_multiple_accounts() {
        let mut other = sample_run(RunStatus::Completed, Some(Conclusion::Success));
        other.account = "codeberg".into();
        let runs = vec![sample_run(RunStatus::InProgress, None), other];
        let text = render_panel(120, 20, runs);
        assert!(text.contains("ACCOUNT"), "badge column expected\n{text}");
        assert!(text.contains("github"), "github badge missing\n{text}");
        assert!(text.contains("codeberg"), "codeberg badge missing\n{text}");
    }

    #[test]
    fn account_width_caps_at_12_and_hides_for_one() {
        let mut a = sample_run(RunStatus::Completed, Some(Conclusion::Success));
        a.account = "a-very-long-account-name".into();
        let runs = vec![sample_run(RunStatus::InProgress, None), a];
        assert_eq!(account_column_width(&runs), 12);
        let runs = vec![sample_run(RunStatus::InProgress, None)];
        assert_eq!(account_column_width(&runs), 0);
    }

    #[test]
    fn collect_annotations_hides_path_for_forgejo_dirs() {
        use crate::model::workflow::{Annotation, JobInfo};
        for path in [
            ".forgejo",
            ".forgejo/workflows/ci.yaml",
            ".gitea",
            ".gitea/workflows/ci.yaml",
        ] {
            let mut run = sample_run(RunStatus::Completed, Some(Conclusion::Failure));
            run.jobs = vec![JobInfo {
                id: 7,
                name: "scan".into(),
                conclusion: Some(Conclusion::Failure),
                annotations: vec![Annotation {
                    level: "failure".into(),
                    path: path.into(),
                    start_line: 1,
                    title: String::new(),
                    message: "Process completed with exit code 1.".into(),
                }],
                ..Default::default()
            }];
            let lines = collect_annotations(&run, 4, 120, &Theme::default());
            let rendered: Vec<String> = lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>())
                .collect();
            assert_eq!(
                rendered,
                vec![
                    "scan".to_string(),
                    "Process completed with exit code 1.".to_string(),
                ],
                "path {path} must be treated as generic"
            );
        }
        // A real source path must still be shown.
        assert!(!is_generic_annotation_path("src/main.rs"));
    }
}
