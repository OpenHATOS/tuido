//! Work out which list the current directory belongs to, from git.
//!
//! See `docs/data-model.md` ("List keys") for the rules.

use std::path::Path;
use std::process::Command;

use crate::model::ListKey;

/// Prefix of project keys for directories outside any git repository.
pub const PATH_PREFIX: &str = "path:";

/// Resolve the list key for `cwd`. Never fails: without git (or outside a
/// repo) it falls back to a `path:<canonical cwd>` key with no branch.
pub fn resolve(cwd: &Path) -> ListKey {
    resolve_with(cwd, "git")
}

/// [`resolve`] using a specific git executable (for tests).
pub fn resolve_with(cwd: &Path, git: &str) -> ListKey {
    git_key(cwd, git).unwrap_or_else(|| {
        let dir = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        ListKey {
            project: format!("{PATH_PREFIX}{}", dir.display()),
            branch: None,
        }
    })
}

fn git_key(cwd: &Path, git: &str) -> Option<ListKey> {
    // Plain `--git-common-dir` (not `--path-format=absolute`, git >= 2.31) may
    // be relative to `cwd`; joining handles both forms. Anything but a single
    // line means an unexpected git; fall back rather than mis-key.
    let common = run(cwd, git, &["rev-parse", "--git-common-dir"])?;
    if common.lines().count() != 1 {
        return None;
    }
    let project = cwd.join(common).canonicalize().ok()?;
    let branch = match run(cwd, git, &["symbolic-ref", "--short", "-q", "HEAD"]) {
        Some(b) => b,
        None => format!(
            "detached@{}",
            run(cwd, git, &["rev-parse", "--short", "HEAD"])?
        ),
    };
    Some(ListKey {
        project: project.display().to_string(),
        branch: Some(branch),
    })
}

/// Run git in `cwd`; `Some(trimmed stdout)` on success with non-empty output.
fn run(cwd: &Path, git: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(git)
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

impl ListKey {
    /// Short human name for headers: `parent/repo` for git projects, the
    /// directory name for `path:` keys.
    pub fn display_name(&self) -> String {
        if let Some(p) = self.project.strip_prefix(PATH_PREFIX) {
            return Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string());
        }
        let mut repo = Path::new(&self.project);
        if repo.file_name().is_some_and(|n| n == ".git") {
            repo = repo.parent().unwrap_or(repo);
        }
        let parts: Vec<_> = repo
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                _ => None,
            })
            .rev()
            .take(2)
            .collect();
        if parts.is_empty() {
            // `/` or `/.git`: no name to show, so show the path.
            return self.project.clone();
        }
        parts.into_iter().rev().collect::<Vec<_>>().join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ceiling = dir.parent().unwrap();
        let st = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CEILING_DIRECTORIES", ceiling)
            .output()
            .unwrap();
        assert!(
            st.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        (tmp, dir)
    }

    fn commit(dir: &Path) {
        git(dir, &["commit", "-q", "--allow-empty", "-m", "x"]);
    }

    #[test]
    fn unborn_repo_reports_branch() {
        let (_t, dir) = repo();
        let k = resolve(&dir);
        assert_eq!(k.branch.as_deref(), Some("main"));
        assert!(k.project.ends_with(".git"), "{}", k.project);
    }

    #[test]
    fn branch_with_slash() {
        let (_t, dir) = repo();
        commit(&dir);
        git(&dir, &["checkout", "-q", "-b", "feat/auth"]);
        assert_eq!(resolve(&dir).branch.as_deref(), Some("feat/auth"));
    }

    #[test]
    fn subdirectory_same_key() {
        let (_t, dir) = repo();
        std::fs::create_dir(dir.join("sub")).unwrap();
        assert_eq!(resolve(&dir.join("sub")), resolve(&dir));
    }

    #[test]
    fn worktree_shares_project() {
        let (t, dir) = repo();
        commit(&dir);
        git(&dir, &["worktree", "add", "-q", "../wt", "-b", "other"]);
        let main = resolve(&dir);
        let wt = resolve(&t.path().join("wt"));
        assert_eq!(wt.project, main.project);
        assert_eq!(wt.branch.as_deref(), Some("other"));
    }

    #[test]
    fn detached_head() {
        let (_t, dir) = repo();
        commit(&dir);
        git(&dir, &["checkout", "-q", "--detach"]);
        let b = resolve(&dir).branch.unwrap();
        assert!(b.starts_with("detached@"), "{b}");
        assert!(b.len() > "detached@".len());
    }

    #[test]
    fn outside_repo_falls_back_to_path() {
        let tmp = tempfile::tempdir().unwrap();
        let canon = tmp.path().canonicalize().unwrap();
        let k = resolve_with(tmp.path(), "git");
        // tempdir may sit inside some outer repo on odd machines; ceiling via env isn't possible here,
        // so only assert when git itself agrees we're outside a repo.
        let inside = Command::new("git")
            .args(["rev-parse"])
            .current_dir(tmp.path())
            .output()
            .unwrap()
            .status
            .success();
        if !inside {
            assert_eq!(k.project, format!("path:{}", canon.display()));
            assert_eq!(k.branch, None);
        }
    }

    #[test]
    fn missing_git_binary_falls_back() {
        let (_t, dir) = repo();
        let k = resolve_with(&dir, "definitely-not-git");
        assert_eq!(
            k.project,
            format!("path:{}", dir.canonicalize().unwrap().display())
        );
        assert_eq!(k.branch, None);
    }

    /// git < 2.31 does not know `--path-format=absolute`: `rev-parse` echoes the
    /// unknown flag and prints `--git-common-dir` relative to the cwd.
    #[test]
    fn old_git_without_path_format() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let fake = tmp.path().join("old-git");
        crate::test_util::write_executable(
            &fake,
            "#!/bin/sh\nshift 2\ncase \"$1\" in\n  rev-parse) shift; for a in \"$@\"; do case \"$a\" in\n    --git-common-dir) echo .git ;;\n    --short) ;;\n    HEAD) echo abc1234 ;;\n    *) echo \"$a\" ;;\n  esac; done ;;\n  symbolic-ref) echo main ;;\nesac\n",
        );
        let k = resolve_with(&dir, fake.to_str().unwrap());
        assert_eq!(
            k.project,
            dir.join(".git")
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        );
        assert_eq!(k.branch.as_deref(), Some("main"));
    }

    #[test]
    fn display_names() {
        let git_key = ListKey {
            project: "/home/u/projects/hatos/tuido/.git".into(),
            branch: Some("main".into()),
        };
        assert_eq!(git_key.display_name(), "hatos/tuido");
        let path_key = ListKey {
            project: "path:/tmp/scratch".into(),
            branch: None,
        };
        assert_eq!(path_key.display_name(), "scratch");
    }

    /// A repo directly under `/` has no parent name; the root is not one.
    #[test]
    fn display_name_of_a_repo_at_the_root_has_no_double_slash() {
        let key = |p: &str| ListKey {
            project: p.into(),
            branch: None,
        };
        assert_eq!(key("/r/.git").display_name(), "r");
        assert_eq!(key("/r").display_name(), "r");
        assert_eq!(key("/a/r/.git").display_name(), "a/r");
        assert_eq!(key("/").display_name(), "/");
        assert_eq!(key("/.git").display_name(), "/.git");
    }
}
