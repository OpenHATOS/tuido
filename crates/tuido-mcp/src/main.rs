//! `tuido-mcp`: stdio MCP server. Configure it in Claude Code as `tuido-mcp`.

use anyhow::Context;
use rmcp::ServiceExt;
use tuido_core::{config, context, paths};
use tuido_mcp::actor::new_proc_id;
use tuido_mcp::server::TuidoMcp;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let paths = paths::Paths::resolve()?;
    paths::bootstrap(&paths)?;
    let cfg = config::load(&paths.config)?;

    // stdout is the MCP channel: log to stderr only.
    let filter = tracing_subscriber::EnvFilter::try_from_env("TUIDO_LOG").unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(cfg.log.level.as_deref().unwrap_or("warn"))
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let cwd = std::env::current_dir().context("cannot read current directory")?;
    let key = context::resolve(&cwd);
    tracing::info!(project = %key.project, branch = ?key.branch, "tuido-mcp starting");

    // The service is not contacted here: each tool call connects on demand.
    let server = TuidoMcp::new(key, paths, cfg, new_proc_id());
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
