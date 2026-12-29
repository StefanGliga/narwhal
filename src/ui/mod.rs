mod commands;
mod draw;
mod timeline;

use std::{collections::BTreeMap, io, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers,
    },
    execute,
};
use impartial_narwhal::{
    chat::{Chat, Handle},
    runtime::{Request, RequestId},
    session::{Session, Update},
    store::Image,
};
use jiff::{Timestamp, tz::TimeZone};
use ratatui::style::{Color, Style};
use ratatui_textarea::{TextArea, WrapMode};
use tokio::signal::unix::{SignalKind, signal};
use tokio_stream::StreamExt;

use commands::Action;
use timeline::Timeline;

const ACCENT: Color = Color::Indexed(80);
const QUIET: Color = Color::Indexed(245);
const RULE: Color = Color::Indexed(239);
const WARN: Color = Color::Indexed(215);
const ERROR: Color = Color::Indexed(203);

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
}

impl View {
    fn common() -> Self {
        Self::Chat(Chat::common())
    }

    fn writable(&self, session: &Session) -> bool {
        let directory = session.store().directory();
        match self {
            View::Chat(chat) => directory.recipients(&directory.human, chat).is_ok(),
            View::Agent(_) => false,
        }
    }

    fn agent(&self, human: &Handle) -> Option<&Handle> {
        match self {
            View::Agent(name) => Some(name),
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
            Self::Agent(name) => name.to_string(),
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
    views.extend(directory.agents.keys().cloned().map(View::Agent));
    for chat in store.direct_chats()? {
        let view = View::Chat(chat);
        if !views.contains(&view) {
            views.push(view);
        }
    }
    Ok(views)
}

fn editor() -> TextArea<'static> {
    let mut area = TextArea::default();
    area.set_wrap_mode(WrapMode::WordOrGlyph);
    area.set_cursor_line_style(Style::default());
    area.set_cursor_style(Style::default().bg(ACCENT).fg(Color::Black));
    area.set_placeholder_style(Style::default().fg(QUIET));
    area
}

struct Draft {
    area: TextArea<'static>,
    images: Vec<Image>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            area: editor(),
            images: Vec::new(),
        }
    }
}

enum Panel {
    Guide,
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
    current: View,
    nav: Vec<View>,
    drafts: BTreeMap<View, Draft>,
    unread: BTreeMap<View, usize>,
    timeline: Timeline,
    panel: Option<Panel>,
    panel_scroll: u16,
    info: Option<String>,
    exit: bool,
}

impl Ui {
    fn new(session: &Session) -> Result<Self> {
        Ok(Self {
            current: View::common(),
            nav: navigation(session)?,
            drafts: BTreeMap::new(),
            unread: BTreeMap::new(),
            timeline: Timeline::default(),
            panel: None,
            panel_scroll: 0,
            info: None,
            exit: false,
        })
    }

    fn select(&mut self, view: View) {
        self.unread.remove(&view);
        self.current = view;
        self.timeline = Timeline::default();
    }

    fn switch(&mut self, forward: bool) {
        let pos = self
            .nav
            .iter()
            .position(|v| v == &self.current)
            .unwrap_or_default();
        let len = self.nav.len();
        let next = if forward {
            (pos + 1) % len
        } else {
            (pos + len - 1) % len
        };
        self.select(self.nav[next].clone());
    }

