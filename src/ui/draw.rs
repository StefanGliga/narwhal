use anyhow::Result;
use impartial_narwhal::{
    chat::{Chat, Handle, Presence},
    config::Permissions,
    session::{LiveAgent, Session, Status},
};
use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Min},
        Layout, Margin, Rect,
    },
    style::{Color, Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use super::{
    ACCENT, ERROR, Focus, Panel, QUIET, RULE, SELECTED, Ui, View, WARN, commands::COMMANDS, plain,
    timeline::peer_color,
};

impl Ui {
    pub(super) fn draw(&mut self, frame: &mut Frame, session: &Session) -> Result<()> {
        let area = frame.area();
        self.questions.banner = Rect::default();
        if area.width < 32 || area.height < 9 {
            self.timeline.hide();
            frame.render_widget(
                Paragraph::new("Enlarge terminal to 32 × 9 or more. Ctrl+Q exits.")
                    .wrap(Wrap { trim: true }),
                area,
            );
            return Ok(());
        }
        self.prepare_questions(session);
        let footer_height = if area.width < 78 { 2 } else { 1 };
        let [top, workspace, bottom] =
            Layout::vertical([Length(1), Min(1), Length(footer_height)]).areas(area);
        header(frame, top, session);
        let middle = if let Some(q) = session.questions().values().next() {
            let [banner, content] = Layout::vertical([Length(1), Min(1)]).areas(workspace);
            self.questions.banner = banner;
            let preview = q.batch.questions()[0]
                .question
                .lines()
                .next()
                .unwrap_or_default();
            frame.render_widget(
                Line::from(vec![
                    format!(" F5 Questions ({}) ", session.questions().len())
                        .bg(WARN)
                        .fg(Color::Black)
                        .bold(),
                    format!("  {}  ", q.agent).fg(ACCENT).bold(),
                    plain(preview).into(),
                ]),
                banner,
            );
            content
        } else {
            workspace
        };
        if area.width >= 72 {
            let [nav, main] =
                Layout::horizontal([Length((area.width / 5).clamp(21, 29)), Min(1)]).areas(middle);
            self.chat(frame, main, session)?;
            self.sidebar(frame, nav, session);
        } else if self.focus == Focus::Navigation {
            self.timeline.hide();
            self.sidebar(frame, middle, session);
        } else {
            self.chat(frame, middle, session)?;
        }
        self.footer(frame, bottom);
        self.dialog(frame, workspace, session)
    }

    fn chat(&mut self, frame: &mut Frame, main: Rect, session: &Session) -> Result<()> {
        let main = main.inner(Margin {
            vertical: 0,
            horizontal: 1,
        });
        let writable = self.current.writable(session);
        let draft = self.drafts.entry(self.current.clone()).or_default();
        let available = usize::from(main.width.saturating_sub(4)).max(1);
        let rows = draft
            .area
            .lines()
            .iter()
            .map(|s| s.width().div_ceil(available).max(1))
            .sum::<usize>();
        let input_height = (rows.min(6) as u16 + 2).min((main.height / 3).max(3));
        let flag = if let Some((who, request)) = session.requests().front() {
            Some(format!(
                " F2  Review  ·  {who}  ·  {}  ({})",
                request.title,
                session.requests().len()
            ))
        } else if !draft.images.is_empty() {
            Some(format!(
                " Attached  {}",
                draft
                    .images
                    .iter()
                    .map(|i| plain(&i.name))
                    .collect::<Vec<_>>()
                    .join("  ·  ")
            ))
        } else if session
            .agents()
            .values()
            .any(|a| matches!(a.status, Status::Offline(_)) || !a.uncertain.is_empty())
        {
            Some(" F3  Review offline agents and interrupted work".into())
        } else {
            None
        };
        let editing = self.focus == Focus::Chat && self.panel.is_none();
        let options = if editing {
            draft.suggestions(session)
        } else {
            vec![]
        };
        let count = u16::try_from(options.len().min(5))?.min(main.height.saturating_sub(6));
        let [heading, body, banner, menu, input] = Layout::vertical([
            Length(if main.height >= 13 { 3 } else { 1 }),
            Min(1),
            Length(u16::from(flag.is_some())),
            Length(count),
            Length(input_height),
        ])
        .areas(main);
        view_title(frame, heading, &self.current, session);
        let inset = Margin {
            horizontal: 1,
            vertical: 0,
        };
        self.timeline.render(frame, body, session, &self.current)?;
        // A narrow terminal shows navigation in place of the chat. Moving
        // the selection there should not mark unseen conversations as read.
        if self.panel.is_none() && !self.timeline.scrolled() {
            self.unread.remove(&self.current);
        }
        if let Some(flag) = flag {
            frame.render_widget(Line::from(flag).fg(WARN).bold(), banner);
        }
        let label = self.current.label(&session.store().directory().human);
        let (title, hint) = if writable {
            (format!(" To {label} "), "Write a message or type /help")
        } else {
            (" Command ".into(), "Read only   /open #common to return")
        };
        draft.draw_suggestions(frame, menu, &options);
        let title = if options.is_empty() {
            title
        } else {
            " ↑↓ choose · Tab complete · Esc hide ".to_owned()
        };
        let border = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(if editing { ACCENT } else { RULE })
            .title(title.bold());
        let inner = border.inner(input).inner(inset);
        frame.render_widget(border, input);
        draft.area.set_cursor_style(if editing {
            Style::default().bg(ACCENT).fg(Color::Black)
        } else {
            Style::default()
        });
        draft.area.set_placeholder_text(hint);
        frame.render_widget(&draft.area, inner);
        Ok(())
    }

    fn sidebar(&self, frame: &mut Frame, area: Rect, session: &Session) {
        let navigating = self.focus == Focus::Navigation && self.panel.is_none();
        let border = Block::default()
            .borders(Borders::RIGHT)
            .border_style(if navigating { ACCENT } else { RULE });
        let inner = border.inner(area);
        frame.render_widget(border, area);
        let directory = session.store().directory();
        let human = &directory.human;
        let mut lines = Vec::new();
        let mut active = 0;
        let mut section = "";
        for (index, view) in self.nav.iter().enumerate() {
            let group = match view {
                View::Chat(Chat::Channel(_)) => "CHATS",
                View::Chat(Chat::Direct(pair))
                    if pair
                        .other(human)
                        .is_some_and(|p| session.agents().contains_key(p)) =>
                {
                    "DIRECT"
                }
                View::Chat(_) => "OBSERVING",
                View::Agent(name) if directory.delegations.contains_key(name) => "WORKERS",
                View::Agent(_) => "AGENTS",
                View::Archived(_) => "ARCHIVED",
            };
            if group != section {
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                lines.push(Line::from(format!("  {group}")).fg(QUIET).bold());
                section = group;
            }
            let label = view.label(human);
            let mut spans = vec![if navigating && view == &self.current {
                "▸ ".fg(ACCENT).bold()
            } else {
                "  ".into()
            }];
            match view {
                View::Agent(name) => {
                    let agent = &session.agents()[name];
                    let (icon, _, color) = status(name, agent, session);
                    spans.push(icon.fg(color));
                    spans.push(" ".into());
                }
                View::Archived(_) => spans.push("· ".fg(QUIET)),
                View::Chat(_) => {
                    let marker = if !view.writable(session) {
                        "◌ ".into()
                    } else if index < 9 {
                        format!("{} ", index + 1)
                    } else {
                        "  ".into()
                    };
                    spans.push(marker.fg(QUIET));
                }
            }
            spans.push(label.bold());
            if let Some(count) = self.unread.get(view) {
                spans.push(format!("  {count}").fg(WARN).bold());
            }
            let mut line = Line::from(spans);
            if view == &self.current {
                line = line.bg(SELECTED).fg(Color::White);
                active = lines.len();
            }
            lines.push(line);
            if let View::Agent(name) = view {
                let agent = &session.agents()[name];
                let (_, text, color) = status(name, agent, session);
                let profile = &directory.agents[name];
                if let Some(job) = directory.delegations.get(name) {
                    lines.push(Line::from(format!("    for {}", job.parent)).fg(ACCENT));
                }
                lines.push(Line::from(format!("    {}", profile.model)).fg(QUIET));
                let mut state = vec![format!("    {text}").fg(color)];
                if agent.permissions == Permissions::Unrestricted {
                    state.push("  YOLO".fg(WARN).bold());
                }
                lines.push(Line::from(state));
                if !agent.uncertain.is_empty() {
                    lines.push(
                        Line::from(format!("    {} uncertain", agent.uncertain.len())).fg(WARN),
                    );
                }
            }
        }
        let height = usize::from(inner.height);
        let first = (active.saturating_sub(height / 2)).min(lines.len().saturating_sub(height));
        let text = lines
            .into_iter()
            .skip(first)
            .take(height)
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(text), inner);
    }

    fn footer(&self, frame: &mut Frame, area: Rect) {
        let keys = if area.width < 38 {
            Line::from(" Ctrl+Q Quit   Ctrl+C interrupt").fg(ACCENT)
        } else {
            Line::from(vec![
                " Ctrl+Q ".fg(ACCENT).bold(),
                "to Quit   ".into(),
                "Ctrl+C ".fg(ACCENT).bold(),
                "to interrupt ".into(),
            ])
        };
        let [context, shortcuts] = if area.height == 1 {
            Layout::horizontal([Min(1), Length(keys.width() as u16)]).areas(area)
        } else {
            Layout::vertical([Length(1), Length(1)]).areas(area)
        };
        let line = if let Some(message) = &self.info {
            Line::from(format!(
                " {}",
                plain(message).lines().next().unwrap_or_default()
            ))
            .fg(WARN)
        } else if matches!(self.panel, Some(Panel::Inbox | Panel::Question(_))) {
            Line::from(" Esc later   F5 questions").fg(QUIET)
        } else if self.panel.is_some() {
            Line::from(" Esc close   Wheel / PgUp / PgDn scroll").fg(QUIET)
        } else if self.focus == Focus::Navigation {
            Line::from(" ↑↓ choose   Enter / Tab chat").fg(ACCENT)
        } else if self.timeline.scrolled() {
            Line::from(" Ctrl+End follow   Tab navigate").fg(ACCENT)
        } else if matches!(self.current, View::Agent(_) | View::Archived(_)) {
            Line::from(" Click ▸ / ▾    F4 toggle all").fg(QUIET)
        } else if context.width < 37 {
            Line::from(" F1 help   Tab navigate").fg(QUIET)
        } else {
            Line::from(vec![
                " F1 ".fg(ACCENT),
                "help    ".into(),
                "Tab ".fg(ACCENT),
                "navigate  ".into(),
                "Ctrl+J ".fg(ACCENT),
                "newline".into(),
            ])
        };
        frame.render_widget(line, context);
        frame.render_widget(keys, shortcuts);
    }
}

