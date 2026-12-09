//! Who an MCP request is attributed to in the activity log.

/// First non-blank of: the tool's `actor` argument; the value of the env var
/// named by `mcp.actor_env`; `<client name>:<proc id>`; `agent:<proc id>`.
pub fn resolve_actor(
    arg: Option<&str>,
    env_value: Option<String>,
    client_name: Option<&str>,
    proc_id: &str,
) -> String {
    let nonblank = |s: &str| !s.trim().is_empty();
    if let Some(a) = arg.filter(|a| nonblank(a)) {
        return a.trim().to_string();
    }
    if let Some(e) = env_value.filter(|e| nonblank(e)) {
        return e.trim().to_string();
    }
    match client_name.filter(|c| nonblank(c)) {
        Some(c) => format!("{}:{proc_id}", c.trim()),
        None => format!("agent:{proc_id}"),
    }
}

/// Short id for this MCP server process, used when nothing better names it.
pub fn new_proc_id() -> String {
    // The random tail of a UUIDv7 (the head is a timestamp shared by processes
    // started in the same millisecond).
    uuid::Uuid::now_v7().simple().to_string()[24..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arg_wins() {
        assert_eq!(
            resolve_actor(
                Some("me"),
                Some("env".into()),
                Some("claude-code"),
                "abcd1234"
            ),
            "me"
        );
    }

    #[test]
    fn env_beats_client() {
        assert_eq!(
            resolve_actor(None, Some("sess-1".into()), Some("claude-code"), "abcd1234"),
            "sess-1"
        );
    }

    #[test]
    fn client_name_used() {
        assert_eq!(
            resolve_actor(None, None, Some("claude-code"), "abcd1234"),
            "claude-code:abcd1234"
        );
    }

    #[test]
    fn empty_strings_skipped() {
        assert_eq!(
            resolve_actor(Some(""), Some("".into()), Some(""), "abcd1234"),
            "agent:abcd1234"
        );
        assert_eq!(
            resolve_actor(Some("  "), None, Some("cc"), "abcd1234"),
            "cc:abcd1234"
        );
    }

    #[test]
    fn last_resort_agent_prefix() {
        assert_eq!(
            resolve_actor(None, None, None, "abcd1234"),
            "agent:abcd1234"
        );
    }

    #[test]
    fn proc_id_is_short() {
        assert_eq!(new_proc_id().len(), 8);
    }
}
