//! `tuido-service`: owns `~/.tuido/tuido.db` and serves clients on `~/.tuido/tuido.sock`.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tuido_core::exec::check_exec_format;
use tuido_core::telemetry::{self, LocalLog};
use tuido_core::{config, paths};
use tuido_service::ServiceError;
use tuido_service::herdr::{HcCli, Herdr};
use tuido_service::ideas::IdeasSetup;
use tuido_service::server::{ServeOptions, Stop, acquire_lock, bind, serve};
use tuido_service::store::Store;
use tuido_service::upgrade::{SETTLE, Watcher, fingerprint, wait_for_upgrade};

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
    // Captured first: once an upgrade replaces the file, /proc/self/exe
    // names the deleted inode, not the new binary.
    let exe = std::env::current_exe()?;
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    let paths = paths::Paths::resolve()?;
    paths::bootstrap(&paths)?;
    let cfg = config::load(&paths.config)?;

    if args.daemon {
        // The child runs telemetry::init; validate here so a bad [otel] fails the parent.
        cfg.otel.settings()?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.log)?;
        Command::new(&exe)
            .env("TUIDO_HOME", &paths.home)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .spawn()?;
        return Ok(());
    }

    // Outside any runtime; dropped when `run` returns (after the serve
    // runtime is gone), which flushes and shuts the exporters down.
    let _telemetry = telemetry::init(
        &cfg,
        "tuido-service",
        LocalLog::Stderr {
            default_level: "info",
            ansi: std::io::IsTerminal::is_terminal(&std::io::stderr()),
        },
    )?;

    // No fingerprint (no execute bit, or the file is gone): never watch.
    let mut watcher = fingerprint(&exe).map(Watcher::new);
    let interval = cfg.service.upgrade_check();
    // Held across iterations. `File` is O_CLOEXEC, so a successful exec
    // releases the flock and the new image normally re-acquires it with the
    // same pid. Not guaranteed: a client auto-starting in the gap can win the
    // flock, the exec'd image then exits AlreadyRunning, and another pid
    // serves the new binary.
    let lock = acquire_lock(&paths.lock)?;
    loop {
        let store = Store::open(&paths.db)?;
        let rt = tokio::runtime::Runtime::new()?;
        let result = rt.block_on(async {
            let listener = bind(&paths.socket).await?;
            tracing::info!(socket = %paths.socket.display(), "tuido-service listening");
            let mut term = signal(SignalKind::terminate())?;
            let signalled = async move {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
                Stop::Shutdown
            };
            let upgraded = async {
                match (&watcher, interval) {
                    (Some(w), Some(every)) => {
                        Stop::Upgrade(wait_for_upgrade(&exe, w, every, SETTLE).await)
                    }
                    _ => std::future::pending().await,
                }
            };
            let stop = async {
                tokio::select! {
                    why = signalled => why,
                    why = upgraded => why,
                }
            };
            // Built per iteration: the GC and hc watcher tasks live on this
            // runtime and die with it. hc is re-detected each time (2 s cap).
            let herdr = HcCli::detect(&cfg.hc)
                .await
                .map(|h| Arc::new(h) as Arc<dyn Herdr>);
            tracing::info!(hc = herdr.is_some(), "hc integration");
            let options = ServeOptions {
                gc_tick: Duration::from_secs(30),
                timeout: cfg.agents.timeout(),
                herdr,
                ideas: Some(IdeasSetup {
                    dir: paths.home.join("ideas"),
                    config: cfg.ideas.clone(),
                }),
            };
            serve(listener, store, options, stop).await
        });
        let _ = std::fs::remove_file(&paths.socket);
        // `serve` has already closed every connection and the store (clients
        // see the connection close and reconnect). This drops what is left:
        // async tasks are cancelled at their next yield; only blocking work
        // is waited on, up to 2 s.
        rt.shutdown_timeout(Duration::from_secs(2));
        match result {
            Ok(Stop::Upgrade(fp)) => {
                tracing::info!("upgrading: exec {}", exe.display());
                // Batched spans and metrics would die with this image. Flush,
                // not shutdown: a failed exec keeps exporting.
                telemetry::flush();
                // `exec` runs non-ELF files with /bin/sh (execvp's ENOEXEC
                // fallback), so refuse those rather than become a shell.
                let err = match check_exec_format(&exe) {
                    Ok(()) => Command::new(&exe).args(&argv).exec(),
                    Err(e) => e,
                };
                // Still the same process, still holding the lock: keep serving.
                tracing::error!("upgrade failed: {err}");
                if let Some(w) = watcher.as_mut() {
                    w.reject(fp);
                }
            }
            other => {
                // Clear the pid while still holding the lock, so a stale pid
                // never outlives a clean shutdown.
                let _ = lock.set_len(0);
                tracing::info!("tuido-service stopped");
                return other.map(|_| ());
            }
        }
    }
}
