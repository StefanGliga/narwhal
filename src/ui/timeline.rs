use anyhow::Result;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use impartial_narwhal::{
    chat::MessageId,
    session::Session,
    store::{Activity, ActivityId},
};
use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Stylize},
    text::{Line, Span, Text},
    widgets::{Paragraph, Wrap},
};

use super::{
    ACCENT, Direction, ERROR, QUIET, Step, View, WARN, plain,
    scrollbar::{Drag, Scrollbar},
    timestamp,
};

const PAGE: u32 = 64;

/// Scroll in rendered rows. When the user pages back, the visible history
/// stays anchored while new messages arrive below it.
#[derive(Default)]
pub(super) struct Timeline {
    offset: usize,
    viewport: u16,
    width: u16,
    height: usize,
    count: u32,
    blocks: Vec<Block>,
    live: Option<Block>,
    snapshot: Option<Snapshot>,
    dirty: bool,
    older: bool,
    bar: Option<Scrollbar>,
    drag: Option<Drag>,
}

/// Exclusive upper bound for older pages, fixed until the user returns to the tail.
enum Snapshot {
    Messages(MessageId),
    Activity(ActivityId),
}

struct Block {
    paragraph: Paragraph<'static>,
    rows: usize,
}

impl Block {
    fn new(width: u16, header: Line<'static>, body: Text<'static>) -> Self {
        let mut text = Text::from(header);
        text.extend(body);
        text.push_line("");
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let rows = paragraph.line_count(width);
        Self { paragraph, rows }
    }
}

impl Timeline {
    pub(super) fn changed(&mut self) {
        if !self.scrolled() {
            self.dirty = true;
        }
    }
    fn max_offset(&self) -> usize {
        (self.height + self.live.as_ref().map_or(0, |b| b.rows))
            .saturating_sub(usize::from(self.viewport))
    }

    pub(super) fn scroll(&mut self, direction: Direction, step: Step) {
        self.drag = None;
        let page = self.viewport.saturating_sub(2).max(1);
        let rows = usize::from(step.rows(page));
        match direction {
            Direction::Up => {
                let max = self.max_offset();
                self.offset = self.offset.saturating_add(rows);
                self.load_older_at_top();
                if !self.dirty {
                    self.offset = self.offset.min(max);
                }
            }
            Direction::Down if self.offset == 0 => {}
            Direction::Down if self.offset <= rows => self.end(),
            Direction::Down => self.offset -= rows,
        }
    }

    fn load_older_at_top(&mut self) {
        if self.older && self.offset >= self.max_offset() {
            self.count = self.count.saturating_add(PAGE);
            self.older = false;
            self.dirty = true;
        }
    }

