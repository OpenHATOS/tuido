//! Editing long text in the user's `$EDITOR`.

use std::process::Command;

use anyhow::{Context, Result, bail};

/// Edit `initial` in `$EDITOR` (or `vi`). `None` if left unchanged.
pub fn edit(initial: &str) -> Result<Option<String>> {
    let editor = std::env::var("EDITOR")
        .ok()
        .filter(|e| !e.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string());
    edit_with(&editor, initial)
}

/// Run `editor` (split on whitespace, the file path appended) on a temp
/// file holding `initial`. Fails if it exits non-zero. Returns the new text
/// with one trailing newline trimmed, or `None` if that equals `initial`
/// (also trimmed).
pub fn edit_with(editor: &str, initial: &str) -> Result<Option<String>> {
    let file = tempfile::Builder::new()
        .prefix("tuido-")
        .suffix(".md")
        .tempfile()
        .context("cannot create a temp file")?;
    std::fs::write(file.path(), initial)?;
    let mut parts = editor.split_whitespace();
    let Some(program) = parts.next() else {
        bail!("no editor set");
    };
    let status = Command::new(program)
        .args(parts)
        .arg(file.path())
        .status()
        .with_context(|| format!("cannot run editor {program:?}"))?;
    if !status.success() {
        bail!("editor {program:?} exited with {status}");
    }
    let text = std::fs::read_to_string(file.path())?;
    // Editors like vi add a final newline on save; trim it before comparing,
    // so opening and saving without changes isn't reported as an edit.
    let new = text.strip_suffix('\n').unwrap_or(&text);
    let old = initial.strip_suffix('\n').unwrap_or(initial);
    if new == old {
        return Ok(None);
    }
    Ok(Some(new.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_with_runs_editor_and_detects_change() {
        assert_eq!(
            edit_with("sed -i s/old/new/", "old text\n")
                .unwrap()
                .as_deref(),
            Some("new text")
        );
        assert_eq!(edit_with("true", "same").unwrap(), None);
        assert!(edit_with("false", "x").is_err());
    }

    /// vi and vim add a final newline on save; opening a description and
    /// quitting with `:wq` is not an edit.
    #[test]
    fn saving_unchanged_text_with_final_newline_is_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("add-newline");
        std::fs::write(&script, "#!/bin/sh\necho >> \"$1\"\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        assert_eq!(
            edit_with(script.to_str().unwrap(), "Cover the CLI.").unwrap(),
            None
        );
    }
}
