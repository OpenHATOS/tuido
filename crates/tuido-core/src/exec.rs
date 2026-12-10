//! Guard for `exec`: refuse files the kernel would not run directly.
//!
//! `std::os::unix::process::CommandExt::exec` uses `execvp`, which on ENOEXEC
//! falls back to running the file with `/bin/sh`. Re-exec'ing a damaged
//! upgrade would then replace this process with a shell instead of failing,
//! so callers check the format first.

use std::io::{self, Read};
use std::path::Path;

/// Ok if `path` starts with an ELF header (`\x7fELF`) or a shebang (`#!`).
/// Otherwise an `InvalidData` error saying `not an executable format`, or the
/// error from opening or reading the file.
pub fn check_exec_format(path: &Path) -> io::Result<()> {
    let mut head = [0u8; 4];
    let mut n = 0;
    let mut f = std::fs::File::open(path)?;
    while n < head.len() {
        match f.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let head = &head[..n];
    if head.starts_with(b"\x7fELF") || head.starts_with(b"#!") {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: not an executable format", path.display()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(body: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, body).unwrap();
        (dir, p)
    }

    #[test]
    fn elf_is_ok() {
        let (_d, p) = file(b"\x7fELF\x02\x01\x01\0rest");
        check_exec_format(&p).unwrap();
    }

    #[test]
    fn shebang_is_ok() {
        let (_d, p) = file(b"#!/bin/sh\necho hi\n");
        check_exec_format(&p).unwrap();
    }

    #[test]
    fn text_is_invalid_data() {
        let (_d, p) = file(b"not a binary\n");
        let e = check_exec_format(&p).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("not an executable format"), "{e}");
    }

    #[test]
    fn short_file_is_invalid_data() {
        let (_d, p) = file(b"#");
        let e = check_exec_format(&p).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn missing_file_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let e = check_exec_format(&d.path().join("nope")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
