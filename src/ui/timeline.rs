use std::collections::BTreeSet;

use anyhow::Result;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use impartial_narwhal::{
    chat::{MessageId, ReportKind},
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
    viewport: Rect,
    height: usize,
    count: u32,
    blocks: Vec<Block>,
    live: Option<Block>,
    snapshot: Option<Snapshot>,
    dirty: bool,
    older: bool,
    bar: Option<Scrollbar>,
    drag: Option<Drag>,
    details: Details,
    headers: Vec<(Rect, usize)>,
}

#[derive(Default)]
struct Details {
    expanded: bool,
    exceptions: BTreeSet<ActivityId>,
}

impl Details {
    fn expanded(&self, id: ActivityId) -> bool {
        self.expanded != self.exceptions.contains(&id)
    }
}

/// Exclusive upper bound for older pages, fixed until the user returns to the tail.
enum Snapshot {
    Messages(MessageId),
    Activity(ActivityId),
}

struct Block {
    paragraph: Paragraph<'static>,
    rows: usize,
    toggle: Option<Activity>,
}

impl Block {
    fn new(width: u16, header: Line<'static>, body: Text<'static>) -> Self {
        let mut text = Text::from(header);
        text.extend(body);
        text.push_line("");
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let rows = paragraph.line_count(width);
        Self {
            paragraph,
            rows,
            toggle: None,
        }
    }
}

impl Timeline {
    pub(super) fn new(expand_tool_results: bool) -> Self {
        Self {
            details: Details {
                expanded: expand_tool_results,
                ..Details::default()
            },
            ..Self::default()
        }
    }

    pub(super) fn reset_view(&mut self) {
        *self = Self {
            details: std::mem::take(&mut self.details),
            ..Self::default()
        };
    }

    pub(super) fn toggle_all(&mut self) -> bool {
        self.details.expanded = !self.details.expanded;
        self.details.exceptions.clear();
        self.dirty = true;
        self.details.expanded
    }

    pub(super) fn changed(&mut self) {
        if !self.scrolled() {
            self.dirty = true;
        }
    }

    fn max_offset(&self) -> usize {
        (self.height + self.live.as_ref().map_or(0, |b| b.rows))
            .saturating_sub(usize::from(self.viewport.height))
    }

    pub(super) fn scroll(&mut self, direction: Direction, step: Step) {
        self.drag = None;
        let page = self.viewport.height.saturating_sub(2).max(1);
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
        self.headers.clear();
        self.bar = None;
        if self.drag.take().is_some() && self.offset == 0 {
            self.end();
        }
    }

