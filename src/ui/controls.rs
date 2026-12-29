use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Stylize},
    text::Line,
};

use super::{ACCENT, QUIET, SELECTED};

pub(super) fn click(event: &Event, area: Rect) -> bool {
    matches!(event, Event::Mouse(mouse)
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
        && area.contains((mouse.column, mouse.row).into()))
}

#[derive(Default)]
pub(super) struct Menu {
    pub(super) selected: usize,
    pub(super) area: Rect,
    pub(super) first: usize,
}

impl Menu {
    pub(super) fn draw<'a>(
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

    pub(super) fn navigate(&mut self, event: &Event, len: usize) -> bool {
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

pub(super) fn toolbar<T>(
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
