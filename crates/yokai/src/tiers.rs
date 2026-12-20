//! Candidate walk at turn open (ADR-0049).

use crate::config::{RoleKind, RoleTiers, RunConfig, TiersConfig};
use crate::domain::{Candidate, LedgerKind, ModelTier, RunRecord, SkipReason};
use crate::ledger;
use crate::turn_policy;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::Sender;
use tori::{AgentConnector, ProgressEvent, StopReason, TurnErrorKind, TurnRequest, TurnSummary};

/// Inputs the walk needs besides the prompt/permission/live-session on the request.
#[derive(Clone, Debug)]
pub struct WalkCtx {
    pub token_savings: bool,
    pub phase_id: String,
    pub phase_tier: ModelTier,
    pub ledger_path: PathBuf,
    pub retry_after_secs: u64,
    pub tiers: TiersConfig,
    pub roles: RoleTiers,
    pub pin: Option<Candidate>,
    pub session_options: BTreeMap<String, String>,
}

impl WalkCtx {
    pub fn from_run(cfg: &RunConfig, phase_id: &str, phase_tier: ModelTier) -> Self {
        Self {
            token_savings: cfg.token_savings,
            phase_id: phase_id.to_string(),
            phase_tier,
            ledger_path: cfg.ledger_path(),
            retry_after_secs: cfg.tiers.retry_after_secs,
            tiers: cfg.tiers.clone(),
            roles: cfg.roles.clone(),
            pin: cfg.pin.clone(),
            session_options: cfg.session_options.clone(),
        }
    }

    fn resolved_tier(&self, kind: RoleKind) -> ModelTier {
        self.roles.get(kind).unwrap_or(if kind.omits_to_ultra() {
            ModelTier::Ultra
        } else {
            self.phase_tier
        })
    }
}

/// Classify a session-open error. Quota/rate-limit → limited; timeout/crash →
/// unstable; everything else → unreachable.
pub fn classify_skip(msg: &str) -> SkipReason {
    let m = msg.to_ascii_lowercase();
    if m.contains("429")
        || m.contains("rate limit")
        || m.contains("rate-limit")
        || m.contains("quota")
        || m.contains("usage limit")
        || m.contains("too many requests")
        || m.contains("resource exhausted")
    {
        SkipReason::Limited
    } else if m.contains("timed out")
        || m.contains("timeout")
        || m.contains("adapter death")
        || m.contains("crashed")
        || m.contains("connection reset")
    {
        SkipReason::Unstable
    } else {
        SkipReason::Unreachable
    }
}

/// Run one turn, walking the resolved band at session open.
pub async fn run_turn(
    connector: &dyn AgentConnector,
    ctx: &WalkCtx,
    role: RoleKind,
    req: TurnRequest,
    events: Sender<ProgressEvent>,
) -> Result<TurnSummary> {
    if ctx.token_savings {
        return crate::session_reuse::run_turn(connector, ctx, role, req, events).await;
    }
    run_fresh_turn(connector, ctx, role, req, events).await
}

