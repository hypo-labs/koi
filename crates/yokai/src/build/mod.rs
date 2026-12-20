//! The Build loop: given a spec, sensors, guides, and a budget, drive a coding
//! agent until the working tree is green, then return a verdict. Knows nothing of
//! phases, commits, or the backlog. Commits nothing and marks nothing; "done" is
//! the supervisor's word.
//!
//! Thin: engineering intelligence lives in the agent and the judge, never here.
//! Sensors (commands, exit 0 means pass) gate convergence. The judge is a
//! read-only review turn that can only veto it. Blocking findings drive another
//! correction; the judge can never flip a red gate green.

use anyhow::Result;
use std::path::PathBuf;
use tokio::sync::mpsc::Sender;
use tori::{
    progress_channel, AgentConnector, PermissionMode, ProgressEvent, TurnRequest, TurnSummary,
};

mod feedback;
mod guide;
mod judge;
pub(crate) mod prompts;
mod sensor;
mod verdict;

pub use guide::Guide;
pub use judge::{Finding, Judge, JudgeReport, Severity};
pub use prompts::{build_spec, coder, judge as judge_prompt, plan, seal};
pub use sensor::{Sensor, SensorOutcome};
pub use verdict::{Budget, Verdict};

/// Everything the loop needs for a run. The connector is injected separately so
/// the loop stays testable (a fake connector drives the unit tests).
#[derive(Debug, Clone)]
pub struct LoopRequest {
    /// Prepared project whose gate must remain identical to its reviewed receipt.
    pub reviewed_gate: Option<PathBuf>,
    /// Repo the agent works in — the cwd for coder/judge turns and sensors.
    pub repo: PathBuf,
    /// Directory the feedback thread (`FEEDBACK.md`) is written to. The coder reads
    /// it by absolute path, so it need not be `repo`; junji points it at the working
    /// folder (`.koi/`) so the thread lives with the rest of the project's memory.
    pub feedback_dir: PathBuf,
    /// Agent to drive (`claude` | `cursor` | `opencode` | `codex`), passed through to the connector.
    pub agent: String,
    /// Desired model id (opaque); `None` ⇒ the agent's default.
    pub model: Option<String>,
    /// Desired effort/reasoning level (opaque); `None` ⇒ the agent's default.
    /// Alias for ACP `ThoughtLevel` — merged into [`Self::session_options`].
    pub effort: Option<String>,
    /// Opaque ACP session-config overrides (Cursor reasoning/fast, Mode, …).
    pub session_options: std::collections::BTreeMap<String, String>,
    /// Wall-clock budget per agent turn; `None` ⇒ tori default (30m).
    pub turn_timeout: Option<std::time::Duration>,
    /// Wall-clock budget per computational sensor; `None` ⇒ tori default (15m).
    pub sensor_timeout: Option<std::time::Duration>,
    /// The task to converge toward (caller-supplied, opaque to this loop).
    pub spec: String,
    /// Sensor commands; authoritative ones gate convergence.
    pub sensors: Vec<Sensor>,
    /// The advisory judge, or `None` to skip review entirely.
    pub judge: Option<Judge>,
    /// Feedforward context (wired in P4; accepted now to fix the signature).
    pub guides: Vec<Guide>,
    /// The loop bound.
    pub budget: Budget,
    /// When true, overwrite `FEEDBACK.md` and number from 1 (a new phase's first
    /// Build). When false, keep any existing thread and continue `## Iteration N`
    /// (triage re-run or resume of `[building]`).
    pub fresh_thread: bool,
    /// Crash-safe ACP session handle (ADR-0041). `None` in unit tests.
    pub live_session_path: Option<PathBuf>,
    /// Candidate walk at session open (ADR-0049). `None` in unit tests that pin agent on the request.
    pub walk: Option<crate::tiers::WalkCtx>,
}

/// Which turn within a Build iteration produced a summary — the coder (who edits)
/// or the advisory judge (read-only, often a different model). Each runs as its own
/// ACP session, so a consumer records them as separate sessions (ADR-0009).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRole {
    Coder,
    Judge,
}

impl TurnRole {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnRole::Coder => "coder",
            TurnRole::Judge => "judge",
        }
    }
}

