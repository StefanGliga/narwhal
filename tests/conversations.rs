use std::collections::BTreeSet;

use anyhow::Result;
use impartial_narwhal::{
    chat::{Chat, Handle, Outcome},
    config::Config,
    store::{Catalog, Image, Store},
};

fn setup() -> Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir()?;
    let mut config: Config = toml::from_str(include_str!("../config.example.toml"))?;
    let mut third = config.agents[0].clone();
    third.name = "@third".parse()?;
    config.agents.push(third);
    let store = Store::create(dir.path(), dir.path(), config)?;
    Ok((dir, store))
}

fn handle(s: &str) -> Handle {
    s.parse().unwrap()
}

#[test]
fn repeated_long_names_stay_distinct_and_round_trip_as_handles() -> Result<()> {
    let template = handle(&format!("@{}", "a".repeat(32)));
    let mut roster = BTreeSet::from([template.clone()]);
    // Cross the boundary to two-digit suffixes with no room left in the name.
    for _ in 0..10 {
        let copy = template.available(|h| roster.contains(h));
        assert_eq!(copy.to_string().parse::<Handle>()?, copy);
        assert!(roster.insert(copy));
    }
    Ok(())
}

#[test]
fn delivery_follows_subscriptions_and_never_echoes_to_the_sender() -> Result<()> {
    let (_dir, mut store) = setup()?;
    let astra = handle("@astra");
    let neon = handle("@neon");
    let third = handle("@third");
    let user = handle("@user");
    let common = Chat::common();
    store.post(&user, &common, "work", &[])?;
    store.post(&astra, &common, "progress", &[])?;
    store.create_group(&neon, "#dev".parse()?, BTreeSet::from([astra.clone()]))?;
    let dev = store.directory().address(&astra, "#dev")?;
    store.post(&astra, &dev, "question", &[])?;
    let dm = store.directory().address(&neon, "@astra")?;
    store.post(&neon, &dm, "answer", &[])?;
    assert!(store.directory().address(&third, "#dev").is_err());
    assert!(store.directory().address(&third, "@astra+@neon").is_err());
    assert!(store.post(&user, &dm, "intrude", &[]).is_err());
    assert!(store.post(&third, &dev, "intrude", &[]).is_err());

    let inbox = |who| -> Result<Vec<_>> {
        Ok(store.pending(who)?.into_iter().map(|m| m.message).collect())
    };
    assert_eq!(inbox(&astra)?, ["work", "answer"]);
    assert_eq!(inbox(&neon)?, ["work", "progress", "question"]);
    assert_eq!(inbox(&third)?, ["work", "progress"]);
    Ok(())
}

#[test]
fn a_dm_is_one_ordered_history_from_either_side_even_after_resume() -> Result<()> {
    let (dir, mut store) = setup()?;
    let a = handle("@astra");
    let n = handle("@neon");
    let dm = store.directory().address(&a, "@Neon")?;
    let image = Image {
        name: "sample.png".into(),
        mime: "image/png".into(),
        data: vec![4, 5, 6],
    };
    let first = store.post(&a, &dm, "look", &[image])?.id;
    let second = store.post(&n, &dm, "seen", &[])?.id;
    let id = store.id;
    drop(store);
    let store = Catalog::read(dir.path(), dir.path())?.resume_last()?;
    assert_eq!(store.id, id);
    let from_neon = store.directory().address(&n, "@astra")?;
    let recent = store.history(&from_neon, None, 1)?;
    assert_eq!(recent[0].id, second);
    assert_eq!(recent[0].to, "@astra");
    let previous = store.history(&from_neon, Some(second), 20)?;
    assert_eq!(previous.len(), 1);
    assert_eq!(previous[0].id, first);
    assert_eq!(previous[0].from, a);
    assert_eq!(previous[0].to, "@neon");
    assert_eq!(store.images(first)?[0].data, [4, 5, 6]);
    Ok(())
}