pub(crate) async fn run_fresh_turn(
    connector: &dyn AgentConnector,
    ctx: &WalkCtx,
    role: RoleKind,
    mut req: TurnRequest,
    events: Sender<ProgressEvent>,
) -> Result<TurnSummary> {
    let candidates = candidates_to_try(ctx, role);
    if candidates.is_empty() {
        anyhow::bail!(
            "no candidates in the {} band for {} — re-run `yokai`",
            ctx.resolved_tier(role).as_str(),
            role.as_str()
        );
    }
    let preferred = candidates[0].clone();
    let now = ledger::now_unix();
    let mut last_err = String::from("all candidates skipped");
    let mut attempted = 0usize;
    // Token-savings lanes retain their session on purpose (ADR-0050/0051).
    let retained = req.continuation_prompt.is_some();
    // The first refusal, while the next candidate gets its one try (ADR-0070).
    let mut refused: Option<TurnSummary> = None;
    for (i, cand) in candidates.iter().enumerate() {
        if in_cooldown(&ctx.ledger_path, cand, now, ctx.retry_after_secs) {
            let _ = events
                .send(ProgressEvent::Notice(format!(
                    "skip {} {} (cooldown)",
                    cand.agent,
                    cand.model.as_deref().unwrap_or("(default)")
                )))
                .await;
            continue;
        }
        attempted += 1;
        apply_candidate(&mut req, cand, &ctx.session_options);
        if i > 0 || cand != &preferred {
            let _ = events
                .send(ProgressEvent::Notice(format!(
                    "fallback {} {} (preferred {} {})",
                    cand.agent,
                    cand.model.as_deref().unwrap_or("(default)"),
                    preferred.agent,
                    preferred.model.as_deref().unwrap_or("(default)")
                )))
                .await;
        }
        match connector.run_turn(req.clone(), events.clone()).await {
            Ok(mut summary) => {
                if summary.agent.is_none() {
                    summary.agent = Some(cand.agent.clone());
                }
                if let Some(first) = &refused {
                    summary = turn_policy::merge_continuation(first, summary);
                }
                // A login error or yokai's own abort is never a skip: stop the
                // walk here (checked before the mid-turn branch: Claude's login
                // error arrives from session/prompt, after the session opened).
                if matches!(
                    summary.error_kind,
                    Some(TurnErrorKind::AuthRequired | TurnErrorKind::Cancelled)
                ) {
                    return Ok(summary);
                }
                if !summary.is_error {
                    if summary.stop_reason == Some(StopReason::Refusal) {
                        let next_free = candidates[i + 1..]
                            .iter()
                            .any(|c| !in_cooldown(&ctx.ledger_path, c, now, ctx.retry_after_secs));
                        if refused.is_none() && next_free {
                            let _ = events
                                .send(ProgressEvent::Notice(format!(
                                    "{} {} refused the turn; trying the next candidate once (fresh session)",
                                    cand.agent,
                                    cand.model.as_deref().unwrap_or("(default)")
                                )))
                                .await;
                            req.resume_session_id = None;
                            refused = Some(summary);
                            continue;
                        }
                        let tried = refused.is_some();
                        return Ok(turn_policy::mark_refused(summary, tried));
                    }
                    return continue_partial(connector, &req, summary, retained, &events).await;
                }
                if summary.session_id.is_some() {
                    // Mid-turn death — interrupt/reattach, not a walk.
                    return Ok(summary);
                }
                let msg = summary
                    .error
                    .clone()
                    .unwrap_or_else(|| "session did not open".into());
                let reason = turn_policy::skip_reason(&summary).unwrap_or(SkipReason::Unreachable);
                record_skip(ctx, role, cand, reason)?;
                last_err = format!("{}: {msg}", reason.as_str());
                let hint = summary
                    .error_kind
                    .and_then(turn_policy::startup_hint)
                    .map(|h| format!(": {h}"))
                    .unwrap_or_default();
                let _ = events
                    .send(ProgressEvent::Notice(format!(
                        "skip {} {} ({}{hint})",
                        cand.agent,
                        cand.model.as_deref().unwrap_or("(default)"),
                        reason.as_str()
                    )))
                    .await;
            }
            Err(e) => {
                if e.is::<crate::session_reuse::PersistenceError>() {
                    return Err(e);
                }
                let msg = e.to_string();
                let reason = classify_skip(&msg);
                record_skip(ctx, role, cand, reason)?;
                last_err = format!("{}: {msg}", reason.as_str());
                let _ = events
                    .send(ProgressEvent::Notice(format!(
                        "skip {} {} ({})",
                        cand.agent,
                        cand.model.as_deref().unwrap_or("(default)"),
                        reason.as_str()
                    )))
                    .await;
            }
        }
    }
    if let Some(first) = refused {
        // The fallback candidate could not even start: halt on the refusal.
        return Ok(turn_policy::mark_refused(first, false));
    }
    if attempted == 0 {
        anyhow::bail!(
            "every candidate in the {} band is in cooldown — wait or re-run `yokai`",
            ctx.resolved_tier(role).as_str()
        );
    }
    anyhow::bail!(
        "all candidates in the {} band failed ({last_err})",
        ctx.resolved_tier(role).as_str()
    )
}

