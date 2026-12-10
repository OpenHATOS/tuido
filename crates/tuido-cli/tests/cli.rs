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
fn init_uses_rack_directory_without_a_tuido_home_override() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let rack = tmp.path().join("rack-data");
    let override_home = tmp.path().join("override");
    let init = |tuido_home: Option<&std::path::Path>| {
        let mut command = tuido();
        command
            .arg("init")
            .env_remove("TUIDO_HOME")
            .env("HOME", &home)
            .env("HATOS_APP_DATA_DIR", &rack);
        if let Some(path) = tuido_home {
            command.env("TUIDO_HOME", path);
        }
        let out = command.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    init(None);
    assert!(rack.join("config.toml").is_file());
    assert!(!home.join(".tuido").exists());
    init(Some(&override_home));
    assert!(override_home.join("config.toml").is_file());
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

/// The real `tuido-service`, next to the `tuido` binary. `cargo test -p
/// tuido-cli` doesn't build other packages' binaries, so build it if needed.
fn service_bin() -> std::path::PathBuf {
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_tuido")).with_file_name("tuido-service");
    if !bin.exists() {
        let ok = Command::new(env!("CARGO"))
            .args(["build", "-p", "tuido-service"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "building tuido-service failed");
    }
    bin
}

/// Stops the auto-started service even if the test fails.
struct Home {
    tmp: tempfile::TempDir,
}

impl Home {
    fn new() -> Home {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("h");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[service]\npath = {:?}\n",
                service_bin().display().to_string()
            ),
        )
        .unwrap();
        Home { tmp }
    }

    fn run(&self, args: &[&str], stdin: Option<&str>) -> std::process::Output {
        self.run_env(args, stdin, &[])
    }

    fn run_env(
        &self,
        args: &[&str],
        stdin: Option<&str>,
        env: &[(&str, &std::path::Path)],
    ) -> std::process::Output {
        use std::io::Write;
        let mut child = tuido()
            .args(args)
            .envs(env.iter().copied())
            .env("TUIDO_HOME", self.tmp.path().join("h"))
            .current_dir(self.tmp.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        if let Some(text) = stdin {
            pipe.write_all(text.as_bytes()).unwrap();
        }
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str], stdin: Option<&str>) -> String {
        let out = self.run(args, stdin);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let lock = self.tmp.path().join("h").join("serve.lock");
        if let Ok(pid) = std::fs::read_to_string(lock)
            && !pid.trim().is_empty()
        {
            let _ = Command::new("kill").args(["-TERM", pid.trim()]).status();
        }
    }
}

/// `added <short id>  <title>` → short id.
fn added_id(out: &str) -> String {
    out.split_whitespace().nth(1).unwrap().to_string()
}

#[test]
fn block_search_describe_end_to_end() {
    let h = Home::new();
    let oauth = added_id(&h.ok(&["add", "OAuth callback"], None));
    let secret = added_id(&h.ok(&["add", "Get secret", "--blocks", &oauth], None));
    let ls = h.ok(&["ls"], None);
    assert!(ls.contains("[!] OAuth callback"), "{ls}");
    assert!(ls.contains("waiting on: Get secret"), "{ls}");
    let done = h.run(&["done", &oauth], None);
    assert!(!done.status.success());
    assert!(String::from_utf8_lossy(&done.stderr).contains("waiting on"));
    h.ok(&["describe", &secret], Some("rotate keys"));
    let found = h.ok(&["search", "rotate"], None);
    assert!(found.contains("Get secret"), "{found}");
    let show = h.ok(&["show", &secret], None);
    assert!(show.contains("rotate keys"), "{show}");
    assert!(show.contains("blocks:"), "{show}");
}

#[test]
fn notes_edit_then_print() {
    let h = Home::new();
    let script = h.tmp.path().join("editor.sh");
    tuido_core::test_util::write_executable(&script, b"#!/bin/sh\nprintf 'idea one\\n' > \"$1\"\n");
    let out = h.run_env(&["notes", "edit"], None, &[("EDITOR", &script)]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("notes saved"));
    assert_eq!(h.ok(&["notes"], None), "idea one\n");
}