fn header(frame: &mut Frame, area: Rect, session: &Session) {
    let store = session.store();
    let workspace = store
        .workspace
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let connected = session
        .agents()
        .values()
        .filter(|a| matches!(a.status, Status::Online { .. }))
        .count();
    let right = format!(
        "{}  ·  {}/{} online  ",
        store.directory().human,
        connected,
        session.agents().len()
    );
    let right_width = if area.width >= 62 {
        right.width() as u16
    } else {
        0
    };
    let [left, right_area] = Layout::horizontal([Min(1), Length(right_width)]).areas(area);
    let id = store.id.simple().to_string();
    let access = if session
        .agents()
        .values()
        .any(|agent| agent.permissions == Permissions::Unrestricted)
    {
        Span::styled(" YOLO ", WARN).bold()
    } else {
        Span::default()
    };
    frame.render_widget(
        Line::from(vec![
            " NARWHAL ".bg(ACCENT).fg(Color::Black).bold(),
            access,
            format!("  {}", plain(&workspace)).bold(),
            format!("  ·  {}", &id[..12]).fg(QUIET),
        ]),
        left,
    );
    frame.render_widget(Line::from(right).fg(QUIET).right_aligned(), right_area);
}

fn status(
    name: &Handle,
    agent: &LiveAgent,
    session: &Session,
) -> (&'static str, &'static str, Color) {
    if session.requests().iter().any(|(h, _)| h == name) {
        return ("?", "Review", WARN);
    }
    if session
        .questions()
        .values()
        .any(|q| &q.agent == name && q.blocking())
    {
        return ("?", "Waiting", WARN);
    }
    match agent.status.presence() {
        Presence::Connecting => ("◌", "Connecting", QUIET),
        Presence::Stopping => ("●", "Stopping", WARN),
        Presence::Idle => ("●", "Idle", ACCENT),
        Presence::Working => ("◆", "Working", Color::Indexed(111)),
        Presence::Offline => ("×", "Offline", ERROR),
    }
}

