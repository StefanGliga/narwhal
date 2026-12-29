mod editor;
mod models;
mod picker;
mod roster;

use std::path::Path;

use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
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

fn click(event: &Event, area: Rect) -> bool {
    matches!(event, Event::Mouse(mouse)
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
        && area.contains((mouse.column, mouse.row).into()))
}

#[derive(Default)]
struct Menu {
    selected: usize,
    area: Rect,
    first: usize,
}

impl Menu {
    fn draw<'a>(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        len: usize,
        focused: bool,
        row: impl Fn(usize) -> Line<'a>,
    ) {
        self.area = area;
        self.selected = self.selected.min(len.saturating_sub(1));
        let height = usize::from(area.height);
        self.first = self
            .selected
            .saturating_sub(height / 2)
            .min(len.saturating_sub(height));
        for (index, rect) in (self.first..len).zip(area.rows()) {
            let active = self.selected == index && focused;
            let mut line = row(index);
            line.spans.insert(
                0,
                if active {
                    "▸ ".fg(ACCENT)
                } else if index == self.selected {
                    "› ".fg(QUIET)
                } else {
                    "  ".into()
                },
            );
            if active {
                line = line.bg(SELECTED).fg(Color::White);
            }
            frame.render_widget(line, rect);
        }
    }

    fn navigate(&mut self, event: &Event, len: usize) -> bool {
        let page = usize::from(self.area.height).max(1);
        let last = len.saturating_sub(1);
        let code = match event {
            Event::Key(key) => key.code,
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => KeyCode::Up,
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ if click(event, self.area) => {
                    let index = self.first + usize::from(m.row - self.area.y);
                    if index < len {
                        self.selected = index;
                        return true;
                    }
                    return false;
                }
                _ => return false,
            },
            _ => return false,
        };
        self.selected = match code {
            KeyCode::Up => self.selected.saturating_sub(1),
            KeyCode::Down => (self.selected + 1).min(last),
            KeyCode::PageUp => self.selected.saturating_sub(page),
            KeyCode::PageDown => (self.selected + page).min(last),
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => return false,
        };
        true
    }
}

fn toolbar<T>(
    frame: &mut Frame,
    mut row: Rect,
    actions: &mut Vec<(Rect, T)>,
    items: impl IntoIterator<Item = (T, &'static str, Color)>,
) -> Rect {
    for (action, label, color) in items {
        let line = Line::from(label).bg(color).fg(Color::Black).bold();
        let width = u16::try_from(line.width())
            .unwrap_or(row.width)
            .min(row.width);
        let area = Rect { width, ..row };
        frame.render_widget(line, area);
        actions.push((area, action));
        row.x = area.right().saturating_add(1).min(row.right());
        row.width = row.width.saturating_sub(width + 1);
    }
    row
}
