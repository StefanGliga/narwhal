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
    let mut third = config.templates[0].clone();
    third.profile.name = "@third".parse()?;
    config.templates.push(third);
    let store = Store::create(dir.path(), dir.path(), &config.human, config.profiles())?;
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
fn a_delegated_task_is_private_and_keeps_its_scope_through_resume_and_reattachment() -> Result<()> {
    let (dir, mut store) = setup()?;
    let parent = handle("@astra");
    let config: Config = toml::from_str(include_str!("../config.example.toml"))?;
    let policy = config.policy(None);
    let template = handle("@neon");
    let human = store.directory().human.clone();
    store.post(&human, &Chat::common(), "previous reasoning", &[])?;
    let (worker, task) = store.spawn_agent(&parent, &policy, &template, None, "review the diff")?;
    drop(store);

    let mut store = Catalog::read(dir.path(), dir.path())?.resume_last()?;
    let assignment = &store.directory().delegations[&worker];
    assert_eq!(assignment.parent, parent);
    assert_eq!(assignment.template, template);
    assert_eq!(assignment.task, task);
    assert!(store.native(&worker)?.id.is_none());
    assert!(store.directory().address(&worker, "#common").is_err());
    assert!(store.post(&worker, &Chat::common(), "leak", &[]).is_err());
    let broadcast = store.post(&human, &Chat::common(), "new broadcast", &[])?;
    assert!(!broadcast.recipients.contains(&worker));
    let pending = store.pending(&worker)?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, task);
    assert_eq!(pending[0].from, parent);
    assert_eq!(pending[0].message, "review the diff");

    let group: Chat = "#audit".parse()?;
    store.create_group(&worker, "#audit".parse()?, [parent.clone()].into())?;
    assert_eq!(
        store.post(&parent, &group, "more context", &[])?.recipients,
        std::slice::from_ref(&worker)
    );
    store.detach(&worker)?;
    assert!(
        store
            .spawn_agent(
                &parent,
                &policy,
                &template,
                Some(worker.clone()),
                "take over"
            )
            .is_err()
    );
    let (other, _) = store.spawn_agent(&parent, &policy, &template, None, "fresh review")?;
    assert_ne!(other, worker);
    assert!(store.directory().address(&other, "#audit").is_err());
    store.attach(&worker)?;
    assert!(store.directory().subscribed(&worker, &group));
    assert!(!store.directory().subscribed(&worker, &Chat::common()));
    Ok(())
}

#[test]
fn a_steered_turn_reports_once_even_if_the_next_turn_has_already_started() -> Result<()> {
    let (dir, mut store) = setup()?;
    let config: Config = toml::from_str(include_str!("../config.example.toml"))?;
    let parent = handle("@astra");
    let (child, task) = store.spawn_agent(
        &parent,
        &config.policy(None),
        &handle("@neon"),
        None,
        "review",
    )?;
    let operator = store.directory().human.clone();
    let dm = Chat::direct(operator.clone(), child.clone())?;
    store.dispatch(&child, task, "worker-session")?;
    let update = store.post(&operator, &dm, "also review this", &[])?.id;
    store.dispatch(&child, update, "worker-session")?;
    // A new native turn can start while the previous completion is in transit.
    let cancelled = store.post(&operator, &dm, "cancel this", &[])?.id;
    store.dispatch(&child, cancelled, "worker-session")?;
    let final_answer = Outcome::Completed(Some("final review".into()));
    store.finish(&child, &[task, update], &final_answer)?;
    store.finish(&child, &[task, update], &final_answer)?;

    store.interrupt(&child)?;
    store.finish(
        &child,
        &[cancelled],
        &Outcome::Completed(Some("late answer".into())),
    )?;
    drop(store);

    let store = Catalog::read(dir.path(), dir.path())?.resume_last()?;
    assert!(store.uncertain(&child)?.is_empty());
    let reports = store.pending(&parent)?;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].message, "final review");
    assert_eq!(reports[0].from, child);
    assert_eq!(reports[0].report.map(|r| r.task), Some(task));
    assert!(store.history(&Chat::common(), None, 10)?.is_empty());
    Ok(())
}

#[test]
fn spawning_honors_template_opt_out_and_counts_depth_through_detached_ancestors() -> Result<()> {
    let (dir, mut store) = setup()?;
    let config: Config = toml::from_str(
        r#"
        human = "@user"
        max_spawn_depth = 2
        [[agents]]
        name = "@private"
        backend = "agy"
        model = "reserved"
        spawnable = false
        [[agents]]
        name = "@helper"
        backend = "codex"
        model = "review"
    "#,
    )?;
    let policy = config.policy(None);
    let parent = handle("@astra");
    let helper = handle("@helper");
    assert!(
        store
            .spawn_agent(&parent, &policy, &handle("@private"), None, "not allowed")
            .is_err()
    );
    let (child, _) = store.spawn_agent(&parent, &policy, &helper, None, "first")?;
    let (grandchild, _) = store.spawn_agent(&child, &policy, &helper, None, "second")?;
    store.detach(&child)?;
    drop(store);
    let mut store = Catalog::read(dir.path(), dir.path())?.resume_last()?;
    assert!(
        store
            .spawn_agent(&grandchild, &policy, &helper, None, "third")
            .is_err()
    );
    assert_eq!(store.directory().delegations.len(), 2);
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
    store.finish(&a, &[first], &Outcome::Completed(None))?;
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
    store.finish(&a, &[work], &Outcome::Completed(None))?;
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
