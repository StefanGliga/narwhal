mod commands;
mod completion;
mod controls;
mod draw;
mod questions;
mod scrollbar;
mod startup;
mod timeline;

use std::{collections::BTreeMap, io, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent,
        MouseEventKind,
    },
    execute,
};
use impartial_narwhal::{
    chat::{Chat, Handle},
    question::QuestionId,
    runtime::{Request, RequestId},
    session::{Session, Update},
    store::Image,
};
use jiff::{Timestamp, tz::TimeZone};
use ratatui::style::{Color, Style};
use ratatui_textarea::{TextArea, WrapMode};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio_stream::StreamExt;

use commands::Action;
use timeline::Timeline;

const ACCENT: Color = Color::Indexed(80);
const QUIET: Color = Color::Indexed(245);
const RULE: Color = Color::Indexed(239);
const SELECTED: Color = Color::Indexed(24);
const WARN: Color = Color::Indexed(215);
const ERROR: Color = Color::Indexed(203);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Chat,
    Navigation,
}

#[derive(Clone, Copy)]
enum Direction {
    Up,
    Down,
}

enum Step {
    Row,
    Wheel,
    Page,
}

impl Step {
    fn rows(self, page: u16) -> u16 {
        match self {
            Self::Row => 1,
            Self::Wheel => page.min(3),
            Self::Page => page,
        }
    }
}

