use anyhow::Result;
use impartial_narwhal::{
    chat::Handle,
    config::{Agent, Config, Permissions, Policy, Template},
};
use ratatui::{
    text::Span,
    widgets::{Block, BorderType},
};

use super::editor::{Edit, EditResult};
use super::*;

#[derive(Clone, Copy)]
enum Choice<'a> {
    Template(&'a Template),
    Custom(Backend),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Templates,
    Agents,
}

#[derive(Clone, Copy)]
enum Action {
    Add,
    Edit,
    Duplicate,
    Remove,
    Switch,
    Start,
    Cancel,
}

pub(super) struct Roster<'a> {
    pub(super) policy: &'a Policy,
    agents: Vec<Agent>,
    human: &'a Handle,
    choices: Vec<Choice<'a>>,
    focus: Pane,
    templates: Menu,
    active: Menu,
    buttons: Vec<(Rect, Action)>,
}

impl Terminal {
    pub async fn new_session(
        &mut self,
        cwd: &Path,
        config: &Config,
        policy: &Policy,
    ) -> Result<Option<Vec<Agent>>> {
        let mut roster = Roster::new(config, policy);
        loop {
            self.screen.draw(|frame| roster.draw(frame, cwd))?;
            let Some(event) = self.startup_event().await? else {
                return Ok(None);
            };
            let Some(action) = roster.action(&event) else {
                continue;
            };
            let index = roster.active.selected;
            let edit = match action {
                Action::Cancel => return Ok(None),
                Action::Start => return Ok(Some(roster.agents)),
                Action::Add => match roster.choices[roster.templates.selected] {
                    Choice::Template(template) => {
                        roster.add(template.profile.clone());
                        continue;
                    }
                    Choice::Custom(backend) => Edit::New(backend),
                },
                Action::Switch => {
                    roster.focus = match roster.focus {
                        Pane::Templates if !roster.agents.is_empty() => Pane::Agents,
                        _ => Pane::Templates,
                    };
                    continue;
                }
                _ if roster.agents.is_empty() => continue,
                Action::Edit => Edit::Existing(&roster.agents[index]),
                Action::Duplicate => {
                    roster.add(roster.agents[index].clone());
                    continue;
                }
                Action::Remove => {
                    roster.agents.remove(index);
                    if roster.agents.is_empty() {
                        roster.focus = Pane::Templates;
                    }
                    continue;
                }
            };
            match self.edit_agent(cwd, &roster, edit).await? {
                EditResult::Quit => return Ok(None),
                EditResult::Cancel => {}
                EditResult::Save(agent) => match edit {
                    Edit::New(_) => roster.add(agent),
                    Edit::Existing(_) => roster.agents[index] = agent,
                },
            }
        }
    }
}

impl<'a> Roster<'a> {
    fn new(config: &'a Config, policy: &'a Policy) -> Self {
        let choices = config
            .templates
            .iter()
            .map(Choice::Template)
            .chain([Backend::Codex, Backend::Agy].map(Choice::Custom))
            .collect();
        Self {
            policy,
            agents: Vec::new(),
            human: &config.human,
            choices,
            focus: Pane::Templates,
            templates: Menu::default(),
            active: Menu::default(),
            buttons: Vec::new(),
        }
    }

    pub(super) fn taken(&self, name: &Handle) -> bool {
        name == self.human || self.agents.iter().any(|a| a.name == *name)
    }

    fn add(&mut self, mut agent: Agent) {
        agent.name = agent.name.available(|name| self.taken(name));
        self.active.selected = self.agents.len();
        self.agents.push(agent);
    }

