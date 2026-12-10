//! `tuido-mcp`: stdio MCP server. Configure it in Claude Code as `tuido-mcp`.

use anyhow::Context;
use rmcp::ServiceExt;
use tuido_core::telemetry::{self, LocalLog};
use tuido_core::{config, context, paths};
use tuido_mcp::actor::new_proc_id;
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
    let server = TuidoMcp::new(key, paths, cfg, new_proc_id());
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