fn view_title(frame: &mut Frame, area: Rect, view: &View, session: &Session) {
    let directory = session.store().directory();
    let mut spans = vec![
        Span::raw(" "),
        view.label(&directory.human).bold().fg(ACCENT),
    ];
    match view {
        View::Archived(name) => {
            let job = &directory.delegations[name];
            spans
                .push(format!("   ARCHIVED  ·  {}  ·  task #{}", job.parent, job.task.0).fg(QUIET));
        }
        View::Agent(name) => {
            let agent = &session.agents()[name];
            let profile = &directory.agents[name];
            let (_, state, color) = status(name, agent, session);
            spans.push("   PRIVATE  ·  ".fg(QUIET));
            spans.push(state.fg(color));
            if let Some(job) = directory.delegations.get(name) {
                spans.push(
                    format!("  ·  Final answers → {}  ·  #{}", job.parent, job.task.0).fg(ACCENT),
                );
            }
            spans.push(
                format!(
                    "  ·  {} {}",
                    profile.model,
                    profile.effort.as_deref().unwrap_or_default()
                )
                .fg(QUIET),
            );
            if let (Some(used), Some(capacity)) = (agent.usage.used, agent.usage.capacity) {
                spans.push(format!("  ·  {used}/{capacity} context").fg(QUIET));
            }
            if let Some(total) = agent.usage.total {
                spans.push(format!("  ·  {total} tokens").fg(QUIET));
            }
        }
        View::Chat(chat) => {
            let writable = view.writable(session);
            if !writable {
                spans.push("   OBSERVING".fg(WARN).bold());
            }
            match chat {
                Chat::Direct(pair) if writable => {
                    spans.push("   Direct message".fg(QUIET));
                    if let Some(worker) = pair.other(&directory.human)
                        && let Some(job) = directory.delegations.get(worker)
                    {
                        spans.push(format!("  ·  Final answers → {}", job.parent).fg(WARN));
                    }
                }
                Chat::Direct(_) => {}
                Chat::Channel(_) => {
                    for member in directory
                        .participants()
                        .filter(|m| directory.subscribed(m, chat))
                    {
                        let color = if *member == directory.human {
                            QUIET
                        } else {
                            peer_color(&member.to_string())
                        };
                        spans.push(format!("  {member}").fg(color));
                    }
                }
            }
        }
    }
    let border = if area.height > 1 {
        Block::default().borders(Borders::BOTTOM).border_style(RULE)
    } else {
        Block::default()
    };
    frame.render_widget(Paragraph::new(Line::from(spans)).block(border), area);
}

