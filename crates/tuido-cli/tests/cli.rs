use std::process::Command;

fn tuido() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tuido"))
}

#[test]
fn init_creates_home() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    let out = tuido()
        .arg("init")
        .env("TUIDO_HOME", &home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config = home.join("config.toml");
    assert!(config.exists());
    assert!(String::from_utf8_lossy(&out.stdout).contains(&config.display().to_string()));
}

#[test]
fn ls_fails_cleanly_without_service() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[service]\npath = \"/nonexistent/tuido-service\"\n",
    )
    .unwrap();
    let out = tuido()
        .arg("ls")
        .env("TUIDO_HOME", &home)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("tuido:"), "{err}");
    assert!(err.contains("service unavailable"), "{err}");
    assert!(!err.contains("panicked"), "{err}");
}