    pub(super) fn hide(&mut self) {
        self.bar = None;
        if self.drag.take().is_some() && self.offset == 0 {
            self.end();
        }
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> bool {
        use MouseEventKind::{Down, Drag, Up};
        match mouse.kind {
            Down(MouseButton::Left) => {
                self.drag = self.bar.and_then(|bar| bar.grab(mouse.column, mouse.row));
            }
            Drag(MouseButton::Left) | Up(MouseButton::Left) => {}
            _ => return false,
        }
        let Some(drag) = &self.drag else {
            return false;
        };
        self.offset = drag.offset(mouse.row);
        if matches!(mouse.kind, Up(_)) {
            // Keep the scale fixed throughout a drag, even across page boundaries.
            self.drag = None;
            if self.offset == 0 {
                self.end();
            } else {
                self.load_older_at_top();
            }
        }
        true
    }

    pub(super) fn end(&mut self) {
        self.drag = None;
        self.offset = 0;
        self.count = PAGE;
        self.dirty = true;
    }
    pub(super) fn scrolled(&self) -> bool {
        self.offset > 0 || self.drag.is_some()
    }

    fn load(&mut self, session: &Session, view: &View, width: u16) -> Result<()> {
        let count = self.count.max(PAGE);
        let store = session.store();
        let blocks: Vec<_> = match view {
            View::Chat(chat) => {
                let before = match self.snapshot {
                    Some(Snapshot::Messages(id)) if self.scrolled() => Some(id),
                    _ => None,
                };
                let messages = store.history(chat, before, count)?;
                self.snapshot = messages
                    .last()
                    .map(|m| Snapshot::Messages(MessageId(m.id.0 + 1)));
                self.older = messages.len() == count as usize;
                let directory = store.directory();
                messages
                    .into_iter()
                    .map(|message| {
                        let color = if message.from == directory.human {
                            ACCENT
                        } else {
                            peer_color(&message.from.to_string())
                        };
                        let header = Line::from(vec![
                            message.from.to_string().fg(color).bold(),
                            format!(
                                "   {}  ·  #{}",
                                timestamp(message.sent_at, "%R"),
                                message.id.0
                            )
                            .fg(QUIET),
                        ]);
                        let mut body = markdown(&message.message, width);
                        for image in message.images {
                            body.push_line(format!("▧  {}", plain(&image)).fg(WARN));
                        }
                        Block::new(width, header, body)
                    })
                    .collect()
            }
            View::Agent(name) => {
                let before = match self.snapshot {
                    Some(Snapshot::Activity(id)) if self.scrolled() => Some(id),
                    _ => None,
                };
                let entries = store.activity(name, before, count)?;
                self.snapshot = entries
                    .last()
                    .map(|a| Snapshot::Activity(ActivityId(a.id.0 + 1)));
                self.older = entries.len() == count as usize;
                entries
                    .into_iter()
                    .map(|entry| activity(entry, width))
                    .collect()
            }
        };
        let height = blocks.iter().map(|block| block.rows).sum::<usize>();
        self.blocks = blocks;
        self.height = height;
        self.width = width;
        self.count = count;
        self.dirty = false;
        Ok(())
    }

    pub(super) fn render(
        &mut self,
        frame: &mut Frame,
        bounds: Rect,
        session: &Session,
        view: &View,
    ) -> Result<()> {
        let area = bounds.inner(Margin {
            horizontal: 1,
            vertical: 0,
        });
        if area.is_empty() {
            self.hide();
            return Ok(());
        }
        self.viewport = area.height;
        if self.dirty || self.width != area.width {
            self.load(session, view, area.width)?;
        }
        if !self.scrolled() {
            self.live = match view {
                View::Agent(name) => {
                    session.agents()[name]
                        .streaming
                        .as_ref()
                        .map(|(label, text)| {
                            Block::new(
                                area.width,
                                Line::from(format!("{label}  …").fg(ACCENT)),
                                Text::raw(plain(text)),
                            )
                        })
                }
                View::Chat(_) => None,
            };
        } else if let Some(live) = &mut self.live {
            live.rows = live.paragraph.line_count(area.width);
        }
        if self.blocks.is_empty() && self.live.is_none() {
            self.hide();
            let placeholder = match view {
                View::Agent(_) => "Private activity will appear here.",
                View::Chat(_) if !view.writable(session) => {
                    "Observing this conversation. You are not a participant."
                }
                View::Chat(chat) if *chat == impartial_narwhal::chat::Chat::common() => {
                    "Send a message to everyone. Press Tab, choose a chat or agent with ↑↓, then press Enter."
                }
                _ => "No messages yet.",
            };
            frame.render_widget(
                Paragraph::new(placeholder)
                    .fg(QUIET)
                    .wrap(Wrap { trim: false }),
                area,
            );
            return Ok(());
        }
        let rows = usize::from(self.viewport);
        let max = self.max_offset();
        self.offset = self.offset.min(max);
        let top = max - self.offset;
        self.bar = Scrollbar::draw(frame, bounds, max, self.offset);
        let mut y = 0;
        for block in self.blocks.iter().chain(self.live.iter()) {
            let bottom = y + block.rows;
            if bottom > top && y < top + rows {
                let start = y.max(top);
                let end = bottom.min(top + rows);
                let rect = Rect::new(
                    area.x,
                    area.y + (start - top) as u16,
                    area.width,
                    (end - start) as u16,
                );
                let scroll = u16::try_from(start - y).unwrap_or(u16::MAX);
                frame.render_widget(block.paragraph.clone().scroll((scroll, 0)), rect);
            }
            y = bottom;
        }
        Ok(())
    }
}

fn activity(entry: Activity, width: u16) -> Block {
    let label = entry.label.as_str();
    let color = match label {
        "Incoming" => ACCENT,
        "Warning" | "Error" | "Offline" => ERROR,
        "Tool" | "Command" | "Edit" => WARN,
        "Assistant" => Color::Indexed(111),
        _ => QUIET,
    };
    let header = Line::from(vec![
        plain(label).fg(color).bold(),
        format!("   {}", timestamp(entry.created, "%T")).fg(QUIET),
    ]);
    let text = match label {
        "Assistant" | "Plan" => markdown(&entry.body, width),
        "Edit" => Text::from(
            plain(&entry.body)
                .lines()
                .map(|s| {
                    let color = match s.chars().next() {
                        Some('+') => Color::Indexed(114),
                        Some('-') => ERROR,
                        _ => Color::Reset,
                    };
                    Line::from(s.to_owned()).fg(color)
                })
                .collect::<Vec<_>>(),
        ),
        _ => Text::raw(plain(&entry.body)),
    };
    Block::new(width, header, text)
}

fn markdown(source: &str, width: u16) -> Text<'static> {
    let options = tui_markdown::Options::default().table_width(width);
    let clean = plain(source);
    let parsed = tui_markdown::from_str_with_options(&clean, &options);
    let lines = parsed
        .lines
        .into_iter()
        .map(|line| {
            let spans = line
                .spans
                .into_iter()
                .map(|span| Span::styled(span.content.into_owned(), span.style))
                .collect::<Vec<_>>();
            Line::from(spans).style(line.style)
        })
        .collect::<Vec<_>>();
    Text::from(lines).style(parsed.style)
}

pub(super) fn peer_color(name: &str) -> Color {
    const COLORS: [u8; 6] = [111, 180, 141, 115, 210, 153];
    let index = name.bytes().map(usize::from).sum::<usize>() % COLORS.len();
    Color::Indexed(COLORS[index])
}