/// What the loop streams to a consumer (the bin's printer, or junji's flow).
#[derive(Debug, Clone)]
pub enum LoopEvent {
    IterationStarted {
        n: u32,
        /// `None` when the Budget is unbounded (ADR-0044).
        max: Option<u32>,
    },
    /// Forwarded from a turn.
    Progress {
        event: ProgressEvent,
    },
    SensorResult(SensorOutcome),
    /// The judge turn is about to start (authoritative sensors green, judge configured).
    JudgeStarted,
    /// The judge turn will not run — authoritative sensors red, or judge disabled.
    JudgeSkipped,
    JudgeReviewed {
        blocking: usize,
        nits: usize,
    },
    /// A coder or judge turn finished — carries the turn's summary (its own session
    /// id, model, tokens, context window, cost) so a consumer can record it as a
    /// session. Emitted once per coder turn and once per judge turn (ADR-0009).
    TurnCompleted {
        iter: u32,
        role: TurnRole,
        summary: TurnSummary,
    },
}

/// Run the loop: coder turn → sensors → (judge only if authoritative sensors are
/// green) → if not converged, record failures to `FEEDBACK.md` → repeat. Stops on
/// convergence (every authoritative sensor green and no blocking judge finding) or
/// when the budget is spent. Writes only `FEEDBACK.md`; makes no commit. The judge
/// is skipped on a red authoritative gate. It cannot grant convergence, so a failed
/// cargo/lint turn would only burn another agent session.
pub async fn run(
    req: LoopRequest,
    connector: &dyn AgentConnector,
    events: Sender<LoopEvent>,
) -> Result<Verdict> {
    let feedback_path = req.feedback_dir.join(feedback::FILENAME);
    let last_recorded = feedback::prepare(&feedback_path, req.fresh_thread)?;
    // Absolute path for the prompt: the agent runs with cwd = repo, which may
    // differ from ours, and the file already exists so canonicalize resolves.
    let feedback_abs =
        std::fs::canonicalize(&feedback_path).unwrap_or_else(|_| feedback_path.clone());

    let mut last: Vec<SensorOutcome> = Vec::new();
    let mut last_judge: Option<JudgeReport> = None;
    let mut ran = last_recorded;
    // Summed across every coder + judge turn, so the verdict carries the run's cost
    // even when it doesn't converge (junji records it in the ledger).
    let mut cost_usd: Option<f64> = None;
    let mut tokens: Option<u64> = None;

    if req.budget.max_iters == Some(0) {
        return Ok(Verdict {
            converged: false,
            iterations: ran,
            sensors: last,
            judge: last_judge,
            cost_usd,
            tokens,
        });
    }
    let start = last_recorded.saturating_add(1);
    let cap = req
        .budget
        .max_iters
        .map(|c| start.saturating_add(c.saturating_sub(1)));
    let mut n = start;
    loop {
        if cap.is_some_and(|max| n > max) {
            break;
        }
        ran = n;
        let _ = events
            .send(LoopEvent::IterationStarted { n, max: cap })
            .await;

        // Coder turn — a fresh agent that rehydrates from the tree + spec +
        // FEEDBACK.md. ApproveAll: it must be free to edit files unattended.
        let prompt = prompts::coder(&req.spec, &feedback_abs, &req.guides);
        let coder = TurnRequest {
            cancel: None,
            repo: req.repo.clone(),
            agent: req.agent.clone(),
            model: req.model.clone(),
            effort: req.effort.clone(),
            session_options: req.session_options.clone(),
            timeout: req.turn_timeout,
            prompt,
            permission: PermissionMode::ApproveAll,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
            continuation_prompt: req
                .walk
                .as_ref()
                .filter(|ctx| ctx.token_savings)
                .map(|ctx| {
                    prompts::coder(
                        &crate::session_reuse::spec_reference(ctx),
                        &feedback_abs,
                        &req.guides,
                    )
                }),
        }
        .bind_live_session(
            req.live_session_path.as_deref(),
            crate::config::RoleKind::Coder.as_str(),
        );
        let coder_summary = run_turn_forwarding(
            connector,
            coder,
            &events,
            crate::config::RoleKind::Coder,
            req.walk.as_ref(),
        )
        .await?;
        add_cost(&mut cost_usd, coder_summary.accounted_cost());
        add_tokens(&mut tokens, coder_summary.accounted_tokens());
        // A login error, a refusal or an abort ends the loop before the sensors:
        // judging the tree would only judge work that never happened (ADR-0070).
        let stop = crate::turn_policy::check(&coder_summary);
        let _ = events
            .send(LoopEvent::TurnCompleted {
                iter: n,
                role: TurnRole::Coder,
                summary: coder_summary,
            })
            .await;
        stop?;

        // Sense — sensor commands against the tree.
        if let Some(folder) = &req.reviewed_gate {
            crate::gate_review::check_folder(folder)?;
        }
        let mut outcomes = Vec::with_capacity(req.sensors.len());
        for c in &req.sensors {
            let outcome = c.sense(&req.repo, req.sensor_timeout).await?;
            // Event omits output_tail (UI only needs name/passed); keep full outcome for feedback.
            let _ = events
                .send(LoopEvent::SensorResult(SensorOutcome {
                    name: outcome.name.clone(),
                    authoritative: outcome.authoritative,
                    passed: outcome.passed,
                    code: outcome.code,
                    output_tail: String::new(),
                }))
                .await;
            outcomes.push(outcome);
        }

        // Judge only when the authoritative gate is green — a red gate already
        // vetoes convergence, and the judge cannot flip it.
        let authoritative_green = outcomes
            .iter()
            .filter(|o| o.authoritative)
            .all(|o| o.passed);
        let judge_report = if authoritative_green {
            match &req.judge {
                Some(j) => {
                    let _ = events.send(LoopEvent::JudgeStarted).await;
                    let (report, judge_summary) = run_judge(connector, j, &req, &events).await?;
                    add_cost(&mut cost_usd, judge_summary.accounted_cost());
                    add_tokens(&mut tokens, judge_summary.accounted_tokens());
                    let stop = crate::turn_policy::check(&judge_summary);
                    let _ = events
                        .send(LoopEvent::TurnCompleted {
                            iter: n,
                            role: TurnRole::Judge,
                            summary: judge_summary,
                        })
                        .await;
                    stop?;
                    Some(report)
                }
                None => {
                    let _ = events.send(LoopEvent::JudgeSkipped).await;
                    None
                }
            }
        } else {
            let _ = events.send(LoopEvent::JudgeSkipped).await;
            None
        };

        if converged(&outcomes, judge_report.as_ref()) {
            return Ok(Verdict {
                converged: true,
                iterations: n,
                sensors: outcomes,
                judge: judge_report,
                cost_usd,
                tokens,
            });
        }

        // Not converged — record failing checks + findings for the next coder.
        let failing: Vec<&SensorOutcome> = outcomes.iter().filter(|o| !o.passed).collect();
        feedback::append_iteration(&feedback_path, n, &failing, judge_report.as_ref())?;
        last = outcomes;
        last_judge = judge_report;
        n = n.saturating_add(1);
    }

    Ok(Verdict {
        converged: false,
        iterations: ran,
        sensors: last,
        judge: last_judge,
        cost_usd,
        tokens,
    })
}

