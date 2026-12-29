mod ui;

use std::{
    ffi::OsStr,
    io::IsTerminal,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use impartial_narwhal::{config::Config, mcp, session::Session, store::Catalog, store::Store};

#[derive(Parser)]
#[command(name = "narwhal", version, about)]
struct Cli {
    /// Work in this checkout.
    #[arg(short = 'C', long, default_value = ".", global = true)]
    cwd: PathBuf,
    /// Disable native permission checks for all agents on this launch, including on resume.
    /// Use --yolo=false to force native permissions. Only enable in trusted workspaces.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    yolo: Option<bool>,
    /// Read agent templates, permissions and display options from a TOML file.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Choose a saved session in this checkout, or resume an ID or unique prefix.
    #[arg(short, long, value_name = "ID", conflicts_with = "resume_last")]
    resume: Option<Option<String>>,
    /// Continue the most recent session in this checkout without a picker.
    #[arg(short = 'c', long, visible_alias = "continue")]
    resume_last: bool,
    /// Parent directory for private session databases.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List saved sessions in this checkout, newest first.
    Sessions,
    /// Print the built-in example configuration.
    Config,
    #[command(hide = true)]
    McpBridge { socket: PathBuf },
}

enum Start<'a> {
    New,
    Pick(Catalog<'a>),
    Resume(Store),
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::McpBridge { socket }) => return mcp::relay(&socket),
        Some(Command::Config) => {
            print!("{}", include_str!("../config.example.toml"));
            return Ok(());
        }
        _ => {}
    }
    let cwd = cli
        .cwd
        .canonicalize()
        .with_context(|| format!("opening {}", cli.cwd.display()))?;
    ensure!(cwd.is_dir(), "{} is not a directory", cwd.display());
    let root = match &cli.state_dir {
        Some(dir) => dir.clone(),
        None => dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .context("no state directory, pass --state-dir")?
            .join("narwhal/sessions"),
    };
    let catalog = || -> Result<_> {
        let catalog = Catalog::read(&root, &cwd)?;
        for error in &catalog.errors {
            eprintln!(
                "Skipping unreadable session. {}",
                ui::plain(&format!("{error:#}"))
            );
        }
        Ok(catalog)
    };
    if matches!(cli.command, Some(Command::Sessions)) {
        let sessions = catalog()?.sessions;
        if sessions.is_empty() {
            println!("No saved sessions in {}", cwd.display());
        }
        for item in sessions {
            let title = item
                .subject
                .lines()
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("(empty)");
            println!(
                "{}  {}  {}",
                item.id.simple(),
                ui::timestamp(item.last_message, "%F %R"),
                ui::plain(title)
            );
        }
        return Ok(());
    }
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "Narwhal needs an interactive terminal"
    );
    let config = Config::load(cli.config.as_deref())?;
    let policy = config.policy(cli.yolo);
    let expand_tool_results = config.expand_tool_results;
    let start = match &cli.resume {
        Some(Some(prefix)) => Start::Resume(catalog()?.resume(prefix)?),
        Some(None) => Start::Pick(catalog()?),
        None if cli.resume_last => Start::Resume(catalog()?.resume_last()?),
        None => Start::New,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let mut saved = None;
    let result = rt.block_on(async {
        let mut terminal = ui::Terminal::new()?;
        let store = match start {
            Start::New => {
                let Some(agents) = terminal.new_session(&cwd, &config, &policy).await? else {
                    return Ok(());
                };
                Store::create(&root, &cwd, Config { agents, ..config })?
            }
            Start::Pick(catalog) => {
                let Some(store) = terminal.pick(&cwd, &catalog).await? else {
                    return Ok(());
                };
                store
            }
            Start::Resume(store) => store,
        };
        saved = Some(store.id.simple());
        let mut session = Session::open(store, std::env::current_exe()?, policy)?;
        let outcome = terminal.run(&mut session, expand_tool_results).await;
        let closed = session.shutdown().await;
        outcome.and(closed)
    });
    if let Some(id) = saved {
        let hint = std::env::args_os()
            .next()
            .and_then(|bin| cli.resume_command(&bin, id.to_string()));
        match hint {
            Some(command) => eprintln!("Resume here with {command}"),
            None => eprintln!("Saved session {id}"),
        }
    }
    result
}

impl Cli {
    fn resume_command(&self, bin: &OsStr, id: String) -> Option<String> {
        let mut words = vec![bin.to_str()?.to_owned(), "--resume".to_owned(), id];
        if self.cwd != Path::new(".") {
            words.push(format!("--cwd={}", self.cwd.to_str()?));
        }
        if let Some(root) = &self.state_dir {
            words.push(format!("--state-dir={}", root.to_str()?));
        }
        if let Some(config) = &self.config {
            words.push(format!("--config={}", config.to_str()?));
        }
        // Never turn a one-off opt-in into a persistent command. Preserve an
        // explicit opt-out, even when the config enables unrestricted access.
        if self.yolo == Some(false) {
            words.push("--yolo=false".into());
        }
        if words.iter().any(|s| s.contains(char::is_control)) {
            return None;
        }
        shlex::try_join(words.iter().map(String::as_str)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resume_hint_round_trips_checkout_paths_and_never_repeats_yolo() {
        for flag in ["--yolo", "--yolo=false"] {
            let initial = Cli::parse_from([
                "narwhal",
                flag,
                "-C",
                "another repo",
                "--state-dir",
                "saves & copies",
                "--config",
                "a'b.toml",
            ]);
            let hint = initial
                .resume_command(OsStr::new("path with spaces/narwhal"), "123abc".into())
                .unwrap();
            let resumed = Cli::parse_from(shlex::split(&hint).unwrap());
            assert_eq!(resumed.cwd, initial.cwd);
            assert_eq!(resumed.state_dir, initial.state_dir);
            assert_eq!(resumed.config, initial.config);
            assert_eq!(resumed.resume, Some(Some("123abc".into())));
            assert_eq!(
                resumed.yolo,
                if flag == "--yolo" { None } else { Some(false) }
            );
        }
    }
}
