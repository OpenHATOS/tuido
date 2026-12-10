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
# Seconds between checks for a newly installed tuido-service binary; 0 turns it off.
# upgrade_check_secs = 15

[mcp]
# Name of an env var whose value identifies the agent in the activity log.
# actor_env = "MY_AGENT_SESSION_ID"

[log]
# level = "info"

# OpenTelemetry export of spans, metrics and logs. Off unless endpoint is set.
[otel]
# endpoint = "http://localhost:4318"
# protocol = "http/protobuf"   # or "grpc" (then usually :4317)
# headers = { "x-api-key" = "…" }
# sample_ratio = 1.0

[tui]
# theme = "default"

[hc]
# enabled = true          # false disables all hc integration
# path = "hc"             # hc binary

[agents]
# heartbeat_secs = 60
# timeout_secs = 300      # gone after this long without a heartbeat

[ideas]
# Command that starts the brainstorming helper agent (needs hc). Split like a
# shell would; {file} is the draft's path and {batch} the batch id.
# helper_command = "claude \"/superpowers:brainstorming Brainstorm the ideas in {file} into tuido tasks for this branch. You are a planner: add and update todos, don't start them. Call finish_ideas when the user is happy.\""
"#;

/// Parsed configuration. Every field has a default; unknown keys are ignored
/// so older binaries tolerate newer config files.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub service: ServiceConfig,
    pub mcp: McpConfig,
    pub log: LogConfig,
    pub otel: OtelConfig,
    pub tui: TuiConfig,
    pub hc: HcConfig,
    pub agents: AgentsConfig,
    pub ideas: IdeasConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct ServiceConfig {
    /// Binary to spawn for auto-start. See `client::locate_service_binary`.
    pub path: Option<PathBuf>,
    /// Seconds between checks for a newly installed service binary; 0 turns
    /// the check off. Unset means 15.
    pub upgrade_check_secs: Option<u64>,
}

impl ServiceConfig {
    /// Interval between upgrade checks, or `None` when disabled.
    pub fn upgrade_check(&self) -> Option<std::time::Duration> {
        match self.upgrade_check_secs {
            None => Some(std::time::Duration::from_secs(15)),
            Some(0) => None,
            Some(n) => Some(std::time::Duration::from_secs(n)),
        }
    }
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

/// `[hc]`: herdr (`hc`) integration.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct HcConfig {
    /// `false` disables all hc integration. Unset means on.
    pub enabled: Option<bool>,
    /// The `hc` binary. Unset means `hc` from PATH.
    pub path: Option<PathBuf>,
}

/// `[ideas]`: the brainstorming helper agent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct IdeasConfig {
    /// Command line of the helper; unset means [`DEFAULT_HELPER_COMMAND`].
    pub helper_command: Option<String>,
}

/// The helper command when `[ideas] helper_command` is unset.
pub const DEFAULT_HELPER_COMMAND: &str = r#"claude "/superpowers:brainstorming Brainstorm the ideas in {file} into tuido tasks for this branch. You are a planner: add and update todos, don't start them. Call finish_ideas when the user is happy.""#;

impl IdeasConfig {
    /// The helper's argv: the command split like a shell would (double and
    /// single quotes, backslash escapes), then `{file}` and `{batch}`
    /// substituted inside each word, so a path with spaces stays one word.
    pub fn helper_argv(&self, file: &Path, batch: &str) -> Result<Vec<String>> {
        let cmd = self
            .helper_command
            .as_deref()
            .unwrap_or(DEFAULT_HELPER_COMMAND);
        let file = file.to_string_lossy();
        let words = split_words(cmd)?;
        if words.is_empty() {
            return Err(Error::Invalid("ideas.helper_command is empty".into()));
        }
        Ok(words
            .into_iter()
            .map(|w| w.replace("{file}", &file).replace("{batch}", batch))
            .collect())
    }
}

/// A minimal shell-words splitter: whitespace separates words; `'…'` is
/// literal; `"…"` allows `\"` and `\\`; outside single quotes a backslash
/// escapes the next character.
fn split_words(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => cur.push(c),
                        None => {
                            return Err(Error::Invalid("unbalanced ' in helper_command".into()));
                        }
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e @ ('"' | '\\')) => cur.push(e),
                            Some(e) => {
                                cur.push('\\');
                                cur.push(e);
                            }
                            None => {
                                return Err(Error::Invalid(
                                    "unbalanced \" in helper_command".into(),
                                ));
                            }
                        },
                        Some(c) => cur.push(c),
                        None => {
                            return Err(Error::Invalid("unbalanced \" in helper_command".into()));
                        }
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(e) => cur.push(e),
                    None => cur.push('\\'),
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

