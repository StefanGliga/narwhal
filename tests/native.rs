//! Explicitly opt in: this suite uses your authenticated coding clients and quota.

use std::{path::Path, process::Command, time::Duration};

use anyhow::{Result, ensure};
use impartial_narwhal::{
    chat::{Chat, Handle},
    config::Config,
    question::Reply,
    session::{Session, Status, Update},
    store::{Catalog, Store},
};
use tokio::time::timeout;

fn live_config() -> Result<Config> {
    let mut config: Config = toml::from_str(include_str!("../config.example.toml"))?;
    for template in &mut config.templates {
        template.profile.effort = Some("low".into());
    }
    Ok(config)
}

fn open(store: Store) -> Result<Session> {
    Session::open(
        store,
        env!("CARGO_BIN_EXE_narwhal").into(),
        live_config()?.policy(None),
    )
}

fn start(root: &Path) -> Result<Session> {
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace)?;
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workspace)
        .status()?;
    ensure!(status.success(), "git init failed");
    let config = live_config()?;
    open(Store::create(
        &root.join("state"),
        &workspace,
        &config.human,
        config.profiles(),
    )?)
}

#[tokio::test]
#[ignore = "launches real Narwhal workers across both native clients and uses model quota"]
async fn cross_model_workers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let cases = [
        ("@astra", "@neon", "@reader", "tide-365"),
        ("@neon", "@astra", "@writer", "shore-924"),
    ];
    let result = async {
        for (parent, template, worker, token) in cases {
            let dm = Chat::direct("@user".parse()?, parent.parse()?)?;
            let prompt = format!(
                "Disposable Narwhal integration check. Do not read files or run commands. \
                 Call spawn_agent on the narwhal MCP server exactly once (no native subagents). \
                 Choose template {template}, name {worker}, and this exact task: \
                 'No tools or files. Write only {token} as your final assistant text. \
                 Narwhal forwards it automatically.' Then end your turn silently. \
                 When the worker replies, leave it attached and finish silently."
            );
            session.post(&dm, &prompt, &[])?;
        }
        settle(&mut session).await?;
        let store = session.store();
        for (parent, template, worker, token) in cases {
            let parent: Handle = parent.parse()?;
            let template: Handle = template.parse()?;
            let worker: Handle = worker.parse()?;
            let job = store
                .directory()
                .delegations
                .get(&worker)
                .ok_or_else(|| anyhow::anyhow!("no Narwhal worker {worker}"))?;
            ensure!(
                job.parent == parent && job.template == template,
                "wrong assignment"
            );
            ensure!(
                store.native(&worker)?.id != store.native(&template)?.id,
                "reused native context"
            );
            let history = store.history(&Chat::direct(parent, worker.clone())?, None, 10)?;
            ensure!(
                history.len() == 2
                    && history[1].report.map(|r| r.task) == Some(job.task)
                    && history[1].from == worker
                    && history[1].message.trim() == token,
                "expected just the task and its final report, got {history:?}"
            );
        }
        ensure!(
            store.history(&Chat::common(), None, 1)?.is_empty(),
            "unexpected broadcast"
        );
        Ok(())
    }
    .await;
    finish(session, result).await
}

async fn settle(session: &mut Session) -> Result<()> {
    drive_until(session, |s| s.agents().values().all(|a| a.status.idle())).await
}

async fn drive_until(session: &mut Session, done: impl Fn(&Session) -> bool) -> Result<()> {
    timeout(Duration::from_secs(150), async {
        loop {
            if let Some((name, request)) = session.requests().front() {
                anyhow::bail!(
                    "approval needed from {name}: {}\n{}",
                    request.title,
                    request.details
                );
            }
            for (name, agent) in session.agents() {
                if let Status::Offline(reason) = &agent.status {
                    anyhow::bail!("{name} offline: {reason}");
                }
                ensure!(
                    agent.uncertain.is_empty(),
                    "{name} did not complete delivery"
                );
            }
            if done(session) {
                return Ok(());
            }
            match session.next_update().await? {
                Update::Attention(name, message) => eprintln!("{name}: {message}"),
                Update::Posted(chat, id) => eprintln!("message {} in {chat}", id.0),
                _ => {}
            }
        }
    })
    .await?
}

