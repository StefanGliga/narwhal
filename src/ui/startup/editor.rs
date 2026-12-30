use anyhow::{Context, Result, ensure};
use impartial_narwhal::{
    chat::Handle,
    config::{Agent, Permissions},
};
use ratatui::style::Style;
use ratatui_textarea::TextArea;

use super::{models::ModelSelection, roster::Roster, *};

#[derive(Clone, Copy)]
pub(super) enum Edit<'a> {
    New(&'a Backend),
    Existing(&'a Agent),
}

pub(super) enum EditResult {
    Quit,
    Cancel,
    Save(Agent),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Harness,
    Model,
    Effort,
}

const FIELDS: [Field; 4] = [Field::Name, Field::Harness, Field::Model, Field::Effort];

#[derive(Clone, Copy)]
enum Action {
    Focus(Field),
    ChangeHarness { backwards: bool },
    Browse,
    Save,
    Cancel,
}

struct Form {
    suggested: Handle,
    name: TextArea<'static>,
    backend: Backend,
    model: TextArea<'static>,
    effort: TextArea<'static>,
    focus: Field,
    buttons: Vec<(Rect, Action)>,
    error: Option<String>,
}

impl Terminal {
    pub(super) async fn edit_agent(
        &mut self,
        cwd: &Path,
        roster: &Roster<'_>,
        edit: Edit<'_>,
    ) -> Result<EditResult> {
        let mut form = Form::new(roster, edit)?;
        let mut action = match edit {
            Edit::New(_) => Some(Action::Browse),
            Edit::Existing(_) => None,
        };
        loop {
            match action {
                Some(Action::Cancel) => return Ok(EditResult::Cancel),
                Some(Action::Save) => match form.agent(roster, edit) {
                    Ok(agent) => return Ok(EditResult::Save(agent)),
                    Err(error) => form.error = Some(error.to_string()),
                },
                Some(Action::Browse) => {
                    let current = form.model.lines()[0].trim();
                    let effort = form.effort.lines()[0].trim();
                    match self
                        .choose_model(cwd, &form.backend, roster.policy, current, effort)
                        .await?
                    {
                        ModelSelection::Quit => return Ok(EditResult::Quit),
                        ModelSelection::Manual(error) => {
                            form.focus = Field::Model;
                            form.error = error;
                        }
                        ModelSelection::Selected { id, effort } => {
                            form.model = field(&id);
                            form.effort = field(effort.as_deref().unwrap_or_default());
                            form.focus = Field::Name;
                        }
                    }
                }
                Some(Action::ChangeHarness { backwards }) => {
                    form.focus = Field::Harness;
                    let mut clients = roster.policy.backends().collect::<Vec<_>>();
                    if backwards {
                        clients.reverse();
                    }
                    let index = clients
                        .iter()
                        .position(|b| **b == form.backend)
                        .context("unknown harness")?;
                    form.backend = clients[(index + 1) % clients.len()].clone();
                    form.model = field("");
                    form.effort = field("");
                }
                Some(Action::Focus(focus)) => form.focus = focus,
                None => {}
            }
            self.screen
                .draw(|frame| form.draw(frame, cwd, roster, edit))?;
            let Some(event) = self.startup_event().await? else {
                return Ok(EditResult::Quit);
            };
            action = form.event(&event);
        }
    }
}

fn field(text: &str) -> TextArea<'static> {
    let mut input = TextArea::from([text]);
    input.set_cursor_line_style(Style::default());
    input.set_placeholder_style(Style::default().fg(QUIET));
    input.select_all();
    input
}

impl Form {
    fn new(roster: &Roster<'_>, edit: Edit<'_>) -> Result<Self> {
        let (suggested, backend, model, effort) = match edit {
            Edit::New(backend) => {
                let base: Handle = format!("@{}", backend.id()).parse()?;
                (
                    base.available(|name| roster.taken(name)),
                    backend.clone(),
                    "",
                    "",
                )
            }
            Edit::Existing(a) => (
                a.name.clone(),
                a.backend.clone(),
                a.model.as_str(),
                a.effort.as_deref().unwrap_or_default(),
            ),
        };
        Ok(Self {
            name: field(&suggested.to_string()),
            suggested,
            backend,
            model: field(model),
            effort: field(effort),
            focus: Field::Name,
            buttons: Vec::new(),
            error: None,
        })
    }

    fn handle(&self) -> Result<Handle> {
        let text = self.name.lines()[0].trim();
        match text {
            "" => Ok(self.suggested.clone()),
            s if s.starts_with('@') => s.parse(),
            _ => format!("@{text}").parse(),
        }
    }

    fn agent(&self, roster: &Roster<'_>, edit: Edit<'_>) -> Result<Agent> {
        let name = self.handle()?;
        let original = match edit {
            Edit::New(_) => None,
            Edit::Existing(agent) => Some(agent),
        };
        ensure!(
            original.is_some_and(|a| a.name == name) || !roster.taken(&name),
            "{name} is already in use"
        );
        let effort = self.effort.lines()[0].trim();
        let agent = Agent {
            name,
            backend: self.backend.clone(),
            model: self.model.lines()[0].trim().to_owned(),
            effort: (!effort.is_empty()).then(|| effort.to_owned()),
            instructions: original.map(|a| a.instructions.clone()).unwrap_or_default(),
        };
        agent.check()?;
        Ok(agent)
    }