impl Ui {
    fn dialog(&mut self, frame: &mut Frame, bounds: Rect, session: &Session) -> Result<()> {
        let Some(panel) = &self.panel else {
            return Ok(());
        };
        let mut editor = None;
        let (title, body, hint) = match panel {
            Panel::Inbox => {
                self.questions.draw_inbox(frame, bounds, session);
                return Ok(());
            }
            Panel::Question(id) => {
                self.questions
                    .draw_form(frame, bounds, &session.questions()[id]);
                return Ok(());
            }
            Panel::Guide => {
                let mut lines = vec![
                    Line::from(
                        "Tab switches focus   ↑↓ choose a view   Enter or Tab returns to chat",
                    )
                    .fg(ACCENT),
                    Line::from(
                        "↑↓ scroll the chat when input is empty or move the cursor in a draft.",
                    ),
                    Line::from("Wheel, drag the scrollbar or PgUp / PgDn to scroll."),
                    Line::from("Ctrl+End follow   Alt+1…9 jump   Ctrl+Q quit"),
                    Line::from("Enter send   Ctrl+J newline   F2 review   F3 status"),
                    Line::from("F5 questions   ↑↓ choose or type   Enter next/send   ⇧Tab back"),
                    Line::from(
                        "Click ▸ / ▾ to show or hide an entry. F4 toggles all tool details.",
                    ),
                    Line::from("Ctrl+C interrupts this DM’s agent or all agents in a group."),
                    Line::from("Other participants’ DMs and private activity are read-only."),
                    Line::from("Workers use DMs and groups. Final answers go to their parent."),
                    Line::default(),
                ];
                lines.extend(COMMANDS.iter().map(|(cmd, help)| {
                    Line::from(vec![format!("{cmd:37}").fg(ACCENT), Span::raw(*help)])
                }));
                (
                    "Keyboard & commands".to_string(),
                    Text::from(lines),
                    "Start with // to send a literal slash".to_string(),
                )
            }
            Panel::Models(name) => {
                let agent = &session.agents()[name];
                let current = &session.store().directory().agents[name];
                let lines = agent
                    .models
                    .iter()
                    .map(|item| {
                        let line = Line::from(plain(item));
                        if item.split_whitespace().next() == Some(current.model.as_str()) {
                            line.fg(ACCENT).bold()
                        } else {
                            line
                        }
                    })
                    .collect::<Vec<_>>();
                (
                    format!("Models · {name}"),
                    Text::from(lines),
                    format!("/model {name} MODEL [EFFORT]"),
                )
            }
            Panel::Review { who, id, input } => {
                let Some(request) = session.request(who, id) else {
                    return Ok(());
                };
                if !request.is_permission() {
                    editor = Some(input.as_ref());
                }
                (
                    format!("{who}  ·  {}", request.title),
                    Text::raw(plain(&request.details)),
                    request.hint().into(),
                )
            }
            Panel::Status => (
                "Session status".into(),
                session_status(session)?,
                "Inspect the checkout before retrying any work".into(),
            ),
            Panel::Fresh(name) => (
                format!("Start a fresh context for {name}?"),
                Text::raw(
                    "This agent will stop using its current native conversation. Chat and activity history stay available. Previously queued inputs will be delivered to the new session.",
                ),
                "Ctrl+Y start fresh   ·   Esc to stay".into(),
            ),
            Panel::Quit => (
                "Agents are still working".into(),
                Text::raw(
                    "Exiting now will disconnect the agents. In-flight deliveries will be marked uncertain, so resuming will not automatically repeat them.",
                ),
                "Ctrl+Q again to exit   ·   Esc to stay".into(),
            ),
        };
        let width = bounds.width.saturating_sub(2).min(98);
        let body = Paragraph::new(body).wrap(Wrap { trim: false });
        let total = body.line_count(width.saturating_sub(4));
        let edit_height = if editor.is_some() { 3 } else { 0 };
        let height = bounds
            .height
            .min((total + 4 + edit_height).min(u16::MAX as usize) as u16);
        let rect = Rect::new(
            bounds.x + (bounds.width - width) / 2,
            bounds.y + (bounds.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, rect);
        let border = Block::bordered()
            .border_style(ACCENT)
            .border_type(BorderType::Rounded)
            .title(format!(" {title} ").bold());
        let inner = border.inner(rect).inner(Margin {
            horizontal: 1,
            vertical: 0,
        });
        frame.render_widget(border, rect);
        let [content, answer, guide] =
            Layout::vertical([Min(1), Length(edit_height as u16), Length(1)]).areas(inner);
        self.panel_scroll = self.panel_scroll.min(
            u16::try_from(total.saturating_sub(usize::from(content.height))).unwrap_or(u16::MAX),
        );
        frame.render_widget(body.scroll((self.panel_scroll, 0)), content);
        if let Some(input) = editor {
            frame.render_widget(input, answer);
        }
        frame.render_widget(Line::from(hint).fg(WARN), guide);
        Ok(())
    }
}

fn session_status(session: &Session) -> Result<Text<'static>> {
    let store = session.store();
    let mut body = Text::raw(plain(&store.workspace.to_string_lossy()));
    body.push_line(store.id.simple().to_string().fg(QUIET));
    let policy = session.policy();
    let templates = policy
        .spawn_templates(0)
        .iter()
        .map(|t| {
            let access = if policy.for_agent(&t.name) == Permissions::Unrestricted {
                " YOLO"
            } else {
                ""
            };
            format!("{}{access}", t.name)
        })
        .collect::<Vec<_>>();
    if templates.is_empty() {
        body.push_line("No templates available for spawning".fg(QUIET));
    } else {
        body.push_line(
            format!(
                "Spawn depth {}  ·  {}",
                policy.max_spawn_depth,
                templates.join("  ")
            )
            .fg(QUIET),
        );
    }
    for (name, agent) in session.agents() {
        let (_, state, color) = status(name, agent, session);
        let profile = &store.directory().agents[name];
        body.push_line("");
        body.push_line(Line::from(vec![
            format!("{name}  ").fg(ACCENT).bold(),
            state.fg(color),
            format!(
                "  ·  {} {}",
                profile.model,
                profile.effort.as_deref().unwrap_or_default()
            )
            .fg(QUIET),
        ]));
        if agent.permissions == Permissions::Unrestricted {
            body.push_line("YOLO enabled".fg(WARN));
        }
        if let Some(task) = store.directory().delegations.get(name) {
            body.push_line(
                format!(
                    "Worker for {}  ·  template {}  ·  depth {}",
                    task.parent, task.template, task.depth
                )
                .fg(ACCENT),
            );
            body.push_line(format!("Task  {}", plain(&store.preview(task.task)?)));
        }
        if let Status::Offline(reason) = &agent.status {
            body.extend(Text::raw(plain(reason)).fg(ERROR));
            body.push_line(format!("/restart {name} to reconnect").fg(ACCENT));
        }
        for id in store.queued_ids(name)? {
            body.push_line(format!("Queued  {}", plain(&store.preview(id)?)));
        }
        for id in &agent.uncertain {
            body.push_line(format!("Uncertain  {}", plain(&store.preview(*id)?)).fg(WARN));
            body.push_line(format!("/retry {name} {}", id.0).fg(ACCENT));
        }
    }
    Ok(body)
}
