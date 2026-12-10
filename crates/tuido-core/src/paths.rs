//! Location of tuido's data directory (`~/.tuido`) and first-run bootstrap.

use std::ffi::OsString;
use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

use crate::config::DEFAULT_CONFIG;
use crate::{Error, Result};

/// File and socket locations for one Tuido instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub home: PathBuf,
    pub config: PathBuf,
    pub db: PathBuf,
    pub socket: PathBuf,
    pub log: PathBuf,
    pub lock: PathBuf,
    rack_managed: bool,
}

impl Paths {
    pub fn from_home(home: PathBuf) -> Paths {
        Paths {
            config: home.join("config.toml"),
            db: home.join("tuido.db"),
            socket: home.join("tuido.sock"),
            log: home.join("tuido.log"),
            lock: home.join("serve.lock"),
            home,
            rack_managed: false,
        }
    }

    /// Explicit Tuido home, then Hat Rack app data, then `~/.tuido`.
    pub fn resolve() -> Result<Paths> {
        resolve_environment(
            std::env::var_os("TUIDO_HOME"),
            std::env::var_os("HATOS_APP_DATA_DIR"),
            std::env::var_os("XDG_RUNTIME_DIR"),
            std::env::home_dir(),
        )
    }

    /// Whether this instance uses the app data directory supplied by Hat Rack.
    pub fn rack_managed(&self) -> bool {
        self.rack_managed
    }
}

fn resolve_environment(
    tuido_home: Option<OsString>,
    rack_home: Option<OsString>,
    runtime: Option<OsString>,
    user_home: Option<PathBuf>,
) -> Result<Paths> {
    let rack_home = rack_home.filter(|home| std::path::Path::new(home).is_absolute());
    let data_home = tuido_home
        .filter(|home| !home.is_empty())
        .or_else(|| rack_home.clone());
    let mut paths = resolve_from(data_home, user_home)?;
    paths.rack_managed = rack_home
        .as_deref()
        .is_some_and(|home| paths.home == std::path::Path::new(home));
    if paths.rack_managed
        && let Some(runtime) = runtime.map(PathBuf::from).filter(|dir| dir.is_absolute())
    {
        paths.socket = runtime.join("tuido.sock");
    }
    Ok(paths)
}

/// Pure form of [`Paths::resolve`], for tests.
pub fn resolve_from(tuido_home: Option<OsString>, user_home: Option<PathBuf>) -> Result<Paths> {
    match (tuido_home.filter(|h| !h.is_empty()), user_home) {
        (Some(h), _) => Ok(Paths::from_home(h.into())),
        (None, Some(u)) => Ok(Paths::from_home(u.join(".tuido"))),
        (None, None) => Err(Error::NoHome),
    }
}

/// Create the data directory (mode 0700) and a default `config.toml` if they
/// are missing. Never overwrites an existing config. Does not touch the DB.
pub fn bootstrap(paths: &Paths) -> Result<()> {
    if !paths.home.exists() {
        if let Some(parent) = paths.home.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match DirBuilder::new().mode(0o700).create(&paths.home) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&paths.config)
    {
        Ok(mut f) => f.write_all(DEFAULT_CONFIG.as_bytes())?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::config::{Config, DEFAULT_CONFIG};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn rack_launch_and_daemon_share_the_runtime_socket() {
        let rack_home = Some(OsString::from("/stored/tuido"));
        let runtime = Some(OsString::from("/run/user/42"));
        let launch = resolve_environment(None, rack_home.clone(), runtime.clone(), None).unwrap();
        let daemon =
            resolve_environment(rack_home.clone(), rack_home.clone(), runtime.clone(), None)
                .unwrap();
        assert_eq!(launch, daemon);
        assert!(launch.rack_managed());
        assert_eq!(launch.db, PathBuf::from("/stored/tuido/tuido.db"));
        assert_eq!(launch.socket, PathBuf::from("/run/user/42/tuido.sock"));

        let explicit =
            resolve_environment(Some("/other".into()), rack_home, runtime, None).unwrap();
        assert!(!explicit.rack_managed());
        assert_eq!(explicit.socket, PathBuf::from("/other/tuido.sock"));
    }

    #[test]
    fn resolve_prefers_tuido_home() {
        let p = resolve_from(Some("/x".into()), Some("/h".into())).unwrap();
        assert_eq!(p.home, PathBuf::from("/x"));
        assert_eq!(p.config, PathBuf::from("/x/config.toml"));
        assert_eq!(p.db, PathBuf::from("/x/tuido.db"));
        assert_eq!(p.socket, PathBuf::from("/x/tuido.sock"));
        assert_eq!(p.log, PathBuf::from("/x/tuido.log"));
        assert_eq!(p.lock, PathBuf::from("/x/serve.lock"));
    }

    #[test]
    fn resolve_defaults_to_dot_tuido() {
        let p = resolve_from(None, Some("/h".into())).unwrap();
        assert_eq!(p.home, PathBuf::from("/h/.tuido"));
        let p = resolve_from(Some("".into()), Some("/h".into())).unwrap();
        assert_eq!(p.home, PathBuf::from("/h/.tuido"));
    }

    #[test]
    fn resolve_without_home_errors() {
        assert!(matches!(resolve_from(None, None), Err(Error::NoHome)));
    }

    #[test]
    fn bootstrap_creates_dir_and_config() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(tmp.path().join("a/b/.tuido"));
        bootstrap(&paths).unwrap();
        let mode = std::fs::metadata(&paths.home).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(
            std::fs::read_to_string(&paths.config).unwrap(),
            DEFAULT_CONFIG
        );
        assert!(!paths.db.exists(), "bootstrap must not create the db");
    }

    #[test]
    fn bootstrap_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(tmp.path().join(".tuido"));
        bootstrap(&paths).unwrap();
        bootstrap(&paths).unwrap();
        assert_eq!(
            std::fs::read_to_string(&paths.config).unwrap(),
            DEFAULT_CONFIG
        );
    }

    #[test]
    fn bootstrap_keeps_existing_config() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(tmp.path().join(".tuido"));
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::write(&paths.config, "version = 1\n# mine\n").unwrap();
        bootstrap(&paths).unwrap();
        bootstrap(&paths).unwrap();
        assert_eq!(
            std::fs::read_to_string(&paths.config).unwrap(),
            "version = 1\n# mine\n"
        );
    }

    #[test]
    fn default_config_parses() {
        assert_eq!(toml::from_str::<Config>(DEFAULT_CONFIG).unwrap().version, 1);
    }
}