/// Converged iff every authoritative sensor passed and the judge has no blocking
/// findings. The judge can only veto, never grant, convergence. Advisory sensors
/// and judge nits are informational.
fn converged(outcomes: &[SensorOutcome], judge: Option<&JudgeReport>) -> bool {
    let sensors_ok = outcomes
        .iter()
        .filter(|o| o.authoritative)
        .all(|o| o.passed);
    let judge_ok = judge.map(|r| !r.has_blocking()).unwrap_or(true);
    sensors_ok && judge_ok
}

/// Run a turn, forwarding its progress to `events` as `LoopEvent::Progress`.
pub(crate) async fn run_turn_forwarding(
    connector: &dyn AgentConnector,
    turn: TurnRequest,
    events: &Sender<LoopEvent>,
    role: crate::config::RoleKind,
    walk: Option<&crate::tiers::WalkCtx>,
) -> Result<TurnSummary> {
    let (ptx, mut prx) = progress_channel();
    let fwd = {
        let events = events.clone();
        tokio::spawn(async move {
            while let Some(ev) = prx.recv().await {
                let _ = events.send(LoopEvent::Progress { event: ev }).await;
            }
        })
    };
    let summary = if let Some(ctx) = walk {
        crate::tiers::run_turn(connector, ctx, role, turn, ptx).await?
    } else {
        connector.run_turn(turn, ptx).await?
    };
    let _ = fwd.await;
    Ok(summary)
}

