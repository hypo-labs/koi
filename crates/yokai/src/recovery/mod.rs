//! Recovery: repair, Diagnose, Fix (ADR-0044). The supervisor classifies whether
//! to call it. This module owns the turn, prompts, parsers, and saves. It never
//! declares a phase done.

use crate::supervisor::ContractFacts;
use anyhow::Result;
use tokio::sync::mpsc::Sender;
use tori::{
    progress_channel, AgentConnector, PermissionMode, ProgressEvent, TurnRequest, TurnSummary,
};

mod prompts;
mod save;

pub use prompts::{
    diagnose as diagnose_prompt, diagnose_step, fix as fix_prompt, parse_diagnose, parse_emitted,
    repair as repair_prompt, DiagnoseDecision, DiagnoseNext, DiagnoseStep, EmittedNote,
};
pub use save::{recent_bodies, write_episode, Episode};

/// Inputs for one recovery turn.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub repo: std::path::PathBuf,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session_options: std::collections::BTreeMap<String, String>,
    pub timeout: Option<std::time::Duration>,
    pub prompt: String,
    pub permission: PermissionMode,
    pub live_session_path: Option<std::path::PathBuf>,
    pub walk: Option<crate::tiers::WalkCtx>,
    pub role: crate::config::RoleKind,
}

/// Run one recovery turn: forward progress and capture agent text for parsing.
pub async fn run(
    req: RunRequest,
    connector: &dyn AgentConnector,
    events: Sender<ProgressEvent>,
) -> Result<(TurnSummary, String)> {
    let (ptx, mut prx) = progress_channel();
    let collector = {
        let events = events.clone();
        tokio::spawn(async move {
            let mut text = String::new();
            while let Some(ev) = prx.recv().await {
                if matches!(ev, ProgressEvent::TurnRestarted) {
                    text.clear();
                }
                if let ProgressEvent::AgentText(t) = &ev {
                    text.push_str(t);
                }
                let _ = events.send(ev).await;
            }
            text
        })
    };
    let turn = TurnRequest {
        cancel: None,
        repo: req.repo,
        agent: req.agent,
        model: req.model,
        effort: req.effort,
        session_options: req.session_options,
        timeout: req.timeout,
        prompt: req.prompt,
        permission: req.permission,
        live_session_path: None,
        live_session_role: None,
        resume_session_id: None,
        keep_open: None,
        images: Default::default(),
        continuation_prompt: None,
    }
    .bind_live_session(req.live_session_path.as_deref(), req.role.as_str());
    let summary = if let Some(ctx) = req.walk.as_ref() {
        crate::tiers::run_turn(connector, ctx, req.role, turn, ptx).await?
    } else {
        connector.run_turn(turn, ptx).await?
    };
    let text = collector.await.unwrap_or_default();
    Ok((summary, text))
}

/// Green-gate bookkeeping recovery may finish (ADR-0010 / ADR-0044). True when the
/// gate proved the code correct and the only miss is unfinished bookkeeping: marked
/// done with no commit or a dirty tree, **or** unmarked with a commit already on
/// disk (transcription). A red gate is never repairable.
pub fn repairable(f: &ContractFacts) -> bool {
    if !f.gate.passed {
        return false;
    }
    if f.advanced && (!f.commit_made || !f.dirty.is_empty()) {
        return true;
    }
    // Transcription: green ∧ commit ∧ unmarked (ADR-0044).
    !f.advanced && f.commit_made
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::GateOutcome;

    fn facts(
        advanced: bool,
        commit_made: bool,
        gate_passed: bool,
        dirty: &[&str],
    ) -> ContractFacts {
        ContractFacts {
            phase_id: "P0".into(),
            advanced,
            commit_made,
            gate: GateOutcome {
                passed: gate_passed,
                code: Some(if gate_passed { 0 } else { 1 }),
                output_tail: String::new(),
                failed_sensor: None,
            },
            dirty: dirty.iter().map(|s| s.to_string()).collect(),
            already_stalled: false,
        }
    }

    #[test]
    fn repairable_is_green_gate_bookkeeping_or_transcription() {
        assert!(repairable(&facts(true, true, true, &["README.md"])));
        assert!(repairable(&facts(true, false, true, &[])));
        assert!(repairable(&facts(false, true, true, &[])));
        assert!(!repairable(&facts(true, true, false, &["README.md"])));
        assert!(!repairable(&facts(false, false, true, &[])));
        assert!(!repairable(&facts(true, true, true, &[])));
    }
}
