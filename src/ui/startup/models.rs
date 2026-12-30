use anyhow::Result;
use impartial_narwhal::runtime::{Model, available_models};
use ratatui::widgets::{Block, BorderType};

use super::*;

pub(super) enum ModelSelection {
    Quit,
    Manual(Option<String>),
    Selected { id: String, effort: Option<String> },
}

#[derive(Clone, Copy)]
enum Action {
    Previous,
    Next,
    Select,
    Back,
}

struct Browser {
    menu: Menu,
    models: Vec<Model>,
    effort: Option<String>,
    buttons: Vec<(Rect, Action)>,
}

impl Terminal {
    pub(super) async fn choose_model(
        &mut self,
        cwd: &Path,
        backend: &Backend,
        policy: &impartial_narwhal::config::Policy,
        current: &str,
        effort: &str,
    ) -> Result<ModelSelection> {
        let title = format!("{} models", backend.label());
        let query = available_models(backend, policy, cwd);
        tokio::pin!(query);
        let models = loop {
            self.screen.draw(|frame| {
                if let Some(area) = page(frame, &title, cwd, 22) {
                    frame.render_widget(
                        Paragraph::new("Loading models…   Esc to enter a model ID manually")
                            .fg(QUIET)
                            .wrap(Wrap { trim: true }),
                        area,
                    );
                }
            })?;
            tokio::select! {
                result = &mut query => match result {
                    Ok(models) => break models,
                    Err(error) => return Ok(ModelSelection::Manual(Some(format!(
                        "Type the model ID manually. {error:#}"
                    )))),
                },
                event = self.startup_event() => match event? {
                    None => return Ok(ModelSelection::Quit),
                    Some(Event::Key(key)) if key.code == KeyCode::Esc => return Ok(ModelSelection::Manual(None)),
                    _ => {}
                }
            }
        };
        let mut browser = Browser::new(models, current, effort);
        loop {
            self.screen.draw(|frame| browser.draw(frame, cwd, &title))?;
            let Some(event) = self.startup_event().await? else {
                return Ok(ModelSelection::Quit);
            };
            match browser.event(&event) {
                Some(Action::Select) => {
                    return Ok(ModelSelection::Selected {
                        id: browser.models[browser.menu.selected].id.clone(),
                        effort: browser.effort,
                    });
                }
                Some(Action::Back) => return Ok(ModelSelection::Manual(None)),
                Some(Action::Previous) => browser.step(false),
                Some(Action::Next) => browser.step(true),
                None => {}
            }
        }
    }
}

impl Browser {
    fn new(models: Vec<Model>, current: &str, effort: &str) -> Self {
        let selected = models
            .iter()
            .position(|m| m.id == current)
            .unwrap_or_default();
        let effort = models[selected]
            .efforts
            .iter()
            .find(|e| *e == effort)
            .cloned();
        Self {
            menu: Menu {
                selected,
                ..Menu::default()
            },
            models,
            effort,
            buttons: Vec::new(),
        }
    }

    fn step(&mut self, forward: bool) {
        let levels = &self.models[self.menu.selected].efforts;
        let index = levels
            .iter()
            .position(|e| Some(e) == self.effort.as_ref())
            .unwrap_or(levels.len());
        let step = if forward { 1 } else { levels.len() };
        self.effort = levels.get((index + step) % (levels.len() + 1)).cloned();
    }

    fn event(&mut self, event: &Event) -> Option<Action> {
        if matches!(event, Event::Key(key) if key.code == KeyCode::Esc) {
            return Some(Action::Back);
        }
        if self.buttons.is_empty() {
            return None;
        }
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Enter => return Some(Action::Select),
                KeyCode::Left => return Some(Action::Previous),
                KeyCode::Right => return Some(Action::Next),
                _ => {}
            }
        }
        if let Some((_, action)) = self.buttons.iter().find(|(area, _)| click(event, *area)) {
            return Some(*action);
        }
        let previous = self.menu.selected;
        self.menu.navigate(event, self.models.len());
        if self.menu.selected != previous {
            self.effort = None;
        }
        None
    }

    fn draw(&mut self, frame: &mut Frame, cwd: &Path, title: &str) {
        self.buttons.clear();
        let Some(body) = page(frame, title, cwd, 22) else {
            return;
        };
        let [list, detail, footer] = Layout::vertical([Min(1), Length(1), Length(1)]).areas(body);
        let border = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(QUIET)
            .title(" ↑↓ Choose model ");
        let inner = border.inner(list);
        frame.render_widget(border, list);
        self.menu.draw(frame, inner, self.models.len(), true, |i| {
            let model = &self.models[i];
            Line::from(vec![
                plain(&model.id).into(),
                format!("   {}", plain(&model.efforts.join("  "))).fg(QUIET),
            ])
        });
        let row = toolbar(
            frame,
            detail,
            &mut self.buttons,
            [
                (Action::Previous, " ← ", QUIET),
                (Action::Next, " → ", QUIET),
            ],
        );
        let level = self.effort.as_deref().unwrap_or("client default");
        frame.render_widget(
            Line::from(format!("Effort  {}", plain(level))).fg(ACCENT),
            row,
        );
        toolbar(
            frame,
            footer,
            &mut self.buttons,
            [
                (Action::Select, " Enter Select ", ACCENT),
                (Action::Back, " Esc Manual ", QUIET),
            ],
        );
    }
}
