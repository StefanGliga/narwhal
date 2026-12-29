//! The operator can return to a partially answered batch. Drafts belong to
//! question IDs, independent of the active chat and of native approvals.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEventKind};
use impartial_narwhal::{
    question::{PendingQuestion, Question, QuestionId, Reply},
    session::Session,
};
use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Max, Min},
        Layout, Rect,
    },
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Block, BorderType, Clear, Paragraph, Wrap},
};
use ratatui_textarea::TextArea;

use super::{
    ACCENT, Panel, QUIET, RULE, SELECTED, Step, Ui, View, WARN,
    controls::{Menu, click, toolbar},
    edit, editor, plain, without_controls,
};

#[derive(Default)]
pub(super) struct Questions {
    pub(super) banner: Rect,
    inbox: Menu,
    rows: Vec<QuestionId>,
    drafts: BTreeMap<QuestionId, Form>,
}

impl Ui {
    pub(super) fn show_inbox(&mut self, session: &Session) -> Result<()> {
        ensure!(!session.questions().is_empty(), "No pending questions");
        self.questions.rows = session.questions().keys().copied().collect();
        self.questions.inbox = Menu::default();
        self.overlay(Panel::Inbox);
        Ok(())
    }

    fn show_question(&mut self, question: &PendingQuestion) {
        self.questions
            .drafts
            .entry(question.id)
            .or_insert_with(|| Form::new(question));
        self.overlay(Panel::Question(question.id));
    }

    pub(super) fn prepare_questions(&mut self, session: &Session) {
        let pending = session.questions();
        self.questions
            .drafts
            .retain(|id, _| pending.contains_key(id));
        let closed = match self.panel {
            Some(Panel::Question(id)) => !pending.contains_key(&id),
            Some(Panel::Inbox) => pending.is_empty(),
            _ => false,
        };
        if closed {
            self.panel = None;
            self.info = Some("Question closed".into());
        }
        // Never replace a form or approval the operator is already editing.
        // A draft also marks a blocking question the operator explicitly hid.
        if matches!(
            self.panel,
            None | Some(Panel::Guide | Panel::Models(_) | Panel::Status | Panel::Inbox)
        ) && let Some(question) = pending
            .values()
            .find(|q| q.blocking() && !self.questions.drafts.contains_key(&q.id))
        {
            self.show_question(question);
        }
    }

    pub(super) fn question_event(&mut self, session: &mut Session, event: Event) -> Result<()> {
        if matches!(event, Event::Key(key) if matches!(key.code, KeyCode::Esc | KeyCode::F(1))) {
            self.panel = None;
            return Ok(());
        }
        if matches!(event, Event::Key(key) if key.code == KeyCode::F(5)) {
            if matches!(self.panel, Some(Panel::Inbox)) {
                self.panel = None;
            } else {
                self.show_inbox(session)?;
            }
            return Ok(());
        }
        let id = match self.panel {
            Some(Panel::Inbox) => {
                let inbox = &mut self.questions.inbox;
                let activate = matches!(event, Event::Key(key) if key.code == KeyCode::Enter)
                    || (inbox.navigate(&event, self.questions.rows.len())
                        && click(&event, inbox.area));
                if activate && let Some(index) = self.questions.rows.get(inbox.selected) {
                    let question = session.questions().get(index).context("Question closed")?;
                    self.show_question(question);
                }
                return Ok(());
            }
            Some(Panel::Question(id)) => id,
            _ => return Ok(()),
        };
        let inquiry = session.questions().get(&id).context("Question closed")?;
        if matches!(event, Event::Key(k) if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL))
        {
            session.interrupt(&inquiry.agent.clone())?;
            self.panel = None;
            return Ok(());
        }
        let form = self
            .questions
            .drafts
            .get_mut(&id)
            .context("Question closed")?;
        let Some(reply) = form.event(&event, inquiry)? else {
            return Ok(());
        };
        let chat = session.answer_question(id, reply)?;
        self.questions.drafts.remove(&id);
        self.panel = None;
        if self.current == View::Chat(chat) {
            self.timeline.changed();
        }
        self.info = Some(format!("Replied to question #{id}"));
        Ok(())
    }
}