/// Run the read-only judge turn: forward its progress, capture its text, parse the
/// findings, and emit a `JudgeReviewed` summary. The judge writes nothing.
async fn run_judge(
    connector: &dyn AgentConnector,
    judge: &Judge,
    req: &LoopRequest,
    events: &Sender<LoopEvent>,
) -> Result<(JudgeReport, TurnSummary)> {
    let turn = TurnRequest {
        cancel: None,
        repo: req.repo.clone(),
        agent: judge.agent.clone().unwrap_or_else(|| req.agent.clone()),
        model: judge.model.clone().or_else(|| req.model.clone()),
        effort: judge.effort.clone().or_else(|| req.effort.clone()),
        session_options: req.session_options.clone(),
        timeout: req.turn_timeout,
        prompt: prompts::judge(&req.spec),
        permission: PermissionMode::ApproveReads,
        live_session_path: None,
        live_session_role: None,
        resume_session_id: None,
        keep_open: None,
        images: Default::default(),
        continuation_prompt: req
            .walk
            .as_ref()
            .filter(|ctx| ctx.token_savings)
            .map(|ctx| prompts::judge(&crate::session_reuse::spec_reference(ctx))),
    }
    .bind_live_session(
        req.live_session_path.as_deref(),
        crate::config::RoleKind::Judge.as_str(),
    );
    let (ptx, mut prx) = progress_channel();
    let collector = {
        let events = events.clone();
        tokio::spawn(async move {
            let mut text = String::new();
            while let Some(ev) = prx.recv().await {
                if let ProgressEvent::AgentText(t) = &ev {
                    text.push_str(t);
                }
                let _ = events.send(LoopEvent::Progress { event: ev }).await;
            }
            text
        })
    };
    let summary = if let Some(ctx) = req.walk.as_ref() {
        crate::tiers::run_turn(connector, ctx, crate::config::RoleKind::Judge, turn, ptx).await?
    } else {
        connector.run_turn(turn, ptx).await?
    };
    let text = collector.await.unwrap_or_default();

    let report = judge::parse_findings(&text);
    let _ = events
        .send(LoopEvent::JudgeReviewed {
            blocking: report.blocking_count(),
            nits: report.nit_count(),
        })
        .await;
    Ok((report, summary))
}

/// Fold an optional turn cost into a running total. `None` + `None` stays `None`
/// so "nothing reported" is never recorded as a real `$0`.
pub(crate) fn add_cost(acc: &mut Option<f64>, v: Option<f64>) {
    if let Some(x) = v {
        *acc = Some(acc.unwrap_or(0.0) + x);
    }
}

