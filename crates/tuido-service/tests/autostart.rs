use tuido_core::client::ensure_running;
use tuido_core::config::Config;
use tuido_core::paths::Paths;
use tuido_core::protocol::{Request, Response};

#[tokio::test]
async fn ensure_running_starts_the_real_service() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().join("home"));
    let mut cfg = Config::default();
    cfg.service.path = Some(env!("CARGO_BIN_EXE_tuido-service").into());
    // The service reads its own config: tests never run a real hc.
    std::fs::create_dir_all(&paths.home).unwrap();
    std::fs::write(&paths.config, "[hc]\nenabled = false\n").unwrap();

    let mut c = ensure_running(&paths, &cfg).await.unwrap();
    assert_eq!(c.call("t", Request::Ping).await.unwrap(), Response::Pong);
    assert!(paths.db.exists());

    // The lock file names the daemon; stop it so the test leaves nothing behind.
    let pid = std::fs::read_to_string(&paths.lock).unwrap();
    let pid = pid.trim();
    assert!(
        pid.parse::<u32>().is_ok(),
        "lock should hold a pid, got {pid:?}"
    );
    std::process::Command::new("kill")
        .args(["-TERM", pid])
        .status()
        .unwrap();

    // A clean shutdown removes the socket and clears the pid, so a later
    // `kill $(cat serve.lock)` cannot hit an unrelated process.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while paths.socket.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !paths.socket.exists(),
        "socket should be removed on shutdown"
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        std::fs::read_to_string(&paths.lock).unwrap(),
        "",
        "pid should be cleared"
    );
}
