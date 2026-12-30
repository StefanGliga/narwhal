use anyhow::{Result, ensure};
use rusqlite::params;

use super::{Content, Store, insert_message};
use crate::{
    chat::{Chat, Handle, MessageId},
    question::{Batch, Delivery, PendingQuestion, QuestionId, Response},
};

impl Store {
    pub(crate) fn ask(
        &mut self,
        agent: &Handle,
        batch: Batch,
        delivery: Delivery,
    ) -> Result<PendingQuestion> {
        let human = &self.directory.human;
        ensure!(
            self.directory.agents.contains_key(agent),
            "agent no longer attached"
        );
        let chat = Chat::direct(agent.clone(), human.clone())?;
        let tx = self.db.transaction()?;
        let id = insert_message(
            &tx,
            &chat,
            agent,
            Content::Message(&batch.message(), &[]),
            &[],
        )?;
        if matches!(delivery, Delivery::DirectMessage) {
            tx.execute(
                "INSERT INTO pending_questions(message, batch) VALUES (?, ?)",
                params![id.0, serde_json::to_string(&batch)?],
            )?;
        }
        tx.commit()?;
        Ok(PendingQuestion {
            id: QuestionId(id),
            agent: agent.clone(),
            batch,
            delivery,
        })
    }

    pub(crate) fn pending_questions(&self, agent: &Handle) -> Result<Vec<PendingQuestion>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT q.message, q.batch FROM pending_questions q
             JOIN messages m ON q.message = m.id WHERE m.sender = ? ORDER BY q.message",
        )?;
        let mut rows = stmt.query([agent.to_string()])?;
        let mut questions = Vec::new();
        while let Some(row) = rows.next()? {
            let batch: String = row.get(1)?;
            questions.push(PendingQuestion {
                id: QuestionId(MessageId(row.get(0)?)),
                agent: agent.clone(),
                batch: serde_json::from_str(&batch)?,
                delivery: Delivery::DirectMessage,
            });
        }
        Ok(questions)
    }

    pub(crate) fn answer(&mut self, inquiry: &PendingQuestion, reply: &Response) -> Result<Chat> {
        let human = &self.directory.human;
        let chat = Chat::direct(human.clone(), inquiry.agent.clone())?;
        let tx = self.db.transaction()?;
        let recipients = match &inquiry.delivery {
            // The waiting tool returns the answer to the existing turn.
            Delivery::Tool(_) => &[][..],
            Delivery::DirectMessage => {
                let QuestionId(MessageId(id)) = inquiry.id;
                let removed =
                    tx.execute("DELETE FROM pending_questions WHERE message = ?", [id])?;
                ensure!(removed == 1, "question already closed");
                std::slice::from_ref(&inquiry.agent)
            }
        };
        insert_message(
            &tx,
            &chat,
            human,
            Content::Message(&reply.message(inquiry.id), &[]),
            recipients,
        )?;
        tx.commit()?;
        Ok(chat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{question::Question, store::Catalog};
    use rusqlite::Connection;
    use tokio::sync::oneshot;

    fn batch() -> Result<Batch> {
        Batch::try_from(vec![Question {
            question: "Which target?".into(),
            options: vec!["Linux".into(), "macOS".into()],
        }])
    }

    #[test]
    fn an_existing_session_keeps_its_history_and_can_defer_a_question() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path();
        let dir = path.join(uuid::Uuid::now_v7().simple().to_string());
        std::fs::create_dir(&dir)?;
        let db = Connection::open(dir.join("session.sqlite3"))?;
        db.execute_batch(include_str!("../schema.sql"))?;
        db.execute(
            "INSERT INTO session(workspace, human) VALUES (?, '@user')",
            [path.to_str().unwrap()],
        )?;
        db.execute_batch(r#"
            INSERT INTO agents(profile) VALUES ('{"name":"@astra","model":"test","backend":"codex"}');
            INSERT INTO messages(chat,sender,body) VALUES ('#common','@user','older work');
        "#)?;
        drop(db);

        let reopen = || Catalog::read(path, path)?.resume_last();
        let mut store = reopen()?;
        let agent: Handle = "@astra".parse()?;
        let asked = store.ask(&agent, batch()?, Delivery::DirectMessage)?;
        drop(store);
        let store = reopen()?;
        assert_eq!(
            store.history(&Chat::common(), None, 1)?[0].message,
            "older work"
        );
        assert_eq!(store.pending_questions(&agent)?[0].id, asked.id);
        Ok(())
    }

    #[test]
    fn only_deferred_replies_become_deliveries_and_survive_reopening() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path();
        let config: crate::config::Config =
            toml::from_str(include_str!("../../tests/fixtures/pair.toml"))?;
        let mut store = Store::create(path, path, &config.human, config.profiles())?;
        let reopen = || Catalog::read(path, path)?.resume_last();
        let agent: Handle = "@astra".parse()?;
        let other: Handle = "@neon".parse()?;
        let (tx, _receiver) = oneshot::channel();
        let waiting = store.ask(&agent, batch()?, Delivery::Tool(tx))?;
        let reply = waiting.batch.answer(vec!["Linux".into()])?;
        let dm = store.answer(&waiting, &reply)?;
        assert!(store.pending(&agent)?.is_empty());
        let pending = store.ask(&agent, batch()?, Delivery::DirectMessage)?;
        drop(store);

        let mut store = reopen()?;
        let restored = store.pending_questions(&agent)?;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, pending.id);
        assert!(store.pending_questions(&other)?.is_empty());
        let reply = restored[0].batch.answer(vec!["FreeBSD".into()])?;
        store.answer(&restored[0], &reply)?;
        assert!(store.answer(&restored[0], &reply).is_err());
        drop(store);

        let store = reopen()?;
        assert!(store.pending_questions(&agent)?.is_empty());
        let inputs = store.pending(&agent)?;
        assert_eq!(inputs.len(), 1);
        assert!(inputs[0].message.contains("FreeBSD"));
        assert_eq!(inputs[0].from, store.directory().human);
        assert!(store.pending(&other)?.is_empty());
        let history = store.history(&dm, None, 10)?;
        assert_eq!(history.len(), 4);
        assert!(history[1].message.contains("Linux"));
        assert_eq!(history[3].id, inputs[0].id);
        assert!(store.history(&Chat::common(), None, 1)?.is_empty());
        Ok(())
    }
}
