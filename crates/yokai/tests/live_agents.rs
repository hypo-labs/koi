//! Live smokes against real agents, resolved the way a run resolves them (ADR-0073): the
//! developer's ACP binary on PATH, else a `koi agents install` record. Ignored by default: each
//! spawns a real agent, so it needs the agent installed and logged in, network, and a fraction
//! of a cent. Run one with
//!   cargo test -p yokai --test live_agents live_cursor_smoke -- --ignored --nocapture
//! The prompt asks for one word under the read-only posture, so nothing is changed.

use std::sync::Arc;
use std::time::Duration;
use tori::{
    progress_channel, AgentConnector, NativeAcpConnector, PermissionMode, TurnRequest, TurnSummary,
};

async fn live_smoke(agent: &str, model: Option<&str>) -> TurnSummary {
    let dir = std::env::temp_dir().join("koi-acp-smoke");
    std::fs::create_dir_all(&dir).unwrap();
    let (tx, mut rx) = progress_channel();
    let drain = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            eprintln!("EVENT {e:?}");
            events.push(e);
        }
        events
    });
    let req = TurnRequest {
        repo: dir,
        agent: agent.to_string(),
        model: model.map(str::to_string),
        effort: None,
        session_options: Default::default(),
        timeout: Some(Duration::from_secs(120)),
        prompt: "Reply with exactly the word READY and nothing else. \
                 Do not call any tools or edit any files."
            .to_string(),
        permission: PermissionMode::ApproveReads,
        live_session_path: None,
        live_session_role: None,
        resume_session_id: None,
        keep_open: None,
        images: Default::default(),
        continuation_prompt: None,
        cancel: None,
    };
    let resolver: Arc<dyn tori::ResolveAgent> = yokai::agent_launch::shared();
    let conn = NativeAcpConnector::new(resolver);
    let summary = tokio::time::timeout(Duration::from_secs(120), conn.run_turn(req, tx))
        .await
        .expect("timed out waiting for the agent")
        .expect("run_turn returned an error");
    let events = drain.await.unwrap();
    eprintln!("SUMMARY {summary:?}");
    assert!(!events.is_empty(), "expected at least one progress event");
    summary
}

#[tokio::test]
#[ignore = "live: spawns a real agent (auth + network + spend)"]
async fn live_cursor_smoke() {
    assert!(!live_smoke("cursor", None).await.is_error);
}

#[tokio::test]
#[ignore = "live: spawns a real agent (auth + network + spend)"]
async fn live_opencode_smoke() {
    assert!(!live_smoke("opencode", None).await.is_error);
}

#[tokio::test]
#[ignore = "live: spawns a real agent (auth + network + spend)"]
async fn live_claude_smoke() {
    assert!(!live_smoke("claude", None).await.is_error);
}

#[tokio::test]
#[ignore = "live: spawns a real agent (auth + network + spend)"]
async fn live_codex_smoke() {
    assert!(!live_smoke("codex", None).await.is_error);
}

/// Antigravity comes from the registry only: `koi agents install antigravity` first.
#[tokio::test]
#[ignore = "live: spawns a real agent (auth + network + spend)"]
async fn live_antigravity_smoke() {
    assert!(!live_smoke("antigravity", None).await.is_error);
}

/// Exercises the --model *set* path against a real claude adapter.
#[tokio::test]
#[ignore = "live: spawns a real agent (auth + network + spend)"]
async fn live_claude_model_smoke() {
    let s = live_smoke("claude", Some("haiku")).await;
    assert!(!s.is_error, "selecting a real model should not error");
    assert_eq!(s.model.as_deref(), Some("haiku"));
}
