//! Connector-owned preflight: the cheap `initialize`-only handshake and the
//! live auth round-trip. Which program to start for an agent is the caller's
//! [`ResolveAgent`] (ADR-0073); the `doctor` CLI (in yokai) renders these into its
//! checklist; it owns presentation, this owns the facts.

use crate::launch::ResolveAgent;
use crate::outcome::{AuthMethodInfo, StopReason, TurnErrorKind};
use crate::{progress_channel, AgentConnector, NativeAcpConnector, PermissionMode, TurnRequest};
use std::path::Path;
use std::sync::Arc;

/// Outcome of a live auth round-trip: one tiny capped turn through the real
/// connector. The only honest auth check, since credentials live inside the
/// agent's adapter, not anywhere we can read.
pub struct AuthProbe {
    /// The agent ran a turn and reported no error.
    pub responded: bool,
    /// The agent ran but reported an error (usually a login/credential problem).
    pub agent_error: bool,
    /// Reported cost of the probe turn, if the agent emitted `usage_update`.
    pub cost_usd: Option<f64>,
    /// Why the probe failed: the agent's error when it ran but failed (e.g. the
    /// login message), or why the turn could not run at all (sanitized).
    pub error: Option<String>,
    /// Typed cause when the probe failed (e.g. [`TurnErrorKind::AuthRequired`]).
    pub error_kind: Option<TurnErrorKind>,
    /// The probe's stop reason, when the agent answered the prompt.
    pub stop_reason: Option<StopReason>,
    /// Login methods the agent advertised — what to show when the probe failed
    /// with [`TurnErrorKind::AuthRequired`]. Tori never runs a login itself.
    pub auth_methods: Vec<AuthMethodInfo>,
}

/// What the agent says about itself in `initialize`, read with
/// [`handshake`]. No session is opened, no prompt sent, nothing charged.
#[derive(Debug, Clone)]
pub struct Handshake {
    /// The protocol version the agent answered (Tori accepts only 1; anything
    /// else is a [`crate::ToriError`] of kind
    /// [`TurnErrorKind::UnsupportedProtocolVersion`] instead).
    pub protocol_version: u16,
    /// The agent's `agentInfo` name and version, when it sends them (sanitized).
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    /// How to log in to the agent (display only).
    pub auth_methods: Vec<AuthMethodInfo>,
    /// Advertised session capabilities that matter for reattach and close.
    pub can_resume: bool,
    pub can_load: bool,
    pub can_close: bool,
}

/// Start the agent's adapter, run `initialize` only, and report what the agent
/// advertised — the cheap way for doctor/preflight to show login methods.
/// Fails with a [`crate::ToriError`] (inside the `anyhow::Error`) of kind
/// `AgentNotFound`, `ExitedDuringStartup`, `UnsupportedProtocolVersion`,
/// `Timeout`, … when the handshake cannot complete.
pub async fn handshake(resolver: &dyn ResolveAgent, agent: &str) -> anyhow::Result<Handshake> {
    crate::native_acp::handshake_facts(resolver, agent).await
}

/// Run one trivial capped turn (`"reply READY"`, approve-all) to prove auth
/// end-to-end. Costs a fraction of a cent.
pub async fn auth_probe(resolver: Arc<dyn ResolveAgent>, agent: &str, repo: &Path) -> AuthProbe {
    let connector = NativeAcpConnector::new(resolver);
    let (tx, mut rx) = progress_channel();
    // Drain events so the bounded channel cannot retain a full turn in RAM.
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let req = TurnRequest {
        repo: repo.to_path_buf(),
        agent: agent.to_string(),
        model: None,
        effort: None,
        session_options: Default::default(),
        timeout: Some(std::time::Duration::from_secs(120)),
        prompt: "Reply with the single word READY and do nothing else.".to_string(),
        // A probe only reads/replies; approving all keeps it from stalling.
        permission: PermissionMode::ApproveAll,
        live_session_path: None,
        live_session_role: None,
        resume_session_id: None,
        keep_open: None,
        images: Default::default(),
        continuation_prompt: None,
        cancel: None,
    };
    let result = connector.run_turn(req, tx).await;
    let _ = drain.await;
    match result {
        Ok(s) if !s.is_error => AuthProbe {
            responded: true,
            agent_error: false,
            cost_usd: s.cost_usd,
            error: None,
            error_kind: None,
            stop_reason: s.stop_reason,
            auth_methods: s.auth_methods,
        },
        Ok(s) => AuthProbe {
            responded: false,
            agent_error: true,
            cost_usd: None,
            // Already sanitized by the connector; carries the login instruction.
            error: s.error,
            error_kind: s.error_kind,
            stop_reason: s.stop_reason,
            auth_methods: s.auth_methods,
        },
        Err(e) => AuthProbe {
            responded: false,
            agent_error: false,
            cost_usd: None,
            error_kind: e.downcast_ref::<crate::ToriError>().map(|t| t.kind),
            error: Some(e.to_string()),
            stop_reason: None,
            auth_methods: Vec::new(),
        },
    }
}
