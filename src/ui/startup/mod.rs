mod editor;
mod models;
mod picker;
mod roster;

use std::path::Path;

use crossterm::event::{Event, KeyCode, KeyModifiers};
use impartial_narwhal::config::Backend;
use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Max, Min},
        Layout, Margin, Rect,
    },
    style::{Color, Stylize},
    text::Line,
    widgets::{Paragraph, Wrap},
};

use super::controls::{Menu, click, toolbar};
use super::{ACCENT, QUIET, RULE, SELECTED, Terminal, WARN, plain, timestamp};

fn client(backend: Backend) -> &'static str {
    match backend {
        Backend::Codex => "Codex",
        Backend::Agy => "Antigravity",
    }
}

fn page(frame: &mut Frame, title: &str, cwd: &Path, max_height: u16) -> Option<Rect> {
    let area = frame.area();
    if area.width < 32 || area.height < 9 {
        frame.render_widget(
            Paragraph::new("Enlarge terminal to 32 × 9 or more. Ctrl+Q exits.")
                .wrap(Wrap { trim: true }),
            area,
        );
        return None;
    }
    let inner = area
        .inner(Margin {
            horizontal: if area.width >= 64 { 3 } else { 1 },
            vertical: u16::from(area.height >= 18),
        })
        .centered(Max(100), Max(max_height));
    let [heading, path, _, body] = Layout::vertical([
        Length(1),
        Length(1),
        Length(u16::from(inner.height >= 14)),
        Min(1),
    ])
    .areas(inner);
    frame.render_widget(
        Line::from(vec![
            " NARWHAL ".bg(ACCENT).fg(Color::Black).bold(),
            format!("  {title}").bold(),
        ]),
        heading,
    );
    frame.render_widget(Line::from(plain(&cwd.to_string_lossy())).fg(QUIET), path);
    Some(body)
}

impl Terminal {
    async fn startup_event(&mut self) -> anyhow::Result<Option<Event>> {
        let event = self.event().await?;
        Ok(event.filter(|event| {
            !matches!(event, Event::Key(key)
            if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('q' | 'c')))
        }))
    }
}
