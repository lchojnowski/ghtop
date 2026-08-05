//! GitHub API + per-org Actions billing quota panel.
//!
//! Layout (single column):
//!   API     ■■■■■■  67%  1640/5000  in 38m
//!
//!   ACTIONS minutes (per org)
//!    PhishSpot          1889 min
//!    unitedideasco         0 min
//!    ...

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::model::workflow::{AccountQuota, ProviderKind};
use crate::theme::Theme;

use super::{btop_block_active, grad_at, make_gradient, remaining_bar, styled_label, truncate_str};

pub(crate) fn draw_quota_panel(f: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    draw_quota_panel_active(f, app, area, theme, false);
}

pub(crate) fn draw_quota_panel_active(
    f: &mut Frame,
    app: &App,
    area: Rect,
    theme: &Theme,
    active: bool,
) {
    let cpu_grad = make_gradient(theme.cpu_grad.start, theme.cpu_grad.mid, theme.cpu_grad.end);

    let block = btop_block_active("quota", "²", theme.cpu_box, theme, active);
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

    let quotas = &app.gh_state.quotas;
    let multi = quotas.len() > 1;
    let name_w = quotas
        .iter()
        .map(|q| q.account.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line> = Vec::new();

    if quotas.is_empty() {
        lines.push(Line::from(Span::styled(
            " API   loading…",
            Style::default().fg(theme.inactive_fg),
        )));
    }

    for (i, aq) in quotas.iter().enumerate() {
        if i > 0 {
            lines.push(Line::from(""));
        }
        lines.push(api_line(aq, multi, name_w, &cpu_grad, inner.width as usize, theme));

        // Backoff banner: when the REST quota is exhausted we pause paid
        // polling until the reset. Surface it once so the empty/stale
        // panels read as intentional rather than broken.
        if i == 0 {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if app.gh_state.paused_until > now {
                let resume = format_reset_time(app.gh_state.paused_until);
                let msg = if resume.is_empty() {
                    " ! quota exhausted — polling paused".to_string()
                } else {
                    format!(" ! quota exhausted — resumes {}", resume)
                };
                lines.push(Line::from(Span::styled(
                    msg,
                    Style::default()
                        .fg(theme.status_fg)
                        .add_modifier(Modifier::BOLD),
                )));
            }
        }

        // Forgejo has no rate limit or Actions billing — the API row
        // already shows "—"; skip the orgs block for that account.
        if aq.kind != ProviderKind::GitHub {
            continue;
        }

        lines.push(Line::from(""));
        let quota = &aq.quota;
        let period_label = if quota.orgs_period.is_empty() {
            " ACTIONS minutes — this month".to_string()
        } else {
            format!(" ACTIONS minutes — {}", quota.orgs_period)
        };
        lines.push(Line::from(Span::styled(
            period_label,
            Style::default()
                .fg(theme.title)
                .add_modifier(Modifier::BOLD),
        )));

        if quota.orgs.is_empty() {
            let msg = if app.gh_state.last_refresh_at == 0 {
                "  loading…"
            } else {
                "  no billing-readable orgs"
            };
            lines.push(Line::from(Span::styled(
                msg,
                Style::default().fg(theme.inactive_fg),
            )));
        } else {
            // Bar width keyed off panel width; left enough for "N / N min  100%+".
            let panel_w = inner.width as usize;
            let bar_w = panel_w.saturating_sub(38).clamp(4, 14);
            // Pick name column width so org names line up regardless of bar size.
            let name_w = panel_w.saturating_sub(bar_w + 26).clamp(10, 24);
            for org in &quota.orgs {
                // Cap precedence: explicit user override > auto-detected
                // plan + budget > none. If neither is known we fall back to
                // the bare "used min" row.
                let cap = app
                    .org_limits
                    .get(&org.org)
                    .copied()
                    .or_else(|| org.available_minutes());
                lines.push(org_line(org, cap, &cpu_grad, name_w, bar_w, theme));
            }
        }
    }

    f.render_widget(Paragraph::new(lines), inner);
}

/// One org row. With a configured limit we render a bar plus the
/// "used / limit min  pct%" suffix. Without a limit we just show
/// "used min" since the API doesn't expose any cap to compare against.
fn org_line(
    org: &crate::model::workflow::OrgBilling,
    limit: Option<u64>,
    grad: &[ratatui::style::Color; 101],
    name_w: usize,
    bar_w: usize,
    theme: &Theme,
) -> Line<'static> {
    let name = format!("  {:<width$}", truncate_str(&org.org, name_w), width = name_w);
    let mut spans: Vec<Span<'static>> =
        vec![Span::styled(name, Style::default().fg(theme.main_fg))];

    if let Some(limit) = limit {
        let used_pct = if limit == 0 {
            0.0
        } else {
            (org.minutes_used as f64 / limit as f64) * 100.0
        };
        let bar_pct = used_pct.min(100.0);
        // remaining_bar fills "remaining" cells with the gradient — we
        // want the bar to fill UP as usage grows, so we pass
        // `remaining = bar_pct` which inverts to the correct fill.
        spans.extend(remaining_bar(bar_pct, bar_w, grad, theme.meter_bg));
        let count_color = if used_pct > 100.0 {
            // Over the configured cap — call it out hard.
            theme.status_fg
        } else if used_pct >= 80.0 {
            grad_at(grad, used_pct)
        } else {
            theme.main_fg
        };
        spans.push(Span::styled(
            format!(
                "  {:>5} / {:<5} min  {:>3.0}%",
                org.minutes_used, limit, used_pct
            ),
            Style::default().fg(count_color),
        ));
    } else {
        spans.push(Span::styled(
            " ".repeat(bar_w + 2),
            Style::default().fg(theme.inactive_fg),
        ));
        let color = if org.minutes_used == 0 {
            theme.inactive_fg
        } else {
            theme.main_fg
        };
        spans.push(Span::styled(
            format!("{:>6} min", org.minutes_used),
            Style::default().fg(color),
        ));
    }
    Line::from(spans)
}