/// A partial stop (`max_tokens` / `max_turn_requests`): continue in the same
/// session, at most [`turn_policy::MAX_CONTINUATIONS`] times, then fail the turn
/// with the reason (ADR-0070). Runs through the same connector, so a
/// token-savings lane keeps owning its handle and accounting, and its
/// context-exhaustion replacement still applies to a continuation that fails.
async fn continue_partial(
    connector: &dyn AgentConnector,
    req: &TurnRequest,
    mut summary: TurnSummary,
    retained: bool,
    events: &Sender<ProgressEvent>,
) -> Result<TurnSummary> {
    let mut continued = 0u32;
    while turn_policy::is_partial(&summary) {
        let (Some(reason), Some(session)) =
            (summary.stop_reason.clone(), summary.session_id.clone())
        else {
            return Ok(turn_policy::mark_still_partial(summary, continued));
        };
        if continued >= turn_policy::MAX_CONTINUATIONS {
            let _ = events
                .send(ProgressEvent::Notice(format!(
                    "{}: still partial after {continued} continuation(s); failing the turn",
                    reason.as_str()
                )))
                .await;
            return Ok(turn_policy::mark_still_partial(summary, continued));
        }
        continued += 1;
        let _ = events
            .send(ProgressEvent::Notice(format!(
                "{}: the work is partial — continuing in the same session ({continued}/{})",
                reason.as_str(),
                turn_policy::MAX_CONTINUATIONS
            )))
            .await;
        let mut next = req.clone();
        next.resume_session_id = Some(session);
        // Only used once the session is reattached; a new session gets the full
        // prompt. Setting it also keeps Tori from closing the session.
        next.continuation_prompt = Some(turn_policy::continuation_prompt(&reason));
        let later = connector.run_turn(next, events.clone()).await?;
        summary = turn_policy::merge_continuation(&summary, later);
    }
    if continued > 0 && !retained && !summary.is_error {
        // The continuation retained the handle; a finished turn drops it, as a
        // normal turn would (a failed one keeps it for reattach, ADR-0041).
        if let Some(path) = &req.live_session_path {
            tori::live_session::clear_if_finished(path, false);
        }
    }
    Ok(summary)
}

fn candidates_to_try(ctx: &WalkCtx, role: RoleKind) -> Vec<Candidate> {
    if let Some(p) = &ctx.pin {
        return vec![p.clone()];
    }
    ctx.tiers.list(ctx.resolved_tier(role)).to_vec()
}

fn apply_candidate(req: &mut TurnRequest, cand: &Candidate, run_opts: &BTreeMap<String, String>) {
    req.agent = cand.agent.clone();
    req.model = cand.model.clone();
    req.effort = cand.effort.clone();
    let mut opts = run_opts.clone();
    if let Some(speed) = &cand.speed {
        opts.insert("fast".into(), speed.clone());
    }
    req.session_options = opts;
}

fn candidate_key(c: &Candidate) -> (String, Option<String>, Option<String>, Option<String>) {
    (
        c.agent.clone(),
        c.model.clone(),
        c.effort.clone(),
        c.speed.clone(),
    )
}

fn in_cooldown(ledger_path: &Path, cand: &Candidate, now: u64, retry_after: u64) -> bool {
    last_skip_at(ledger_path, cand).is_some_and(|t| now.saturating_sub(t) < retry_after)
}

/// Latest skip timestamp for this candidate tuple.
pub fn last_skip_at(ledger_path: &Path, cand: &Candidate) -> Option<u64> {
    let want = candidate_key(cand);
    ledger::read(ledger_path)
        .into_iter()
        .rev()
        .filter(|r| r.kind == LedgerKind::Skip)
        .find(|r| {
            candidate_key(&Candidate {
                agent: r.agent.clone(),
                model: r.model.clone(),
                effort: r.effort.clone(),
                speed: r.speed.clone(),
            }) == want
        })
        .map(|r| r.ended_at_unix)
}

