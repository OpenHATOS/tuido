//! `tuido-mcp`: stdio MCP server. Configure it in Claude Code as `tuido-mcp`.

use anyhow::Context;
use rmcp::ServiceExt;
use tuido_core::telemetry::{self, LocalLog};
use tuido_core::{config, context, paths};
use tuido_mcp::actor::new_proc_id;
use tuido_mcp::lifecycle;
use tuido_mcp::server::TuidoMcp;

fn main() {
    if let Err(e) = start() {
        eprintln!("tuido-mcp: {e:#}");
        std::process::exit(1);
    }
}

fn start() -> anyhow::Result<()> {
    let paths = paths::Paths::resolve()?;
    paths::bootstrap(&paths)?;
    let cfg = config::load(&paths.config)?;

    // stdout is the MCP channel: log to stderr only. Initialised outside any
    // runtime; the guard drops after the runtime, flushing the exporters.
    let _telemetry = telemetry::init(
        &cfg,
        "tuido-mcp",
        LocalLog::Stderr {
            default_level: "warn",
            ansi: false,
        },
    )?;

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")?
        .block_on(run(paths, cfg))
}

async fn run(paths: paths::Paths, cfg: config::Config) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("cannot read current directory")?;
    let key = context::resolve(&cwd);
    tracing::info!(project = %key.project, branch = ?key.branch, "tuido-mcp starting");

    // The service is not contacted here: each tool call connects on demand.
    let every = lifecycle::heartbeat_override(std::env::var("TUIDO_HEARTBEAT_MS").ok().as_deref())
        .unwrap_or_else(|| cfg.agents.heartbeat());
    let mut server = TuidoMcp::new(key, paths, cfg, new_proc_id());
    if lifecycle::idea_batch_from(|k| std::env::var(k).ok()).is_some() {
        server = server.as_helper();
    }
    let heartbeat = tokio::spawn(lifecycle::heartbeat_loop(server.clone(), every));
    let running = server.clone().serve(rmcp::transport::stdio()).await?;
    let waited = running.waiting().await;
    heartbeat.abort();
    let _ = heartbeat.await;
    lifecycle::deregister(&server, std::time::Duration::from_secs(1)).await;
    waited?;
    Ok(())
}