#[tokio::test]
#[ignore = "uses live agents to test the Narwhal question tool alongside native tools"]
async fn narwhal_questions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let human: Handle = "@user".parse()?;
    let agents = [
        ("@astra".parse::<Handle>()?, false, "harbor-349"),
        ("@neon".parse::<Handle>()?, true, "pier-916"),
    ];
    let result = async {
        for (agent, asynchronous, _) in &agents {
            let dm = Chat::direct(human.clone(), agent.clone())?;
            let instruction = format!(
                "Disposable Narwhal tool test. Do not access files or run commands. \
                 Use the narwhal MCP server's ask_question tool exactly once. \
                 Set async to {asynchronous} and ask one question, 'What is the code word?'. \
                 If async, end your turn silently after the pending receipt. \
                 Once the human answers via tool result or DM, use Narwhal send_message \
                 exactly once to @user containing only their code word."
            );
            session.post(&dm, &instruction, &[])?;
        }
        drive_until(&mut session, |s| {
            s.agents().iter().all(|(name, a)| {
                a.status.idle()
                    || s.questions()
                        .values()
                        .any(|q| q.blocking() && &q.agent == name)
            })
        })
        .await?;
        ensure!(
            session.questions().len() == agents.len(),
            "missing Narwhal question"
        );
        for (name, asynchronous, word) in &agents {
            let q = session
                .questions()
                .values()
                .find(|q| &q.agent == name)
                .ok_or_else(|| anyhow::anyhow!("{name} did not ask the human"))?;
            ensure!(q.blocking() != *asynchronous, "{name} used the wrong mode");
            session.answer_question(q.id, Reply::Submit(vec![word.to_string()]))?;
        }
        settle(&mut session).await?;
        for (name, _, word) in agents {
            let dm = Chat::direct(human.clone(), name.clone())?;
            let history = session.store().history(&dm, None, 10)?;
            ensure!(
                history.len() == 4 && history[3].from == name && history[3].message.trim() == word,
                "{name} failed to receive the right answer: {history:?}"
            );
        }
        ensure!(
            session
                .store()
                .history(&Chat::common(), None, 1)?
                .is_empty(),
            "question leaked to common"
        );
        Ok(())
    }
    .await;
    finish(session, result).await
}

async fn finish(session: Session, result: Result<()>) -> Result<()> {
    if result.is_err() {
        for (name, agent) in session.agents() {
            eprintln!("{name} {:?}", agent.status);
            for entry in session.store().activity(name, None, 12)? {
                eprintln!(
                    "{}: {}",
                    entry.label,
                    entry.body.chars().take(700).collect::<String>()
                );
            }
        }
    }
    session.shutdown().await?;
    result
}

#[tokio::test]
#[ignore = "uses live Codex and Antigravity accounts"]
async fn native_dm_relay() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let human: Handle = "@user".parse()?;
    let astra: Handle = "@astra".parse()?;
    let neon: Handle = "@neon".parse()?;
    let initial = Chat::direct(human.clone(), astra.clone())?;
    let hop = Chat::direct(astra.clone(), neon.clone())?;
    let reply = Chat::direct(neon.clone(), human.clone())?;
    let result = async {
        let instruction = concat!(
            "This is a disposable chat transport check. Do not inspect or edit files. ",
            "Use Narwhal send_message exactly once to @neon with this text: ",
            "“Relay check. Send exactly one DM via Narwhal send_message to @user ",
            "containing only 'harbor-731', then stop. Do not inspect files or reply to me.” ",
            "End your own turn silently after sending."
        );
        session.post(&initial, instruction, &[])?;
        settle(&mut session).await?;
        let messages = session.store().history(&hop, None, 5)?;
        ensure!(
            messages.len() == 1 && messages[0].from == astra,
            "missing or misattributed handoff"
        );
        let messages = session.store().history(&reply, None, 5)?;
        ensure!(
            messages.len() == 1
                && messages[0].from == neon
                && messages[0].message.trim() == "harbor-731",
            "unexpected relay result: {messages:?}"
        );
        ensure!(
            session
                .store()
                .history(&Chat::common(), None, 1)?
                .is_empty(),
            "private activity reached the common chat"
        );
        Ok(())
    }
    .await;
    finish(session, result).await?;

    let mut session = open(
        Catalog::read(&root.path().join("state"), &root.path().join("workspace"))?.resume_last()?,
    )?;
    let result = async {
        let instruction = concat!(
            "Second transport check, for both agents. Each of you should now send one DM to @user ",
            "containing only the code word relayed in the preceding test, then end silently. ",
            "Do not inspect files or call read_history. Use your own session memory."
        );
        session.post(&Chat::common(), instruction, &[])?;
        settle(&mut session).await?;
        for (chat, agent) in [(&initial, &astra), (&reply, &neon)] {
            let messages = session.store().history(chat, None, 5)?;
            ensure!(
                messages.len() == 2
                    && &messages[1].from == agent
                    && messages[1].message.trim() == "harbor-731",
                "unexpected response after resume: {messages:?}"
            );
        }
        Ok(())
    }
    .await;
    finish(session, result).await
}