fn record_skip(ctx: &WalkCtx, role: RoleKind, cand: &Candidate, reason: SkipReason) -> Result<()> {
    ledger::append(
        &ctx.ledger_path,
        &RunRecord {
            kind: LedgerKind::Skip,
            phase: ctx.phase_id.clone(),
            agent: cand.agent.clone(),
            model: cand.model.clone(),
            effort: cand.effort.clone(),
            speed: cand.speed.clone(),
            role: Some(role.as_str().into()),
            skip_reason: Some(reason),
            session_id: None,
            tokens: None,
            context_size: None,
            cost_usd: None,
            gate_passed: false,
            advanced: false,
            commit_made: false,
            head_before: None,
            head_after: None,
            recovery: None,
            ended_at_unix: ledger::now_unix(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_limited_from_quota_copy() {
        assert_eq!(classify_skip("HTTP 429 rate limit"), SkipReason::Limited);
        assert_eq!(classify_skip("quota exceeded"), SkipReason::Limited);
    }

    #[test]
    fn classify_unstable_from_timeout() {
        assert_eq!(
            classify_skip("agent turn timed out after 30m"),
            SkipReason::Unstable
        );
    }

    #[test]
    fn classify_unreachable_default() {
        assert_eq!(
            classify_skip("spawning cursor-agent: no such file"),
            SkipReason::Unreachable
        );
    }

    struct FailThenOk {
        calls: std::sync::atomic::AtomicUsize,
        fail_agent: String,
    }

    #[async_trait::async_trait]
    impl AgentConnector for FailThenOk {
        async fn run_turn(
            &self,
            req: TurnRequest,
            _events: tokio::sync::mpsc::Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if req.agent == self.fail_agent {
                anyhow::bail!("spawning {}: no such file", req.agent);
            }
            Ok(TurnSummary {
                session_id: Some("ok".into()),
                agent: Some(req.agent),
                ..TurnSummary::default()
            })
        }

        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                fail_agent: self.fail_agent.clone(),
            })
        }
    }

    fn walk_ctx(dir: &std::path::Path, pin: Option<Candidate>) -> WalkCtx {
        let mut tiers = crate::config::TiersConfig::uniform("claude", None, None);
        tiers.medium = vec![Candidate::new("down"), Candidate::new("claude")];
        WalkCtx {
            token_savings: false,
            phase_id: "P0".into(),
            phase_tier: ModelTier::Medium,
            ledger_path: dir.join("ledger.jsonl"),
            retry_after_secs: 3600,
            tiers,
            roles: crate::config::RoleTiers::default(),
            pin,
            session_options: Default::default(),
        }
    }

    #[tokio::test]
    async fn walk_tries_next_after_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        let (tx, mut rx) = tori::progress_channel();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let conn = FailThenOk {
            calls: std::sync::atomic::AtomicUsize::new(0),
            fail_agent: "down".into(),
        };
        let req = TurnRequest {
            cancel: None,
            repo: dir.path().to_path_buf(),
            agent: "down".into(),
            model: None,
            effort: None,
            session_options: Default::default(),
            timeout: None,
            prompt: "hi".into(),
            permission: tori::PermissionMode::ApproveAll,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
            continuation_prompt: None,
        };
        let summary = run_turn(&conn, &ctx, crate::config::RoleKind::Coder, req, tx)
            .await
            .unwrap();
        assert_eq!(summary.agent.as_deref(), Some("claude"));
        assert_eq!(conn.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let skips: Vec<_> = ledger::read(&ctx.ledger_path)
            .into_iter()
            .filter(|r| r.kind == LedgerKind::Skip)
            .collect();
        assert_eq!(skips.len(), 1);
        assert_eq!(skips[0].skip_reason, Some(SkipReason::Unreachable));
    }

    #[tokio::test]
    async fn walk_honors_cooldown_from_skip_rows() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        record_skip(
            &ctx,
            crate::config::RoleKind::Coder,
            &Candidate::new("down"),
            SkipReason::Limited,
        )
        .unwrap();
        assert!(in_cooldown(
            &ctx.ledger_path,
            &Candidate::new("down"),
            ledger::now_unix(),
            3600
        ));
        assert!(!in_cooldown(
            &ctx.ledger_path,
            &Candidate::new("claude"),
            ledger::now_unix(),
            3600
        ));
    }

    #[tokio::test]
    async fn pin_skips_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let pin = Candidate::new("pinned");
        let ctx = walk_ctx(dir.path(), Some(pin.clone()));
        let (tx, mut rx) = tori::progress_channel();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let conn = FailThenOk {
            calls: std::sync::atomic::AtomicUsize::new(0),
            fail_agent: "down".into(),
        };
        let req = TurnRequest {
            cancel: None,
            repo: dir.path().to_path_buf(),
            agent: "x".into(),
            model: None,
            effort: None,
            session_options: Default::default(),
            timeout: None,
            prompt: "hi".into(),
            permission: tori::PermissionMode::ApproveAll,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
            continuation_prompt: None,
        };
        let summary = run_turn(&conn, &ctx, crate::config::RoleKind::Coder, req, tx)
            .await
            .unwrap();
        assert_eq!(summary.agent.as_deref(), Some("pinned"));
        assert_eq!(conn.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Scripted outcomes per call (last repeats); records every request.
    struct Script {
        outcomes: Vec<TurnSummary>,
        requests: std::sync::Mutex<Vec<TurnRequest>>,
    }

    impl Script {
        fn new(outcomes: Vec<TurnSummary>) -> Self {
            Self {
                outcomes,
                requests: Default::default(),
            }
        }
        fn requests(&self) -> Vec<TurnRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl AgentConnector for Script {
        async fn run_turn(
            &self,
            req: TurnRequest,
            _events: tokio::sync::mpsc::Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            let mut calls = self.requests.lock().unwrap();
            let mut s = self.outcomes[calls.len().min(self.outcomes.len() - 1)].clone();
            if s.session_id.is_none() && s.error_kind.is_none() {
                s.session_id = Some(
                    req.resume_session_id
                        .clone()
                        .unwrap_or(format!("s{}", calls.len())),
                );
            }
            calls.push(req);
            Ok(s)
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            unreachable!()
        }
    }

    fn stopped(reason: tori::StopReason) -> TurnSummary {
        TurnSummary {
            stop_reason: Some(reason),
            tokens: Some(100),
            ..Default::default()
        }
    }

    fn failed(kind: tori::TurnErrorKind, session: bool) -> TurnSummary {
        TurnSummary {
            is_error: true,
            error_kind: Some(kind),
            error: Some(format!("{kind} failure")),
            session_id: session.then(|| "open".into()),
            ..Default::default()
        }
    }

    async fn walk(conn: &Script, ctx: &WalkCtx) -> TurnSummary {
        let (tx, mut rx) = tori::progress_channel();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let req = TurnRequest {
            cancel: None,
            repo: ".".into(),
            agent: "x".into(),
            model: None,
            effort: None,
            session_options: Default::default(),
            timeout: None,
            prompt: "FULL PROMPT".into(),
            permission: tori::PermissionMode::ApproveAll,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
            continuation_prompt: None,
        };
        run_turn(conn, ctx, crate::config::RoleKind::Coder, req, tx)
            .await
            .unwrap()
    }

    fn skips(ctx: &WalkCtx) -> Vec<SkipReason> {
        ledger::read(&ctx.ledger_path)
            .into_iter()
            .filter(|r| r.kind == LedgerKind::Skip)
            .filter_map(|r| r.skip_reason)
            .collect()
    }

    use tori::StopReason as Stop;
    use tori::TurnErrorKind as Kind;

    #[tokio::test]
    async fn end_turn_runs_exactly_one_turn() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        let conn = Script::new(vec![stopped(Stop::EndTurn)]);
        let s = walk(&conn, &ctx).await;
        assert!(!s.is_error);
        assert_eq!(conn.requests().len(), 1);
    }

    #[tokio::test]
    async fn max_tokens_continues_in_the_same_session_then_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        let conn = Script::new(vec![stopped(Stop::MaxTokens), stopped(Stop::EndTurn)]);
        let s = walk(&conn, &ctx).await;
        assert!(!s.is_error, "{:?}", s.error);
        let reqs = conn.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].agent, reqs[0].agent, "same candidate");
        assert_eq!(
            reqs[1].resume_session_id.as_deref(),
            Some("s0"),
            "same session"
        );
        assert!(reqs[1]
            .continuation_prompt
            .as_deref()
            .is_some_and(|p| p.contains("max_tokens") && p.contains("Continue")));
        // A new session (resume failed) would still get the whole task.
        assert_eq!(reqs[1].prompt, "FULL PROMPT");
        assert!(skips(&ctx).is_empty());
    }

    #[tokio::test]
    async fn partial_work_fails_with_the_reason_after_the_continuation_bound() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        let conn = Script::new(vec![stopped(Stop::MaxTurnRequests)]);
        let s = walk(&conn, &ctx).await;
        assert_eq!(
            conn.requests().len() as u32,
            1 + crate::turn_policy::MAX_CONTINUATIONS
        );
        assert!(s.is_error);
        assert!(crate::turn_policy::is_partial_failure(&s));
        assert!(s.error.as_deref().unwrap().contains("max_turn_requests"));
        // Partial work is the normal failure path, not a run stop.
        assert!(crate::turn_policy::check(&s).is_ok());
    }

    #[tokio::test]
    async fn refusal_tries_the_next_candidate_once_then_halts() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        // Two candidates in the band ("down", "claude"); both refuse.
        let conn = Script::new(vec![stopped(Stop::Refusal)]);
        let s = walk(&conn, &ctx).await;
        let reqs = conn.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            (reqs[0].agent.as_str(), reqs[1].agent.as_str()),
            ("down", "claude")
        );
        assert!(reqs[1].resume_session_id.is_none(), "fresh session");
        assert!(matches!(
            crate::turn_policy::check(&s),
            Err(crate::turn_policy::RunStop::Refused(m)) if m.contains("next candidate")
        ));
        assert!(
            skips(&ctx).is_empty(),
            "a refusal is not an availability skip"
        );
        // The second candidate's success after a refusal carries on normally.
        let conn = Script::new(vec![stopped(Stop::Refusal), stopped(Stop::EndTurn)]);
        let s = walk(&conn, &ctx).await;
        assert!(!s.is_error);
        assert_eq!(s.accounted_tokens(), Some(200), "both turns are accounted");
    }

    #[tokio::test]
    async fn refusal_with_no_other_candidate_halts_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), Some(Candidate::new("pinned")));
        let conn = Script::new(vec![stopped(Stop::Refusal)]);
        let s = walk(&conn, &ctx).await;
        assert_eq!(conn.requests().len(), 1);
        assert!(crate::turn_policy::check(&s).is_err());
    }

    #[tokio::test]
    async fn login_errors_stop_the_walk_even_after_the_session_opened() {
        for session in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = walk_ctx(dir.path(), None);
            let conn = Script::new(vec![failed(Kind::AuthRequired, session)]);
            let s = walk(&conn, &ctx).await;
            assert_eq!(conn.requests().len(), 1, "no other candidate is tried");
            assert!(skips(&ctx).is_empty(), "no cooldown is recorded");
            assert!(matches!(
                crate::turn_policy::check(&s),
                Err(crate::turn_policy::RunStop::AuthRequired(_))
            ));
        }
    }

    #[tokio::test]
    async fn yokai_aborts_are_never_skips() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        let conn = Script::new(vec![failed(Kind::Cancelled, false)]);
        let s = walk(&conn, &ctx).await;
        assert_eq!(conn.requests().len(), 1);
        assert!(skips(&ctx).is_empty());
        assert_eq!(
            crate::turn_policy::check(&s),
            Err(crate::turn_policy::RunStop::Aborted)
        );
    }

    #[tokio::test]
    async fn startup_failures_skip_with_their_typed_reason() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        let conn = Script::new(vec![
            failed(Kind::ExitedDuringStartup, false),
            stopped(Stop::EndTurn),
        ]);
        let s = walk(&conn, &ctx).await;
        assert!(!s.is_error);
        assert_eq!(skips(&ctx), vec![SkipReason::Unreachable]);
        let dir = tempfile::tempdir().unwrap();
        let ctx = walk_ctx(dir.path(), None);
        let conn = Script::new(vec![failed(Kind::Timeout, false), stopped(Stop::EndTurn)]);
        walk(&conn, &ctx).await;
        assert_eq!(skips(&ctx), vec![SkipReason::Unstable]);
    }
}
