//! `tuido`: TUI (no arguments) and CLI for the tuido todo list.

mod cli;
mod commands;
mod editor;
mod tui;

use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::Instrument as _;
use tuido_core::telemetry::{self, LocalLog};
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
    // Outside any runtime; declared before `rt`, so it drops after it.
    let _telemetry = telemetry::init(&config, "tuido", LocalLog::Off)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        match cli.command {
            None => {
                let restore = tui::Restore {
                    select: cli.select,
                    restarted: cli.restarted,
                };
                tui::run(paths, config, key, restore).await
            }
            Some(cmd) => {
                let name = commands::command_name(&cmd);
                let span = tracing::info_span!(
                    "command",
                    otel.name = %format!("tuido {name}"),
                    command = name,
                    outcome = tracing::field::Empty,
                );
                let result = commands::run(cmd, &paths, &config, key)
                    .instrument(span.clone())
                    .await;
                // Never the error text: it can name a todo.
                span.record("outcome", if result.is_ok() { "ok" } else { "error" });
                result
            }
        }
    })
}
