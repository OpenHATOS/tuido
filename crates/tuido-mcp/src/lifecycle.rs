//! This process as an agent: register, heartbeat, deregister.

use std::time::Duration;

use tuido_core::client::ServiceClient;
use tuido_core::protocol::{ErrorCode, Request};

use crate::server::TuidoMcp;

/// Heartbeat interval override in milliseconds. Undocumented, test-only;
/// anything that isn't a positive integer is ignored.
pub fn heartbeat_override(raw: Option<&str>) -> Option<Duration> {
    let ms: u64 = raw?.trim().parse().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// The brainstorming batch this process was started for, if any.
pub fn idea_batch_from(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    env("TUIDO_IDEA_BATCH").filter(|v| !v.trim().is_empty())
}

/// The `RegisterAgent` request for this process, reading the environment
/// through `env` so tests don't touch the process environment.
pub fn registration_from(server: &TuidoMcp, env: impl Fn(&str) -> Option<String>) -> Request {
    let nonblank = |name: &str| env(name).filter(|v| !v.trim().is_empty());
    Request::RegisterAgent {
        agent_id: server.proc_id().to_string(),
        key: server.list_key().clone(),
        pid: std::process::id(),
        host_pid: std::os::unix::process::parent_id(),
        hc_terminal: nonblank("HC_TERMINAL_ID"),
        idea_batch: idea_batch_from(&env),
    }
}

pub fn registration(server: &TuidoMcp) -> Request {
    registration_from(server, |k| std::env::var(k).ok())
}

/// Send one lifecycle request without starting the service.
async fn send(server: &TuidoMcp, req: Request) -> tuido_core::Result<()> {
    let mut client = ServiceClient::connect(server.paths()).await?;
    client
        .call_as(&server.agent_actor(), Some(server.proc_id()), req)
        .await?;
    Ok(())
}

/// Register, then heartbeat every `every`; re-register when the service
/// doesn't know this agent. An unreachable service is retried next tick.
pub async fn heartbeat_loop(server: TuidoMcp, every: Duration) {
    // Registering before `initialize` would store `agent:<id>` as the actor.
    server.wait_for_client(Duration::from_secs(10)).await;
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // The first tick completes immediately: that is the registration.
        tick.tick().await;
        let req = if server.registered() {
            Request::Heartbeat {
                agent_id: server.proc_id().to_string(),
            }
        } else {
            registration(&server)
        };
        match send(&server, req).await {
            Ok(()) => server.set_registered(true),
            Err(tuido_core::Error::Service(e)) if e.code == ErrorCode::NotFound => {
                tracing::debug!("service does not know this agent; registering again");
                server.set_registered(false);
                if send(&server, registration(&server)).await.is_ok() {
                    server.set_registered(true);
                }
            }
            Err(e) => tracing::debug!(error = %e, "agent heartbeat failed"),
        }
    }
}

/// Tell the service this agent is leaving, giving up after `limit`.
pub async fn deregister(server: &TuidoMcp, limit: Duration) {
    let req = Request::DeregisterAgent {
        agent_id: server.proc_id().to_string(),
    };
    match tokio::time::timeout(limit, send(server, req)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::debug!(error = %e, "deregister failed"),
        Err(_) => tracing::debug!("deregister timed out"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuido_core::config::Config;
    use tuido_core::model::ListKey;
    use tuido_core::paths::Paths;

    fn server() -> TuidoMcp {
        TuidoMcp::new(
            ListKey {
                project: "/p/.git".into(),
                branch: Some("main".into()),
            },
            Paths::from_home("/nonexistent/home".into()),
            Config::default(),
            "abc123".into(),
        )
    }

    #[test]
    fn registration_reads_hc_terminal() {
        let s = server();
        let req = registration_from(&s, |k| match k {
            "HC_TERMINAL_ID" => Some("t99".into()),
            "TUIDO_IDEA_BATCH" => Some("  ".into()),
            _ => None,
        });
        let Request::RegisterAgent {
            agent_id,
            hc_terminal,
            idea_batch,
            host_pid,
            ..
        } = req
        else {
            panic!("not a RegisterAgent");
        };
        assert_eq!(agent_id, "abc123");
        assert_eq!(hc_terminal.as_deref(), Some("t99"));
        assert_eq!(idea_batch, None);
        assert_eq!(host_pid, std::os::unix::process::parent_id());
        let none = registration_from(&s, |_| None);
        assert!(matches!(
            none,
            Request::RegisterAgent {
                hc_terminal: None,
                ..
            }
        ));
    }

    #[test]
    fn heartbeat_override_ignores_junk_and_zero() {
        assert_eq!(
            heartbeat_override(Some("200")),
            Some(Duration::from_millis(200))
        );
        assert_eq!(heartbeat_override(Some("0")), None);
        assert_eq!(heartbeat_override(Some("abc")), None);
        assert_eq!(heartbeat_override(None), None);
    }
}
