//! Phase-scoped reusable conversations. The native connector retains the handle
//! at session open; candidate identity and accounting survive process restarts.

use crate::config::RoleKind;
use crate::domain::{Candidate, SessionRecord};
use crate::tiers::{self, WalkCtx};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::Sender;
use tori::{AgentConnector, ProgressEvent, TurnRequest, TurnSummary, UsageDelta};

const NO_DELEGATION: &str = "Token savings mode: work serially yourself. Do not spawn subagents, delegate tasks, or start swarms. This applies even when a referenced skill recommends delegation.";

/// Storage failures must halt, not be mistaken for an unavailable candidate.
#[derive(Debug)]
pub(crate) struct PersistenceError(anyhow::Error);

impl std::fmt::Display for PersistenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session persistence failed: {:#}", self.0)
    }
}
impl std::error::Error for PersistenceError {}

fn persisted<T>(result: Result<T>) -> Result<T> {
    result.map_err(|e| PersistenceError(e).into())
}

fn clear_handle(path: &Path) -> Result<()> {
    persisted(match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("clearing {}", path.display())),
    })
}

#[derive(Default, Serialize, Deserialize)]
struct Usage {
    session_id: Option<String>,
    tokens: Option<u64>,
    cost_usd: Option<f64>,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    persisted((|| match std::fs::read(path) {
        Ok(body) => Ok(Some(
            serde_json::from_slice(&body).with_context(|| format!("reading {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    })())
}

fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    persisted((|| {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(value)?)?;
        std::fs::rename(tmp, path).with_context(|| format!("saving {}", path.display()))
    })())
}

fn lane_dir(ctx: &WalkCtx, role: RoleKind) -> PathBuf {
    // Encode the phase identifier so it cannot escape the working folder.
    let phase: String = ctx.phase_id.bytes().map(|b| format!("{b:02x}")).collect();
    ctx.ledger_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("session-reuse")
        .join(phase)
        .join(role.session_role().as_str())
}

/// Reference the current spec so resumed turns also observe recovery edits.
pub(crate) fn spec_reference(ctx: &WalkCtx) -> String {
    let folder = ctx.ledger_path.parent().unwrap_or(Path::new("."));
    let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    format!("Continue phase {}. Read its current phase plan under {}/phases and the current {}/FEEDBACK.md. Preserve its scope and verification bar. Implementation must not commit or perform Seal bookkeeping.", ctx.phase_id, folder.display(), folder.display())
}

fn continuation(prompt: &str, role: RoleKind) -> String {
    format!("{NO_DELEGATION}\nCurrent role: {}. The following instructions replace earlier turn-specific role and output instructions.\n\n{prompt}", role.as_str())
}

fn context_exhausted(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "context window exceeded",
        "context length exceeded",
        "maximum context length",
        "context window is full",
    ]
    .iter()
    .any(|s| e.contains(s))
}

fn account(summary: &mut TurnSummary, path: &Path) -> Result<()> {
    let previous: Usage = read(path)?.unwrap_or_default();
    let same = summary.session_id.is_some() && previous.session_id == summary.session_id;
    summary.usage_delta = Some(UsageDelta {
        // Occupancy can shrink after compaction; never count a negative delta.
        tokens: summary.tokens.map(|n| {
            n.saturating_sub(if same {
                previous.tokens.unwrap_or(0)
            } else {
                0
            })
        }),
        cost_usd: summary.cost_usd.map(|n| {
            (n - if same {
                previous.cost_usd.unwrap_or(0.0)
            } else {
                0.0
            })
            .max(0.0)
        }),
    });
    if summary.session_id.is_some() {
        save(
            path,
            &Usage {
                session_id: summary.session_id.clone(),
                tokens: summary.tokens.or(if same { previous.tokens } else { None }),
                cost_usd: summary
                    .cost_usd
                    .or(if same { previous.cost_usd } else { None }),
            },
        )?;
    }
    Ok(())
}

pub(crate) async fn run_turn(
    connector: &dyn AgentConnector,
    ctx: &WalkCtx,
    role: RoleKind,
    mut req: TurnRequest,
    events: Sender<ProgressEvent>,
) -> Result<TurnSummary> {
    let dir = lane_dir(ctx, role);
    let stored: Option<Candidate> = read(&dir.join("candidate.json"))?;
    let mut walk = ctx.clone();
    walk.token_savings = false;
    let profile = role.session_role();
    // Prefer the existing conversation even if the normal per-turn walk would
    // select a different candidate now. Explicit launch pins still take precedence.
    if walk.pin.is_none() {
        if let Some(candidate) = stored {
            let tier = walk.roles.get(profile).unwrap_or(walk.phase_tier);
            let list = match tier {
                crate::domain::ModelTier::Low => &mut walk.tiers.low,
                crate::domain::ModelTier::Medium => &mut walk.tiers.medium,
                crate::domain::ModelTier::High => &mut walk.tiers.high,
                crate::domain::ModelTier::Ultra => &mut walk.tiers.ultra,
            };
            list.retain(|c| c != &candidate);
            list.insert(0, candidate);
        }
    }
    let short = req
        .continuation_prompt
        .take()
        .unwrap_or_else(|| req.prompt.clone());
    req.continuation_prompt = Some(continuation(&short, role));
    req.prompt = format!(
        "{NO_DELEGATION}\nCurrent role: {}. Follow this turn's role and output instructions.\n\n{}",
        role.as_str(),
        req.prompt
    );
    let lane = LaneConnector {
        inner: connector,
        dir,
        ctx,
        role,
        replacement_used: AtomicBool::new(false),
    };
    tiers::run_fresh_turn(&lane, &walk, profile, req, events).await
}

struct LaneConnector<'a> {
    inner: &'a dyn AgentConnector,
    dir: PathBuf,
    ctx: &'a WalkCtx,
    role: RoleKind,
    replacement_used: AtomicBool,
}

#[async_trait::async_trait]
impl AgentConnector for LaneConnector<'_> {
    async fn run_turn(
        &self,
        mut req: TurnRequest,
        events: Sender<ProgressEvent>,
    ) -> Result<TurnSummary> {
        let mut candidate = Candidate {
            agent: req.agent.clone(),
            model: req.model.clone(),
            effort: req.effort.clone(),
            speed: req.session_options.get("fast").cloned(),
        };
        let candidate_path = self.dir.join("candidate.json");
        let handle = self.dir.join("live.json");
        let usage_path = self.dir.join("usage.json");
        let old: Option<Candidate> = read(&candidate_path)?;
        if old.as_ref() != Some(&candidate) {
            // Clear before changing identity: interruption between these writes
            // can lose context, but can never attach another candidate's session.
            clear_handle(&handle)?;
            save(&usage_path, &Usage::default())?;
            save(&candidate_path, &candidate)?;
        }
        // Lanes share one conversation per session role (ADR-0050/0051): key the
        // handle on the lane's role, not the turn's.
        req = req.bind_live_session(Some(&handle), self.role.session_role().as_str());
        let mut summary = self.inner.run_turn(req.clone(), events.clone()).await?;
        account(&mut summary, &usage_path)?;
        if summary.is_error
            && summary.error.as_deref().is_some_and(context_exhausted)
            && !self.replacement_used.swap(true, Ordering::Relaxed)
        {
            let _ = events.send(ProgressEvent::TurnRestarted).await;
            let _ = events.send(ProgressEvent::Notice("token savings: context exhausted; replacing this session once with full context".into())).await;
            let path = self.ctx.ledger_path.with_file_name("sessions.jsonl");
            persisted(crate::sessions::append(
                &path,
                &SessionRecord {
                    phase: self.ctx.phase_id.clone(),
                    agent: req.agent.clone(),
                    model: summary.model.clone(),
                    session_id: summary.session_id.clone(),
                    tokens: summary.tokens,
                    context_size: summary.context_size,
                    cost_usd: summary.cost_usd,
                    is_error: true,
                    role: Some(self.role.as_str().into()),
                    act: None,
                    iter: None,
                    work_item: None,
                    work_title: None,
                    stop_reason: summary.stop_reason.as_ref().map(|r| r.as_str().to_string()),
                    title: summary.session_title.as_deref().map(tori::sanitize),
                    ended_at_unix: crate::ledger::now_unix(),
                },
            ))?;
            clear_handle(&handle)?;
            req.resume_session_id = None;
            let mut replacement = self.inner.run_turn(req, events).await?;
            account(&mut replacement, &usage_path)?;
            replacement.usage_delta = Some(UsageDelta {
                tokens: sum_u64(summary.accounted_tokens(), replacement.accounted_tokens()),
                cost_usd: sum_f64(summary.accounted_cost(), replacement.accounted_cost()),
            });
            summary = replacement;
        }
        // Test/custom connectors may not persist at open. Native ACP does, which
        // is what guarantees crash-safe pickup before a turn completes.
        if let Some(id) = &summary.session_id {
            if candidate.model.is_none() && summary.model.is_some() {
                candidate.model.clone_from(&summary.model);
                save(&candidate_path, &candidate)?;
            }
            persisted(tori::live_session::write_atomic(
                &handle,
                &tori::live_session::LiveSession {
                    session_id: id.clone(),
                    agent: candidate.agent,
                    role: Some(self.role.session_role().as_str().into()),
                },
            ))?;
        }
        Ok(summary)
    }

    fn for_parallel(&self) -> Box<dyn AgentConnector> {
        self.inner.for_parallel()
    }
}

fn sum_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    if a.is_none() && b.is_none() {
        None
    } else {
        Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0)))
    }
}
fn sum_f64(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    if a.is_none() && b.is_none() {
        None
    } else {
        Some(a.unwrap_or(0.0) + b.unwrap_or(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RunConfig;
    use crate::domain::ModelTier;
    use std::sync::{Arc, Mutex};

    #[derive(Default, Clone)]
    struct Fake {
        requests: Arc<Mutex<Vec<TurnRequest>>>,
        errors: Arc<Mutex<std::collections::VecDeque<Option<&'static str>>>>,
    }

    #[async_trait::async_trait]
    impl AgentConnector for Fake {
        async fn run_turn(
            &self,
            req: TurnRequest,
            events: Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            let (id, turn) = {
                let mut calls = self.requests.lock().unwrap();
                let id = req
                    .resume_session_id
                    .clone()
                    .unwrap_or_else(|| format!("s{}", calls.len()));
                let turn = 1 + calls
                    .iter()
                    .filter(|r| r.live_session_path == req.live_session_path)
                    .count() as u64;
                calls.push(req);
                (id, turn)
            };
            let error = self.errors.lock().unwrap().pop_front().flatten();
            let _ = events
                .send(ProgressEvent::AgentText(
                    if error.is_some() { "partial" } else { "[]" }.into(),
                ))
                .await;
            Ok(TurnSummary {
                session_id: Some(id),
                tokens: Some(turn * 100),
                cost_usd: Some(turn as f64),
                error: error.map(str::to_string),
                is_error: error.is_some(),
                ..Default::default()
            })
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(self.clone())
        }
    }

    fn cfg(dir: &Path) -> RunConfig {
        let mut cfg = RunConfig::for_tests("coder");
        cfg.token_savings = true;
        cfg.working_folder = dir.to_path_buf();
        cfg.roles.plan = Some(ModelTier::Ultra);
        cfg.roles.triage = Some(ModelTier::Ultra);
        cfg.tiers.ultra = vec![Candidate::new("unused")];
        cfg
    }

    fn request() -> TurnRequest {
        TurnRequest {
            cancel: None,
            repo: PathBuf::from("."),
            agent: "ignored".into(),
            model: None,
            effort: None,
            session_options: Default::default(),
            timeout: None,
            prompt: crate::build::coder("LARGE SPEC", Path::new("/tmp/FEEDBACK.md"), &[]),
            permission: tori::PermissionMode::ApproveAll,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
            continuation_prompt: None,
        }
    }

    async fn turn(fake: &Fake, cfg: &RunConfig, phase: &str, role: RoleKind) -> TurnSummary {
        let (tx, mut rx) = tori::progress_channel();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        // Reconstruct the walk for every turn, as happens after a restart.
        let ctx = WalkCtx::from_run(cfg, phase, ModelTier::Medium);
        let mut req = request();
        req.continuation_prompt = Some(crate::build::coder(
            &spec_reference(&ctx),
            Path::new("/tmp/FEEDBACK.md"),
            &[],
        ));
        tiers::run_turn(fake, &ctx, role, req, tx).await.unwrap()
    }

    #[tokio::test]
    async fn lifecycle_and_recovery_reuse_two_phase_scoped_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let fake = Fake::default();
        let mut ids = Vec::new();
        let mut tokens = 0;
        let mut cost = 0.0;
        for role in [
            RoleKind::Plan,
            RoleKind::Coder,
            RoleKind::Judge,
            RoleKind::Coder,
            RoleKind::Judge,
            RoleKind::Seal,
            RoleKind::Triage,
            RoleKind::Fix,
            RoleKind::Repair,
        ] {
            let summary = turn(&fake, &cfg, "P0", role).await;
            tokens += summary.accounted_tokens().unwrap();
            cost += summary.accounted_cost().unwrap();
            ids.push(summary.session_id.unwrap());
        }
        assert_eq!(ids, ["s0", "s0", "s2", "s0", "s2", "s0", "s2", "s0", "s0"]);
        assert_eq!((tokens, cost), (900, 9.0));
        let next = turn(&fake, &cfg, "P1", RoleKind::Coder).await;
        assert_eq!(next.session_id.as_deref(), Some("s9"));
        let calls = fake.requests.lock().unwrap();
        assert!(calls
            .iter()
            .all(|r| r.agent == "coder" && r.prompt.contains(NO_DELEGATION)));
        assert!(calls[1]
            .continuation_prompt
            .as_ref()
            .unwrap()
            .contains("Current role: coder"));
        assert!(!calls[1]
            .continuation_prompt
            .as_ref()
            .unwrap()
            .contains("LARGE SPEC"));
        assert!(calls[1].prompt.contains("LARGE SPEC"));
    }

    #[tokio::test]
    async fn stored_candidate_stays_pinned_when_preferences_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        let fake = Fake::default();
        turn(&fake, &cfg, "P0", RoleKind::Plan).await;
        cfg.tiers.medium = vec![Candidate::new("new-preferred")];
        turn(&fake, &cfg, "P0", RoleKind::Coder).await;
        let calls = fake.requests.lock().unwrap();
        assert_eq!(calls[1].agent, "coder");
        assert_eq!(calls[1].resume_session_id.as_deref(), Some("s0"));
    }

    #[tokio::test]
    async fn exhausted_context_replaces_once_and_records_failed_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let fake = Fake::default();
        turn(&fake, &cfg, "P0", RoleKind::Coder).await;
        fake.errors.lock().unwrap().extend([
            Some("context_length_exceeded"),
            Some("context_length_exceeded"),
        ]);
        let summary = turn(&fake, &cfg, "P0", RoleKind::Coder).await;
        assert!(summary.is_error);
        assert_eq!(fake.requests.lock().unwrap().len(), 3);
        assert!(fake.requests.lock().unwrap()[2].resume_session_id.is_none());
        assert_eq!(crate::sessions::read(&cfg.sessions_path()).len(), 1);
        assert_eq!(summary.accounted_tokens(), Some(400));
    }

    #[tokio::test]
    async fn interruption_keeps_handle_without_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let fake = Fake::default();
        fake.errors.lock().unwrap().push_back(Some("timed out"));
        assert!(turn(&fake, &cfg, "P0", RoleKind::Coder).await.is_error);
        assert!(!turn(&fake, &cfg, "P0", RoleKind::Coder).await.is_error);
        assert_eq!(
            fake.requests.lock().unwrap()[1]
                .resume_session_id
                .as_deref(),
            Some("s0")
        );
    }

    #[test]
    fn compaction_and_missing_usage_do_not_duplicate_totals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        let mut summary = TurnSummary {
            session_id: Some("s".into()),
            tokens: Some(1000),
            cost_usd: Some(2.0),
            ..Default::default()
        };
        account(&mut summary, &path).unwrap();
        summary.tokens = Some(200);
        summary.cost_usd = Some(3.0);
        account(&mut summary, &path).unwrap();
        assert_eq!(
            (summary.accounted_tokens(), summary.accounted_cost()),
            (Some(0), Some(1.0))
        );
        summary.tokens = None;
        summary.cost_usd = None;
        account(&mut summary, &path).unwrap();
        summary.tokens = Some(250);
        summary.cost_usd = Some(4.0);
        account(&mut summary, &path).unwrap();
        assert_eq!(
            (summary.accounted_tokens(), summary.accounted_cost()),
            (Some(50), Some(1.0))
        );
    }

    #[test]
    fn review_continuation_preserves_output_and_read_only_contract() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = WalkCtx::from_run(&cfg(dir.path()), "P0", ModelTier::Medium);
        let short = continuation(
            &crate::build::judge_prompt(&spec_reference(&ctx)),
            RoleKind::Judge,
        );
        assert!(!short.contains("LARGE SPEC"));
        assert!(short.contains("READ-ONLY"));
        assert!(short.contains("JSON array"));
        assert!(short.contains(NO_DELEGATION));
        assert!(!context_exhausted("MaxTokens"));
    }
}
