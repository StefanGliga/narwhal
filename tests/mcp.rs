use std::{process::Stdio, time::Duration};

use anyhow::Result;
use impartial_narwhal::{
    chat::{Chat, Handle, Presence},
    mcp::Bridge,
    runtime::Event,
    store::Store,
};
use rmcp::{ServiceExt, model::CallToolRequestParams};
use serde_json::json;
use tokio::{process::Command, sync::mpsc, time::timeout};

#[tokio::test]
async fn stdio_tools_attribute_the_caller_and_respect_membership() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let tmp = tempfile::tempdir()?;
        let config: impartial_narwhal::config::Config =
            toml::from_str(include_str!("../config.example.toml"))?;
        let mut store = Store::create(tmp.path(), tmp.path(), &config.human, config.profiles())?;
        let policy = config.policy(None);
        let me = "@astra".parse()?;
        let peer: Handle = "@neon".parse()?;
        let human = store.directory().human.clone();
        store.create_group(&human, "#hidden".parse()?, [peer.clone()].into())?;

        let secret = "not shared with Astra";
        store.post(&human, &"#hidden".parse()?, secret, &[])?;
        let bridge = Bridge::bind()?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut relay = Command::new(env!("CARGO_BIN_EXE_narwhal"))
            .arg("mcp-bridge")
            .arg(&bridge.path)
            .stdout(Stdio::piped())
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let server = tokio::spawn(async move { bridge.serve(tx).await });
        let owner = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                match event {
                    Event::Tool(call) => {
                        call.resolve(&me, &mut store, &policy, |_| Some(Presence::Working));
                    }
                    Event::Ask(_) => panic!("an invalid question reached the session"),
                    _ => {}
                }
            }
            store
        });
        let client = ().serve((relay.stdout.take().unwrap(), relay.stdin.take().unwrap())).await?;
        let tools = client.list_all_tools().await?;
        assert!(tools.iter().any(|t| t.name == "send_message"));
        let ask = tools.iter().find(|t| t.name == "ask_question").unwrap();
        assert!(
            ask.input_schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("async"))
        );
        for args in [
            json!({"questions":[{"question":"Missing mode?"}]}),
            json!({"async":true, "questions":[]}),
            json!({"async":false, "questions":[{"question":"  "}]}),
            json!({"async":true, "to":"#common", "questions":[{"question":"Publish?"}]}),
        ] {
            let call = CallToolRequestParams::new("ask_question")
                .with_arguments(args.as_object().unwrap().clone());
            let response = client.call_tool(call).await;
            assert!(response.is_err() || response?.is_error == Some(true));
        }
        for args in [
            json!({"template":"@neon","task":"inspect","permissions":"unrestricted"}),
            json!({"template":"@neon","task":"inspect","model":"unlisted"}),
            json!({"template":"@neon","task":"inspect","parent":"@user"}),
            json!({"template":"@neon","task":"inspect","name":"@user"}),
            json!({"template":"@neon","task":"  "}),
        ] {
            let call = CallToolRequestParams::new("spawn_agent")
                .with_arguments(args.as_object().unwrap().clone());
            let response = client.call_tool(call).await;
            assert!(response.is_err() || response?.is_error == Some(true));
        }
        let post = |args: serde_json::Value| {
            client.call_tool(
                CallToolRequestParams::new("send_message")
                    .with_arguments(args.as_object().unwrap().clone()),
            )
        };
        let sent = post(json!({"to": "@neon", "message": "hello"})).await?;
        assert_ne!(sent.is_error, Some(true));
        let private = post(json!({"to": "#hidden", "message": "intrusion"})).await?;
        assert_eq!(private.is_error, Some(true));
        let read = client
            .call_tool(
                CallToolRequestParams::new("read_history")
                    .with_arguments(json!({"chat":"#hidden"}).as_object().unwrap().clone()),
            )
            .await?;
        assert_eq!(read.is_error, Some(true));
        assert!(!serde_json::to_string(&read.content)?.contains(secret));
        let forged = post(json!({"from": "@user", "to": "#common", "message": "spoof"})).await;
        assert!(forged.is_err() || forged?.is_error == Some(true));

        client.cancel().await?;
        assert!(relay.wait().await?.success());
        server.abort();
        let store = owner.await?;
        assert!(store.directory().delegations.is_empty());
        let dm = Chat::direct("@astra".parse()?, peer)?;
        let posted = store.history(&dm, None, 10)?;
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].from.to_string(), "@astra");
        assert_eq!(posted[0].message, "hello");
        assert!(store.history(&Chat::common(), None, 10)?.is_empty());
        anyhow::Ok(())
    })
    .await?
}
