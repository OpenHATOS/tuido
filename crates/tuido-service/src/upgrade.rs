//! Detects that the running binary was replaced on disk (an upgrade).

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

/// Identity of an executable file: changes when an installer replaces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime_ns: i128,
}

/// None if `path` is missing or has no execute bit (mode & 0o111 == 0).
pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let m = std::fs::metadata(path).ok()?;
    if m.mode() & 0o111 == 0 {
        return None;
    }
    Some(Fingerprint {
        dev: m.dev(),
        ino: m.ino(),
        len: m.size(),
        mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
    })
}

/// How long a changed binary must stay unchanged before we trust it.
pub const SETTLE: Duration = Duration::from_secs(2);

pub struct Watcher {
    baseline: Fingerprint,
    rejected: Option<Fingerprint>,
}

impl Watcher {
    pub fn new(baseline: Fingerprint) -> Watcher {
        Watcher {
            baseline,
            rejected: None,
        }
    }

    /// Some(now) when `now` is present, differs from the baseline, and is not rejected.
    pub fn changed(&self, now: Option<Fingerprint>) -> Option<Fingerprint> {
        now.filter(|n| *n != self.baseline && Some(*n) != self.rejected)
    }

    /// Never report `fp` again (its exec failed).
    pub fn reject(&mut self, fp: Fingerprint) {
        self.rejected = Some(fp);
    }
}

/// Tick every `interval`. On a change, sleep `settle` and return the
/// fingerprint only if it is unchanged; otherwise keep ticking.
pub async fn wait_for_upgrade(
    path: &Path,
    w: &Watcher,
    interval: Duration,
    settle: Duration,
) -> Fingerprint {
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(seen) = w.changed(fingerprint(path)) else {
            continue;
        };
        tokio::time::sleep(settle).await;
        if w.changed(fingerprint(path)) == Some(seen) {
            return seen;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    /// Replace `target` the way an installer does: write a sibling, rename over.
    fn replace(target: &Path, mode: u32, body: &str) {
        let tmp = target.with_extension("new");
        fs::write(&tmp, body).unwrap();
        fs::set_permissions(&tmp, Permissions::from_mode(mode)).unwrap();
        fs::rename(&tmp, target).unwrap();
    }

    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bin");
        replace(&p, 0o755, "v1");
        (dir, p)
    }

    #[test]
    fn replaced_file_is_a_change() {
        let (_d, p) = setup();
        let old = fingerprint(&p).unwrap();
        let w = Watcher::new(old);
        replace(&p, 0o755, "version two");
        let new = fingerprint(&p).unwrap();
        assert_eq!(w.changed(Some(new)), Some(new));
        assert_ne!(new.ino, old.ino);
    }

    #[test]
    fn same_file_is_not_a_change() {
        let (_d, p) = setup();
        let old = fingerprint(&p).unwrap();
        let w = Watcher::new(old);
        assert_eq!(w.changed(Some(old)), None);
    }

    #[test]
    fn missing_or_non_executable_is_not_a_change() {
        let (d, p) = setup();
        assert_eq!(fingerprint(&d.path().join("nope")), None);
        let w = Watcher::new(fingerprint(&p).unwrap());
        replace(&p, 0o644, "not executable");
        let now = fingerprint(&p);
        assert_eq!(now, None);
        assert_eq!(w.changed(now), None);
    }

    #[test]
    fn rejected_fingerprint_is_not_reported_again() {
        let (_d, p) = setup();
        let mut w = Watcher::new(fingerprint(&p).unwrap());
        replace(&p, 0o755, "version two");
        let new = fingerprint(&p).unwrap();
        w.reject(new);
        assert_eq!(w.changed(Some(new)), None);
        replace(&p, 0o755, "version three!");
        let newer = fingerprint(&p).unwrap();
        assert_eq!(w.changed(Some(newer)), Some(newer));
    }

    #[tokio::test]
    async fn settle_waits_for_a_stable_file() {
        let (_d, p) = setup();
        let w = Watcher::new(fingerprint(&p).unwrap());
        let p2 = p.clone();
        let h = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            replace(&p2, 0o755, "second");
            tokio::time::sleep(Duration::from_millis(150)).await;
            replace(&p2, 0o755, "third version");
        });
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_upgrade(
                &p,
                &w,
                Duration::from_millis(50),
                Duration::from_millis(300),
            ),
        )
        .await
        .unwrap();
        h.await.unwrap();
        assert_eq!(Some(got), fingerprint(&p));
    }

    #[tokio::test]
    async fn wait_returns_after_a_change() {
        let (_d, p) = setup();
        let w = Watcher::new(fingerprint(&p).unwrap());
        replace(&p, 0o755, "changed");
        let got = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_upgrade(
                &p,
                &w,
                Duration::from_millis(50),
                Duration::from_millis(100),
            ),
        )
        .await
        .unwrap();
        assert_eq!(Some(got), fingerprint(&p));
    }
}
