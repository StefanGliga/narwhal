//! Exercise the same inputs as the terminal. No native runtimes are launched.

use impartial_narwhal::store::Store;
use ratatui::{Terminal, backend::TestBackend};

use super::*;

fn historical_session() -> Result<(tempfile::TempDir, Session)> {
    let root = tempfile::tempdir()?;
    let config: impartial_narwhal::config::Config =
        toml::from_str(include_str!("../../tests/fixtures/pair.toml"))?;
    let mut store = Store::create(root.path(), root.path(), &config.human, config.profiles())?;
    let a: Handle = "@astra".parse()?;
    let n: Handle = "@neon".parse()?;
    let user = store.directory().human.clone();
    store.create_group(&user, "#group".parse()?, [a.clone()].into())?;
    let dm = Chat::direct(a.clone(), n.clone())?;
    store.post(&a, &dm, "internal findings", &[])?;
    for agent in config.profiles() {
        store.detach(&agent.name)?;
    }
    Ok((
        root,
        Session::open(store, std::env::current_exe()?, Default::default())?,
    ))
}

fn press(ui: &mut Ui, session: &mut Session, key: KeyCode) -> Result<()> {
    ui.key(session, KeyEvent::new(key, KeyModifiers::NONE))
}

fn screen(ui: &mut Ui, session: &Session, width: u16, height: u16) -> Result<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    terminal.draw(|frame| ui.draw(frame, session).unwrap())?;
    let buffer = terminal.backend().buffer();
    Ok(buffer
        .content()
        .chunks(usize::from(width))
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n"))
}

#[test]
fn a_draft_and_its_attachment_follow_the_chat_across_navigation() -> Result<()> {
    let (root, mut session) = historical_session()?;
    let mut ui = Ui::new(&session, false)?;
    let png = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIW2P4//8/AwAI/AL+KDvZAQAAAABJRU5ErkJggg==",
    )?;
    std::fs::write(root.path().join("test image.png"), &png)?;
    ui.paste("/image test image.png");
    press(&mut ui, &mut session, KeyCode::Enter)?;
    ui.paste("first line\r\n\tsecond line");
    press(&mut ui, &mut session, KeyCode::Tab)?;
    press(&mut ui, &mut session, KeyCode::Down)?;
    press(&mut ui, &mut session, KeyCode::Enter)?;
    ui.paste("group only");
    press(&mut ui, &mut session, KeyCode::Enter)?;
    press(&mut ui, &mut session, KeyCode::BackTab)?;
    press(&mut ui, &mut session, KeyCode::Up)?;
    press(&mut ui, &mut session, KeyCode::Tab)?;
    press(&mut ui, &mut session, KeyCode::Enter)?;
    let common = session.store().history(&Chat::common(), None, 10)?;
    assert_eq!(common.len(), 1);
    assert_eq!(common[0].message, "first line\n\tsecond line");
    assert_eq!(session.store().images(common[0].id)?[0].data, png);
    let group = session.store().history(&"#group".parse()?, None, 10)?;
    assert_eq!(group[0].message, "group only");
    assert!(group[0].images.is_empty());
    Ok(())
}

#[test]
fn observing_a_dm_does_not_grant_posting_rights() -> Result<()> {
    let (_root, mut session) = historical_session()?;
    let mut ui = Ui::new(&session, false)?;
    press(&mut ui, &mut session, KeyCode::BackTab)?;
    press(&mut ui, &mut session, KeyCode::Up)?;
    press(&mut ui, &mut session, KeyCode::Enter)?;
    for (width, height) in [(45, 14), (120, 25)] {
        let rendered = screen(&mut ui, &session, width, height)?;
        assert!(rendered.contains("internal findings"));
    }
    ui.paste("accidental submission");
    assert!(press(&mut ui, &mut session, KeyCode::Enter).is_err());
    let history = session
        .store()
        .history(&"@astra+@neon".parse()?, None, 10)?;
    assert_eq!(history.len(), 1);
    assert!(
        session
            .store()
            .history(&Chat::common(), None, 1)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn arrows_scroll_with_an_empty_composer_and_edit_a_multiline_draft() -> Result<()> {
    let (_root, mut session) = historical_session()?;
    let mut ui = Ui::new(&session, false)?;
    let message = format!("beginning {} end-marker", "wrapped text ".repeat(45));
    session.post(&Chat::common(), &message, &[])?;
    let tail = screen(&mut ui, &session, 52, 17)?;
    assert!(tail.contains("end-marker") && !tail.contains("beginning"));
    for _ in 0..20 {
        press(&mut ui, &mut session, KeyCode::Up)?;
    }
    assert!(screen(&mut ui, &session, 52, 17)?.contains("beginning"));
    for _ in 0..20 {
        press(&mut ui, &mut session, KeyCode::Down)?;
    }
    assert!(screen(&mut ui, &session, 52, 17)?.contains("end-marker"));

    ui.paste("one\ntwo");
    press(&mut ui, &mut session, KeyCode::Up)?;
    ui.paste("!");
    press(&mut ui, &mut session, KeyCode::Down)?;
    ui.paste("?");
    press(&mut ui, &mut session, KeyCode::Enter)?;
    let posted = session.store().history(&Chat::common(), None, 1)?;
    assert_eq!(posted[0].message, "one!\ntwo?");
    Ok(())
}

#[test]
fn scrollback_reaches_archived_messages_and_can_follow_the_tail_again() -> Result<()> {
    let (_root, mut session) = historical_session()?;
    for n in 0..96 {
        session.post(&Chat::common(), &format!("letter {n:03}"), &[])?;
    }
    let mut ui = Ui::new(&session, false)?;
    let mut visible = screen(&mut ui, &session, 80, 26)?;
    assert!(visible.contains("letter 095"));
    for _ in 0..40 {
        press(&mut ui, &mut session, KeyCode::PageUp)?;
        visible = screen(&mut ui, &session, 80, 26)?;
        if visible.contains("letter 000") {
            break;
        }
    }
    assert!(visible.contains("letter 000"));
    ui.key(
        &mut session,
        KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
    )?;
    assert!(screen(&mut ui, &session, 80, 26)?.contains("letter 095"));
    Ok(())
}

#[test]
fn reading_history_stays_anchored_when_new_posts_arrive() -> Result<()> {
    let (_root, mut session) = historical_session()?;
    let mut ui = Ui::new(&session, false)?;
    let chat = Chat::common();
    for n in 0..80 {
        session.post(&chat, &format!("dispatch {n:03}"), &[])?;
    }
    screen(&mut ui, &session, 89, 24)?;
    press(&mut ui, &mut session, KeyCode::PageUp)?;
    let visible = |ui: &mut Ui, session: &Session| -> Result<Vec<_>> {
        Ok(screen(ui, session, 89, 24)?
            .lines()
            .filter_map(|row| {
                row.split_once("dispatch ")
                    .map(|(_, n)| n.trim().to_owned())
            })
            .collect())
    };
    let before = visible(&mut ui, &session)?;
    assert!(!before.is_empty());
    for n in 80..100 {
        let id = session.post(&chat, &format!("dispatch {n:03}"), &[])?;
        ui.update(&session, Update::Posted(chat.clone(), id))?;
    }
    assert_eq!(before, visible(&mut ui, &session)?);
    ui.key(
        &mut session,
        KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
    )?;
    assert!(screen(&mut ui, &session, 89, 24)?.contains("dispatch 099"));
    Ok(())
}