/// Fold an optional token count into a running total.
pub(crate) fn add_tokens(acc: &mut Option<u64>, v: Option<u64>) {
    if let Some(x) = v {
        *acc = Some(acc.unwrap_or(0) + x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use tokio::task::JoinHandle;
    use tori::TurnSummary;

    /// A connector that runs no real agent. Coder turns optionally write a
    /// `marker` file (so a sensor can flip green); judge turns emit a canned JSON
    /// response per call. Coder vs judge is told apart by the prompt.
    const COST_PER_TURN: f64 = 0.01;
    const TOK_PER_TURN: u64 = 100;

    struct FakeConnector {
        coder_calls: Arc<AtomicU32>,
        judge_calls: Arc<AtomicU32>,
        marker_on_coder_call: Option<u32>,
        judge_responses: Vec<String>,
    }

    #[async_trait]
    impl AgentConnector for FakeConnector {
        async fn run_turn(
            &self,
            req: TurnRequest,
            events: tokio::sync::mpsc::Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            if req.prompt.contains("code reviewer") {
                let idx = self.judge_calls.fetch_add(1, Ordering::SeqCst) as usize;
                let resp = self
                    .judge_responses
                    .get(idx)
                    .or_else(|| self.judge_responses.last())
                    .cloned()
                    .unwrap_or_else(|| "[]".to_string());
                let _ = events.send(ProgressEvent::AgentText(resp)).await;
            } else {
                let t = self.coder_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if Some(t) == self.marker_on_coder_call {
                    std::fs::write(req.repo.join("marker"), "ok")?;
                }
            }
            Ok(TurnSummary {
                cost_usd: Some(COST_PER_TURN),
                tokens: Some(TOK_PER_TURN),
                ..Default::default()
            })
        }

        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(Self {
                coder_calls: self.coder_calls.clone(),
                judge_calls: self.judge_calls.clone(),
                marker_on_coder_call: self.marker_on_coder_call,
                judge_responses: self.judge_responses.clone(),
            })
        }
    }

    fn fake(marker_on_coder_call: Option<u32>, judge_responses: Vec<&str>) -> FakeConnector {
        FakeConnector {
            coder_calls: Arc::new(AtomicU32::new(0)),
            judge_calls: Arc::new(AtomicU32::new(0)),
            marker_on_coder_call,
            judge_responses: judge_responses.into_iter().map(String::from).collect(),
        }
    }

    fn comp(command: &str, authoritative: bool) -> Sensor {
        Sensor {
            name: command.into(),
            command: command.into(),
            authoritative,
        }
    }

    fn outcome(name: &str, authoritative: bool, passed: bool) -> SensorOutcome {
        SensorOutcome {
            name: name.into(),
            authoritative,
            passed,
            code: Some(if passed { 0 } else { 1 }),
            output_tail: String::new(),
        }
    }

    fn request(
        repo: PathBuf,
        sensors: Vec<Sensor>,
        max_iters: u32,
        judge: Option<Judge>,
    ) -> LoopRequest {
        LoopRequest {
            reviewed_gate: None,
            feedback_dir: repo.clone(),
            repo,
            agent: "fake".into(),
            model: None,
            effort: None,
            session_options: Default::default(),
            turn_timeout: None,
            sensor_timeout: None,
            spec: "do the task".into(),
            sensors,
            judge,
            guides: vec![],
            budget: Budget {
                max_iters: Some(max_iters),
            },
            fresh_thread: true,
            live_session_path: None,
            walk: None,
        }
    }

    /// Drain LoopEvents into a vec so the channel stays open for the whole run.
    fn drain() -> (Sender<LoopEvent>, JoinHandle<Vec<LoopEvent>>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(tori::PROGRESS_CHANNEL_CAP);
        let h = tokio::spawn(async move {
            let mut v = Vec::new();
            while let Some(e) = rx.recv().await {
                v.push(e);
            }
            v
        });
        (tx, h)
    }

    fn read_feedback(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("FEEDBACK.md")).unwrap()
    }

    #[tokio::test]
    async fn converges_immediately_when_sensor_green() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        let req = request(dir.path().to_path_buf(), vec![comp("true", true)], 3, None);
        let v = run(req, &fake(None, vec![]), tx).await.unwrap();
        let _ = h.await;

        assert!(v.converged);
        assert_eq!(v.iterations, 1);
        let fb = read_feedback(dir.path());
        assert!(fb.contains("Build feedback"));
        assert!(!fb.contains("## Iteration")); // nothing failed, nothing recorded
    }

    #[tokio::test]
    async fn exhausts_budget_when_sensor_stays_red() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        let req = request(dir.path().to_path_buf(), vec![comp("false", true)], 2, None);
        let v = run(req, &fake(None, vec![]), tx).await.unwrap();
        let _ = h.await;

        assert!(!v.converged);
        assert_eq!(v.iterations, 2);
        let fb = read_feedback(dir.path());
        assert!(fb.contains("## Iteration 1"));
        assert!(fb.contains("## Iteration 2"));
    }

    #[tokio::test]
    async fn verdict_aggregates_cost_and_tokens_across_turns() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        // Sensor never green, no judge → exactly one coder turn per iteration.
        let req = request(dir.path().to_path_buf(), vec![comp("false", true)], 3, None);
        let v = run(req, &fake(None, vec![]), tx).await.unwrap();
        let _ = h.await;

        assert_eq!(v.iterations, 3);
        // 3 coder turns, each reporting TOK_PER_TURN — exact, so no float compare.
        assert_eq!(v.tokens, Some(3 * TOK_PER_TURN));
        assert!(v.cost_usd.is_some());
    }

    #[tokio::test]
    async fn converges_after_correction() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        // Sensor passes once `marker` exists; the fake creates it on coder call 2.
        let req = request(
            dir.path().to_path_buf(),
            vec![comp("test -f marker", true)],
            5,
            None,
        );
        let v = run(req, &fake(Some(2), vec![]), tx).await.unwrap();
        let _ = h.await;

        assert!(v.converged);
        assert_eq!(v.iterations, 2);
        let fb = read_feedback(dir.path());
        assert!(fb.contains("## Iteration 1")); // iter 1 failed → recorded
        assert!(!fb.contains("## Iteration 2")); // iter 2 converged → not recorded
    }

    #[tokio::test]
    async fn skips_judge_when_authoritative_sensors_are_red() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        let conn = fake(
            None,
            vec!["[{\"severity\":\"blocking\",\"message\":\"should not run\"}]"],
        );
        let req = request(
            dir.path().to_path_buf(),
            vec![comp("false", true)],
            2,
            Some(Judge::default()),
        );
        let v = run(req, &conn, tx).await.unwrap();
        let events = h.await.unwrap();

        assert!(!v.converged);
        assert_eq!(v.iterations, 2);
        assert!(v.judge.is_none());
        assert_eq!(conn.judge_calls.load(Ordering::SeqCst), 0);
        assert!(!events.iter().any(|e| matches!(
            e,
            LoopEvent::TurnCompleted {
                role: TurnRole::Judge,
                ..
            }
        )));
        assert!(
            events.iter().any(|e| matches!(e, LoopEvent::JudgeSkipped)),
            "red authoritative sensors must emit JudgeSkipped"
        );
        assert!(
            !events.iter().any(|e| matches!(e, LoopEvent::JudgeStarted)),
            "judge must not start when sensors are red"
        );
        let fb = read_feedback(dir.path());
        assert!(fb.contains("## Iteration 1"));
        assert!(!fb.contains("Judge findings"));
    }

    #[tokio::test]
    async fn judge_blocking_finding_vetoes_then_clears() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        // Gate is green throughout; the judge blocks on iteration 1, clears on 2.
        let req = request(
            dir.path().to_path_buf(),
            vec![comp("true", true)],
            3,
            Some(Judge::default()),
        );
        let responses = vec![
            "[{\"severity\":\"blocking\",\"message\":\"fix the edge case\"}]",
            "[]",
        ];
        let v = run(req, &fake(None, responses), tx).await.unwrap();
        let _ = h.await;

        assert!(v.converged);
        assert_eq!(v.iterations, 2); // gate green, but the veto cost one more pass
        let fb = read_feedback(dir.path());
        assert!(fb.contains("Judge findings"));
        assert!(fb.contains("fix the edge case"));
    }

    #[tokio::test]
    async fn judge_veto_can_exhaust_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        let req = request(
            dir.path().to_path_buf(),
            vec![comp("true", true)],
            2,
            Some(Judge::default()),
        );
        // One response, reused every call: the judge never relents.
        let v = run(
            req,
            &fake(
                None,
                vec!["[{\"severity\":\"blocking\",\"message\":\"nope\"}]"],
            ),
            tx,
        )
        .await
        .unwrap();
        let _ = h.await;

        assert!(!v.converged);
        assert_eq!(v.iterations, 2);
        assert!(v.judge.unwrap().has_blocking());
    }

    #[tokio::test]
    async fn judge_nits_do_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        let req = request(
            dir.path().to_path_buf(),
            vec![comp("true", true)],
            3,
            Some(Judge::default()),
        );
        let v = run(
            req,
            &fake(
                None,
                vec!["[{\"severity\":\"nit\",\"message\":\"rename this\"}]"],
            ),
            tx,
        )
        .await
        .unwrap();
        let _ = h.await;

        assert!(v.converged);
        assert_eq!(v.iterations, 1); // nits are advisory — they don't veto
        let judge = v.judge.unwrap();
        assert_eq!(judge.nit_count(), 1);
        assert!(!judge.has_blocking());
    }

    #[test]
    fn convergence_rule() {
        let pass_auth = outcome("a", true, true);
        let fail_auth = outcome("c", true, false);
        let fail_adv = outcome("b", false, false);

        // Authoritative green, advisory red, no judge → converged.
        assert!(converged(&[pass_auth.clone(), fail_adv], None));
        // A failing authoritative sensor → not converged.
        assert!(!converged(&[pass_auth.clone(), fail_auth], None));

        let blocking = JudgeReport {
            findings: vec![Finding {
                severity: Severity::Blocking,
                file: None,
                line: None,
                message: "x".into(),
            }],
            parse_error: None,
        };
        let nit = JudgeReport {
            findings: vec![Finding {
                severity: Severity::Nit,
                file: None,
                line: None,
                message: "y".into(),
            }],
            parse_error: None,
        };
        // Green gate but a blocking finding → vetoed.
        assert!(!converged(
            std::slice::from_ref(&pass_auth),
            Some(&blocking)
        ));
        // Green gate + only nits → converged.
        assert!(converged(std::slice::from_ref(&pass_auth), Some(&nit)));
    }

    #[test]
    fn prompt_carries_spec_and_guards() {
        let p = prompts::coder("SPECTEXT", Path::new("/tmp/FEEDBACK.md"), &[]);
        assert!(p.contains("SPECTEXT"));
        assert!(p.contains("FEEDBACK.md"));
        assert!(p.contains("do not run `git commit`"));
    }

    #[test]
    fn prompt_prepends_guides_before_the_spec() {
        let guides = vec![Guide::Inline("use snake_case".into())];
        let p = prompts::coder("SPECTEXT", Path::new("/tmp/FEEDBACK.md"), &guides);
        assert!(p.contains("use snake_case"));
        // Feedforward: guides land ahead of the task.
        assert!(p.find("use snake_case").unwrap() < p.find("SPECTEXT").unwrap());
    }

    #[tokio::test]
    async fn resume_keeps_prior_sections_and_continues_numbering() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        let first = request(dir.path().to_path_buf(), vec![comp("false", true)], 1, None);
        let v = run(first, &fake(None, vec![]), tx).await.unwrap();
        let _ = h.await;
        assert!(!v.converged);
        assert_eq!(v.iterations, 1);
        assert!(read_feedback(dir.path()).contains("## Iteration 1"));

        let (tx, h) = drain();
        let mut second = request(dir.path().to_path_buf(), vec![comp("false", true)], 1, None);
        second.fresh_thread = false;
        let v = run(second, &fake(None, vec![]), tx).await.unwrap();
        let events = h.await.unwrap();

        assert!(!v.converged);
        assert_eq!(v.iterations, 2);
        let fb = read_feedback(dir.path());
        assert!(fb.contains("## Iteration 1"), "{fb}");
        assert!(fb.contains("## Iteration 2"), "{fb}");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, LoopEvent::IterationStarted { n: 2, max: Some(2) })),
            "resume must emit IterationStarted at n=2, not restart at 1: {events:?}"
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, LoopEvent::IterationStarted { n: 1, .. })));
    }

    #[tokio::test]
    async fn fresh_thread_second_run_wipes_prior_sections() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, h) = drain();
        let first = request(dir.path().to_path_buf(), vec![comp("false", true)], 1, None);
        let _ = run(first, &fake(None, vec![]), tx).await.unwrap();
        let _ = h.await;
        std::fs::write(
            dir.path().join("FEEDBACK.md"),
            "# Build feedback\n\n## Iteration 1\n\nPRIOR_SECTION\n",
        )
        .unwrap();

        let (tx, h) = drain();
        let second = request(dir.path().to_path_buf(), vec![comp("false", true)], 1, None);
        let v = run(second, &fake(None, vec![]), tx).await.unwrap();
        let events = h.await.unwrap();

        assert_eq!(v.iterations, 1);
        let fb = read_feedback(dir.path());
        assert!(!fb.contains("PRIOR_SECTION"), "{fb}");
        assert!(fb.contains("## Iteration 1"), "{fb}");
        assert!(events
            .iter()
            .any(|e| matches!(e, LoopEvent::IterationStarted { n: 1, max: Some(1) })));
    }
}