/// `[agents]`: liveness timing.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    pub heartbeat_secs: Option<u64>,
    pub timeout_secs: Option<u64>,
}

impl AgentsConfig {
    /// Interval between heartbeats; default 60 s.
    pub fn heartbeat(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.heartbeat_secs.unwrap_or(60))
    }

    /// Silence after which an agent is gone; default 300 s.
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.timeout_secs.unwrap_or(300))
    }
}

/// `[otel]`: OpenTelemetry export. Off unless `endpoint` is set.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct OtelConfig {
    pub endpoint: Option<String>,
    pub protocol: OtelProtocol,
    pub headers: std::collections::BTreeMap<String, String>,
    pub sample_ratio: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub enum OtelProtocol {
    #[default]
    #[serde(rename = "http/protobuf")]
    HttpProtobuf,
    #[serde(rename = "grpc")]
    Grpc,
}

/// Validated `[otel]` settings; only exists when export is on.
#[derive(Debug, Clone, PartialEq)]
pub struct OtelSettings {
    /// Collector endpoint with any trailing `/` trimmed.
    pub endpoint: String,
    pub protocol: OtelProtocol,
    pub headers: std::collections::BTreeMap<String, String>,
    pub sample_ratio: f64,
}

impl OtelConfig {
    /// `Ok(None)` when the endpoint is unset or blank. `Err(Error::Telemetry)`
    /// for an `https://` or non-http endpoint, a ratio outside 0..=1 or NaN,
    /// or an empty header name.
    pub fn settings(&self) -> Result<Option<OtelSettings>> {
        let Some(endpoint) = self.endpoint.as_deref().map(str::trim) else {
            return Ok(None);
        };
        if endpoint.is_empty() {
            return Ok(None);
        }
        if endpoint.starts_with("https://") {
            return Err(Error::Telemetry(
                "https:// endpoints are not supported; point endpoint at a local plain-http collector"
                    .into(),
            ));
        }
        let rest = endpoint.strip_prefix("http://").unwrap_or("");
        if rest.is_empty() {
            return Err(Error::Telemetry(format!(
                "endpoint {endpoint:?} must start with http:// and name a host"
            )));
        }
        let sample_ratio = self.sample_ratio.unwrap_or(1.0);
        if !(0.0..=1.0).contains(&sample_ratio) {
            return Err(Error::Telemetry(format!(
                "sample_ratio {sample_ratio} must be between 0 and 1"
            )));
        }
        if self.headers.keys().any(|k| k.trim().is_empty()) {
            return Err(Error::Telemetry("header names must not be empty".into()));
        }
        Ok(Some(OtelSettings {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            protocol: self.protocol,
            headers: self.headers.clone(),
            sample_ratio,
        }))
    }
}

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
    fn upgrade_check_defaults_and_disables() {
        use std::time::Duration;
        assert_eq!(
            Config::default().service.upgrade_check(),
            Some(Duration::from_secs(15))
        );
        let c: Config = toml::from_str("[service]\nupgrade_check_secs = 0\n").unwrap();
        assert_eq!(c.service.upgrade_check(), None);
        let c: Config = toml::from_str("[service]\nupgrade_check_secs = 1\n").unwrap();
        assert_eq!(c.service.upgrade_check(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn agents_defaults_are_60_and_300() {
        use std::time::Duration;
        let c = Config::default();
        assert_eq!(c.agents.heartbeat(), Duration::from_secs(60));
        assert_eq!(c.agents.timeout(), Duration::from_secs(300));
        let c: Config =
            toml::from_str("[agents]\nheartbeat_secs = 5\ntimeout_secs = 20\n").unwrap();
        assert_eq!(c.agents.heartbeat(), Duration::from_secs(5));
        assert_eq!(c.agents.timeout(), Duration::from_secs(20));
    }

    #[test]
    fn default_config_parses_with_hc_and_agents() {
        assert!(DEFAULT_CONFIG.contains("[hc]"));
        assert!(DEFAULT_CONFIG.contains("[agents]"));
        let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(c.hc, HcConfig::default());
        assert_eq!(c.agents, AgentsConfig::default());
        let c: Config = toml::from_str("[hc]\nenabled = false\npath = \"/x/hc\"\n").unwrap();
        assert_eq!(c.hc.enabled, Some(false));
        assert_eq!(c.hc.path, Some(PathBuf::from("/x/hc")));
    }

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

    fn otel(text: &str) -> OtelConfig {
        toml::from_str::<Config>(text).unwrap().otel
    }

    #[test]
    fn default_config_parses_with_otel_off() {
        let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert!(DEFAULT_CONFIG.contains("[otel]"));
        assert!(DEFAULT_CONFIG.contains("# endpoint = \"http://localhost:4318\""));
        assert_eq!(c.otel.settings().unwrap(), None);
    }

    #[test]
    fn otel_full_section_parses() {
        let o = otel(
            "[otel]\nendpoint = \"http://c:4317/\"\nprotocol = \"grpc\"\nheaders = { \"x-api-key\" = \"k\" }\nsample_ratio = 0.25\n",
        );
        let s = o.settings().unwrap().unwrap();
        assert_eq!(s.endpoint, "http://c:4317");
        assert_eq!(s.protocol, OtelProtocol::Grpc);
        assert_eq!(s.headers["x-api-key"], "k");
        assert_eq!(s.sample_ratio, 0.25);
    }

    #[test]
    fn otel_blank_endpoint_is_off() {
        assert_eq!(
            otel("[otel]\nendpoint = \"  \"\n").settings().unwrap(),
            None
        );
    }

    #[test]
    fn otel_defaults_are_http_and_ratio_one() {
        let s = otel("[otel]\nendpoint = \"http://x:4318\"\n")
            .settings()
            .unwrap()
            .unwrap();
        assert_eq!(s.protocol, OtelProtocol::HttpProtobuf);
        assert_eq!(s.sample_ratio, 1.0);
        assert!(s.headers.is_empty());
    }

    #[test]
    fn otel_rejects_bad_values() {
        let with = |endpoint: &str, ratio: f64| OtelConfig {
            endpoint: Some(endpoint.into()),
            sample_ratio: Some(ratio),
            ..Default::default()
        };
        let e = with("https://x", 1.0).settings().unwrap_err();
        assert!(matches!(e, Error::Telemetry(_)));
        assert!(e.to_string().contains("collector"));
        assert!(with("ftp://x", 1.0).settings().is_err());
        assert!(with("http://x", 1.5).settings().is_err());
        assert!(with("http://x", -0.1).settings().is_err());
        assert!(with("http://x", f64::NAN).settings().is_err());
        let mut o = with("http://x", 1.0);
        o.headers.insert(" ".into(), "v".into());
        assert!(o.settings().is_err());
    }

    #[test]
    fn otel_unknown_protocol_fails_load() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(&p, "[otel]\nprotocol = \"udp\"\n").unwrap();
        assert!(matches!(load(&p), Err(Error::Config { .. })));
    }

    #[test]
    fn helper_argv_substitutes_and_splits() {
        let d = IdeasConfig::default();
        let argv = d.helper_argv(Path::new("/h/ideas/b 1.md"), "b1").unwrap();
        assert_eq!(argv.len(), 2);
        assert_eq!(argv[0], "claude");
        assert!(argv[1].starts_with(
            "/superpowers:brainstorming Brainstorm the ideas in /h/ideas/b 1.md into"
        ));
        assert!(argv[1].ends_with("when the user is happy."));
        let c = IdeasConfig {
            helper_command: Some(
                r#"my-agent --batch={batch} 'a "b" c' "d \"e\"" f\ g {file}"#.into(),
            ),
        };
        let argv = c.helper_argv(Path::new("/x.md"), "B").unwrap();
        assert_eq!(
            argv,
            [
                "my-agent",
                "--batch=B",
                r#"a "b" c"#,
                r#"d "e""#,
                "f g",
                "/x.md"
            ]
        );
    }

    #[test]
    fn helper_argv_unbalanced_quote_invalid() {
        for bad in [r#"claude "oops"#, "claude 'oops", r#"claude "a\"#, ""] {
            let c = IdeasConfig {
                helper_command: Some(bad.into()),
            };
            let e = c.helper_argv(Path::new("/x"), "b").unwrap_err();
            assert!(matches!(e, Error::Invalid(_)), "{bad:?}: {e:?}");
        }
    }

    #[test]
    fn default_config_has_commented_ideas_block() {
        assert!(DEFAULT_CONFIG.contains("[ideas]"));
        let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(c.ideas, IdeasConfig::default());
    }
}
