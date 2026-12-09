//! `tuido-service`: owns `~/.tuido/tuido.db` and serves clients on `~/.tuido/tuido.sock`.

use std::fs::OpenOptions;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};

use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tuido_core::{config, paths};
use tuido_service::ServiceError;
use tuido_service::server::{acquire_lock, bind, serve};
use tuido_service::store::Store;

#[derive(Parser)]
#[command(
    version,
    about = "tuido background service (single writer of the todo database)"
)]
struct Args {
    /// Detach and run in the background, logging to ~/.tuido/tuido.log.
    #[arg(long)]
    daemon: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tuido-service: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), ServiceError> {
    let paths = paths::Paths::resolve()?;
    paths::bootstrap(&paths)?;
    let cfg = config::load(&paths.config)?;

    if args.daemon {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.log)?;
        Command::new(std::env::current_exe()?)
            .env("TUIDO_HOME", &paths.home)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .spawn()?;
        return Ok(());
    }

    let filter = tracing_subscriber::EnvFilter::try_from_env("TUIDO_LOG").unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(cfg.log.level.as_deref().unwrap_or("info"))
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();

    let lock = acquire_lock(&paths.lock)?;
    let store = Store::open(&paths.db)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let listener = bind(&paths.socket).await?;
        tracing::info!(socket = %paths.socket.display(), "tuido-service listening");
        let mut term = signal(SignalKind::terminate())?;
        let shutdown = async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        };
        let result = serve(listener, store, shutdown).await;
        let _ = std::fs::remove_file(&paths.socket);
        // Clear the pid while still holding the lock, so a stale pid never
        // outlives a clean shutdown.
        let _ = lock.set_len(0);
        tracing::info!("tuido-service stopped");
        result
    })
}
