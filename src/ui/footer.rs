use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::theme::Theme;

pub(crate) fn draw_footer(f: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    let ultra_compact = area.width <= 70;
    let compact = area.width <= 80;

    let mut spans: Vec<Span> = vec![
        Span::styled(" ↑↓", Style::default().fg(theme.hi_fg)),
        Span::styled(" select ", Style::default().fg(theme.main_fg)),
    ];

    if !ultra_compact {
        spans.push(Span::styled("r", Style::default().fg(theme.hi_fg)));
        spans.push(Span::styled(" refresh ", Style::default().fg(theme.main_fg)));
        spans.push(Span::styled("v", Style::default().fg(theme.hi_fg)));
        spans.push(Span::styled(" view ", Style::default().fg(theme.main_fg)));
        if crate::zellij::is_inside_zellij() {
            spans.push(Span::styled("o", Style::default().fg(theme.hi_fg)));
            spans.push(Span::styled(" jump ", Style::default().fg(theme.main_fg)));
        }
        if !compact {
            spans.push(Span::styled("c", Style::default().fg(theme.hi_fg)));
            spans.push(Span::styled(" config ", Style::default().fg(theme.main_fg)));
        }
        spans.push(Span::styled("?", Style::default().fg(theme.hi_fg)));
        spans.push(Span::styled(" help ", Style::default().fg(theme.main_fg)));
    }
    spans.push(Span::styled("q", Style::default().fg(theme.hi_fg)));
    spans.push(Span::styled(" quit", Style::default().fg(theme.main_fg)));

    // Transient status message at the right.
    if !compact {
        if let Some((msg, when)) = app.status_msg.as_ref() {
            if when.elapsed().as_secs() < 3 {
                spans.push(Span::styled(
                    format!("  {msg}"),
                    Style::default().fg(theme.status_fg),
                ));
            }
        }
    }

    // Hint: a background tick is in flight. Lives between the status
    // message and the right-aligned run count so the user knows that
    // `r` (or the 2 s heartbeat) is doing work.
    if app.tick_pending && !compact {
        spans.push(Span::styled(
            "  · refreshing…",
            Style::default().fg(theme.graph_text),
        ));
    }

    // Right-aligned run count.
    let count_label = format!("{} runs ", app.gh_state.runs.len());
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let count_w = count_label.chars().count();
    if used + count_w < area.width as usize {
        let pad = (area.width as usize).saturating_sub(used + count_w);
        spans.push(Span::styled(
            format!("{:>width$}", count_label, width = pad + count_w),
            Style::default().fg(theme.graph_text),
        ));
    }

    f.render_widget(Paragraph::new(Line::from(spans)), area);
}