    fn event(&mut self, event: &Event) -> Option<Action> {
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
            self.error = None;
            match key.code {
                KeyCode::Enter => return Some(Action::Save),
                KeyCode::F(2) => return Some(Action::Browse),
                KeyCode::Up | KeyCode::BackTab | KeyCode::Down | KeyCode::Tab => {
                    let delta = if matches!(key.code, KeyCode::Up | KeyCode::BackTab) {
                        FIELDS.len() - 1
                    } else {
                        1
                    };
                    return Some(Action::Focus(
                        FIELDS[(self.focus as usize + delta) % FIELDS.len()],
                    ));
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                    if self.focus == Field::Harness =>
                {
                    return Some(Action::ChangeHarness {
                        backwards: key.code == KeyCode::Left,
                    });
                }
                _ => {}
            }
        }
        let input = match self.focus {
            Field::Name => &mut self.name,
            Field::Harness => return None,
            Field::Model => &mut self.model,
            Field::Effort => &mut self.effort,
        };
        match event {
            Event::Key(key) if key.modifiers.contains(KeyModifiers::CONTROL) => match key.code {
                KeyCode::Char('u') => *input = field(""),
                KeyCode::Char('a') => input.select_all(),
                _ => {}
            },
            Event::Key(key) => {
                input.input(*key);
            }
            Event::Paste(text) => {
                input.insert_str(plain(text).lines().next().unwrap_or_default());
            }
            _ => {}
        }
        None
    }

    fn draw(&mut self, frame: &mut Frame, cwd: &Path, roster: &Roster<'_>, edit: Edit<'_>) {
        self.buttons.clear();
        let title = match edit {
            Edit::New(_) => "Add agent",
            Edit::Existing(_) => "Edit agent",
        };
        let Some(body) = page(frame, title, cwd, 14) else {
            return;
        };
        let spacing = if body.height >= 11 { 2 } else { 1 };
        let [fields, status, help, controls] =
            Layout::vertical([Length(4 * spacing), Length(1), Length(1), Length(1)]).areas(body);
        self.name.set_placeholder_text(self.suggested.to_string());
        self.model
            .set_placeholder_text("Type a model ID or press F2");
        self.effort.set_placeholder_text("Client default");
        for (field, row) in FIELDS
            .into_iter()
            .zip(fields.rows().step_by(usize::from(spacing)))
        {
            let focused = self.focus == field;
            let [label, value] = Layout::horizontal([Length(11), Min(1)]).areas(row);
            let title = match field {
                Field::Name => "Name",
                Field::Harness => "Harness",
                Field::Model => "Model",
                Field::Effort => "Effort",
            };
            let prefix = if focused { "▸ " } else { "  " };
            frame.render_widget(
                Line::from(format!("{prefix}{title}"))
                    .fg(if focused { ACCENT } else { QUIET })
                    .bold(),
                label,
            );
            if field == Field::Harness {
                self.buttons
                    .push((value, Action::ChangeHarness { backwards: false }));
            }
            self.buttons.push((row, Action::Focus(field)));
            let input = match field {
                Field::Name => &mut self.name,
                Field::Model => &mut self.model,
                Field::Effort => &mut self.effort,
                Field::Harness => {
                    frame.render_widget(
                        Line::from(format!("← {} →", self.backend.label())).fg(ACCENT),
                        value,
                    );
                    continue;
                }
            };
            let mut cursor = Style::default();
            let mut selection = Style::default();
            if focused {
                cursor = cursor.fg(Color::Black).bg(ACCENT);
                selection = selection.bg(SELECTED);
            }
            input.set_cursor_style(cursor);
            input.set_selection_style(selection);
            frame.render_widget(&*input, value);
        }
        if let Some(error) = &self.error {
            frame.render_widget(Line::from(plain(error)).fg(WARN), status);
        } else if let Ok(handle) = self.handle() {
            let access = match roster.policy.for_agent(&handle) {
                Permissions::Native => "native permissions".fg(QUIET),
                Permissions::Unrestricted => "YOLO · unrestricted".fg(WARN).bold(),
            };
            frame.render_widget(
                Line::from(vec![format!("  {handle}  ·  ").fg(QUIET), access]),
                status,
            );
        }
        let hint = if help.width >= 46 {
            "  ↑↓ fields   Ctrl+U clear   ←→ switch harness"
        } else if self.focus == Field::Harness {
            " ↑↓ fields   ←→ switch"
        } else {
            " ↑↓ fields   Ctrl+U clear"
        };
        frame.render_widget(Line::from(hint).fg(QUIET), help);
        toolbar(
            frame,
            controls,
            &mut self.buttons,
            [
                (Action::Save, " Enter Save ", ACCENT),
                (Action::Browse, " F2 Models ", QUIET),
                (Action::Cancel, " Esc ", QUIET),
            ],
        );
    }
}