/// One account's core-rate-limit row. With more than one account the row
/// is prefixed with the account name; providers without a rate-limit
/// endpoint (Forgejo) render `—` instead of a bar.
fn api_line(
    aq: &AccountQuota,
    multi: bool,
    name_w: usize,
    grad: &[ratatui::style::Color; 101],
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let quota = &aq.quota;
    let label = if multi {
        format!(
            " {:<w$} API ",
            truncate_str(&aq.account, name_w),
            w = name_w
        )
    } else {
        " API   ".to_string()
    };
    if quota.core_limit == 0 {
        let msg = if aq.kind == ProviderKind::Forgejo {
            "—"
        } else {
            "loading…"
        };
        return Line::from(vec![
            styled_label(&label, theme.graph_text),
            Span::styled(format!(" {}", msg), Style::default().fg(theme.inactive_fg)),
        ]);
    }
    let bar_w = width.saturating_sub(28).clamp(4, 16);
    let used_pct = quota.core_used_percent();
    let remaining_pct = (100.0 - used_pct).clamp(0.0, 100.0);
    let color = grad_at(grad, used_pct);
    let reset = format_reset_time(quota.core_resets_at);

    let mut spans: Vec<Span<'static>> = vec![styled_label(&label, theme.graph_text)];
    spans.extend(remaining_bar(remaining_pct, bar_w, grad, theme.meter_bg));
    spans.push(Span::styled(
        format!(" {:>3.0}%  ", remaining_pct),
        Style::default().fg(color),
    ));
    spans.push(Span::styled(
        format!("{}/{}", quota.core_used, quota.core_limit),
        Style::default().fg(theme.main_fg),
    ));
    if !reset.is_empty() {
        spans.push(Span::styled(
            format!("  {}", reset),
            Style::default().fg(theme.graph_text),
        ));
    }
    Line::from(spans)
}

/// Format an absolute reset timestamp as a human-readable countdown
/// ("in 12m"). Returns an empty string when the reset is in the past.
pub(crate) fn format_reset_time(reset_ts: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if reset_ts <= now {
        return String::new();
    }
    let diff = reset_ts - now;
    if diff < 60 {
        format!("in {}s", diff)
    } else if diff < 3600 {
        format!("in {}m", diff / 60)
    } else if diff < 86400 {
        format!("in {}h {}m", diff / 3600, (diff % 3600) / 60)
    } else {
        format!("in {}d {}h", diff / 86400, (diff % 86400) / 3600)
    }
}
