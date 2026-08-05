//! Top-level TUI drawing for ghtop.
//!
//! `draw(f, app)` is the single entry point. Layout is a fixed vertical
//! stack:
//!   ┌─ header (1) ──┐
//!   │     quota     │  (content-sized, capped)
//!   │      runs     │  (rest of the screen)
//!   └─ footer (1) ──┘
//!
//! Either of the two panels can be hidden via `1` / `2`; the remaining
//! one takes the full body.

mod config;
mod footer;
mod header;
mod help;
mod hyperlink;
mod jump;
mod quota;
mod runs;
mod view_menu;

pub use hyperlink::flush as flush_hyperlinks;

use ratatui::layout::{Alignment, Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

use crate::app::App;
use crate::model::workflow::ProviderKind;
use crate::theme::Theme;

// ── braille graph symbols — from btop_draw.cpp ──────────────────────────────
#[allow(dead_code)]
pub(crate) const BRAILLE_UP: [&str; 25] = [
    " ", "⢀", "⢠", "⢰", "⢸", "⡀", "⣀", "⣠", "⣰", "⣸", "⡄", "⣄", "⣤", "⣴", "⣼", "⡆", "⣆", "⣦", "⣶",
    "⣾", "⡇", "⣇", "⣧", "⣷", "⣿",
];

pub(crate) fn make_gradient(
    start: (u8, u8, u8),
    mid: (u8, u8, u8),
    end: (u8, u8, u8),
) -> [Color; 101] {
    let mut out = [Color::Reset; 101];
    #[allow(clippy::needless_range_loop)]
    for i in 0..=100 {
        let (s, e, offset, range) = if i <= 50 {
            (start, mid, 0, 50)
        } else {
            (mid, end, 50, 50)
        };
        let t = i - offset;
        let r = s.0 as i32 + t as i32 * (e.0 as i32 - s.0 as i32) / range;
        let g = s.1 as i32 + t as i32 * (e.1 as i32 - s.1 as i32) / range;
        let b = s.2 as i32 + t as i32 * (e.2 as i32 - s.2 as i32) / range;
        out[i] = Color::Rgb(
            r.clamp(0, 255) as u8,
            g.clamp(0, 255) as u8,
            b.clamp(0, 255) as u8,
        );
    }
    out
}

pub(crate) fn grad_at(gradient: &[Color; 101], pct: f64) -> Color {
    let idx = pct.clamp(0.0, 100.0).round() as usize;
    gradient[idx.min(100)]
}

pub(crate) fn remaining_bar(
    remaining_pct: f64,
    width: usize,
    gradient: &[Color; 101],
    meter_bg: Color,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let clamped = remaining_pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let used_pct = 100.0 - clamped;
    let mut spans = Vec::new();
    for i in 0..width {
        if i < filled {
            spans.push(Span::styled(
                "■",
                Style::default().fg(grad_at(gradient, used_pct)),
            ));
        } else {
            spans.push(Span::styled("■", Style::default().fg(meter_bg)));
        }
    }
    spans
}

pub(crate) fn btop_block_active(
    title: &str,
    number: &str,
    box_color: Color,
    theme: &Theme,
    _active: bool,
) -> Block<'static> {
    Block::default()
        .title(Line::from(vec![
            Span::styled("┐", Style::default().fg(box_color)),
            Span::styled(
                number.to_string(),
                Style::default()
                    .fg(theme.hi_fg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                title.to_string(),
                Style::default()
                    .fg(theme.title)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("┌", Style::default().fg(box_color)),
        ]))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(box_color))
}

pub(crate) fn styled_label(text: &str, graph_text: Color) -> Span<'static> {
    Span::styled(text.to_string(), Style::default().fg(graph_text))
}