fn without_controls(text: &str) -> String {
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

pub fn plain(text: &str) -> String {
    without_controls(text).replace('\t', "    ")
}

pub fn timestamp(seconds: i64, format: &str) -> String {
    Timestamp::from_second(seconds)
        .map(|ts| {
            ts.to_zoned_datetime(TimeZone::system())
                .strftime(format)
                .to_string()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum View {
    Chat(Chat),
    Agent(Handle),
    Archived(Handle),
}

impl View {
    fn common() -> Self {
        Self::Chat(Chat::common())
    }

    fn activity(session: &Session, name: &Handle) -> Option<Self> {
        if session.agents().contains_key(name) {
            Some(Self::Agent(name.clone()))
        } else if session.store().directory().delegations.contains_key(name) {
            Some(Self::Archived(name.clone()))
        } else {
            None
        }
    }

    fn writable(&self, session: &Session) -> bool {
        let directory = session.store().directory();
        match self {
            View::Chat(chat) => directory.recipients(&directory.human, chat).is_ok(),
            View::Agent(_) | View::Archived(_) => false,
        }
    }

    fn agent(&self, human: &Handle) -> Option<&Handle> {
        match self {
            View::Agent(name) | View::Archived(name) => Some(name),
            View::Chat(Chat::Direct(pair)) => pair.other(human),
            _ => None,
        }
    }

    fn label(&self, human: &Handle) -> String {
        match self {
            Self::Chat(Chat::Channel(channel)) => channel.to_string(),
            Self::Chat(Chat::Direct(pair)) => match pair.other(human) {
                Some(peer) => peer.to_string(),
                None => format!("{} ↔ {}", pair.members()[0], pair.members()[1]),
            },
            Self::Agent(name) | Self::Archived(name) => name.to_string(),
        }
    }
}

fn navigation(session: &Session) -> Result<Vec<View>> {
    let store = session.store();
    let directory = store.directory();
    let mut views = vec![View::common()];
    for group in directory.groups.keys() {
        views.push(View::Chat(Chat::Channel(group.clone())));
    }
    for name in directory.agents.keys() {
        views.push(View::Chat(Chat::direct(
            directory.human.clone(),
            name.clone(),
        )?));
    }
    let (workers, regular): (Vec<_>, Vec<_>) = directory
        .agents
        .keys()
        .partition(|name| directory.delegations.contains_key(*name));
    views.extend(regular.into_iter().chain(workers).cloned().map(View::Agent));
    for chat in store.direct_chats()? {
        let view = View::Chat(chat);
        if !views.contains(&view) {
            views.push(view);
        }
    }
    views.extend(
        directory
            .delegations
            .keys()
            .filter(|name| !directory.attached(name))
            .cloned()
            .map(View::Archived),
    );
    Ok(views)
}

fn editor() -> TextArea<'static> {
    let mut area = TextArea::default();
    area.set_wrap_mode(WrapMode::WordOrGlyph);
    area.set_cursor_line_style(Style::default());
    area.set_placeholder_style(Style::default().fg(QUIET));
    area
}

struct Draft {
    menu: Option<controls::Menu>,
    area: TextArea<'static>,
    images: Vec<Image>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            area: editor(),
            menu: Some(controls::Menu::default()),
            images: Vec::new(),
        }
    }
}

enum Panel {
    Guide,
    Inbox,
    Question(QuestionId),
    Models(Handle),
    Status,
    Fresh(Handle),
    Review {
        who: Handle,
        id: RequestId,
        input: Box<TextArea<'static>>,
    },
    Quit,
}

struct Ui {
    focus: Focus,
    current: View,
    nav: Vec<View>,
    drafts: BTreeMap<View, Draft>,
    unread: BTreeMap<View, usize>,
    timeline: Timeline,
    questions: questions::Questions,
    panel: Option<Panel>,
    panel_scroll: u16,
    info: Option<String>,
    exit: bool,
}

impl Ui {
    fn new(session: &Session, expand_tool_results: bool) -> Result<Self> {
        Ok(Self {
            focus: Focus::Chat,
            current: View::common(),
            nav: navigation(session)?,
            drafts: BTreeMap::new(),
            unread: BTreeMap::new(),
            timeline: Timeline::new(expand_tool_results),
            questions: questions::Questions::default(),
            panel: None,
            panel_scroll: 0,
            info: None,
            exit: false,
        })
    }

    fn select(&mut self, view: View) {
        self.current = view;
        self.timeline.reset_view();
    }

    fn refresh_views(&mut self, session: &Session) -> Result<()> {
        self.nav = navigation(session)?;
        if !self.nav.contains(&self.current) {
            // A parent can dismiss a worker while the operator is typing its
            // first DM. Never redirect further keystrokes to a broadcast.
            let next = self
                .current
                .agent(&session.store().directory().human)
                .and_then(|name| View::activity(session, name))
                .unwrap_or_else(View::common);
            self.select(next);
        } else if matches!(self.current, View::Agent(_)) {
            self.timeline.changed();
        }
        if let Some(Panel::Models(name) | Panel::Fresh(name)) = &self.panel
            && !session.agents().contains_key(name)
        {
            self.panel = None;
        }
        Ok(())
    }

    fn switch(&mut self, direction: Direction) {
        let pos = self
            .nav
            .iter()
            .position(|v| v == &self.current)
            .unwrap_or_default();
        let len = self.nav.len();
        let next = match direction {
            Direction::Down => (pos + 1) % len,
            Direction::Up => (pos + len - 1) % len,
        };
        if next != pos {
            self.select(self.nav[next].clone());
        }
    }

    fn scroll(&mut self, direction: Direction, step: Step) {
        if self.panel.is_some() {
            let rows = step.rows(5);
            self.panel_scroll = match direction {
                Direction::Up => self.panel_scroll.saturating_sub(rows),
                Direction::Down => self.panel_scroll.saturating_add(rows),
            };
        } else {
            self.timeline.scroll(direction, step);
        }
    }

    fn overlay(&mut self, panel: Panel) {
        self.timeline.hide();
        self.panel = Some(panel);
        self.panel_scroll = 0;
    }

    fn review(&mut self, session: &Session) -> Result<()> {
        let (who, request) = session.requests().front().context("No requests waiting")?;
        self.overlay(Panel::Review {
            who: who.clone(),
            id: request.id.clone(),
            input: Box::new(editor()),
        });
        Ok(())
    }

    fn update(&mut self, session: &Session, update: Update) -> Result<()> {
        if let Some(Panel::Review { who, id, .. }) = &self.panel
            && session.request(who, id).is_none()
        {
            self.panel = None;
            self.info = Some("Request is no longer active".into());
        }
        match update {
            Update::Spawned(worker) => {
                self.refresh_views(session)?;
                let task = &session.store().directory().delegations[&worker];
                let dm = Chat::direct(task.parent.clone(), worker.clone())?;
                self.unread.insert(View::Chat(dm), 1);
                self.info = Some(format!(
                    "{} spawned {worker} for task #{}",
                    task.parent, task.task.0
                ));
            }
            Update::Dismissed(worker) => {
                self.refresh_views(session)?;
                self.info = Some(format!("{worker} dismissed. History retained."));
            }
            Update::Posted(chat, _) => {
                // Posting can flush the sender's final answer and record
                // incoming work for a recipient in the same update.
                let watching_participant = matches!(&self.current, View::Agent(name)
                    if session.store().directory().subscribed(name, &chat));
                let view = View::Chat(chat);
                if !self.nav.contains(&view) {
                    self.nav = navigation(session)?;
                }
                if self.current == view || watching_participant {
                    self.timeline.changed();
                }
                *self.unread.entry(view).or_default() += 1;
            }
            Update::Created(channel) => {
                self.refresh_views(session)?;
                self.info = Some(format!("New group  {channel}"));
            }
            Update::Streaming(_) => {}
            Update::Agent(name) => {
                if self.current == View::Agent(name) {
                    self.timeline.changed();
                }
            }
            Update::Attention(name, message) => {
                self.info = Some(format!("{name}  {message}"));
                if self.current == View::Agent(name) {
                    self.timeline.changed();
                }
            }
        }
        Ok(())
    }

    fn quit(&mut self, session: &Session) {
        if !matches!(self.panel, Some(Panel::Quit))
            && session.agents().values().any(|a| a.status.busy())
        {
            self.overlay(Panel::Quit);
        } else {
            self.exit = true;
        }
    }

    fn key(&mut self, session: &mut Session, key: KeyEvent) -> Result<()> {
        self.info = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (self.panel.as_mut(), key.code) {
            (_, KeyCode::Char('q')) if ctrl => self.quit(session),
            (Some(Panel::Inbox | Panel::Question(_)), _) => {
                return self.question_event(session, Event::Key(key));
            }
            (_, KeyCode::PageUp) => self.scroll(Direction::Up, Step::Page),
            (_, KeyCode::PageDown) => self.scroll(Direction::Down, Step::Page),
            (Some(_), KeyCode::Esc | KeyCode::F(1)) => self.panel = None,
            (Some(Panel::Fresh(name)), KeyCode::Char('y')) if ctrl => {
                session.fresh_context(name)?;
                self.panel = None;
            }
            (Some(Panel::Review { who, id, .. }), KeyCode::Char('y')) if ctrl => {
                session.respond(who, id, Request::allow)?;
                self.panel = None;
            }
            (Some(Panel::Review { who, id, .. }), KeyCode::Char('n')) if ctrl => {
                session.respond(who, id, Request::deny)?;
                self.panel = None;
            }
            (Some(Panel::Review { who, id, input }), KeyCode::Enter)
                if key.modifiers.is_empty() =>
            {
                let text = input.lines().join("\n");
                session.respond(who, id, |request| request.answer(&text))?;
                self.panel = None;
            }
            (Some(Panel::Review { input, .. }), _) => edit(input, key),
            (Some(_), _) => {}
            (None, _) => return self.workspace_key(session, key),
        }
        Ok(())
    }

    fn workspace_key(&mut self, session: &mut Session, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.focus == Focus::Chat
            && self
                .drafts
                .entry(self.current.clone())
                .or_default()
                .complete(session, key)
        {
            return Ok(());
        }
        match (self.focus, key.code) {
            (_, KeyCode::F(1)) => self.overlay(Panel::Guide),
            (_, KeyCode::F(2)) => self.review(session)?,
            (_, KeyCode::F(3)) => self.overlay(Panel::Status),
            (_, KeyCode::F(5)) => self.show_inbox(session)?,
            (_, KeyCode::F(4)) => {
                let state = if self.timeline.toggle_all() {
                    "expanded"
                } else {
                    "collapsed"
                };
                self.info = Some(format!("Tool results and edits {state}"));
            }
            (_, KeyCode::Tab | KeyCode::BackTab) => {
                self.focus = match self.focus {
                    Focus::Chat => Focus::Navigation,
                    Focus::Navigation => Focus::Chat,
                };
            }
            (_, KeyCode::Char('n')) if ctrl => self.switch(Direction::Down),
            (_, KeyCode::Char('p')) if ctrl => self.switch(Direction::Up),
            (_, KeyCode::Char(digit @ '1'..='9')) if alt => {
                let index = digit as usize - '1' as usize;
                if let Some(view) = self.nav.get(index) {
                    self.select(view.clone());
                }
            }
            (_, KeyCode::Char('c')) if ctrl => {
                if let Some(agent) = self.current.agent(&session.store().directory().human) {
                    ensure!(session.agents().contains_key(agent), "{agent} is detached");
                    session.interrupt(agent)?;
                    self.info = Some(format!("Interrupted {agent}"));
                } else {
                    session.stop_all()?;
                    self.info = Some("Interrupted all agents".into());
                }
            }
            (Focus::Navigation, KeyCode::Up) => self.switch(Direction::Up),
            (Focus::Navigation, KeyCode::Down) => self.switch(Direction::Down),
            (Focus::Navigation, KeyCode::Enter | KeyCode::Esc | KeyCode::Right) => {
                self.focus = Focus::Chat;
            }
            (Focus::Navigation, _) => {}
            (Focus::Chat, KeyCode::End) if ctrl => self.timeline.end(),
            (Focus::Chat, KeyCode::Enter) if key.modifiers.is_empty() => self.submit(session)?,
            (Focus::Chat, code) => {
                let area = &mut self.drafts.entry(self.current.clone()).or_default().area;
                match code {
                    KeyCode::Up if area.is_empty() => {
                        self.timeline.scroll(Direction::Up, Step::Row)
                    }
                    KeyCode::Down if area.is_empty() => {
                        self.timeline.scroll(Direction::Down, Step::Row)
                    }
                    _ => edit(area, key),
                }
            }
        }
        Ok(())
    }

    fn mouse(&mut self, session: &mut Session, mouse: MouseEvent) -> Result<bool> {
        let event = Event::Mouse(mouse);
        if matches!(self.panel, Some(Panel::Inbox | Panel::Question(_))) {
            self.question_event(session, event)?;
        } else if self.panel.is_none() && controls::click(&event, self.questions.banner) {
            self.show_inbox(session)?;
        } else {
            match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll(Direction::Up, Step::Wheel),
                MouseEventKind::ScrollDown => self.scroll(Direction::Down, Step::Wheel),
                _ => return Ok(self.panel.is_none() && self.timeline.mouse(mouse)),
            }
        }
        Ok(true)
    }

    fn paste(&mut self, text: &str) {
        let area = match &mut self.panel {
            Some(Panel::Review { input, .. }) => input.as_mut(),
            Some(Panel::Question(id)) => return self.questions.paste(*id, text),
            Some(_) => return,
            None if self.focus == Focus::Navigation => {
                self.info = Some("Press Tab to focus the chat before pasting".into());
                return;
            }
            None => {
                let draft = self.drafts.entry(self.current.clone()).or_default();
                draft.menu = Some(controls::Menu::default());
                &mut draft.area
            }
        };
        area.insert_str(without_controls(
            &text.replace("\r\n", "\n").replace('\r', "\n"),
        ));
    }

    fn submit(&mut self, session: &mut Session) -> Result<()> {
        let origin = self.current.clone();
        let draft = self.drafts.entry(origin.clone()).or_default();
        let text = draft.area.lines().join("\n");
        if text.trim().is_empty() && draft.images.is_empty() {
            return Ok(());
        }
        let action = commands::parse(&text)?;
        match action {
            Action::Send(body) => {
                let View::Chat(chat) = &origin else {
                    bail!("Private activity is read-only. Use /open @name to send a DM.")
                };
                ensure!(
                    origin.writable(session),
                    "Observing this chat. You cannot post here."
                );
                session.post(chat, &body, &draft.images)?;
                draft.images.clear();
                self.timeline.changed();
                self.timeline.end();
            }
            Action::Open(target) => {
                let directory = session.store().directory();
                let chat = directory.address(&directory.human, &target)?;
                let view = View::Chat(chat);
                ensure!(self.nav.contains(&view), "Unknown chat");
                self.select(view);
            }
            Action::Inspect(name) => {
                let view = View::activity(session, &name)
                    .with_context(|| format!("{name} is not attached"))?;
                self.select(view);
            }
            Action::Group(channel, members) => {
                session.create_group(channel.clone(), members.into_iter().collect())?;
                self.select(View::Chat(Chat::Channel(channel)));
            }
            Action::Image(path) => {
                ensure!(origin.writable(session), "Choose a writable chat first");
                draft.images.push(commands::image(
                    &session.store().workspace,
                    &path,
                    &draft.images,
                )?);
            }
            Action::ClearImages => draft.images.clear(),
            Action::Add(agent) => session.add(agent)?,
            Action::Detach(name) => session.detach(&name)?,
            Action::Attach(name) => session.attach(&name)?,
            Action::Restart(name) => session.restart(&name)?,
            Action::Status => self.overlay(Panel::Status),
            Action::Fresh(name) => {
                ensure!(
                    session.agents().contains_key(&name),
                    "{name} is not attached"
                );
                self.overlay(Panel::Fresh(name));
            }
            Action::Models(name) => {
                ensure!(
                    session.agents().contains_key(&name),
                    "{name} is not attached"
                );
                self.overlay(Panel::Models(name));
            }
            Action::Model(name, model, effort) => session.set_model(&name, model, effort)?,
            Action::Retry(name, id) => session.retry(&name, id)?,
            Action::Stop(Some(name)) => session.interrupt(&name)?,
            Action::Stop(None) => session.stop_all()?,
            Action::Review => self.review(session)?,
            Action::Questions => self.show_inbox(session)?,
            Action::Help => self.overlay(Panel::Guide),
            Action::Quit => self.quit(session),
        }
        self.drafts.entry(origin).or_default().area = editor();
        self.refresh_views(session)
    }
}

