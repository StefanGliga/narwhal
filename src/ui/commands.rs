use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

use anyhow::{Context, Result, bail, ensure};
use impartial_narwhal::{
    chat::{Channel, Handle, MessageId},
    config::{Agent, Backend},
    store::Image,
};

pub enum Action {
    Send(String),
    Open(String),
    Inspect(Handle),
    Group(Channel, Vec<Handle>),
    Add(Agent),
    Detach(Handle),
    Attach(Handle),
    Restart(Handle),
    Fresh(Handle),
    Status,
    Models(Handle),
    Model(Handle, String, Option<String>),
    Retry(Handle, MessageId),
    Image(String),
    ClearImages,
    Stop(Option<Handle>),
    Review,
    Questions,
    Help,
    Quit,
}

pub const COMMANDS: &[(&str, &str)] = &[
    ("/open #room | @name", "Switch to a chat or DM"),
    (
        "/inspect @name",
        "Show activity, including archived workers",
    ),
    (
        "/group #room @a @b",
        "Create a group with you and the listed agents",
    ),
    ("/image PATH", "Attach a local image to the next message"),
    ("/clear-images", "Remove pending attachments"),
    ("/review", "Review a permission or input request"),
    ("/stop [@name]", "Interrupt one agent or all agents"),
    ("/models @name", "List models from the native client"),
    (
        "/model @name MODEL [EFFORT]",
        "Change the model and resume context",
    ),
    ("/add @name codex|agy MODEL [EFFORT]", "Add a new agent"),
    ("/detach @name", "Disconnect an idle agent or worker"),
    ("/attach @name", "Restore a detached agent"),
    ("/status", "Show agent status, queued work and retry IDs"),
    ("/restart @name", "Reconnect an agent after stopping it"),
    (
        "/fresh @name",
        "Start a new native context and keep chat history",
    ),
    ("/retry @name ID", "Replay one interrupted delivery"),
    ("/help", "Show this guide"),
    ("/quit", "Save and exit"),
];

pub fn parse(input: &str) -> Result<Action> {
    if let Some(rest) = input.strip_prefix("//") {
        return Ok(Action::Send(format!("/{rest}")));
    }
    if !input.starts_with('/') {
        return Ok(Action::Send(input.into()));
    }
    let (verb, args) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    let args = args.trim();
    let words = args.split_whitespace().collect::<Vec<_>>();
    Ok(match (verb, words.as_slice()) {
        ("/open", [target]) => Action::Open((*target).into()),
        ("/inspect", [name]) => Action::Inspect(name.parse()?),
        ("/group", [name, members @ ..]) if !members.is_empty() => Action::Group(
            name.parse()?,
            members.iter().map(|m| m.parse()).collect::<Result<_>>()?,
        ),
        ("/add", [name, backend, model, effort @ ..]) if effort.len() <= 1 => Action::Add(Agent {
            name: name.parse()?,
            backend: match *backend {
                "codex" => Backend::Codex,
                "agy" => Backend::Agy,
                _ => bail!("backend must be codex or agy"),
            },
            model: (*model).into(),
            effort: effort.first().map(|s| s.to_string()),
            instructions: String::new(),
        }),
        ("/detach", [name]) => Action::Detach(name.parse()?),
        ("/attach", [name]) => Action::Attach(name.parse()?),
        ("/restart", [name]) => Action::Restart(name.parse()?),
        ("/fresh", [name]) => Action::Fresh(name.parse()?),
        ("/status", []) => Action::Status,
        ("/models", [name]) => Action::Models(name.parse()?),
        ("/model", [name, model, effort @ ..]) if effort.len() <= 1 => Action::Model(
            name.parse()?,
            (*model).into(),
            effort.first().map(|s| s.to_string()),
        ),
        ("/retry", [name, id]) => Action::Retry(
            name.parse()?,
            MessageId(id.trim_start_matches('#').parse()?),
        ),
        ("/image", _) if !args.is_empty() => Action::Image(args.into()),
        ("/clear-images", []) => Action::ClearImages,
        ("/stop", []) => Action::Stop(None),
        ("/stop", [name]) => Action::Stop(Some(name.parse()?)),
        ("/review", []) => Action::Review,
        ("/questions", []) => Action::Questions,
        ("/help", []) => Action::Help,
        ("/quit", []) => Action::Quit,
        _ => {
            if let Some((usage, _)) = COMMANDS
                .iter()
                .find(|(usage, _)| usage.split_whitespace().next() == Some(verb))
            {
                bail!("Usage  {usage}")
            }
            bail!("Unknown command {verb}. Use /help or // for a literal slash.")
        }
    })
}

const MAX_BYTES: u64 = 10 * 1024 * 1024;

pub fn image(workspace: &Path, path: &str, staged: &[Image]) -> Result<Image> {
    let path = workspace.join(path);
    let used: usize = staged.iter().map(|i| i.data.len()).sum();
    let mut data = Vec::new();
    // Opening a named pipe must not block the event loop before the file type check.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    ensure!(file.metadata()?.is_file(), "expected a regular image file");
    let available = MAX_BYTES.saturating_sub(u64::try_from(used)?);
    file.take(available + 1).read_to_end(&mut data)?;
    ensure!(
        u64::try_from(data.len())? <= available,
        "images exceed 10 MiB per message"
    );
    let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        bail!("expected a PNG, JPEG or WebP image")
    };
    let name = path
        .file_name()
        .context("missing filename")?
        .to_string_lossy()
        .into_owned();
    Ok(Image {
        name,
        mime: mime.into(),
        data,
    })
}