    fn action(&mut self, event: &Event) -> Option<Action> {
        if matches!(event, Event::Key(key) if key.code == KeyCode::Esc) {
            return Some(Action::Cancel);
        }
        if self.buttons.is_empty() {
            return None;
        }
        if let Some((_, action)) = self.buttons.iter().find(|(area, _)| click(event, *area)) {
            return Some(*action);
        }
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Char('s' | 'S') | KeyCode::F(5) => return Some(Action::Start),
                KeyCode::Tab | KeyCode::BackTab => return Some(Action::Switch),
                KeyCode::Char('e' | 'E') => return Some(Action::Edit),
                KeyCode::Char('d' | 'D') => return Some(Action::Duplicate),
                KeyCode::Delete | KeyCode::Backspace => return Some(Action::Remove),
                KeyCode::Char(n @ '1'..='9') => {
                    let index = n as usize - '1' as usize;
                    if matches!(self.choices.get(index), Some(Choice::Template(_))) {
                        self.templates.selected = index;
                        return Some(Action::Add);
                    }
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    return Some(match self.focus {
                        Pane::Templates => Action::Add,
                        Pane::Agents => Action::Edit,
                    });
                }
                _ => {}
            }
        }
        if let Event::Mouse(mouse) = event {
            let position = (mouse.column, mouse.row).into();
            if self.templates.area.contains(position) {
                self.focus = Pane::Templates;
            } else if self.active.area.contains(position) && !self.agents.is_empty() {
                self.focus = Pane::Agents;
            }
        }
        let (menu, count, action) = match self.focus {
            Pane::Templates => (&mut self.templates, self.choices.len(), Action::Add),
            Pane::Agents => (&mut self.active, self.agents.len(), Action::Edit),
        };
        (menu.navigate(event, count) && click(event, menu.area)).then_some(action)
    }

    fn draw(&mut self, frame: &mut Frame, cwd: &Path) {
        self.buttons.clear();
        let title = if frame.area().width < 36 {
            format!("New session {}", self.human)
        } else {
            format!("New session  ·  {}", self.human)
        };
        let Some(body) = page(frame, &title, cwd, 22) else {
            return;
        };
        let room = body.height.saturating_sub(2);
        let desired = u16::try_from(self.choices.len() + 2).unwrap_or(u16::MAX);
        let [templates, active, actions, footer] = Layout::vertical([
            Length(desired.min(room / 2 + room % 2)),
            Min(2),
            Length(1),
            Length(1),
        ])
        .areas(body);
        let adding = self.focus == Pane::Templates;
        let spawning = match self.policy.max_spawn_depth {
            0 => "spawning off".into(),
            limit => format!("spawn depth {limit}"),
        };
        let add = if templates.width >= 36 {
            "Add an agent"
        } else {
            "Add"
        };
        let templates = section(frame, templates, &format!("{add}  ·  {spawning}"), adding);
        let active = section(
            frame,
            active,
            &format!("This session  ·  {}", self.agents.len()),
            !adding,
        );
        self.templates.draw(
            frame,
            templates,
            self.choices.len(),
            adding,
            |i| match self.choices[i] {
                Choice::Template(template) => {
                    let key = if i < 9 {
                        format!("{} ", i + 1)
                    } else {
                        "  ".into()
                    };
                    let agent = &template.profile;
                    let mut row = profile(agent, templates.width.saturating_sub(4), None);
                    if self.policy.max_spawn_depth > 0 {
                        if !template.spawnable {
                            row.spans.insert(0, "Manual only  ".fg(QUIET));
                        } else if self.policy.for_agent(&agent.name) == Permissions::Unrestricted {
                            row.spans.insert(0, "YOLO  ".fg(WARN).bold());
                        }
                    }
                    row.spans.insert(0, key.fg(ACCENT));
                    row
                }
                Choice::Custom(backend) => Line::from(vec![
                    "+ ".fg(ACCENT),
                    client(backend).bold(),
                    "   Choose model…".fg(QUIET),
                ]),
            },
        );
        self.active
            .draw(frame, active, self.agents.len(), !adding, |i| {
                let agent = &self.agents[i];
                profile(
                    agent,
                    active.width.saturating_sub(2),
                    Some(self.policy.for_agent(&agent.name)),
                )
            });
        if self.agents.is_empty() {
            let hint = if active.width >= 62 {
                "  Add a template more than once to run independent copies."
            } else {
                "  No agents added yet."
            };
            frame.render_widget(Line::from(hint).fg(QUIET), active);
        }

        let empty = self.agents.is_empty();
        let actions = if empty {
            toolbar(
                frame,
                actions,
                &mut self.buttons,
                [(Action::Add, " Enter Add ", ACCENT)],
            )
        } else {
            toolbar(
                frame,
                actions,
                &mut self.buttons,
                [
                    (Action::Edit, " E Edit ", QUIET),
                    (Action::Duplicate, " D Copy ", QUIET),
                    (Action::Remove, " Del Remove ", QUIET),
                ],
            )
        };
        let hint = match (empty, adding) {
            (true, _) => " ↑↓ choose",
            (false, true) => " Enter adds an agent",
            (false, false) => " Enter edits an agent",
        };
        if usize::from(actions.width) >= hint.chars().count() {
            frame.render_widget(Line::from(hint).fg(QUIET), actions);
        }
        let switch = if footer.width >= 40 {
            " Tab Switch list "
        } else {
            " Tab "
        };
        let label = if empty {
            " S Start empty "
        } else {
            " S Start "
        };
        let start = (Action::Start, label, ACCENT);
        let tab = (!empty).then_some((Action::Switch, switch, QUIET));
        let cancel = (Action::Cancel, " Esc Cancel ", QUIET);
        toolbar(
            frame,
            footer,
            &mut self.buttons,
            [Some(start), tab, Some(cancel)].into_iter().flatten(),
        );
    }
}

fn section(frame: &mut Frame, area: Rect, title: &str, focused: bool) -> Rect {
    let style = if focused { ACCENT } else { QUIET };
    if area.height < 4 {
        let [heading, list] = Layout::vertical([Length(1), Min(1)]).areas(area);
        frame.render_widget(Line::from(title).fg(style).bold(), heading);
        return list;
    }
    let border = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {title} ").fg(style).bold())
        .border_style(if focused { ACCENT } else { RULE });
    let list = border.inner(area);
    frame.render_widget(border, area);
    list
}

fn profile(agent: &Agent, width: u16, permissions: Option<Permissions>) -> Line<'static> {
    let mut spans = Vec::new();
    match permissions {
        Some(Permissions::Unrestricted) => spans.push(if width < 40 {
            "YOLO ".fg(WARN).bold()
        } else {
            "YOLO    ".fg(WARN).bold()
        }),
        Some(Permissions::Native) if width >= 40 => spans.push("Native  ".fg(QUIET)),
        Some(Permissions::Native) | None => {}
    }
    let name = agent.name.to_string();
    let backend = match agent.backend {
        Backend::Agy if width < 64 => "agy",
        other => client(other),
    };
    if width >= 74 {
        spans.extend([
            format!("{name:<19} ").bold(),
            format!("{backend:<14}").fg(QUIET),
        ]);
    } else {
        spans.push(format!("{name} ").bold());
        if width >= 40 {
            spans.push(format!("{backend} ").fg(QUIET));
        }
    }
    spans.push(Span::raw(plain(&agent.model)));
    let mut row = Line::from(spans);
    if let Some(effort) = &agent.effort {
        let sep = if width >= 64 { "  ·  " } else { " " };
        let level = format!("{sep}{}", plain(effort)).fg(QUIET);
        if row.width() + level.width() <= usize::from(width) {
            row.push_span(level);
        }
    }
    row
}