    fn toggle(&mut self, index: usize, row: u16) {
        let top = self.max_offset().saturating_sub(self.offset);
        let block = &mut self.blocks[index];
        let Some(entry) = block.toggle.take() else {
            return;
        };
        if !self.details.exceptions.insert(entry.id) {
            self.details.exceptions.remove(&entry.id);
        }
        let old_rows = block.rows;
        *block = activity(entry, self.viewport.width, &self.details);
        self.height = self.height - old_rows + block.rows;
        // Keep the clicked header in place unless it would leave the new
        // content below the fold. In that case reveal up to half a screen.
        let reveal = block.rows.min(usize::from(self.viewport.height / 2));
        let shift = (usize::from(row) + reveal).saturating_sub(usize::from(self.viewport.height));
        self.offset = self.max_offset().saturating_sub(top + shift);
        if self.offset == 0 {
            self.end();
        }
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> bool {
        use MouseEventKind::{Down, Drag, Up};
        match mouse.kind {
            Down(MouseButton::Left) => {
                let pos = (mouse.column, mouse.row).into();
                if let Some(&(rect, index)) = self.headers.iter().find(|(r, _)| r.contains(pos)) {
                    self.toggle(index, rect.y - self.viewport.y);
                    return true;
                }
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
                        let mut header = Line::from(vec![
                            message.from.to_string().fg(color).bold(),
                            format!(
                                "   {}  ·  #{}",
                                timestamp(message.sent_at, "%R"),
                                message.id.0
                            )
                            .fg(QUIET),
                        ]);
                        if let Some(report) = message.report {
                            let task = report.task.0;
                            match report.kind {
                                ReportKind::Final => {
                                    header.push_span(format!("  ·  Report for #{task}").fg(ACCENT))
                                }
                                ReportKind::Failure => header.push_span(
                                    format!("  ·  Narwhal failure  ·  #{task}").fg(ERROR),
                                ),
                            };
                        }
                        let mut body = markdown(&message.message, width);
                        for image in message.images {
                            body.push_line(format!("▧  {}", plain(&image)).fg(WARN));
                        }
                        Block::new(width, header, body)
                    })
                    .collect()
            }
            View::Agent(name) | View::Archived(name) => {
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
                    .map(|entry| activity(entry, width, &self.details))
                    .collect()
            }
        };
        let height = blocks.iter().map(|block| block.rows).sum::<usize>();
        self.blocks = blocks;
        self.height = height;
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
        self.headers.clear();
        if self.dirty || self.viewport.width != area.width {
            self.load(session, view, area.width)?;
        }
        self.viewport = area;
        if self.scrolled() {
            if let Some(live) = &mut self.live {
                live.rows = live.paragraph.line_count(area.width);
            }
            // Resizing or folding may make a frozen page fit. Resume from
            // storage before marking the view read, including any new posts.
            if self.drag.is_none() && self.max_offset() == 0 {
                self.end();
                self.load(session, view, area.width)?;
            }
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
                View::Chat(_) | View::Archived(_) => None,
            };
        }
        if self.blocks.is_empty() && self.live.is_none() {
            self.hide();
            let placeholder = match view {
                View::Agent(_) => "Private activity will appear here.",
                View::Archived(_) => "No activity recorded.",
                View::Chat(_) if !view.writable(session) => {
                    "Observing this conversation. You are not a participant."
                }
                View::Chat(chat) if *chat == impartial_narwhal::chat::Chat::common() => {
                    "Message all subscribers. Press Tab, choose a chat or agent with ↑↓, then press Enter."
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
        let rows = usize::from(self.viewport.height);
        let max = self.max_offset();
        self.offset = self.offset.min(max);
        let top = max - self.offset;
        self.bar = Scrollbar::draw(frame, bounds, max, self.offset);
        let mut y = 0;
        for (index, block) in self
            .blocks
            .iter_mut()
            .chain(self.live.iter_mut())
            .enumerate()
        {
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
                if scroll == 0 && block.toggle.is_some() {
                    self.headers.push((Rect { height: 1, ..rect }, index));
                }
                block.paragraph = std::mem::take(&mut block.paragraph).scroll((scroll, 0));
                frame.render_widget(&block.paragraph, rect);
            }
            y = bottom;
        }
        Ok(())
    }
}

// Stored activity labels are shared by the Codex and ACP adapters, including
// sessions written before folding was introduced.
fn detail_summary(entry: &Activity) -> Option<String> {
    let first = entry.body.lines().next().unwrap_or_default();
    let summary = match entry.label.as_str() {
        "Edit" | "Edit result" => first,
        "Tool" => first.split_once(" {").map_or(first, |(name, _)| name),
        "Output" if first.contains(" · exit ") => first,
        "Output" | "Result" | "Tool permission" | "Apply file changes" => {
            let count = entry.body.lines().count();
            return Some(if count == 1 {
                "1 line".into()
            } else {
                format!("{count} lines")
            });
        }
        _ => return None,
    };
    Some(plain(summary))
}

fn activity(entry: Activity, width: u16, details: &Details) -> Block {
    let label = entry.label.as_str();
    let color = match label {
        "Incoming" => ACCENT,
        "Warning" | "Error" | "Offline" => ERROR,
        "Tool" | "Command" | "Edit" => WARN,
        "Assistant" => Color::Indexed(111),
        _ => QUIET,
    };
    let mut header = Line::from(vec![
        plain(label).fg(color).bold(),
        format!("   {}", timestamp(entry.created, "%T")).fg(QUIET),
    ]);
    let summary = detail_summary(&entry);
    if let Some(summary) = &summary {
        if !details.expanded(entry.id) {
            header.spans.insert(0, "▸ ".fg(ACCENT));
            header.push_span(format!("   {summary}"));
            return Block {
                paragraph: Paragraph::new(header),
                rows: 1,
                toggle: Some(entry),
            };
        }
        header.spans.insert(0, "▾ ".fg(ACCENT));
    }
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
    let mut block = Block::new(width, header, text);
    block.toggle = summary.map(|_| entry);
    block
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
