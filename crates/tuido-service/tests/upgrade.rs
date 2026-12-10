//! The service re-execs itself when its binary is replaced on disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokio::time::timeout;
use tuido_core::client::{EventStream, ServiceClient};
use tuido_core::model::ListKey;
use tuido_core::paths::Paths;
use tuido_core::protocol::{Event, PROTOCOL_VERSION, Request, Response};
use tuido_core::test_util::{copy_executable, write_executable};

/// A temp dir on the target disk: each test copies the ~60 MB debug binary
/// twice, too much for a tmpfs `/tmp` with a per-user quota.
fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// A copied service binary running in a temp home, killed on drop.
struct Svc {
    tmp: tempfile::TempDir,
    bin: PathBuf,
    paths: Paths,
    child: Child,
}

impl Svc {
    async fn start() -> Svc {
        let tmp = tempdir();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("tuido-service");
        // Never written in-process: see `write_executable` on ETXTBSY.
        copy_executable(Path::new(env!("CARGO_BIN_EXE_tuido-service")), &bin);

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("config.toml"),
            "[service]\nupgrade_check_secs = 1\n[hc]\nenabled = false\n",
        )
        .unwrap();
        let paths = Paths::from_home(home.clone());

        let log = fs::File::create(tmp.path().join("svc.log")).unwrap();
        let child = Command::new(&bin)
            .env("TUIDO_HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let svc = Svc {
            tmp,
            bin,
            paths,
            child,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while ServiceClient::connect(&svc.paths).await.is_err() {
            assert!(Instant::now() < deadline, "service did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        svc
    }

    /// Install a new binary the way an installer does: write a sibling, rename over.
    /// The service execs it, so it is written by a child process (ETXTBSY).
    fn replace_with(&self, new_binary: NewBinary) {
        let new = self.bin.with_file_name(".new");
        match new_binary {
            NewBinary::Real => {
                copy_executable(Path::new(env!("CARGO_BIN_EXE_tuido-service")), &new)
            }
            NewBinary::Garbage => write_executable(&new, b"not a binary\n"),
        }
        fs::rename(&new, &self.bin).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.tmp.path().join("svc.log")).unwrap_or_default()
    }

    fn lock_pid(&self) -> u32 {
        fs::read_to_string(&self.paths.lock)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    async fn subscribe(&self, branch: &str) -> EventStream {
        ServiceClient::connect(&self.paths)
            .await
            .unwrap()
            .subscribe("t", key(branch))
            .await
            .unwrap()
    }
}

impl Drop for Svc {
    fn drop(&mut self) {
        // Same pid after exec, so this stops whichever binary is running now.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn key(b: &str) -> ListKey {
    ListKey {
        project: "/r/.git".into(),
        branch: Some(b.into()),
    }
}

enum NewBinary {
    /// A fresh copy of the real service binary.
    Real,
    /// An executable file that is not a valid executable format.
    Garbage,
}

async fn next_event(s: &mut EventStream) -> Event {
    timeout(Duration::from_secs(15), s.next())
        .await
        .expect("no event within 15 s")
        .expect("stream closed")
        .unwrap()
}

#[tokio::test]
async fn restarts_in_place_on_new_binary() {
    let mut svc = Svc::start().await;
    let mut sub = svc.subscribe("main").await;
    svc.replace_with(NewBinary::Real);

    assert_eq!(next_event(&mut sub).await, Event::Restarting);

    let deadline = Instant::now() + Duration::from_secs(10);
    let protocol = loop {
        if let Ok(mut c) = ServiceClient::connect(&svc.paths).await
            && let Ok(Response::Version { protocol }) = c.call("t", Request::Version).await
        {
            break protocol;
        }
        assert!(
            Instant::now() < deadline,
            "service did not come back:\n{}",
            svc.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(protocol, PROTOCOL_VERSION);
    let log = svc.log();
    assert!(log.contains("upgrading: exec"), "{log}");
    // A failed exec falls back to serving too; prove it did not happen.
    assert!(!log.contains("upgrade failed"), "{log}");
    assert_eq!(log.matches("tuido-service listening").count(), 2, "{log}");
    // The running image is the new file, not the replaced (deleted) inode.
    let image = fs::read_link(format!("/proc/{}/exe", svc.child.id())).unwrap();
    assert_eq!(image, svc.bin, "process still runs the old image");
    assert_eq!(svc.lock_pid(), svc.child.id());
    assert!(
        svc.child.try_wait().unwrap().is_none(),
        "same process, still running"
    );
}

#[tokio::test]
async fn restarting_reaches_every_list() {
    let svc = Svc::start().await;
    let mut a = svc.subscribe("main").await;
    let mut b = svc.subscribe("other").await;
    svc.replace_with(NewBinary::Real);
    assert_eq!(next_event(&mut a).await, Event::Restarting);
    assert_eq!(next_event(&mut b).await, Event::Restarting);
}

#[tokio::test]
async fn failed_exec_keeps_serving() {
    let mut svc = Svc::start().await;
    svc.replace_with(NewBinary::Garbage);

    let deadline = Instant::now() + Duration::from_secs(15);
    while !svc.log().contains("upgrade failed") {
        assert!(
            Instant::now() < deadline,
            "no failure logged:\n{}",
            svc.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(mut c) = ServiceClient::connect(&svc.paths).await
            && let Ok(Response::Pong) = c.call("t", Request::Ping).await
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "service stopped serving:\n{}",
            svc.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        svc.log().matches("upgrade failed").count(),
        1,
        "the same file is not retried:\n{}",
        svc.log()
    );
    assert_eq!(svc.lock_pid(), svc.child.id());
    assert!(svc.child.try_wait().unwrap().is_none());
}