impl Questions {
    pub(super) fn draw_inbox(&mut self, frame: &mut Frame, bounds: Rect, session: &Session) {
        let pending = session.questions();
        let current = self.rows.get(self.inbox.selected).copied();
        self.rows = pending.keys().copied().collect();
        if let Some(id) = current
            && let Ok(index) = self.rows.binary_search(&id)
        {
            self.inbox.selected = index;
        }
        let title = format!("Questions  ·  {}", self.rows.len());
        let inner = dialog(frame, bounds, &title, self.rows.len().max(3) + 3);
        let [list, help] = Layout::vertical([Min(1), Length(1)]).areas(inner);
        self.inbox.draw(frame, list, self.rows.len(), true, |i| {
            let q = &pending[&self.rows[i]];
            let mode = if q.blocking() {
                "Waiting".fg(WARN)
            } else {
                "Async".fg(ACCENT)
            };
            let text = &q.batch.questions()[0].question;
            Line::from(vec![
                format!("{}  ", q.agent).bold(),
                mode,
                format!("  #{}  ", q.id).fg(QUIET),
                plain(text.lines().next().unwrap_or_default()).into(),
            ])
        });
        frame.render_widget(Line::from(" ↑↓ choose  Enter open  Esc").fg(QUIET), help);
    }

    pub(super) fn draw_form(&mut self, frame: &mut Frame, bounds: Rect, inquiry: &PendingQuestion) {
        let form = self
            .drafts
            .get_mut(&inquiry.id)
            .expect("open question has a draft");
        form.draw(frame, bounds, inquiry);
    }

    pub(super) fn paste(&mut self, id: QuestionId, text: &str) {
        if let Some(form) = self.drafts.get_mut(&id) {
            let field = &mut form.fields[form.current];
            field.pick = Pick::Custom;
            field.input.insert_str(without_controls(
                &text.replace("\r\n", "\n").replace('\r', "\n"),
            ));
        }
    }
}