#[tokio::test]
#[ignore = "uses live native tools in a temporary Git repository"]
async fn native_coding() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let chat = Chat::direct("@user".parse()?, "@neon".parse()?)?;
    let challenge = uuid::Uuid::now_v7().simple().to_string();
    std::fs::write(root.path().join("workspace/challenge.txt"), &challenge)?;
    let result = async {
        let instruction = concat!(
            "This is a disposable coding harness check in a fresh Git checkout. Use your native ",
            "file editing tool to create check.txt here containing exactly one line, 'orbital', ",
            "with a final newline. Use your shell tool to run exactly this command here: ",
            "wc -c check.txt && cat challenge.txt. Use Narwhal send_message to send one DM ",
            "to @user containing ONLY the contents of challenge.txt, then stop."
        );
        session.post(&chat, instruction, &[])?;
        settle(&mut session).await?;
        let contents = std::fs::read(root.path().join("workspace/check.txt"))?;
        ensure!(
            contents == b"orbital\n",
            "wrong stored contents: {contents:?}"
        );
        let log = session.store().activity(&"@neon".parse()?, None, 100)?;
        ensure!(
            log.iter()
                .any(|entry| entry.body.contains("8 check.txt") && entry.body.contains(&challenge)),
            "activity missing the command output and challenge"
        );
        let messages = session.store().history(&chat, None, 2)?;
        ensure!(
            messages.len() == 2 && messages[1].message.trim() == challenge,
            "unexpected reply: {messages:?}"
        );
        Ok(())
    }
    .await;
    finish(session, result).await
}

#[tokio::test]
#[ignore = "uses live native agents and steers their active turns"]
async fn native_steering() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let user: Handle = "@user".parse()?;
    let result = async {
        let instruction = concat!(
            "Live interaction check for both agents. Each agent must independently send ",
            "one DM containing only 'ready' to @user using Narwhal send_message, then ",
            "run the shell command sleep 5 once, then act on any new instructions. ",
            "No other initial action. Do not post in #common."
        );
        session.post(&Chat::common(), instruction, &[])?;
        let mut steered = std::collections::BTreeSet::new();
        let steering = concat!(
            "Steering check. Send exactly one DM to @user containing only ",
            "'received', then stop."
        );
        timeout(Duration::from_secs(120), async {
            while steered.len() < 2 {
                if let Update::Posted(Chat::Direct(pair), _) = session.next_update().await?
                    && let Some(agent) = pair.other(&user)
                    && steered.insert(agent.clone())
                {
                    ensure!(
                        session.agents()[agent].status.busy(),
                        "{agent} already idle"
                    );
                    session.post(&Chat::Direct(pair), steering, &[])?;
                }
                ensure!(
                    session.requests().is_empty(),
                    "unexpected permission request"
                );
            }
            anyhow::Ok(())
        })
        .await??;
        settle(&mut session).await?;
        for agent in steered {
            let chat = Chat::direct(agent.clone(), user.clone())?;
            let history = session.store().history(&chat, None, 10)?;
            let replies = history
                .iter()
                .filter(|message| message.from == agent)
                .map(|message| message.message.trim())
                .collect::<Vec<_>>();
            ensure!(
                replies == ["ready", "received"],
                "unexpected replies from {agent}: {replies:?}"
            );
        }
        Ok(())
    }
    .await;
    finish(session, result).await
}

