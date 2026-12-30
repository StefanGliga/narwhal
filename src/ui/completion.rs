use crossterm::event::{Event, KeyCode, KeyEvent};
use impartial_narwhal::{chat::Handle, session::Session};
use ratatui::{Frame, layout::Rect, style::Stylize, text::Line};

use super::{Draft, QUIET, commands::COMMANDS, controls::Menu};

pub(super) struct Suggestion {
    suffix: String,
    usage: String,
    help: &'static str,
}

impl Draft {
    pub(super) fn suggestions(&self, session: &Session) -> Vec<Suggestion> {
        let [line] = self.area.lines() else {
            return vec![];
        };
        if self.menu.is_none()
            || !line.starts_with('/')
            || line.starts_with("//")
            || self.area.cursor() != (0, line.chars().count())
        {
            return vec![];
        }
        let (before, prefix) = line.rsplit_once(char::is_whitespace).unwrap_or(("", line));
        let mut results = vec![];
        let mut suggest = |token: &str, usage: &str, help, space| {
            if let Some(rest) = token.strip_prefix(prefix)
                && (!rest.is_empty() || space)
            {
                results.push(Suggestion {
                    suffix: if space {
                        format!("{rest} ")
                    } else {
                        rest.to_owned()
                    },
                    usage: usage.to_owned(),
                    help,
                });
            }
        };
        let directory = session.store().directory();
        let args = before.split_whitespace().collect::<Vec<_>>();
        match args.as_slice() {
            [] => {
                for &(usage, help) in COMMANDS {
                    let verb = usage.split_whitespace().next().unwrap();
                    suggest(verb, usage, help, verb != usage);
                }
            }
            ["/add", _] => {
                for backend in session.policy().backends() {
                    suggest(backend.id(), backend.id(), "Harness", true);
                }
            }
            ["/attach"] => {
                for agent in &directory.detached {
                    let name = agent.to_string();
                    suggest(&name, &name, "Reattach agent", false);
                }
            }
            ["/model", name] => {
                if let Ok(handle) = name.parse::<Handle>()
                    && let Some(agent) = session.agents().get(&handle)
                {
                    for row in &agent.models {
                        // Codex lists effort choices after the model ID.
                        if let Some(model) = row.split_whitespace().next() {
                            suggest(model, row, "", false);
                        }
                    }
                }
            }
            ["/open"] => {
                for name in std::iter::once("#common".to_owned())
                    .chain(directory.groups.keys().map(ToString::to_string))
                    .chain(directory.agents.keys().map(ToString::to_string))
                {
                    suggest(&name, &name, "Open chat", false);
                }
            }
            ["/inspect"] => {
                for name in directory
                    .delegations
                    .keys()
                    .filter(|n| !directory.attached(n))
                {
                    let name = name.to_string();
                    suggest(&name, &name, "Archived worker", false);
                }
                for name in directory.agents.keys() {
                    let name = name.to_string();
                    suggest(&name, &name, "Activity", false);
                }
            }
            ["/group", _, ..]
            | ["/stop" | "/models" | "/model" | "/detach" | "/restart" | "/fresh" | "/retry"] => {
                for agent in directory.agents.values() {
                    let name = agent.name.to_string();
                    if !args.contains(&name.as_str()) {
                        suggest(
                            &name,
                            &name,
                            "Agent",
                            matches!(args[0], "/model" | "/retry"),
                        );
                    }
                }
            }
            _ => {}
        }
        results
    }

    pub(super) fn complete(&mut self, session: &Session, key: KeyEvent) -> bool {
        if !key.modifiers.is_empty()
            || !matches!(
                key.code,
                KeyCode::Tab | KeyCode::Up | KeyCode::Down | KeyCode::Esc
            )
        {
            self.menu = Some(Menu::default());
            return false;
        }
        let options = self.suggestions(session);
        let Some(menu) = self.menu.as_mut().filter(|_| !options.is_empty()) else {
            return false;
        };
        match key.code {
            KeyCode::Tab => {
                let index = menu.selected.min(options.len() - 1);
                self.area.insert_str(&options[index].suffix);
                self.menu = Some(Menu::default());
            }
            KeyCode::Esc => self.menu = None,
            _ => return menu.navigate(&Event::Key(key), options.len()),
        }
        true
    }

    pub(super) fn draw_suggestions(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        options: &[Suggestion],
    ) {
        if let Some(menu) = &mut self.menu {
            menu.draw(frame, area, options.len(), true, |i| {
                let option = &options[i];
                Line::from(vec![
                    super::plain(&option.usage).bold(),
                    "  ".into(),
                    option.help.fg(QUIET),
                ])
            });
        }
    }
}