fn dialog(frame: &mut Frame, bounds: Rect, title: &str, height: usize) -> Rect {
    let rect = bounds.centered(Max(92), Max(u16::try_from(height).unwrap_or(u16::MAX)));
    let border = Block::bordered()
        .border_style(ACCENT)
        .border_type(BorderType::Rounded)
        .title(format!(" {title} ").bold());
    let inner = border.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(border, rect);
    inner
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pick {
    Option(usize),
    Custom,
}

struct Field {
    pick: Pick,
    input: TextArea<'static>,
}

impl Field {
    fn answer(&self, question: &Question) -> String {
        match self.pick {
            Pick::Option(index) => question.options[index].clone(),
            Pick::Custom => self.input.lines().join("\n"),
        }
    }

    fn move_selection(&mut self, options: usize, down: bool) {
        self.pick = match (self.pick, down) {
            (Pick::Option(i), false) => Pick::Option(i.saturating_sub(1)),
            (Pick::Option(i), true) if i + 1 < options => Pick::Option(i + 1),
            (Pick::Custom, false) if options > 0 => Pick::Option(options - 1),
            _ => Pick::Custom,
        };
    }
}

#[derive(Clone, Copy)]
enum Action {
    Pick(Pick),
    Advance,
    Previous,
    Decline,
}

struct Form {
    fields: Vec<Field>,
    current: usize,
    scroll: usize,
    viewport: u16,
    reveal: bool,
    targets: Vec<(Rect, Action)>,
}

impl Form {
    fn new(inquiry: &PendingQuestion) -> Self {
        let fields = inquiry
            .batch
            .questions()
            .iter()
            .map(|q| {
                let mut input = editor();
                let pick = if q.options.is_empty() {
                    input.set_placeholder_text("Type your answer");
                    Pick::Custom
                } else {
                    input.set_placeholder_text("Type your own answer");
                    Pick::Option(0)
                };
                Field { pick, input }
            })
            .collect();
        Self {
            fields,
            current: 0,
            scroll: 0,
            viewport: 0,
            reveal: false,
            targets: Vec::new(),
        }
    }

    fn event(&mut self, event: &Event, inquiry: &PendingQuestion) -> Result<Option<Reply>> {
        let questions = inquiry.batch.questions();
        let question = &questions[self.current];
        let field = &mut self.fields[self.current];
        let page = self.viewport.saturating_sub(1).max(1);
        let wheel = usize::from(Step::Wheel.rows(page));
        let action = match event {
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => {
                    self.scroll = self.scroll.saturating_sub(wheel);
                    return Ok(None);
                }
                MouseEventKind::ScrollDown => {
                    self.scroll = self.scroll.saturating_add(wheel);
                    return Ok(None);
                }
                _ => self
                    .targets
                    .iter()
                    .find(|(area, _)| click(event, *area))
                    .map(|(_, a)| *a),
            },
            Event::Key(key) => match key.code {
                KeyCode::Enter if key.modifiers.is_empty() => Some(Action::Advance),
                KeyCode::BackTab => Some(Action::Previous),
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Some(Action::Decline)
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(usize::from(page));
                    None
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(usize::from(page));
                    None
                }
                KeyCode::Up | KeyCode::Down
                    if field.pick != Pick::Custom || field.input.is_empty() =>
                {
                    field.move_selection(question.options.len(), key.code == KeyCode::Down);
                    self.reveal = true;
                    None
                }
                KeyCode::Tab if field.pick == Pick::Custom && !question.options.is_empty() => {
                    self.reveal = true;
                    Some(Action::Pick(Pick::Option(0)))
                }
                KeyCode::Tab => Some(Action::Pick(Pick::Custom)),
                _ => {
                    if matches!(key.code, KeyCode::Char(_) | KeyCode::Enter)
                        && !key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        field.pick = Pick::Custom;
                    }
                    if field.pick == Pick::Custom {
                        edit(&mut field.input, *key);
                    }
                    None
                }
            },
            _ => None,
        };
        match action {
            Some(Action::Pick(pick)) => field.pick = pick,
            Some(Action::Previous) => self.go(self.current.saturating_sub(1)),
            Some(Action::Advance) => {
                // Never accept a preselected answer below a long prompt
                // before the user has had a chance to see it.
                if matches!(field.pick, Pick::Option(_))
                    && !self
                        .targets
                        .iter()
                        .any(|(_, action)| matches!(action, Action::Pick(p) if *p == field.pick))
                {
                    self.reveal = true;
                    anyhow::bail!("Check choice, then Enter")
                }
                ensure!(
                    !field.answer(question).trim().is_empty(),
                    "Type an answer or choose an option"
                );
                if self.current + 1 < self.fields.len() {
                    self.go(self.current + 1);
                } else {
                    return Ok(Some(Reply::Submit(
                        self.fields
                            .iter()
                            .zip(questions)
                            .map(|(field, q)| field.answer(q))
                            .collect(),
                    )));
                }
            }
            Some(Action::Decline) => return Ok(Some(Reply::Decline)),
            None => {}
        }
        Ok(None)
    }

    fn go(&mut self, index: usize) {
        self.current = index;
        self.scroll = 0;
        self.reveal = false;
        self.targets.clear();
    }

    fn draw(&mut self, frame: &mut Frame, bounds: Rect, inquiry: &PendingQuestion) {
        let q = &inquiry.batch.questions()[self.current];
        let total = self.fields.len();
        let field = &mut self.fields[self.current];
        let mode = if inquiry.blocking() {
            "Waiting"
        } else {
            "Async"
        };
        let step = self.current + 1;
        let title = if bounds.width < 46 {
            format!("{step}/{total}  {}  {mode}", inquiry.agent)
        } else {
            format!(
                "{}  ·  {step}/{total}  ·  {mode}  ·  #{}",
                inquiry.agent, inquiry.id
            )
        };
        let width = bounds.width.min(92).saturating_sub(2);
        let prompt = Paragraph::new(plain(&q.question))
            .bold()
            .wrap(Wrap { trim: false });
        let mut parts = vec![(None, prompt)];
        for (i, choice) in q.options.iter().enumerate() {
            let selected = field.pick == Pick::Option(i);
            let dot = if selected { "●" } else { "○" };
            let mut line =
                Paragraph::new(format!(" {dot}  {}", plain(choice))).wrap(Wrap { trim: false });
            if selected {
                line = line.bg(SELECTED).fg(Color::White).bold();
            }
            parts.push((Some(i), line));
        }
        let mut height = 0;
        let parts = parts
            .into_iter()
            .map(|(choice, part)| {
                let top = height;
                height += part.line_count(width);
                (choice, part, top..height)
            })
            .collect::<Vec<_>>();
        let edit_height = if bounds.height >= 12 { 3 } else { 1 };
        let help_height = u16::from(bounds.height >= 9);
        let inner = dialog(
            frame,
            bounds,
            &title,
            height + 3 + usize::from(edit_height + help_height),
        );
        let [body, write, help, controls] =
            Layout::vertical([Min(1), Length(edit_height), Length(help_height), Length(1)])
                .areas(inner);
        self.targets.clear();
        self.viewport = body.height;
        let viewport = usize::from(body.height);
        if self.reveal {
            if let Pick::Option(selected) = field.pick {
                let range = &parts[1 + selected].2;
                self.scroll = self
                    .scroll
                    .max(range.end.saturating_sub(viewport))
                    .min(range.start);
            }
            self.reveal = false;
        }
        self.scroll = self.scroll.min(height.saturating_sub(viewport));
        for (choice, paragraph, range) in parts {
            let start = range.start.max(self.scroll);
            let end = range.end.min(self.scroll + viewport);
            if start >= end {
                continue;
            }
            let visible = Rect::new(
                body.x,
                body.y + (start - self.scroll) as u16,
                width,
                (end - start) as u16,
            );
            let skip = u16::try_from(start - range.start).unwrap_or(u16::MAX);
            frame.render_widget(paragraph.scroll((skip, 0)), visible);
            if let Some(i) = choice {
                self.targets.push((visible, Action::Pick(Pick::Option(i))));
            }
        }

        self.targets.push((write, Action::Pick(Pick::Custom)));
        let writing = field.pick == Pick::Custom;
        let [marker, input] = Layout::horizontal([Length(3), Min(1)]).areas(write);
        frame.render_widget(
            if writing {
                " ▸ ".fg(ACCENT)
            } else {
                " ○ ".fg(RULE)
            },
            marker,
        );
        field.input.set_cursor_style(if writing {
            Style::default().bg(ACCENT).fg(Color::Black)
        } else {
            Style::default()
        });
        frame.render_widget(&field.input, input);

        let hint = if height > viewport && help.width < 54 {
            " PgUp/PgDn scroll  ↑↓ choose"
        } else if height > viewport {
            " PgUp/PgDn scroll   ↑↓ choose   Tab write   Esc later"
        } else if q.options.is_empty() {
            " Ctrl+J newline   Esc later"
        } else {
            " ↑↓ choose  Tab write  Esc"
        };
        frame.render_widget(Line::from(hint).fg(QUIET), help);
        let advance = if self.current + 1 == total {
            " Enter Send "
        } else {
            " Enter Next "
        };
        let previous = (self.current > 0 && controls.width >= 44).then_some((
            Action::Previous,
            " ⇧Tab Back ",
            QUIET,
        ));
        toolbar(
            frame,
            controls,
            &mut self.targets,
            [
                Some((Action::Advance, advance, ACCENT)),
                previous,
                Some((Action::Decline, " Ctrl+N Decline ", WARN)),
            ]
            .into_iter()
            .flatten(),
        );
    }
}
