use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::theme::Theme;

pub(crate) fn draw_header(f: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    let state = &app.gh_state;
    let runs = state.runs.len();
    let in_progress = state
        .runs
        .iter()
        .filter(|r| r.status.is_active())
        .count();
    let cutoff_24h = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_sub(24 * 3600);
    let failures_24h = state
        .runs
        .iter()
        .filter(|r| {
            r.created_at >= cutoff_24h
                && r.conclusion.map(|c| c.is_failure()).unwrap_or(false)
        })
        .count();

    let now = chrono::Local::now().format("%H:%M").to_string();
    let version = env!("CARGO_PKG_VERSION");

    let title = format!(" ghtop v{version} ");
    let middle = format!(
        " runs {runs}  in-progress {in_progress}  failures/24h {failures_24h} ",
    );
    let right = format!(" {now} ");

    let width = area.width as usize;
    let title_w = title.chars().count();
    let right_w = right.chars().count();
    let middle_w = middle.chars().count();
    let pad = width
        .saturating_sub(title_w + middle_w + right_w);

    let spans = vec![
        Span::styled(
            title,
            Style::default()
                .fg(theme.title)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(middle, Style::default().fg(theme.graph_text)),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, Style::default().fg(theme.graph_text)),
    ];

    f.render_widget(Paragraph::new(Line::from(spans)), area);
}