pub(crate) fn fmt_age(secs: u64) -> String {
    if secs < 60 {
        format!("{}s ago", secs)
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

pub(crate) fn truncate_str(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        s.to_string()
    } else if max == 0 {
        String::new()
    } else {
        let take = max.saturating_sub(1);
        let truncated: String = s.chars().take(take).collect();
        format!("{}…", truncated)
    }
}

// ── main draw ────────────────────────────────────────────────────────────────

const MIN_WIDTH: u16 = 60;
const MIN_HEIGHT: u16 = 14;

/// Vertical space reserved for the quota panel when visible. Grows with
/// the number of accounts and their org rows; the caller caps it so the
/// runs panel keeps a sane share of the terminal.
fn quota_height(app: &App) -> u16 {
    let quotas = &app.gh_state.quotas;
    if quotas.is_empty() {
        return 3; // borders + "loading…" placeholder
    }
    let mut lines: u16 = 2; // top/bottom border
    for (i, aq) in quotas.iter().enumerate() {
        if i > 0 {
            lines += 1; // blank separator between accounts
        }
        lines += 1; // API rate-limit row
        if aq.kind == ProviderKind::GitHub {
            lines += 2; // blank + "ACTIONS minutes" header
            // One row per org, or a single placeholder row when empty.
            lines += aq.quota.orgs.len().max(1) as u16;
        }
    }
    lines
}

pub fn draw(f: &mut Frame, app: &App) {
    let theme = &app.theme;
    let area = f.area();
    let w = area.width;
    let h = area.height;

    f.render_widget(
        Block::default().style(Style::default().bg(theme.main_bg).fg(theme.main_fg)),
        area,
    );

    if w < MIN_WIDTH || h < MIN_HEIGHT {
        let msg = vec![
            Line::from(Span::styled(
                "Terminal too small",
                Style::default()
                    .fg(theme.main_fg)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(format!("have {w}×{h}, need {MIN_WIDTH}×{MIN_HEIGHT}")),
        ];
        let p = Paragraph::new(msg).alignment(Alignment::Center);
        f.render_widget(p, area);
        return;
    }

    let quota_h = if app.show_quota {
        // Content-sized, but never more than half the terminal so the
        // runs panel stays usable.
        quota_height(app).min(h / 2).min(h.saturating_sub(4))
    } else {
        0
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),       // header
            Constraint::Length(quota_h), // quota (zero when hidden)
            Constraint::Min(0),          // runs fills the rest
            Constraint::Length(1),       // footer
        ])
        .split(area);

    header::draw_header(f, app, chunks[0], theme);
    if app.show_quota && quota_h > 0 {
        quota::draw_quota_panel(f, app, chunks[1], theme);
    }
    if app.show_runs {
        runs::draw_runs_panel(f, app, chunks[2], theme);
    }
    footer::draw_footer(f, app, chunks[3], theme);

    draw_overlays(f, app, theme);
}

fn draw_overlays(f: &mut Frame, app: &App, theme: &Theme) {
    if app.help_open {
        help::draw_help_overlay(f, theme);
    } else if app.jump_open {
        jump::draw_jump_overlay(f, app, theme);
    } else if app.view_open {
        view_menu::draw_view_overlay(f, app, theme);
    } else if app.config_open {
        config::draw_config_overlay(f, app, theme);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PanelVisibility;
    use crate::theme::Theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn render(width: u16, height: u16) -> String {
        render_with_limits(width, height, std::collections::HashMap::new())
    }

    fn render_with_limits(
        width: u16,
        height: u16,
        org_limits: std::collections::HashMap<String, u64>,
    ) -> String {
        let mut app = App::new_with_config(
            Theme::default(),
            PanelVisibility::default(),
            None,
            org_limits,
        );
        crate::demo::populate_demo(&mut app);

        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        format!("{}", terminal.backend())
    }

    #[test]
    fn renders_quota_and_runs() {
        let text = render(140, 40);
        assert!(text.contains("quota"), "quota panel must render\n{text}");
        assert!(text.contains("runs"), "runs panel must render\n{text}");
    }

    #[test]
    fn shows_demo_runs() {
        let text = render(140, 40);
        assert!(text.contains("demo/webshop"), "missing demo run\n{text}");
    }

    #[test]
    fn shows_org_billing_rows() {
        let text = render(140, 40);
        assert!(
            text.contains("ACTIONS minutes"),
            "quota panel must show org billing section\n{text}"
        );
        // Period must be labeled so the user knows what window they see.
        assert!(
            text.contains("May 2026"),
            "quota panel must label the time period\n{text}"
        );
        assert!(text.contains("PhishSpot"), "missing org row\n{text}");
        // Demo seeds PhishSpot with the Free-tier 2000-min cap, so the
        // panel must show the auto-detected used/total ratio.
        assert!(
            text.contains("1889 / 2000"),
            "expected auto-detected cap for PhishSpot\n{text}"
        );
    }

    #[test]
    fn user_org_limit_overrides_auto_detected_cap() {
        let mut limits = std::collections::HashMap::new();
        // Override the demo's auto-detected Free-tier 2000 with 3000.
        limits.insert("PhishSpot".to_string(), 3000);
        let text = render_with_limits(140, 40, limits);
        assert!(
            text.contains("1889 / 3000"),
            "user override must take precedence over auto cap\n{text}"
        );
        assert!(
            text.contains("63%"),
            "percent must reflect the override\n{text}"
        );
    }

    #[test]
    fn org_without_known_plan_renders_minutes_only() {
        let text = render(140, 40);
        // Demo seeds anyrobotcom with included_minutes = None and 0 used.
        // The row must still render — without a "/ N" suffix.
        assert!(
            text.contains("anyrobotcom"),
            "missing capless org row\n{text}"
        );
        assert!(
            !text.contains("anyrobotcom") || text.lines().any(|l| {
                l.contains("anyrobotcom") && l.contains("0 min") && !l.contains(" / ")
            }),
            "capless org row must not show a ' / N' ratio\n{text}"
        );
    }

    #[test]
    fn quota_height_grows_with_accounts_and_orgs() {
        let mut app = App::new_with_config(
            Theme::default(),
            PanelVisibility::default(),
            None,
            std::collections::HashMap::new(),
        );
        crate::demo::populate_demo(&mut app);
        // Demo: github (API row + blank + header + 3 orgs) + separator +
        // codeberg (API row only), plus 2 border rows.
        assert_eq!(quota_height(&app), 10);
        app.gh_state.quotas.truncate(1);
        assert_eq!(quota_height(&app), 8);
    }

    #[test]
    fn truncate_str_basic() {
        assert_eq!(truncate_str("hello", 10), "hello");
        assert_eq!(truncate_str("hello world", 6), "hello…");
    }

    #[test]
    fn fmt_age_buckets() {
        assert_eq!(fmt_age(5), "5s ago");
        assert_eq!(fmt_age(120), "2m ago");
        assert_eq!(fmt_age(7200), "2h ago");
        assert_eq!(fmt_age(86400 * 3 + 100), "3d ago");
    }
}