fn edit(area: &mut TextArea<'_>, key: KeyEvent) {
    match key.code {
        KeyCode::Enter => area.insert_newline(),
        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            area.insert_newline()
        }
        _ => {
            area.input(key);
        }
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
        ratatui::restore();
    }
}

pub struct Terminal {
    screen: ratatui::DefaultTerminal,
    input: EventStream,
    term: Signal,
    hangup: Signal,
    _guard: TerminalGuard,
}

impl Terminal {
    pub fn new() -> Result<Self> {
        let screen = ratatui::try_init()?;
        let guard = TerminalGuard;
        execute!(io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
        Ok(Self {
            screen,
            input: EventStream::new(),
            term: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            _guard: guard,
        })
    }

    async fn event(&mut self) -> Result<Option<Event>> {
        loop {
            let event = tokio::select! {
                _ = self.term.recv() => return Ok(None),
                _ = self.hangup.recv() => return Ok(None),
                event = self.input.next() => event.transpose()?,
            };
            match event {
                Some(Event::Key(k)) if k.kind == KeyEventKind::Release => continue,
                Some(Event::Mouse(m)) if m.kind == MouseEventKind::Moved => continue,
                other => return Ok(other),
            }
        }
    }

    pub async fn run(&mut self, session: &mut Session, expand_tool_results: bool) -> Result<()> {
        let mut ui = Ui::new(session, expand_tool_results)?;
        let mut redraw = tokio::time::interval(Duration::from_millis(33));
        redraw.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        while !ui.exit {
            tokio::select! {
                event = self.event() => match event? {
                    Some(Event::Key(key)) => {
                        if let Err(error) = ui.key(session, key) {
                            ui.info = Some(format!("{error:#}"));
                        }
                    }
                    Some(Event::Paste(text)) => ui.paste(&text),
                    Some(Event::Mouse(mouse)) => match ui.mouse(session, mouse) {
                        Ok(false) => continue,
                        Ok(true) => {}
                        Err(error) => ui.info = Some(format!("{error:#}")),
                    },
                    None => break,
                    _ => {}
                },
                update = session.next_update() => match update? {
                    Update::Streaming(name) if !matches!(&ui.current, View::Agent(active) if active == &name) => continue,
                    change => ui.update(session, change)?,
                },
                _ = redraw.tick(), if dirty => {
                    let mut result = Ok(());
                    self.screen.draw(|frame| result = ui.draw(frame, session))?;
                    result?;
                    dirty = false;
                    continue;
                }
            }
            dirty = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
