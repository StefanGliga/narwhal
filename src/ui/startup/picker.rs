use anyhow::Result;
use impartial_narwhal::store::{Catalog, Store, Summary};
use ratatui::widgets::{Block, BorderType};

use super::*;

#[derive(Default)]
struct Picker {
    menu: Menu,
    filter: String,
    error: Option<String>,
    resume: Rect,
}

impl Terminal {
    pub async fn pick(&mut self, cwd: &Path, catalog: &Catalog<'_>) -> Result<Option<Store>> {
        let mut picker = Picker::default();
        loop {
            let rows = picker.matches(&catalog.sessions);
            self.screen.draw(|frame| picker.draw(frame, cwd, &rows))?;
            let Some(event) = self.event().await? else {
                return Ok(None);
            };
            if matches!(event, Event::Key(key) if quit(key) || key.code == KeyCode::Esc) {
                return Ok(None);
            }
            if picker.resume.is_empty() {
                continue;
            }
            picker.error = None;
            if click(&event, picker.resume)
                || matches!(event, Event::Key(key) if key.code == KeyCode::Enter)
            {
                if let Some(session) = rows.get(picker.menu.selected) {
                    match catalog.open(session) {
                        Ok(store) => return Ok(Some(store)),
                        Err(error) => picker.error = Some(plain(&format!("{error:#}"))),
                    }
                }
            } else if !picker.menu.navigate(&event, rows.len()) {
                picker.filter(event);
            }
        }
    }
}

impl Picker {
    fn matches<'a>(&self, sessions: &'a [Summary]) -> Vec<&'a Summary> {
        let query = self.filter.to_lowercase();
        sessions
            .iter()
            .filter(|s| {
                query.is_empty()
                    || s.subject.to_lowercase().contains(&query)
                    || s.id.simple().to_string().contains(&query)
                    || s.agents.contains(&query)
            })
            .collect()
    }

    fn filter(&mut self, event: Event) {
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.clear()
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.filter.push(c)
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                _ => return,
            },
            Event::Paste(text) => self
                .filter
                .push_str(plain(&text).lines().next().unwrap_or_default()),
            _ => return,
        }
        self.menu.selected = 0;
    }

    fn draw(&mut self, frame: &mut Frame, cwd: &Path, rows: &[&Summary]) {
        self.resume = Rect::default();
        let Some(body) = page(frame, "Resume session", cwd) else {
            return;
        };
        let [query, list, detail, footer] =
            Layout::vertical([Length(1), Min(1), Length(1), Length(1)]).areas(body);
        let hint = if self.filter.is_empty() {
            "Type to filter sessions".fg(QUIET)
        } else {
            self.filter.as_str().fg(Color::White)
        };
        frame.render_widget(Line::from(vec![" / ".fg(ACCENT), hint]), query);

        let border = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(QUIET)
            .title(format!(" Recent  ·  {} ", rows.len()));
        let area = border.inner(list);
        frame.render_widget(border, list);
        self.menu.draw(frame, area, rows.len(), true, |index| {
            let session = rows[index];
            let date = timestamp(
                session.last_message,
                if area.width >= 56 { "%F %R" } else { "%m-%d" },
            );
            let title = session
                .subject
                .lines()
                .next()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(empty)");
            Line::from(vec![format!("{date}  ").fg(ACCENT), plain(title).into()])
        });
        if rows.is_empty() {
            let label = if self.filter.is_empty() {
                "No saved sessions here"
            } else {
                "No matching sessions"
            };
            frame.render_widget(Line::from(label).fg(QUIET).centered(), area);
        }
        if let Some(error) = &self.error {
            frame.render_widget(Line::from(error.as_str()).fg(WARN), detail);
        } else if let Some(session) = rows.get(self.menu.selected) {
            frame.render_widget(
                Line::from(vec![
                    format!(" {}  ", session.id.simple()).fg(QUIET),
                    plain(&session.agents).into(),
                ]),
                detail,
            );
        }
        let [button, help] = Layout::horizontal([Length(14), Min(1)]).areas(footer);
        self.resume = button;
        let color = if rows.is_empty() { QUIET } else { ACCENT };
        frame.render_widget(" Enter Resume ".bg(color).fg(Color::Black).bold(), button);
        let hint = if help.width >= 46 {
            "  ↑↓ choose   Ctrl+U clear filter   Esc cancel"
        } else {
            "  ↑↓   Esc cancel"
        };
        frame.render_widget(Line::from(hint).fg(QUIET), help);
    }
}
