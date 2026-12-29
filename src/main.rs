mod ui;

use std::{io::IsTerminal, path::PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use impartial_narwhal::{config::Config, mcp, session::Session, store::Store};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Work in this checkout.
    #[arg(short = 'C', long, default_value = ".", global = true)]
    cwd: PathBuf,
    /// Disable native permission checks for all agents on this launch, including on resume.
    /// Use --yolo=false to force native permissions. Only enable in trusted workspaces.
    #[arg(long,num_args=0..=1,require_equals=true,default_missing_value="true")]
    yolo: Option<bool>,
    /// Read permissions and the initial roster from a TOML file.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Resume the most recent session in this checkout or select one by ID prefix.
    #[arg(short, long, num_args = 0..=1, default_missing_value = "latest")]
    resume: Option<String>,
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
    let root = match cli.state_dir {
        Some(dir) => dir,
        None => dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .context("no state directory, pass --state-dir")?
            .join("narwhal/sessions"),
    };
    if matches!(cli.command, Some(Command::Sessions)) {
        let sessions = Store::list(&root, &cwd)?;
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
    let store = match cli.resume {
        Some(prefix) => Store::resume(&root, &cwd, &prefix)?,
        None => Store::create(&root, &cwd, config)?,
    };
    let id = store.id.simple();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(async {
        let mut session = Session::open(store, std::env::current_exe()?, policy)?;
        let outcome = ui::run(&mut session).await;
        let closed = session.shutdown().await;
        outcome.and(closed)
    });
    eprintln!("Resume here with narwhal --resume {id}");
    result
}
