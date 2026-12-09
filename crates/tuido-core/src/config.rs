//! `~/.tuido/config.toml`: loading and the default file written by bootstrap.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{Error, Result};

/// Written to `config.toml` by `paths::bootstrap` when the file is missing.
pub const DEFAULT_CONFIG: &str = r#"# tuido configuration. Unknown keys are ignored.
version = 1

[service]
# Binary used to auto-start the service.
# Default: tuido-service next to the running executable, then PATH.
# path = "/usr/local/bin/tuido-service"

[mcp]
# Name of an env var whose value identifies the agent in the activity log.
# actor_env = "MY_AGENT_SESSION_ID"

[log]
# level = "info"

[tui]
# theme = "default"
"#;

/// Parsed configuration. Every field has a default; unknown keys are ignored
/// so older binaries tolerate newer config files.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub service: ServiceConfig,
    pub mcp: McpConfig,
    pub log: LogConfig,
    pub tui: TuiConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct ServiceConfig {
    /// Binary to spawn for auto-start. See `client::locate_service_binary`.
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Env var whose value names the agent in the activity log.
    pub actor_env: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    pub level: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct TuiConfig {}

/// Load `path`; a missing file yields `Config::default()`.
pub fn load(path: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e.into()),
    };
    toml::from_str(&text).map_err(|source| Error::Config {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    #[test]
    fn load_missing_is_default() {
        let tmp = tempfile::tempdir().unwrap();
        let c = load(&tmp.path().join("config.toml")).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn load_ignores_unknown_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(&p, "version = 1\nfuture = true\n[tui]\nx = 1\n").unwrap();
        assert_eq!(load(&p).unwrap().version, 1);
    }

    #[test]
    fn load_reads_known_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(
            &p,
            "[service]\npath = \"/opt/ts\"\n[mcp]\nactor_env = \"SID\"\n",
        )
        .unwrap();
        let c = load(&p).unwrap();
        assert_eq!(c.service.path.as_deref(), Some(Path::new("/opt/ts")));
        assert_eq!(c.mcp.actor_env.as_deref(), Some("SID"));
    }

    #[test]
    fn load_malformed_reports_path() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(&p, "version = = 1").unwrap();
        let err = load(&p).unwrap_err();
        assert!(err.to_string().contains(&p.display().to_string()));
        match err {
            Error::Config { path, .. } => assert_eq!(path, p),
            other => panic!("expected Config error, got {other:?}"),
        }
    }
}