    fn overlay(&mut self, panel: Panel) {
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
            && !session
                .requests()
                .front()
                .is_some_and(|(owner, request)| owner == who && request.id == *id)
        {
            self.panel = None;
            self.info = Some("Request is no longer active".into());
        }
        match update {
            Update::Posted(chat, _) => {
                let view = View::Chat(chat);
                if !self.nav.contains(&view) {
                    self.nav = navigation(session)?;
                }
                if self.current == view {
                    self.timeline.changed();
                } else {
                    *self.unread.entry(view).or_default() += 1;
                }
            }
            Update::Created(channel) => {
                self.nav = navigation(session)?;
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
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && key.code == KeyCode::Char('q') {
            self.quit(session);
            return Ok(());
        }
        if let Some(panel) = &mut self.panel {
            match (panel, key.code) {
                (_, KeyCode::Esc | KeyCode::F(1)) => self.panel = None,
                (_, KeyCode::PageUp) => self.panel_scroll = self.panel_scroll.saturating_sub(5),
                (_, KeyCode::PageDown) => self.panel_scroll = self.panel_scroll.saturating_add(5),
                (Panel::Fresh(name), KeyCode::Char('y')) if ctrl => {
                    session.fresh_context(name)?;
                    self.panel = None;
                }
                (Panel::Review { .. }, KeyCode::Char('y')) if ctrl => {
                    session.respond(Request::allow)?;
                    self.panel = None;
                }
                (Panel::Review { .. }, KeyCode::Char('n')) if ctrl => {
                    session.respond(Request::deny)?;
                    self.panel = None;
                }
                (Panel::Review { input, .. }, KeyCode::Enter) if key.modifiers.is_empty() => {
                    let text = input.lines().join("\n");
                    session.respond(|request| request.answer(&text))?;
                    self.panel = None;
                }
                (Panel::Review { input, .. }, _) => edit(input, key),
                _ => {}
            }
            return Ok(());
        }
        match key.code {
            KeyCode::F(1) => self.overlay(Panel::Guide),
            KeyCode::F(2) => self.review(session)?,
            KeyCode::F(3) => self.overlay(Panel::Status),
            KeyCode::Tab => self.switch(true),
            KeyCode::BackTab => self.switch(false),
            KeyCode::Char('n') if ctrl => self.switch(true),
            KeyCode::Char('p') if ctrl => self.switch(false),
            KeyCode::Char(digit @ '1'..='9') if alt => {
                let index = digit as usize - '1' as usize;
                if let Some(view) = self.nav.get(index) {
                    self.select(view.clone());
                }
            }
            KeyCode::Char('c') if ctrl => {
                if let Some(agent) = self.current.agent(&session.store().directory().human)
                    && session.agents().contains_key(agent)
                {
                    session.interrupt(agent)?;
                    self.info = Some(format!("Interrupted {agent}"));
                } else {
                    session.stop_all()?;
                    self.info = Some("Interrupted all agents".into());
                }
            }
            KeyCode::PageUp => self.timeline.page_up(),
            KeyCode::PageDown => self.timeline.page_down(),
            KeyCode::End if ctrl => self.timeline.end(),
            KeyCode::Enter if key.modifiers.is_empty() => self.submit(session)?,
            _ => edit(
                &mut self.drafts.entry(self.current.clone()).or_default().area,
                key,
            ),
        }
        Ok(())
    }

    fn paste(&mut self, text: &str) {
        let area = match &mut self.panel {
            Some(Panel::Review { input, .. }) => input.as_mut(),
            Some(_) => return,
            None => &mut self.drafts.entry(self.current.clone()).or_default().area,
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
                ensure!(
                    session.agents().contains_key(&name),
                    "{name} is not attached"
                );
                self.select(View::Agent(name));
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
            Action::Help => self.overlay(Panel::Guide),
            Action::Quit => self.quit(session),
        }
        self.drafts.entry(origin).or_default().area = editor();
        self.nav = navigation(session)?;
        if !self.nav.contains(&self.current) {
            self.select(View::common());
        }
        Ok(())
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
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        ratatui::restore();
    }
}

pub async fn run(session: &mut Session) -> Result<()> {
    let mut ui = Ui::new(session)?;
    let mut terminal = ratatui::try_init()?;
    let _guard = TerminalGuard;
    execute!(io::stdout(), EnableBracketedPaste)?;
    let mut input = EventStream::new();
    let mut term = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut redraw = tokio::time::interval(Duration::from_millis(33));
    redraw.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    while !ui.exit {
        tokio::select! {
            _ = term.recv() => break,
            _ = hangup.recv() => break,
            event = input.next() => match event.transpose()? {
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    if let Err(error) = ui.key(session, key) {
                        ui.info = Some(format!("{error:#}"));
                    }
                }
                Some(Event::Paste(text)) => ui.paste(&text),
                None => break,
                _ => {}
            },
            update = session.next_update() => match update? {
                Update::Streaming(name) if !matches!(&ui.current, View::Agent(active) if active == &name) => continue,
                change => ui.update(session, change)?,
            },
            _ = redraw.tick(), if dirty => {
                let mut result = Ok(());
                terminal.draw(|frame| result = ui.draw(frame, session))?;
                result?;
                dirty = false;
                continue;
            }
        }
        dirty = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
