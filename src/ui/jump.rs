use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::app::App;
use crate::theme::Theme;
use crate::ui::truncate_str;

pub(crate) fn draw_jump_overlay(f: &mut Frame, app: &App, theme: &Theme) {
    let area = f.area();
    let candidates = &app.jump_candidates;

    let row_count = candidates.len().max(1) as u16;
    let popup_w = 80u16.min(area.width.saturating_sub(4));
    let popup_h = (row_count + 5).min(area.height.saturating_sub(4));
    let x = (area.width.saturating_sub(popup_w)) / 2;
    let y = (area.height.saturating_sub(popup_h)) / 2;
    let popup = Rect::new(x, y, popup_w, popup_h);

    f.render_widget(Clear, popup);

    let title = match app.gh_state.runs.get(app.selected_run) {
        Some(r) => format!(" jump to zellij tab — {} ", r.repo),
        None => " jump to zellij tab ".to_string(),
    };

    let block = Block::default()
        .style(Style::default().bg(theme.main_bg))
        .title(
            Line::from(vec![Span::styled(
                title,
                Style::default()
                    .fg(theme.title)
                    .add_modifier(Modifier::BOLD),
            )])
            .alignment(Alignment::Center),
        )
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.cpu_box));
    f.render_widget(block, popup);

    let inner = Rect::new(
        popup.x + 2,
        popup.y + 1,
        popup.width.saturating_sub(4),
        popup.height.saturating_sub(2),
    );

    let mut lines: Vec<Line> = Vec::with_capacity(candidates.len() + 2);
    let inner_w = inner.width as usize;
    // Layout: marker(2) name(20) cwd(rest) right-tag(~14)
    let name_w = 20usize;
    let tag_w = 14usize;
    let cwd_w = inner_w.saturating_sub(2 + name_w + 1 + tag_w + 1).max(10);

    for (i, c) in candidates.iter().enumerate() {
        let selected = i == app.jump_selected;
        let marker = if selected { "▸ " } else { "  " };
        let cwd_str = c
            .cwds
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let extra_panes = c.cwds.len().saturating_sub(1);
        let tag = if extra_panes > 0 {
            format!("tab {} (+{})", c.tab_index + 1, extra_panes)
        } else {
            format!("tab {}", c.tab_index + 1)
        };

        let name_style = if selected {
            Style::default()
                .fg(theme.hi_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.main_fg)
        };
        let cwd_style = Style::default().fg(theme.graph_text);
        let tag_style = Style::default().fg(theme.session_id);

        lines.push(Line::from(vec![
            Span::styled(marker, Style::default().fg(theme.hi_fg)),
            Span::styled(format!("{:<width$}", truncate_str(&c.tab_name, name_w), width = name_w), name_style),
            Span::raw(" "),
            Span::styled(format!("{:<width$}", truncate_str(&cwd_str, cwd_w), width = cwd_w), cwd_style),
            Span::raw(" "),
            Span::styled(format!("{:>width$}", tag, width = tag_w), tag_style),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "↑/↓ select  Enter focus  Esc cancel",
        Style::default().fg(theme.graph_text),
    )));

    f.render_widget(Paragraph::new(lines), inner);
}
