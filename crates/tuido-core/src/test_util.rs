//! Test helpers shared across crates (feature `test-util`).

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// Create the executable `path` holding `contents`, written by a child
/// process so this process never holds a write fd on it.
///
/// Writing a file in a multi-threaded test and then executing it races with
/// any other thread's fork: the forked child inherits the write fd until it
/// execs, and executing a file that is open for writing fails with ETXTBSY
/// ("Text file busy"). A file written by `cat` in its own process has no
/// writer left once `cat` exits.
pub fn write_executable(path: &Path, contents: impl AsRef<[u8]>) {
    let mut cat = Command::new("sh")
        .args(["-c", "cat > \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn sh");
    cat.stdin
        .take()
        .expect("stdin")
        .write_all(contents.as_ref())
        .expect("write to cat");
    assert!(cat.wait().expect("wait for cat").success(), "cat failed");
    set_mode(path, 0o755);
}

/// Copy `from` to the executable `to` with `cp`, for the same reason as
/// [`write_executable`].
pub fn copy_executable(from: &Path, to: &Path) {
    let st = Command::new("cp")
        .arg(from)
        .arg(to)
        .status()
        .expect("spawn cp");
    assert!(st.success(), "cp failed");
    set_mode(to, 0o755);
}

/// chmod by path; opens no fd.
fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_script_runs() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s");
        write_executable(&p, b"#!/bin/sh\necho hi\n");
        let out = Command::new(&p).output().unwrap();
        assert_eq!(out.stdout, b"hi\n");
        let c = dir.path().join("c");
        copy_executable(&p, &c);
        assert_eq!(Command::new(&c).output().unwrap().stdout, b"hi\n");
    }
}