#[test]
fn restarting_recovers_unsent_work_and_requires_consent_to_repeat_uncertain_work() -> Result<()> {
    let (dir, mut store) = setup()?;
    let a = handle("@astra");
    let first = store
        .post(&handle("@user"), &Chat::common(), "first", &[])?
        .id;
    store.dispatch(&a, first, "thread-1")?;
    store.finish(&a, first, &Outcome::Completed)?;
    let active = store
        .post(&handle("@user"), &Chat::common(), "act", &[])?
        .id;
    store.dispatch(&a, active, "thread-1")?;
    let queued = store
        .post(&handle("@user"), &Chat::common(), "wait", &[])?
        .id;
    assert!(
        Catalog::read(dir.path(), dir.path())?
            .resume_last()
            .is_err()
    );
    drop(store);

    let store = Catalog::read(dir.path(), dir.path())?.resume_last()?;
    assert_eq!(store.native(&a)?.id.as_deref(), Some("thread-1"));
    assert!(store.native(&a)?.introduced);
    assert_eq!(store.uncertain(&a)?, [active]);
    let pending = || -> Result<Vec<_>> { Ok(store.pending(&a)?.iter().map(|m| m.id).collect()) };
    assert_eq!(pending()?, [queued]);
    assert!(store.retry(&a, first).is_err());
    store.retry(&a, active)?;
    assert_eq!(pending()?, [active, queued]);
    Ok(())
}

#[test]
fn detached_agents_keep_their_identity_without_getting_new_work() -> Result<()> {
    let (dir, mut store) = setup()?;
    let a = handle("@astra");
    let n = handle("@neon");
    let old = store.directory().agents[&a].clone();
    let work = store.post(&n, &Chat::common(), "initial", &[])?.id;
    store.dispatch(&a, work, "thread-2")?;
    store.finish(&a, work, &Outcome::Completed)?;
    store.detach(&a)?;
    assert!(store.add_agent(old).is_err());
    store.post(&n, &Chat::common(), "before", &[])?;
    drop(store);

    let mut store = Catalog::read(dir.path(), dir.path())?.resume_last()?;
    store.attach(&a)?;
    assert_eq!(store.native(&a)?.id.as_deref(), Some("thread-2"));
    let after = store.post(&n, &Chat::common(), "after", &[])?.id;
    let inbox = store.pending(&a)?;
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].id, after);
    Ok(())
}

#[test]
fn permission_overrides_are_scoped_to_the_current_invocation() -> Result<()> {
    use impartial_narwhal::config::Permissions::{Native, Unrestricted};
    let mut config: Config = toml::from_str(include_str!("../config.example.toml"))?;
    let a = handle("@astra");
    let n = handle("@neon");
    assert_eq!(config.policy(None).for_agent(&a), Native);
    config.yolo = true;
    config.permissions.insert(n.clone(), Native);
    let configured = config.policy(None);
    assert_eq!(configured.for_agent(&a), Unrestricted);
    assert_eq!(configured.for_agent(&n), Native);
    assert_eq!(configured.for_agent(&handle("@new")), Unrestricted);
    assert_eq!(config.policy(Some(true)).for_agent(&n), Unrestricted);
    assert_eq!(config.policy(Some(false)).for_agent(&a), Native);
    Ok(())
}

#[test]
fn unreadable_sessions_do_not_hide_other_conversations() -> Result<()> {
    let (dir, mut store) = setup()?;
    let id = store.id;
    store.post(&handle("@user"), &Chat::common(), "preserved", &[])?;
    drop(store);
    let damaged = dir.path().join(uuid::Uuid::nil().simple().to_string());
    std::fs::create_dir(&damaged)?;
    std::fs::write(damaged.join("session.sqlite3"), b"incomplete")?;
    let list = Catalog::read(dir.path(), dir.path())?;
    assert_eq!(list.errors.len(), 1);
    assert_eq!(list.sessions.len(), 1);
    let resumed = list.resume(&id.simple().to_string())?;
    assert_eq!(
        resumed.history(&Chat::common(), None, 1)?[0].message,
        "preserved"
    );
    Ok(())
}
