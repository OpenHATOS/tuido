//! `tuido`: TUI (no arguments) and CLI for the tuido todo list.

mod cli;
mod commands;
mod editor;
mod tui;

use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use tuido_core::{config, context, paths};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tuido: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cli = cli::Cli::parse();
    let paths = paths::Paths::resolve()?;
    paths::bootstrap(&paths)?;
    let config = config::load(&paths.config)?;
    let cwd = std::env::current_dir().context("cannot read current directory")?;
    let mut key = context::resolve(&cwd);
    if let Some(b) = cli.branch {
        key.branch = Some(b);
    }
    let rt = if paths.rack_managed() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
    } else {
        tokio::runtime::Runtime::new()?
    };
    rt.block_on(async {
        match cli.command {
            None => {
                let restore = tui::Restore {
                    select: cli.select,
                    restarted: cli.restarted,
                };
                tui::run(paths, config, key, restore).await
            }
            Some(cmd) => commands::run(cmd, &paths, &config, key).await,
        }
    })
}
