use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use impartial_narwhal::mcp;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(hide = true)]
    McpBridge { socket: PathBuf },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::McpBridge { socket } => mcp::relay(&socket),
    }
}