#[tokio::test]
#[ignore = "starts installed native agents, without sending a model prompt"]
async fn reopening_unused_sessions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let result = settle(&mut session).await;
    finish(session, result).await?;
    let mut session = open(
        Catalog::read(&root.path().join("state"), &root.path().join("workspace"))?.resume_last()?,
    )?;
    let result = settle(&mut session).await;
    finish(session, result).await
}

#[tokio::test]
#[ignore = "uses live vision input in both clients"]
async fn shared_image() -> Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use impartial_narwhal::store::Image;

    // A 96 by 64 PNG with opaque solid red and blue halves. It never appears
    // in the checkout, so the agents can only inspect the attached pixels.
    let data = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAGAAAABACAIAAABqVuVZAAAAiUlEQVR4nO3QsQkAQRDEsO2/6f8CroBx",
        "IHBu0H13qdb/p/UfECBAgEqt/4AAAQKUav0HBAgQoFLrPyBAgAClWv8BAQIEqNT6DwgQIECp1n9AgAAB",
        "KrX+AwIECFCq9R8QIECASq3/gAABApRq/QcECBCgUus/IECAAKVa/wEBAgSo1PoPCBAgQKV+5WHpWnY4",
        "WfIAAAAASUVORK5CYII="
    ))?;
    let image = Image {
        name: "sample.png".into(),
        mime: "image/png".into(),
        data,
    };
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let result = async {
        let instruction = concat!(
            "Image transport test. Each of you independently look at the attached image. ",
            "Use send_message to DM @user with its two colors from left to right, ",
            "lowercase English names separated by a space. Do nothing else."
        );
        session.post(&Chat::common(), instruction, &[image])?;
        settle(&mut session).await?;
        for who in ["@neon", "@astra"] {
            let dm = Chat::direct("@user".parse()?, who.parse()?)?;
            let messages = session.store().history(&dm, None, 10)?;
            ensure!(
                messages.len() == 1 && messages[0].message.trim() == "red blue",
                "unexpected image response from {who}: {messages:?}"
            );
        }
        Ok(())
    }
    .await;
    finish(session, result).await
}

#[tokio::test]
#[ignore = "uses live agents to create and communicate in a private group"]
async fn native_agent_created_group() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut session = start(root.path())?;
    let neon: Handle = "@neon".parse()?;
    let astra: Handle = "@astra".parse()?;
    let human: Handle = "@user".parse()?;
    let dm = Chat::direct(human.clone(), neon.clone())?;
    let result = async {
        let instruction = concat!(
            "Group transport check. Use Narwhal list_chats to locate @astra. ",
            "Use create_chat to make #pair with just you and @astra. ",
            "Post only this message to #pair via send_message and finish silently. ",
            "“@astra please read the history of #pair with read_history and DM @user ",
            "the sender handle of the first message as the entire reply. No other actions.” ",
            "Do not inspect or edit the checkout."
        );
        session.post(&dm, instruction, &[])?;
        settle(&mut session).await?;
        let store = session.store();
        let pair = store.directory().address(&astra, "#pair")?;
        ensure!(
            !store.directory().subscribed(&human, &pair),
            "operator subscribed to private group"
        );
        let group = store.history(&pair, None, 5)?;
        ensure!(
            group.len() == 1 && group[0].from == neon,
            "unexpected group traffic: {group:?}"
        );
        let replies = store.history(&Chat::direct(astra.clone(), human)?, None, 5)?;
        ensure!(
            replies.len() == 1 && replies[0].from == astra && replies[0].message.trim() == "@neon",
            "unexpected private response: {replies:?}"
        );
        Ok(())
    }
    .await;
    finish(session, result).await
}
