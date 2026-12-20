//! The supervisor — junji's autonomous-driver control loop, factored so both the
//! headless runner and the TUI drive the same per-phase logic (`step_once`).
//!
//! `step_once` runs exactly one runnable phase and verifies the on-disk contract
//! (phase `[done]` + new commit + gate green + a clean tree). The run is autonomous: `run` (headless)
//! and `drive` (the TUI) both loop it until a halt condition. Whether to stop
//! after one phase (`--once`) and whether to proceed through `[gated]` phases
//! (`allow_gated` / `--guarded`) come from the config; the live controls are the
//! abort, resume, and quit escape hatches.
//!
//! The supervisor carries NO knowledge of what the code should be. The connector
//! runs the agent; git + the gate decide "done".

use crate::abort::{AbortHandle, AbortRequest, CancellableConnector, STOP_BOUND};
use crate::config::RunConfig;
use crate::domain::{
    Act, GateOutcome, Phase, RecoveryMarker, RecoveryMode, RunRecord, SessionRecord,
};
use crate::turn_policy::{self, RunStop};
use crate::{acts, backlog, gate, ledger, recovery, sessions, vcs};
use anyhow::Result;
use tokio::sync::mpsc::{Sender, UnboundedReceiver};
use tori::{progress_channel, AgentConnector, PermissionMode, ProgressEvent, TurnSummary};

/// Terminal result of a whole run.
#[derive(Debug, Clone)]
pub enum Outcome {
    Complete,
    Halt(Halt),
    Advanced(String),
}

/// Why a run stopped, as a stable identifier a caller can act on (ADR-0082).
/// The sentence next to it is for a person and may be reworded; the code may not
/// change meaning once published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaltCode {
    /// The next phase is gated and the launch had no `--allow-gated`.
    Gated,
    /// The board's next action is not `/junji next`.
    BoardAction,
    /// The sensors are missing or their review does not match them.
    GateReviewRequired,
    /// A phase has no tier or no reason.
    AssessmentRequired,
    /// The `--max-cost` or `--max-tokens` ceiling is reached.
    Budget,
    /// A phase made no progress in two runs.
    Stall,
    /// The card, the commit, the gate or the tree missed and recovery did not take it.
    ContractMiss,
    /// Recovery is off and Build spent its Budget.
    NotConverged,
    /// Recovery spent `recovery_cycles` on one phase (ADR-0081).
    RecoveryExhausted,
    /// The agent asked for a login.
    LoginRequired,
    /// The agent refused, after the one fallback.
    Refusal,
    /// An agent turn failed or timed out.
    TurnFailed,
    /// The turn was cancelled with `session/cancel`.
    Aborted,
}

impl HaltCode {
    /// Every code, in the order the ADR lists them.
    pub const ALL: [HaltCode; 13] = [
        HaltCode::Gated,
        HaltCode::BoardAction,
        HaltCode::GateReviewRequired,
        HaltCode::AssessmentRequired,
        HaltCode::Budget,
        HaltCode::Stall,
        HaltCode::ContractMiss,
        HaltCode::NotConverged,
        HaltCode::RecoveryExhausted,
        HaltCode::LoginRequired,
        HaltCode::Refusal,
        HaltCode::TurnFailed,
        HaltCode::Aborted,
    ];

    /// The published spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            HaltCode::Gated => "gated",
            HaltCode::BoardAction => "board-action",
            HaltCode::GateReviewRequired => "gate-review-required",
            HaltCode::AssessmentRequired => "assessment-required",
            HaltCode::Budget => "budget",
            HaltCode::Stall => "stall",
            HaltCode::ContractMiss => "contract-miss",
            HaltCode::NotConverged => "not-converged",
            HaltCode::RecoveryExhausted => "recovery-exhausted",
            HaltCode::LoginRequired => "login-required",
            HaltCode::Refusal => "refusal",
            HaltCode::TurnFailed => "turn-failed",
            HaltCode::Aborted => "aborted",
        }
    }
}

/// A run that stopped for a person: the code, the phase in play (when one was
/// chosen) and the sentence shown to people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Halt {
    pub code: HaltCode,
    pub phase: Option<String>,
    pub reason: String,
}

/// Events streamed to a consumer (headless printer or the TUI).
///
/// Two layers share this channel. **Lifecycle** events mark where the run is —
/// `PhaseStarted`, `ActStarted`, `IterationStarted`, `SensorResult`,
/// `JudgeStarted` / `JudgeSkipped` / `JudgeReviewed`, `GateStarted`,
/// `PhaseVerified` — and let a consumer attribute everything else to its
/// phase → act → iteration context (ADR-0008 / ADR-0037). `Progress` carries the
/// connector's normalized agent output (text, tool calls, file edits) — a
/// *progress event*, deliberately distinct from a lifecycle event.
#[derive(Debug, Clone)]
pub enum SupervisorEvent {
    Log(String),
    PhaseStarted {
        id: String,
        title: String,
    },
    /// A new act began (Plan / Build / Seal). Only the acts flow emits these.
    ActStarted {
        act: Act,
    },
    /// A new Build iteration began (`n` of `max`; `max` is `None` when unbounded).
    IterationStarted {
        n: u32,
        max: Option<u32>,
    },
    /// One sensor's verdict for the current iteration (the gate, the judge…).
    SensorResult {
        name: String,
        passed: bool,
    },
    /// The judge turn is about to start.
    JudgeStarted,
    /// The judge turn will not run (red authoritative sensors, or judge off).
    JudgeSkipped,
    /// The judge reviewed this iteration: `blocking` vetoes, `nits` advisory.
    JudgeReviewed {
        blocking: usize,
        nits: usize,
    },
    /// Post-Seal contract gate check is underway (reuse or live sensors).
    GateStarted,
    /// A turn finished and was recorded as a session — Plan / Seal, or a
    /// Build coder/judge turn. Carries the durable `SessionRecord` (already appended to
    /// `sessions.jsonl`) so the TUI's sessions view shows every turn live (ADR-0009).
    SessionRecorded(SessionRecord),
    /// Connector progress.
    Progress {
        event: ProgressEvent,
    },
    PhaseVerified {
        id: String,
        gate_passed: bool,
        advanced: bool,
        commit_made: bool,
        cost_usd: Option<f64>,
        tokens: Option<u64>,
    },
    /// A recovery turn is underway — repair, Diagnose, or Fix (ADR-0044).
    Recovering {
        phase: String,
        mode: RecoveryMode,
    },
    /// In-flight work was killed or the agent disconnected; the TUI may resume.
    Stopped(String),
    Halted(String),
    Completed,
}

/// Commands from a consumer (the TUI) into the `drive` loop. Abort/Resume/Quit
/// are escape hatches — there is no pacing to control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// Kill the in-flight phase and park the run for inspection or resume.
    Abort,
    /// Continue after [`Control::Abort`] or an agent interrupt (fresh `LoopState`).
    Resume,
    /// Stop at the next phase boundary so preparation can safely edit settings.
    Prepare,
    Quit,
}

/// State threaded across `step_once` calls (the liveness/stall guard).
#[derive(Default)]
pub struct LoopState {
    stalled_phase: Option<String>,
    /// The phase the last step picked, for the Halt record (ADR-0082).
    phase: Option<String>,
}

/// Result of one `step_once`.
#[derive(Debug)]
pub enum StepResult {
    Advanced(String),
    /// Not marked done, but retryable once in a fresh run.
    Retry,
    /// Next runnable phase is `[gated]` and `allow_gated` was false.
    GatedPending {
        id: String,
    },
    /// No runnable phases remain.
    Complete,
    /// Broken contract or exhausted retry — needs a human. Not resumable in the TUI.
    Halt(HaltCode, String),
    /// Agent turn failed, timed out, or the adapter dropped. TUI parks; headless exits.
    Interrupted(String),
}

/// The on-disk facts gathered after a phase's turn — the raw material the
/// contract check reasons over. Pure data: no I/O, no agent, no clock. The
/// supervisor gathers these (git + backlog + gate), then [`classify`] turns
/// them into a [`Verdict`]. Keeping the decision pure is what makes the contract
/// testable without spawning an agent — the seam the recovery work builds on.
#[derive(Debug)]
pub struct ContractFacts {
    pub phase_id: String,
    /// Phase marked `[done]` in the backlog after the turn.
    pub advanced: bool,
    /// HEAD advanced — a new commit exists.
    pub commit_made: bool,
    /// The gate's verdict for this phase.
    pub gate: GateOutcome,
    /// Repo-relative dirty paths, already filtered of driver-owned audit files.
    pub dirty: Vec<String>,
    /// This phase already failed to advance once in a prior fresh run (the
    /// liveness/stall guard's memory).
    pub already_stalled: bool,
}

/// The contract verdict for a finished phase — the pure outcome of [`classify`],
/// which the supervisor maps back to a [`StepResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Contract satisfied — the phase is done.
    Advanced,
    /// Not marked done on its first run — retry once in a fresh window.
    Retry,
    /// Broken contract (or exhausted retry) — halt with this reason.
    Halt(String),
}

/// Decide a phase's fate from the on-disk facts — the contract, as a pure
/// function. The check order is load-bearing: progress (with the one-retry stall
/// guard) → commit → gate → clean tree. Every non-`Advanced` outcome is a halt
/// or a single retry; nothing here trusts the agent's self-report.
pub fn classify(f: &ContractFacts) -> Verdict {
    if !f.advanced {
        // Liveness guard: the first miss retries once in a fresh run; a second
        // consecutive miss on the same phase is a stall.
        return if f.already_stalled {
            Verdict::Halt(format!("phase {} made no progress in 2 runs", f.phase_id))
        } else {
            Verdict::Retry
        };
    }
    if !f.commit_made {
        return Verdict::Halt(format!(
            "phase {} marked done but produced no commit",
            f.phase_id
        ));
    }
    if !f.gate.passed {
        let last = f
            .gate
            .output_tail
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        // Put the sensor name early so a narrow header still shows which script
        // failed even when the output tail is clipped.
        let sensor = f
            .gate
            .failed_sensor
            .as_deref()
            .map(|s| format!("sensor {s}, "))
            .unwrap_or_default();
        return Verdict::Halt(format!(
            "gate red after phase {} ({}exit {:?}): {last}",
            f.phase_id, sensor, f.gate.code
        ));
    }
    if !f.dirty.is_empty() {
        // The deliverable must be *committed*, not merely present in the working
        // tree — a commit that omits it still satisfies commit_made and a green
        // gate (the gate reads the tree).
        return Verdict::Halt(format!(
            "phase {} left uncommitted changes ({}) — the work must be committed, \
             not left in the working tree",
            f.phase_id,
            f.dirty.join(", ")
        ));
    }
    Verdict::Advanced
}

pub struct Supervisor {
    pub cfg: RunConfig,
    /// The connector every turn of this run goes through, wrapped so each turn
    /// carries the run's cancel token (ADR-0071).
    pub connector: Box<dyn AgentConnector>,
    /// Graceful abort for the turn in flight (TUI abort/quit, headless closed pipe).
    abort: AbortHandle,
    /// Cached `.koi` path relative to the repo (stable for the run).
    wf_rel: Option<String>,
}

impl Supervisor {
    pub fn new(cfg: RunConfig, connector: Box<dyn AgentConnector>) -> Self {
        let wf_rel = working_folder_rel_to_repo(&cfg);
        let abort = AbortHandle::new();
        let connector: Box<dyn AgentConnector> = Box::new(CancellableConnector::new(
            std::sync::Arc::from(connector),
            abort.clone(),
        ));
        Self {
            cfg,
            connector,
            abort,
            wf_rel,
        }
    }

    /// The run's abort switch: `abort()` sends `session/cancel` to the live turn
    /// and makes every later turn stop before it starts, until `reset()`.
    pub fn abort_handle(&self) -> AbortHandle {
        self.abort.clone()
    }

    /// Run the next pending phase once and verify it — see [`Self::step_inner`].
    /// A turn that stops the run ([`RunStop`]: login, refusal, abort) ends the
    /// step here: a halt with the reason, or the abort park.
    pub async fn step_once(
        &self,
        st: &mut LoopState,
        allow_gated: bool,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<StepResult> {
        match self.step_inner(st, allow_gated, tx).await {
            Err(e) => match e.downcast::<RunStop>() {
                Ok(RunStop::Aborted) => Ok(StepResult::Interrupted(turn_policy::ABORTED.into())),
                Ok(stop) => {
                    let code = match stop {
                        RunStop::AuthRequired(_) => HaltCode::LoginRequired,
                        _ => HaltCode::Refusal,
                    };
                    Ok(StepResult::Halt(code, stop.to_string()))
                }
                Err(e) => Err(e),
            },
            other => other,
        }
    }

    /// Run the next pending phase once and verify it. Emits per-phase events
    /// (`PhaseStarted` / `Progress` / `PhaseVerified`) on `tx`; lifecycle events
    /// are the caller's responsibility.
    async fn step_inner(
        &self,
        st: &mut LoopState,
        allow_gated: bool,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<StepResult> {
        let phases = backlog::parse(&self.cfg.backlog_path())?;
        let Some(mut next) = backlog::first_runnable(&phases)?.cloned() else {
            return Ok(StepResult::Complete);
        };
        st.phase = Some(next.id.clone());

        let path = self.cfg.backlog_path();
        if crate::board::is_board(&path) {
            let action = crate::board::Board::read(&path)?.action;
            if action != "/junji next" {
                return Ok(StepResult::Halt(
                    HaltCode::BoardAction,
                    format!("Board next action is {action}"),
                ));
            }
        }
        self.cfg.apply_phase_override(&mut next);

        if next.gated && !allow_gated {
            return Ok(StepResult::GatedPending { id: next.id });
        }

        // The gate is the authoritative sensor and a precondition for every phase:
        // when no sensors exist the gate fails closed, and no agent turn can make it
        // green — the coder cannot infer the project's verification bar. Halt before
        // spending a turn (and before the Build loop burns its whole budget) rather
        // than discovering it after. Mirrors `doctor`'s sensors check.
        if let Some(reason) = missing_gate_halt(&self.cfg) {
            return Ok(StepResult::Halt(HaltCode::GateReviewRequired, reason));
        }
        if let Err(reason) = crate::assessment::check_phase(&self.cfg, &next.id) {
            return Ok(StepResult::Halt(
                HaltCode::AssessmentRequired,
                format!("phase assessment required: {reason}"),
            ));
        }

        // The run-wide cost ceiling (ADR-0010), enforced *before* spending a turn:
        // sum what the run already spent — every ledger row, recovery turns included
        // (the ledger accumulates across the fresh process spawned per phase, so the
        // sum is genuinely run-wide) — and halt at a phase boundary if a configured
        // ceiling is reached. Unset ceilings impose no limit. A turn's own cost is
        // unknowable until it runs, so a single turn may overshoot; the next phase's
        // pre-turn check is what halts (the cost/token ceiling is the economic brake).
        let (spent_cost, spent_tokens) = ledger::totals(&self.cfg.ledger_path());
        if let Some(reason) = cost_ceiling_halt_totals(
            spent_cost,
            spent_tokens,
            self.cfg.max_cost,
            self.cfg.max_tokens,
        ) {
            return Ok(StepResult::Halt(HaltCode::Budget, reason));
        }

        let head_before = vcs::head(&self.cfg.repo).await?;
        let _ = tx
            .send(SupervisorEvent::PhaseStarted {
                id: next.id.clone(),
                title: next.title.clone(),
            })
            .await;

        // Produce the work through Plan → Build → Seal.
        let (summary, build_gate) = match acts::run(
            &self.cfg,
            self.connector.as_ref(),
            &next,
            &self.cfg.build,
            tx,
        )
        .await?
        {
            acts::ActsOutcome::Sealed {
                summary,
                build_gate,
            } => (summary, build_gate),
            acts::ActsOutcome::BuildHalted { reason, summary } => {
                // Record what the non-converging build spent before halting. This
                // path returns before the ledger append below, so without it the
                // cost (often several turns) would vanish. The contract is broken
                // by definition — not advanced, no commit, gate not green — and
                // re-running the gate here would only repeat tengu's own sense.
                crate::gate_review::check(&self.cfg)?;
                let after = backlog::parse(&self.cfg.backlog_path())?;
                let advanced = backlog::is_done(&after, &next.id);
                let head_after = vcs::head(&self.cfg.repo).await?;
                let commit_made = head_after != head_before;
                self.append_ledger(
                    &next.id,
                    &summary,
                    false,
                    advanced,
                    commit_made,
                    head_before.clone(),
                    head_after,
                )?;
                if self.cfg.recovery {
                    return self
                        .recover_cycle(&next, &reason, head_before, st, tx)
                        .await;
                }
                return Ok(StepResult::Halt(HaltCode::NotConverged, reason));
            }
        };

        if summary.is_error {
            return Ok(StepResult::Interrupted(interrupt_reason(
                &format!("agent turn for {}", next.id),
                "failed or timed out",
                &summary,
            )));
        }

        // Verify the contract on disk — never trust the agent's self-report.
        let after = backlog::parse(&self.cfg.backlog_path())?;
        let advanced = backlog::is_done(&after, &next.id);
        let head_after = vcs::head(&self.cfg.repo).await?;
        let commit_made = head_after != head_before;
        // Snapshot dirty *before* the gate: paths the gate itself rewrites are not
        // a Seal bookkeeping miss (ADR-0022). Audit logs are excluded throughout.
        let dirty_before = self.audit_filtered_dirty().await?;
        let gate_outcome = self
            .resolve_gate(build_gate.as_ref(), &head_after, tx)
            .await?;
        let dirty_after = self.audit_filtered_dirty().await?;
        let dirty = contract_dirty(&dirty_before, &dirty_after);

        self.append_ledger(
            &next.id,
            &summary,
            gate_outcome.passed,
            advanced,
            commit_made,
            head_before.clone(),
            head_after,
        )?;

        let _ = tx
            .send(SupervisorEvent::PhaseVerified {
                id: next.id.clone(),
                gate_passed: gate_outcome.passed,
                advanced,
                commit_made,
                cost_usd: summary.accounted_cost(),
                tokens: summary.accounted_tokens(),
            })
            .await;

        let facts = ContractFacts {
            phase_id: next.id.clone(),
            advanced,
            commit_made,
            gate: gate_outcome,
            dirty,
            already_stalled: st.stalled_phase.as_deref() == Some(next.id.as_str()),
        };
        match classify(&facts) {
            Verdict::Advanced => {
                st.stalled_phase = None;
                Ok(StepResult::Advanced(next.id))
            }
            Verdict::Retry => {
                st.stalled_phase = Some(next.id.clone());
                let _ = tx
                    .send(SupervisorEvent::Log(format!(
                        "phase {} not marked done; retrying once in a fresh run",
                        next.id
                    )))
                    .await;
                Ok(StepResult::Retry)
            }
            Verdict::Halt(reason) => {
                if !self.cfg.recovery {
                    if !facts.gate.passed && facts.advanced {
                        self.unmark_after_gate_red(&facts.phase_id, tx).await;
                    }
                    let code = if facts.advanced {
                        HaltCode::ContractMiss
                    } else {
                        HaltCode::Stall
                    };
                    return Ok(StepResult::Halt(code, reason));
                }
                if let Some(ceiling) = ledger_ceiling(&self.cfg) {
                    return Ok(StepResult::Halt(HaltCode::Budget, ceiling));
                }
                if recovery::repairable(&facts) {
                    match self
                        .repair_once(
                            &next.id,
                            &facts.dirty,
                            head_before.clone(),
                            &reason,
                            None,
                            tx,
                        )
                        .await?
                    {
                        StepResult::Advanced(id) => {
                            st.stalled_phase = None;
                            return Ok(StepResult::Advanced(id));
                        }
                        StepResult::Interrupted(m) => {
                            return Ok(StepResult::Interrupted(m));
                        }
                        StepResult::Halt(HaltCode::Budget, m) => {
                            return Ok(StepResult::Halt(HaltCode::Budget, m));
                        }
                        _ => {}
                    }
                } else if !facts.gate.passed && facts.advanced {
                    self.unmark_after_gate_red(&facts.phase_id, tx).await;
                }
                self.recover_cycle(&next, &reason, head_before, st, tx)
                    .await
            }
        }
    }

    async fn unmark_after_gate_red(&self, phase_id: &str, tx: &Sender<SupervisorEvent>) {
        match backlog::unmark_done(&self.cfg.backlog_path(), phase_id) {
            Ok(true) => {
                let _ = tx
                    .send(SupervisorEvent::Log(format!(
                        "backlog: unmarked {phase_id} after gate red — relaunch will retry"
                    )))
                    .await;
            }
            Ok(false) => {}
            Err(e) => {
                let _ = tx
                    .send(SupervisorEvent::Log(format!(
                        "backlog: failed to unmark {phase_id} after gate red: {e}"
                    )))
                    .await;
            }
        }
    }

    /// One repair turn (ADR-0010 / ADR-0044). Advance on a clean re-verify; else
    /// return Halt so the caller can escalate into Diagnose. Never loops.
    async fn repair_once(
        &self,
        phase_id: &str,
        dirty: &[String],
        head_before: Option<String>,
        miss: &str,
        diagnosis: Option<&str>,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<StepResult> {
        let _ = tx
            .send(SupervisorEvent::Recovering {
                phase: phase_id.to_string(),
                mode: RecoveryMode::Repair,
            })
            .await;
        let (summary, text) = self
            .run_recovery_turn(
                recovery::repair_prompt(phase_id, dirty, diagnosis, &self.cfg.feedback_path()),
                PermissionMode::ApproveAll,
                crate::config::RoleKind::Repair,
                phase_id,
                tx,
            )
            .await?;
        sessions::record(
            &self.cfg.sessions_path(),
            tx,
            phase_id,
            summary.agent.as_deref().unwrap_or(&self.cfg.agent),
            None,
            None,
            Some("repair"),
            &summary,
            None,
            None,
        );
        turn_policy::check(&summary)?;
        if summary.is_error {
            return Ok(StepResult::Interrupted(interrupt_reason(
                &format!("recovery turn for {phase_id}"),
                "reported an error",
                &summary,
            )));
        }
        let re_facts = self.reverify(phase_id, &head_before).await?;
        let advanced_now = classify(&re_facts) == Verdict::Advanced;
        let outcome = if advanced_now {
            "resolved"
        } else {
            "unresolved"
        };
        let head_after = vcs::head(&self.cfg.repo).await?;
        let (decision, why, pointer) = match recovery::parse_emitted(&text) {
            Some(e) => (e.decision, e.why, e.pointer.or(head_after.clone())),
            None => (
                "repair turn".into(),
                "the gate was green; repair restored bookkeeping".into(),
                head_after.clone(),
            ),
        };
        self.persist_episode(
            recovery::Episode {
                phase: phase_id.to_string(),
                mode: RecoveryMode::Repair,
                miss: miss.to_string(),
                decision,
                why,
                outcome: outcome.to_string(),
                pointer,
            },
            &summary,
            &re_facts,
            head_before.clone(),
        )
        .await?;
        if advanced_now {
            let _ = tx
                .send(SupervisorEvent::Log(format!(
                    "recovered {phase_id} (repair) — restored a clean tree; advancing"
                )))
                .await;
            return Ok(StepResult::Advanced(phase_id.to_string()));
        }
        let _ = tx
            .send(SupervisorEvent::Log(format!(
                "repair for {phase_id} did not clear the contract"
            )))
            .await;
        Ok(StepResult::Halt(
            HaltCode::ContractMiss,
            format!("repair could not resolve {phase_id}"),
        ))
    }

    /// Diagnose → optional Fix → supervisor put-back, looping until Advanced, a
    /// real Halt (cost ceiling, interrupt) or `recovery_cycles` Diagnose cycles
    /// spent on this phase (ADR-0081). Diagnose itself cannot Halt (ADR-0044).
    async fn recover_cycle(
        &self,
        phase: &Phase,
        miss: &str,
        head_before: Option<String>,
        st: &mut LoopState,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<StepResult> {
        let phase_id = phase.id.clone();
        let mut cycles: u32 = 0;
        loop {
            if let Some(reason) = ledger_ceiling(&self.cfg) {
                return Ok(StepResult::Halt(HaltCode::Budget, reason));
            }
            if self.cfg.recovery_cycles.is_some_and(|max| cycles >= max) {
                return Ok(StepResult::Halt(
                    HaltCode::RecoveryExhausted,
                    format!(
                    "recovery did not resolve {phase_id} after {cycles} cycle(s); read {} and {}",
                    self.cfg.saves_dir().display(),
                    self.cfg.feedback_path().display()
                ),
                ));
            }
            cycles += 1;
            let _ = tx
                .send(SupervisorEvent::Recovering {
                    phase: phase_id.clone(),
                    mode: RecoveryMode::Diagnose,
                })
                .await;
            let recent = recovery::recent_bodies(&self.cfg.saves_dir(), 3);
            let prompt = recovery::diagnose_prompt(
                &phase_id,
                miss,
                &self.cfg.feedback_path(),
                &self.cfg.recovery_path(),
                &self.cfg.saves_dir(),
                &recent,
            );
            let (summary, text) = self
                .run_recovery_turn(
                    prompt,
                    PermissionMode::ApproveReads,
                    crate::config::RoleKind::Triage,
                    &phase_id,
                    tx,
                )
                .await?;
            sessions::record(
                &self.cfg.sessions_path(),
                tx,
                &phase_id,
                summary.agent.as_deref().unwrap_or(
                    self.cfg
                        .display_agent(crate::config::RoleKind::Triage, self.phase_tier(&phase_id)),
                ),
                None,
                None,
                Some("diagnose"),
                &summary,
                None,
                None,
            );
            turn_policy::check(&summary)?;
            if summary.is_error {
                return Ok(StepResult::Interrupted(interrupt_reason(
                    &format!("recovery turn for {phase_id}"),
                    "reported an error",
                    &summary,
                )));
            }
            let decision = recovery::parse_diagnose(&text);
            let step = recovery::diagnose_step(None, decision.as_ref());
            let (next_kind, diagnosis, guide) = match step {
                recovery::DiagnoseStep::Ceiling { reason } => {
                    return Ok(StepResult::Halt(HaltCode::Budget, reason));
                }
                recovery::DiagnoseStep::Fix { diagnosis } => ("fix", diagnosis, None),
                recovery::DiagnoseStep::Repair { diagnosis } => ("repair", diagnosis, None),
                recovery::DiagnoseStep::GrantBuild { guide, diagnosis } => {
                    ("grant_build", diagnosis, Some(guide))
                }
            };
            let facts = self.reverify(&phase_id, &head_before).await?;
            self.persist_episode(
                recovery::Episode {
                    phase: phase_id.clone(),
                    mode: RecoveryMode::Diagnose,
                    miss: miss.to_string(),
                    decision: next_kind.to_string(),
                    why: diagnosis.clone(),
                    outcome: "diagnosed".into(),
                    pointer: None,
                },
                &summary,
                &facts,
                head_before.clone(),
            )
            .await?;
            if let Some(reason) = ledger_ceiling(&self.cfg) {
                return Ok(StepResult::Halt(HaltCode::Budget, reason));
            }

            let after = match next_kind {
                "fix" => {
                    self.fix_once(&phase_id, &diagnosis, miss, head_before.clone(), tx)
                        .await?
                }
                "repair" => {
                    let dirty = self.audit_filtered_dirty().await?;
                    self.repair_once(
                        &phase_id,
                        &dirty,
                        head_before.clone(),
                        miss,
                        Some(&diagnosis),
                        tx,
                    )
                    .await?
                }
                _ => {
                    self.grant_build(
                        phase,
                        guide.unwrap_or(diagnosis.clone()),
                        head_before.clone(),
                        miss,
                        tx,
                    )
                    .await?
                }
            };
            match after {
                StepResult::Advanced(id) => {
                    st.stalled_phase = None;
                    return Ok(StepResult::Advanced(id));
                }
                StepResult::Interrupted(m) => return Ok(StepResult::Interrupted(m)),
                StepResult::Halt(HaltCode::Budget, m) => {
                    return Ok(StepResult::Halt(HaltCode::Budget, m));
                }
                _ => {
                    let re = self.reverify(&phase_id, &head_before).await?;
                    if classify(&re) == Verdict::Advanced {
                        st.stalled_phase = None;
                        return Ok(StepResult::Advanced(phase_id));
                    }
                    if next_kind != "repair" && recovery::repairable(&re) {
                        match self
                            .repair_once(
                                &phase_id,
                                &re.dirty,
                                head_before.clone(),
                                miss,
                                Some(&diagnosis),
                                tx,
                            )
                            .await?
                        {
                            StepResult::Advanced(id) => {
                                st.stalled_phase = None;
                                return Ok(StepResult::Advanced(id));
                            }
                            StepResult::Interrupted(m) => {
                                return Ok(StepResult::Interrupted(m));
                            }
                            StepResult::Halt(HaltCode::Budget, m) => {
                                return Ok(StepResult::Halt(HaltCode::Budget, m));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    async fn fix_once(
        &self,
        phase_id: &str,
        diagnosis: &str,
        miss: &str,
        head_before: Option<String>,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<StepResult> {
        let _ = tx
            .send(SupervisorEvent::Recovering {
                phase: phase_id.to_string(),
                mode: RecoveryMode::Fix,
            })
            .await;
        let (summary, text) = self
            .run_recovery_turn(
                recovery::fix_prompt(phase_id, diagnosis),
                PermissionMode::ApproveAll,
                crate::config::RoleKind::Fix,
                phase_id,
                tx,
            )
            .await?;
        sessions::record(
            &self.cfg.sessions_path(),
            tx,
            phase_id,
            summary.agent.as_deref().unwrap_or(&self.cfg.agent),
            None,
            None,
            Some("fix"),
            &summary,
            None,
            None,
        );
        turn_policy::check(&summary)?;
        if summary.is_error {
            return Ok(StepResult::Interrupted(interrupt_reason(
                &format!("recovery turn for {phase_id}"),
                "reported an error",
                &summary,
            )));
        }
        let re_facts = self.reverify(phase_id, &head_before).await?;
        let advanced_now = classify(&re_facts) == Verdict::Advanced;
        let (decision, why, pointer) = match recovery::parse_emitted(&text) {
            Some(e) => (e.decision, e.why, e.pointer),
            None => ("fix turn".into(), diagnosis.to_string(), None),
        };
        self.persist_episode(
            recovery::Episode {
                phase: phase_id.to_string(),
                mode: RecoveryMode::Fix,
                miss: miss.to_string(),
                decision,
                why,
                outcome: if advanced_now {
                    "resolved".into()
                } else {
                    "unresolved".into()
                },
                pointer,
            },
            &summary,
            &re_facts,
            head_before,
        )
        .await?;
        if advanced_now {
            return Ok(StepResult::Advanced(phase_id.to_string()));
        }
        Ok(StepResult::Halt(
            HaltCode::ContractMiss,
            format!("fix did not clear the contract for {phase_id}"),
        ))
    }

    async fn grant_build(
        &self,
        phase: &Phase,
        guide: String,
        head_before: Option<String>,
        miss: &str,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<StepResult> {
        let phase_id = phase.id.clone();
        if let Some(reason) = ledger_ceiling(&self.cfg) {
            return Ok(StepResult::Halt(HaltCode::Budget, reason));
        }
        let acts = acts::rerun_with_guide(
            &self.cfg,
            self.connector.as_ref(),
            phase,
            &self.cfg.build,
            guide,
            tx,
        )
        .await?;
        if acts.summary().is_error {
            return Ok(StepResult::Interrupted(interrupt_reason(
                &format!("agent turn for {phase_id}"),
                "failed or timed out",
                acts.summary(),
            )));
        }
        let build_gate = match &acts {
            acts::ActsOutcome::Sealed { build_gate, .. } => build_gate.clone(),
            acts::ActsOutcome::BuildHalted { .. } => None,
        };
        let re_facts = self
            .reverify_with_gate(&phase_id, &head_before, build_gate.as_ref(), tx)
            .await?;
        let advanced_now = classify(&re_facts) == Verdict::Advanced;
        self.persist_episode(
            recovery::Episode {
                phase: phase_id.clone(),
                mode: RecoveryMode::Diagnose,
                miss: miss.to_string(),
                decision: "grant_build".into(),
                why: "granted a full Build run".into(),
                outcome: if advanced_now {
                    "advanced".into()
                } else {
                    "unresolved".into()
                },
                pointer: Some(self.cfg.feedback_path().display().to_string()),
            },
            acts.summary(),
            &re_facts,
            head_before,
        )
        .await?;
        if advanced_now {
            let _ = tx
                .send(SupervisorEvent::Log(format!(
                    "recovered {phase_id} (diagnose) — granted Build advanced"
                )))
                .await;
            return Ok(StepResult::Advanced(phase_id));
        }
        Ok(StepResult::Halt(
            HaltCode::ContractMiss,
            format!("granted Build did not clear the contract for {phase_id}"),
        ))
    }

    async fn persist_episode(
        &self,
        ep: recovery::Episode,
        summary: &TurnSummary,
        facts: &ContractFacts,
        head_before: Option<String>,
    ) -> Result<()> {
        let head_after = vcs::head(&self.cfg.repo).await?;
        recovery::write_episode(&self.cfg.saves_dir(), &self.cfg.recovery_path(), &ep)?;
        self.append_recovery_ledger_row(
            summary,
            facts,
            head_before,
            head_after,
            ep.mode,
            &ep.outcome,
        )
    }

    async fn reverify(
        &self,
        phase_id: &str,
        head_before: &Option<String>,
    ) -> Result<ContractFacts> {
        self.reverify_inner(phase_id, head_before, None, None).await
    }

    async fn reverify_with_gate(
        &self,
        phase_id: &str,
        head_before: &Option<String>,
        build_gate: Option<&acts::BuildGateCache>,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<ContractFacts> {
        self.reverify_inner(phase_id, head_before, build_gate, Some(tx))
            .await
    }

    async fn reverify_inner(
        &self,
        phase_id: &str,
        head_before: &Option<String>,
        build_gate: Option<&acts::BuildGateCache>,
        tx: Option<&Sender<SupervisorEvent>>,
    ) -> Result<ContractFacts> {
        let after = backlog::parse(&self.cfg.backlog_path())?;
        let advanced = backlog::is_done(&after, phase_id);
        let head_after = vcs::head(&self.cfg.repo).await?;
        let commit_made = head_after != *head_before;
        let dirty_before = self.audit_filtered_dirty().await?;
        let gate_outcome = match tx {
            Some(tx) => self.resolve_gate(build_gate, &head_after, tx).await?,
            None => {
                gate::run(
                    &self.cfg.repo,
                    &self.cfg.sensors_dir(),
                    self.cfg.sensor_timeout,
                )
                .await?
            }
        };
        let dirty_after = self.audit_filtered_dirty().await?;
        let dirty = contract_dirty(&dirty_before, &dirty_after);
        Ok(ContractFacts {
            phase_id: phase_id.to_string(),
            advanced,
            commit_made,
            gate: gate_outcome,
            dirty,
            already_stalled: false,
        })
    }

    /// Run one recovery turn: walk the slot's band at session open (ADR-0049).
    /// Repair/Fix run `ApproveAll`; Diagnose runs `ApproveReads`.
    async fn run_recovery_turn(
        &self,
        prompt: String,
        permission: PermissionMode,
        role: crate::config::RoleKind,
        phase_id: &str,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<(TurnSummary, String)> {
        let (ptx, mut prx) = progress_channel();
        let fwd = {
            let tx = tx.clone();
            tokio::spawn(async move {
                while let Some(ev) = prx.recv().await {
                    let _ = tx.send(SupervisorEvent::Progress { event: ev }).await;
                }
            })
        };
        let phase_tier = self.phase_tier(phase_id);
        let req = recovery::RunRequest {
            repo: self.cfg.repo.clone(),
            agent: self.cfg.display_agent(role, phase_tier).to_string(),
            model: None,
            effort: None,
            session_options: self.cfg.session_options.clone(),
            timeout: self.cfg.agent_timeout,
            prompt,
            permission,
            live_session_path: Some(self.cfg.live_session_path()),
            walk: Some(crate::tiers::WalkCtx::from_run(
                &self.cfg, phase_id, phase_tier,
            )),
            role,
        };
        let (summary, text) = recovery::run(req, self.connector.as_ref(), ptx).await?;
        let _ = fwd.await;
        Ok((summary, text))
    }

    fn phase_tier(&self, phase_id: &str) -> crate::domain::ModelTier {
        crate::backlog::parse(&self.cfg.backlog_path())
            .ok()
            .and_then(|ph| {
                ph.into_iter().find(|p| p.id == phase_id).map(|mut p| {
                    self.cfg.apply_phase_override(&mut p);
                    p.tier
                })
            })
            .unwrap_or_default()
    }

    /// Dirty paths minus driver audit logs (ADR-0009 / ADR-0010).
    async fn audit_filtered_dirty(&self) -> Result<Vec<String>> {
        let wf_rel = self.wf_rel.as_deref();
        Ok(vcs::dirty_paths(&self.cfg.repo)
            .await?
            .into_iter()
            .filter(|p| !is_driver_audit_log(p, wf_rel))
            .collect())
    }

    /// Reuse a green Build sensor pass when Seal left the product tree unchanged
    /// (ADR-0035); otherwise re-run sensors.
    async fn resolve_gate(
        &self,
        build_gate: Option<&acts::BuildGateCache>,
        _head_after: &Option<String>,
        tx: &Sender<SupervisorEvent>,
    ) -> Result<GateOutcome> {
        crate::gate_review::check(&self.cfg)?;
        if let Some(cache) = build_gate {
            if cache.gate.passed {
                let wf_rel = self.wf_rel.clone().unwrap_or_else(|| ".koi/run".into());
                let after_fp = vcs::product_tree_fingerprint(
                    &self.cfg.repo,
                    &wf_rel,
                    vcs::ProductTreeSource::Head,
                )
                .await
                .ok()
                .flatten();
                let reuse = matches!(
                    (&cache.product_fingerprint, &after_fp),
                    (Some(before), Some(after)) if before == after
                );
                if reuse {
                    let _ = tx.send(SupervisorEvent::GateStarted).await;
                    let _ = tx
                        .send(SupervisorEvent::Log(
                            "gate: reusing green Build sensors (product tree unchanged after Seal)"
                                .into(),
                        ))
                        .await;
                    return Ok(cache.gate.clone());
                }
            }
        }
        let _ = tx.send(SupervisorEvent::GateStarted).await;
        let _ = tx
            .send(SupervisorEvent::Log("gate: running sensors…".into()))
            .await;
        gate::run(
            &self.cfg.repo,
            &self.cfg.sensors_dir(),
            self.cfg.sensor_timeout,
        )
        .await
    }

    /// Append a ledger row for a recovery turn, carrying the [`RecoveryMarker`].
    /// A distinct row from the phase's own (already appended) line — append-only —
    /// so the recovery turn's cost and outcome are audited without rewriting history.
    fn append_recovery_ledger_row(
        &self,
        summary: &TurnSummary,
        facts: &ContractFacts,
        head_before: Option<String>,
        head_after: Option<String>,
        mode: RecoveryMode,
        outcome: &str,
    ) -> Result<()> {
        ledger::append(
            &self.cfg.ledger_path(),
            &RunRecord {
                phase: facts.phase_id.clone(),
                agent: summary
                    .agent
                    .clone()
                    .unwrap_or_else(|| self.cfg.agent.clone()),
                model: summary.model.clone(),
                session_id: summary.session_id.clone(),
                tokens: summary.accounted_tokens(),
                context_size: summary.context_size,
                cost_usd: summary.accounted_cost(),
                gate_passed: facts.gate.passed,
                advanced: facts.advanced,
                commit_made: facts.commit_made,
                head_before,
                head_after,
                recovery: Some(RecoveryMarker {
                    mode,
                    outcome: outcome.to_string(),
                }),
                ended_at_unix: ledger::now_unix(),
                ..Default::default()
            },
        )
    }

    /// Append one phase's ledger row — the durable audit line (cost, tokens, gate,
    /// commit). Called from both the normal verify path and the tengu build-halt
    /// path, so a halted phase's cost is recorded too, never silently dropped.
    /// `advanced` is the backlog mark *at verify time* (before any ADR-0036 un-mark).
    #[allow(clippy::too_many_arguments)]
    fn append_ledger(
        &self,
        phase_id: &str,
        summary: &TurnSummary,
        gate_passed: bool,
        advanced: bool,
        commit_made: bool,
        head_before: Option<String>,
        head_after: Option<String>,
    ) -> Result<()> {
        ledger::append(
            &self.cfg.ledger_path(),
            &RunRecord {
                phase: phase_id.to_string(),
                agent: summary
                    .agent
                    .clone()
                    .unwrap_or_else(|| self.cfg.agent.clone()),
                model: summary.model.clone(),
                session_id: summary.session_id.clone(),
                tokens: summary.accounted_tokens(),
                context_size: summary.context_size,
                cost_usd: summary.accounted_cost(),
                gate_passed,
                advanced,
                commit_made,
                head_before,
                head_after,
                recovery: None,
                ended_at_unix: ledger::now_unix(),
                ..Default::default()
            },
        )
    }

    /// Headless runner. Loops until a halt/complete condition; with `--once`
    /// (`cfg.run_once`) returns after the first advanced phase instead.
    pub async fn run(&self, tx: Sender<SupervisorEvent>) -> Result<Outcome> {
        let mut st = LoopState::default();
        loop {
            match self.step_once(&mut st, self.cfg.allow_gated, &tx).await? {
                StepResult::Complete => {
                    let _ = tx
                        .send(SupervisorEvent::Log(consolidate_hint(&self.cfg)))
                        .await;
                    let _ = tx.send(SupervisorEvent::Completed).await;
                    return Ok(Outcome::Complete);
                }
                StepResult::GatedPending { id } => {
                    let msg =
                        format!("phase {id} is [gated] — explicitly authorize with --allow-gated to run it (standing directives still apply)");
                    let _ = tx.send(SupervisorEvent::Halted(msg.clone())).await;
                    return Ok(Outcome::Halt(Halt {
                        code: HaltCode::Gated,
                        phase: Some(id),
                        reason: msg,
                    }));
                }
                StepResult::Halt(code, msg) => {
                    let _ = tx.send(SupervisorEvent::Halted(msg.clone())).await;
                    return Ok(Outcome::Halt(Halt {
                        code,
                        phase: st.phase.take(),
                        reason: msg,
                    }));
                }
                StepResult::Interrupted(msg) => {
                    let _ = tx.send(SupervisorEvent::Halted(msg.clone())).await;
                    return Ok(Outcome::Halt(Halt {
                        code: interrupt_code(&msg),
                        phase: st.phase.take(),
                        reason: msg,
                    }));
                }
                StepResult::Retry => continue,
                StepResult::Advanced(id) => {
                    if self.cfg.run_once {
                        return Ok(Outcome::Advanced(id));
                    }
                }
            }
        }
    }

    /// Interactive runner for the TUI. Runs phases back to back with no pacing,
    /// staying responsive to abort/quit while a phase is in flight. Parks on abort
    /// or agent interrupt until Resume or Quit (ADR-0041). Returns on complete /
    /// contract halt / gated-with-`--guarded`, leaving the TUI open for inspection.
    pub async fn drive(self, mut ctrl_rx: UnboundedReceiver<Control>, tx: Sender<SupervisorEvent>) {
        let mut st = LoopState::default();
        let mut prepare = false;
        let mut retrying = false;

        loop {
            while let Ok(control) = ctrl_rx.try_recv() {
                match control {
                    Control::Quit => return,
                    Control::Prepare if !retrying => return,
                    Control::Prepare => prepare = true,
                    Control::Abort => {
                        let _ = tx
                            .send(SupervisorEvent::Stopped(
                                "stopped at phase boundary — [r] to resume".into(),
                            ))
                            .await;
                        if !park_until_resume(&mut ctrl_rx).await {
                            return;
                        }
                        self.abort.reset();
                    }
                    Control::Resume => {}
                }
            }
            // Run one phase, staying responsive to abort/quit while it runs.
            // Abort/quit with a turn live is graceful (ADR-0071): the run's token
            // sends `session/cancel` and the step unwinds on its own, bounded by
            // STOP_BOUND; a second request (or the bound) drops the `step`
            // future, which kills the agent's process group at once. With no
            // turn live (sensors, the gate) the step is dropped right away. The
            // inner block ends the borrow of `st` before we reset it on resume.
            let mut quitting = false;
            let res = {
                let step = self.step_once(&mut st, self.cfg.allow_gated, &tx);
                tokio::pin!(step);
                let mut stop_by: Option<tokio::time::Instant> = None;
                loop {
                    let bound = async {
                        match stop_by {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        done = &mut step => break Some(done),
                        _ = bound => {
                            let _ = tx
                                .send(SupervisorEvent::Log(
                                    "the agent did not stop in time — killed it".into(),
                                ))
                                .await;
                            break None;
                        }
                        ctrl = ctrl_rx.recv() => match ctrl {
                            None => return, // consumer gone: drop `step` ⇒ kill the agent
                            Some(c @ (Control::Abort | Control::Quit)) => {
                                quitting |= c == Control::Quit;
                                if stop_by.is_some() {
                                    // Second request: force.
                                    if quitting {
                                        return;
                                    }
                                    break None;
                                }
                                match self.abort.abort() {
                                    AbortRequest::Immediate if quitting => return,
                                    AbortRequest::Immediate => break None,
                                    AbortRequest::Graceful => {
                                        let _ = tx
                                            .send(SupervisorEvent::Log(format!(
                                                "stopping — sent session/cancel to the agent; waiting up to {}s for a clean stop ({} again to force)",
                                                STOP_BOUND.as_secs(),
                                                if quitting { "q" } else { "x" }
                                            )))
                                            .await;
                                        stop_by = Some(tokio::time::Instant::now() + STOP_BOUND);
                                    }
                                }
                            }
                            Some(Control::Resume) => {} // ignore while a phase is live
                            Some(Control::Prepare) => prepare = true,
                        },
                    }
                }
            };
            if quitting {
                return;
            }

            retrying = matches!(res, Some(Ok(StepResult::Retry)));
            if prepare && !retrying {
                let _ = tx
                    .send(SupervisorEvent::Stopped(
                        "phase finished — opening preparation".into(),
                    ))
                    .await;
                return;
            }
            let park = match res {
                None => Some(ABORTED_KILLED.to_string()),
                Some(Err(e)) => {
                    let _ = tx
                        .send(SupervisorEvent::Halted(format!("error: {e}")))
                        .await;
                    return;
                }
                Some(Ok(StepResult::Complete)) => {
                    let _ = tx
                        .send(SupervisorEvent::Log(consolidate_hint(&self.cfg)))
                        .await;
                    let _ = tx.send(SupervisorEvent::Completed).await;
                    return;
                }
                Some(Ok(StepResult::Halt(_, m))) => {
                    let _ = tx.send(SupervisorEvent::Halted(m)).await;
                    return;
                }
                Some(Ok(StepResult::Interrupted(m))) => Some(m),
                Some(Ok(StepResult::GatedPending { id })) => {
                    let _ = tx
                        .send(SupervisorEvent::Halted(format!(
                            "phase {id} is [gated] — explicitly authorize with --allow-gated to run it (standing directives still apply)"
                        )))
                        .await;
                    return;
                }
                Some(Ok(StepResult::Retry)) => {
                    continue;
                }
                Some(Ok(StepResult::Advanced(id))) => {
                    if self.cfg.run_once {
                        let _ = tx
                            .send(SupervisorEvent::Log(format!(
                                "ran one phase ({id}); stopping (--once) — [q] to quit"
                            )))
                            .await;
                        return;
                    }
                    None
                }
            };

            if let Some(reason) = park {
                let _ = tx.send(SupervisorEvent::Stopped(reason)).await;
                if !park_until_resume(&mut ctrl_rx).await {
                    return;
                }
                st = LoopState::default();
                self.abort.reset();
            }
        }
    }
}

/// Park reason when an abort had to kill the agent (no turn live, a second
/// request, or the agent ignored `session/cancel` past [`STOP_BOUND`]).
pub const ABORTED_KILLED: &str = "aborted — in-flight phase killed; [r] to resume";

/// The park reason for a failed turn: the turn's own reason when yokai knows a
/// specific one (partial work after the continuation bound, a typed failure),
/// else the generic wording.
fn interrupt_reason(what: &str, generic: &str, summary: &TurnSummary) -> String {
    let specific = turn_policy::is_partial_failure(summary)
        .then(|| summary.error.clone())
        .flatten();
    match specific {
        Some(reason) => format!("{what} stopped: {reason} — [r] to resume"),
        None => format!("{what} {generic} — [r] to resume"),
    }
}

/// Wait for Resume or Quit while the run is parked. `true` ⇒ continue driving.
async fn park_until_resume(ctrl_rx: &mut UnboundedReceiver<Control>) -> bool {
    loop {
        match ctrl_rx.recv().await {
            None | Some(Control::Quit | Control::Prepare) => return false,
            Some(Control::Resume) => return true,
            Some(Control::Abort) => {}
        }
    }
}

/// Precondition for running any phase: the gate a human reviewed still stands.
/// That is the sensor scripts in `.koi/sensors`, or the saved choice to run without
/// them. Returns the halt reason when it does not, else `None`.
fn missing_gate_halt(cfg: &RunConfig) -> Option<String> {
    crate::gate_review::check(cfg)
        .err()
        .map(|e| format!("gate review required: {e}"))
}

/// The run-wide cost ceiling (ADR-0010), as a pure decision over the ledger rows —
/// the I/O (reading the ledger) is the caller's, mirroring [`missing_gate_halt`].
/// Sums the run's spend and returns a halt reason when a *configured* ceiling has
/// been reached (`spent >= limit`), else `None`. **Cost is the preferred meter**
/// (agent-reported, so only the rows that reported it count); **tokens are the
/// fallback** (an approximate aggregate — the sum of each session's reported
/// occupancy); an unset ceiling imposes no limit. Recovery rows are ordinary rows
/// here, so their spend counts too. `>=` (reached), not `==`, so no float compare.
fn cost_ceiling_halt_totals(
    spent_cost: f64,
    spent_tokens: u64,
    max_cost: Option<f64>,
    max_tokens: Option<u64>,
) -> Option<String> {
    if let Some(limit) = max_cost {
        if spent_cost >= limit {
            return Some(format!(
                "cost ceiling reached — the run has spent ${spent_cost:.2}, at or above the --max-cost \
                 ${limit:.2} ceiling; halting before the next turn (raise --max-cost to continue)"
            ));
        }
    }
    if let Some(limit) = max_tokens {
        if spent_tokens >= limit {
            return Some(format!(
                "token ceiling reached — the run has spent {spent_tokens} tokens, at or above the \
                 --max-tokens {limit} ceiling; halting before the next turn (raise --max-tokens \
                 to continue)"
            ));
        }
    }
    None
}

fn ledger_ceiling(cfg: &RunConfig) -> Option<String> {
    let (spent_cost, spent_tokens) = ledger::totals(&cfg.ledger_path());
    cost_ceiling_halt_totals(spent_cost, spent_tokens, cfg.max_cost, cfg.max_tokens)
}

/// The code of an interrupted turn: a graceful abort, or a turn that failed.
fn interrupt_code(reason: &str) -> HaltCode {
    if reason == turn_policy::ABORTED {
        HaltCode::Aborted
    } else {
        HaltCode::TurnFailed
    }
}

#[cfg(test)]
fn cost_ceiling_halt(
    rows: &[RunRecord],
    max_cost: Option<f64>,
    max_tokens: Option<u64>,
) -> Option<String> {
    let spent_cost: f64 = rows.iter().filter_map(|r| r.cost_usd).sum();
    let spent_tokens: u64 = rows.iter().filter_map(|r| r.tokens).sum();
    cost_ceiling_halt_totals(spent_cost, spent_tokens, max_cost, max_tokens)
}

/// The actionable next step once every phase is done. `consolidate` is now
/// destructive (it removes the working folder), so we surface the command for a
/// human instead of auto-running it. `iterate` is the non-destructive alternative.
fn consolidate_hint(cfg: &RunConfig) -> String {
    format!(
        "all phases [done] — finalize with `/junji consolidate` on {} \
         (collapses the working folder into the deliverable spec and removes it; \
         git history is the archive), or `/junji iterate <request>` to grill more \
         work onto the backlog",
        cfg.working_folder.display()
    )
}

/// The working folder's path relative to the repo root (forward-slashed), so the
/// clean-tree check can recognize the driver's own audit logs living inside it.
/// `None` when it can't be resolved or lives outside the repo (git won't report
/// paths there anyway).
fn working_folder_rel_to_repo(cfg: &RunConfig) -> Option<String> {
    let repo = std::fs::canonicalize(&cfg.repo).ok()?;
    let wf = std::fs::canonicalize(&cfg.working_folder).ok()?;
    wf.strip_prefix(&repo)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
}

/// Contract dirtiness (ADR-0022): paths still dirty after the gate that were
/// already dirty before it. Gate-only side-effects are not a bookkeeping miss.
fn contract_dirty(before: &[String], after: &[String]) -> Vec<String> {
    after
        .iter()
        .filter(|p| before.iter().any(|b| b == *p))
        .cloned()
        .collect()
}

/// Is `path` (repo-relative, forward-slashed, as `git status` reports it) a
/// driver-owned bookkeeping file — a `.jsonl` audit log, the `RECOVERY.md` index,
/// the live-session handle, a save under `saves/`, or swarm scratch under `swarm/`
/// — inside the working folder?
/// Those are the supervisor's own appends, written during a turn or its recovery
/// and never the agent's to commit, so they must not count as a dirty tree.
fn is_driver_audit_log(path: &str, working_folder_rel: Option<&str>) -> bool {
    let Some(wf) = working_folder_rel else {
        return false;
    };
    match path
        .strip_prefix(wf)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        Some(name) => {
            if name == "session-reuse" || name.starts_with("session-reuse/") {
                return true;
            }
            if let Some(rest) = name.strip_prefix("saves/") {
                return !rest.is_empty() && !rest.contains('/');
            }
            // Worker scratches (ADR-0045) — entire `swarm/` tree is driver scratch.
            if name == "swarm" || name.starts_with("swarm/") {
                return true;
            }
            !name.contains('/')
                && (name.ends_with(".jsonl")
                    || name == "RECOVERY.md"
                    || name == "live-session.json")
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::Duration;
    use tori::PermissionMode;
    use tori::TurnRequest;
    use tori::PROGRESS_CHANNEL_CAP;

    fn default_build() -> crate::config::BuildConfig {
        crate::config::BuildConfig {
            max_iters: Some(1),
            judge: false,
            judge_model: None,
            guides: vec![],
        }
    }

    fn cfg_with_working_folder(working_folder: PathBuf) -> RunConfig {
        let mut cfg = RunConfig::for_tests("claude");
        cfg.working_folder = working_folder;
        cfg.build = default_build();
        cfg
    }

    #[test]
    fn missing_gate_halts_with_actionable_reason() {
        let dir = tempfile::tempdir().unwrap();
        // No sensors and no reviewed choice: every phase must halt before a turn.
        let cfg = cfg_with_working_folder(dir.path().to_path_buf());
        std::fs::write(cfg.context_path(), "## Verification bar\ncargo test\n").unwrap();
        let reason = missing_gate_halt(&cfg).expect("an unreviewed empty gate must halt the run");
        assert!(reason.contains("no sensor scripts"), "{reason}");
        assert!(reason.contains("run without them"), "{reason}");
    }

    #[test]
    fn a_reviewed_choice_to_run_without_checks_does_not_halt() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_working_folder(dir.path().to_path_buf());
        std::fs::write(cfg.context_path(), "## Verification bar\ncargo test\n").unwrap();
        crate::gate_review::record(&cfg, &crate::gate_review::capture(&cfg).unwrap()).unwrap();
        assert!(missing_gate_halt(&cfg).is_none());
        assert!(crate::gate_review::runs_without_checks(&cfg));
        // A script added later was never reviewed: the choice no longer stands.
        let sensors = cfg.sensors_dir();
        std::fs::create_dir_all(&sensors).unwrap();
        std::fs::write(sensors.join("new.sh"), "exit 0\n").unwrap();
        assert!(missing_gate_halt(&cfg).is_some());
    }

    #[test]
    fn present_gate_does_not_halt() {
        let dir = tempfile::tempdir().unwrap();
        let sensors = dir.path().join("sensors");
        std::fs::create_dir_all(&sensors).unwrap();
        std::fs::write(sensors.join("ok.sh"), "#!/usr/bin/env bash\nexit 0\n").unwrap();
        let cfg = cfg_with_working_folder(dir.path().to_path_buf());
        std::fs::write(
            cfg.context_path(),
            "## Verification bar\nbash sensors/ok.sh\n",
        )
        .unwrap();
        crate::gate_review::record(&cfg, &crate::gate_review::capture(&cfg).unwrap()).unwrap();
        assert!(missing_gate_halt(&cfg).is_none());
    }

    #[test]
    fn consolidate_hint_mentions_iterate() {
        let hint = consolidate_hint(&cfg_with_working_folder(PathBuf::from(".koi/run")));
        assert!(hint.contains("/junji consolidate"), "{hint}");
        assert!(hint.contains("/junji iterate"), "{hint}");
        assert!(hint.contains(".koi/run"), "{hint}");
    }

    // --- The contract, decided purely: classify() across every branch ---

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
                output_tail: if gate_passed {
                    String::new()
                } else {
                    "boom\n".into()
                },
                failed_sensor: if gate_passed {
                    None
                } else {
                    Some("boom".into())
                },
            },
            dirty: dirty.iter().map(|s| s.to_string()).collect(),
            already_stalled: false,
        }
    }

    #[test]
    fn classify_advances_on_a_clean_green_contract() {
        assert_eq!(classify(&facts(true, true, true, &[])), Verdict::Advanced);
    }

    #[test]
    fn classify_retries_a_first_miss_then_halts_on_repeat() {
        let mut f = facts(false, false, true, &[]);
        assert_eq!(classify(&f), Verdict::Retry);
        f.already_stalled = true;
        match classify(&f) {
            Verdict::Halt(m) => assert!(m.contains("made no progress in 2 runs"), "{m}"),
            v => panic!("expected stall halt, got {v:?}"),
        }
    }

    #[test]
    fn classify_halts_when_marked_done_without_a_commit() {
        match classify(&facts(true, false, true, &[])) {
            Verdict::Halt(m) => assert!(m.contains("produced no commit"), "{m}"),
            v => panic!("expected no-commit halt, got {v:?}"),
        }
    }

    #[test]
    fn classify_halts_on_a_red_gate_with_the_last_line() {
        match classify(&facts(true, true, false, &[])) {
            Verdict::Halt(m) => {
                assert!(m.contains("gate red after phase P0"), "{m}");
                assert!(m.contains("sensor boom"), "{m}");
                assert!(m.contains("exit Some(1)"), "{m}");
                assert!(m.contains("boom"), "{m}");
            }
            v => panic!("expected gate-red halt, got {v:?}"),
        }
    }

    #[test]
    fn classify_gate_red_without_sensor_name_still_halts() {
        let mut f = facts(true, true, false, &[]);
        f.gate.failed_sensor = None;
        match classify(&f) {
            Verdict::Halt(m) => {
                assert!(m.contains("gate red after phase P0"), "{m}");
                assert!(!m.contains("sensor "), "{m}");
            }
            v => panic!("expected gate-red halt, got {v:?}"),
        }
    }

    #[test]
    fn classify_halts_on_a_dirty_tree_listing_the_paths() {
        match classify(&facts(true, true, true, &["README.md", "src/x.rs"])) {
            Verdict::Halt(m) => {
                assert!(m.contains("left uncommitted changes"), "{m}");
                assert!(m.contains("README.md") && m.contains("src/x.rs"), "{m}");
            }
            v => panic!("expected dirty halt, got {v:?}"),
        }
    }

    // --- The dirty-check exclusion: which paths are the driver's own audit logs ---

    #[test]
    fn driver_audit_files_excluded_only_as_direct_children() {
        let wf = Some(".koi");
        // The driver's own appends — excluded so they never read as uncommitted work.
        assert!(is_driver_audit_log(".koi/sessions.jsonl", wf));
        assert!(is_driver_audit_log(".koi/ledger.jsonl", wf));
        assert!(is_driver_audit_log(".koi/RECOVERY.md", wf));
        assert!(is_driver_audit_log(".koi/live-session.json", wf));
        assert!(is_driver_audit_log(".koi/saves/0001.md", wf));
        assert!(is_driver_audit_log(".koi/swarm/implement/1/foo", wf));
        assert!(is_driver_audit_log(".koi/swarm/judge/items.json", wf));
        // Still dirty: a non-audit working file, a nested file, a source file, bare
        // root files, a nested save, and the case where the working folder can't be resolved.
        assert!(!is_driver_audit_log(".koi/BACKLOG.md", wf));
        assert!(!is_driver_audit_log(".koi/phases/p.jsonl", wf));
        assert!(!is_driver_audit_log(".koi/phases/RECOVERY.md", wf));
        assert!(!is_driver_audit_log(".koi/saves/nested/0001.md", wf));
        assert!(!is_driver_audit_log("src/main.rs", wf));
        assert!(!is_driver_audit_log("sessions.jsonl", wf));
        assert!(!is_driver_audit_log("RECOVERY.md", wf));
        assert!(!is_driver_audit_log(".koi/sessions.jsonl", None));
    }

    // --- The connector seam: a fake agent drives a whole step_once ---

    type TurnEffect = Box<dyn Fn(&Path) + Send + Sync>;

    /// One scripted turn: a side effect on the tree, plus optional `AgentText` to
    /// stream (e.g. a recovery turn's emitted JSON note).
    struct TurnBehavior {
        effect: TurnEffect,
        text: Option<String>,
    }

    impl TurnBehavior {
        fn effect(effect: impl Fn(&Path) + Send + Sync + 'static) -> Self {
            Self {
                effect: Box::new(effect),
                text: None,
            }
        }
        fn with_text(mut self, text: &str) -> Self {
            self.text = Some(text.to_string());
            self
        }
    }

    /// A connector that runs no real agent: each turn runs a scripted side effect to
    /// simulate the agent's work on the tree, optionally streams `AgentText`, then
    /// returns a canned summary. Behaviors are consumed in order and the **last one
    /// repeats**, so a single-behavior connector acts identically every turn (the
    /// P0/P1 scenarios) while a multi-behavior one scripts a phase turn and then its
    /// recovery turn(s). The reusable seam recovery phases drive their scenarios through.
    struct FakeConnector {
        behaviors: Vec<TurnBehavior>,
        calls: std::sync::atomic::AtomicUsize,
        hang_first: std::sync::atomic::AtomicBool,
        /// The hanging turn ignores `session/cancel` (an unresponsive agent).
        deaf: std::sync::atomic::AtomicBool,
        /// Scripted summaries (stop reason, error kind…) for turns by index; the
        /// last one repeats. Empty ⇒ the plain summary.
        outcomes: Vec<TurnSummary>,
        error_all: std::sync::atomic::AtomicBool,
        last_resume: std::sync::Mutex<Option<String>>,
        /// `(prompt, posture)` of every turn, for the ADR-0066 posture sensor.
        turns: std::sync::Arc<std::sync::Mutex<Vec<(String, PermissionMode)>>>,
    }

    impl FakeConnector {
        fn noop() -> Self {
            Self::scripted(vec![TurnBehavior::effect(|_: &Path| {})])
        }
        fn with_effect(effect: impl Fn(&Path) + Send + Sync + 'static) -> Self {
            Self::scripted(vec![TurnBehavior::effect(effect)])
        }
        fn scripted(behaviors: Vec<TurnBehavior>) -> Self {
            Self {
                behaviors,
                calls: std::sync::atomic::AtomicUsize::new(0),
                hang_first: std::sync::atomic::AtomicBool::new(false),
                deaf: std::sync::atomic::AtomicBool::new(false),
                outcomes: Vec::new(),
                error_all: std::sync::atomic::AtomicBool::new(false),
                last_resume: std::sync::Mutex::new(None),
                turns: Default::default(),
            }
        }
        fn hanging() -> Self {
            let s = Self::noop();
            s.hang_first
                .store(true, std::sync::atomic::Ordering::SeqCst);
            s
        }
        fn failing() -> Self {
            let s = Self::noop();
            s.error_all.store(true, std::sync::atomic::Ordering::SeqCst);
            s
        }
        /// Hangs on its first turn and ignores the cancel token.
        fn deaf() -> Self {
            let s = Self::hanging();
            s.deaf.store(true, std::sync::atomic::Ordering::SeqCst);
            s
        }
        fn with_outcomes(mut self, outcomes: Vec<TurnSummary>) -> Self {
            self.outcomes = outcomes;
            self
        }
    }

    #[async_trait]
    impl AgentConnector for FakeConnector {
        async fn run_turn(
            &self,
            req: TurnRequest,
            events: Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            use std::sync::atomic::Ordering;
            let i = self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_resume.lock().unwrap() = req.resume_session_id.clone();
            self.turns
                .lock()
                .unwrap()
                .push((req.prompt.clone(), req.permission.clone()));
            if self.hang_first.load(Ordering::SeqCst) && i == 0 {
                // Like Tori: a live turn stops on its cancel token, unless deaf.
                match req.cancel.clone() {
                    Some(token) if !self.deaf.load(Ordering::SeqCst) => {
                        token.cancelled().await;
                        let mut s = crate::abort::cancelled_summary(&req.agent);
                        s.session_id = Some("fake".into());
                        s.stop_reason = Some(tori::StopReason::Cancelled);
                        return Ok(s);
                    }
                    _ => std::future::pending::<()>().await,
                }
            }
            let b = &self.behaviors[i.min(self.behaviors.len() - 1)];
            (b.effect)(&req.repo);
            if let Some(t) = &b.text {
                let _ = events.try_send(ProgressEvent::AgentText(t.clone()));
            }
            if !self.outcomes.is_empty() {
                let mut s = self.outcomes[i.min(self.outcomes.len() - 1)].clone();
                s.session_id.get_or_insert_with(|| "fake".into());
                return Ok(s);
            }
            Ok(TurnSummary {
                is_error: self.error_all.load(Ordering::SeqCst),
                session_id: Some("fake".into()),
                ..TurnSummary::default()
            })
        }

        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(Self::noop())
        }
    }

    /// Bounded event channel with a background drain so tests never block on send.
    fn event_tx() -> Sender<SupervisorEvent> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(PROGRESS_CHANNEL_CAP);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        tx
    }

    fn git(repo: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }

    /// A temp git repo with a committed `.koi/` working folder holding one
    /// pending phase, a phase plan (Plan act is skipped when it already exists),
    /// and a passing gate. Keep the returned TempDir alive.
    fn setup_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        let wf = repo.join(".koi");
        std::fs::create_dir_all(wf.join("phases")).unwrap();
        std::fs::write(wf.join("BACKLOG.md"), "### [todo] P0 - Test phase\n").unwrap();
        std::fs::write(
            wf.join("phases/phase-00-test.md"),
            "# Phase 00 — Test\n\nImplement P0.\n",
        )
        .unwrap();
        std::fs::create_dir_all(wf.join("sensors")).unwrap();
        std::fs::write(wf.join("sensors/ok.sh"), "#!/usr/bin/env bash\nexit 0\n").unwrap();
        // METHOD / CONTEXT are referenced by tengu guides; content unused by the fake agent.
        std::fs::write(wf.join("METHOD.md"), "# how\n").unwrap();
        std::fs::write(
            wf.join("CONTEXT.md"),
            "# context\n## Verification bar\nbash .koi/sensors/ok.sh\n",
        )
        .unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "init"]);
        dir
    }

    fn cfg_in_repo(repo: &Path) -> RunConfig {
        let mut cfg = RunConfig::for_tests("claude");
        cfg.repo = repo.to_path_buf();
        cfg.working_folder = repo.join(".koi");
        cfg.build = default_build();
        crate::gate_review::record(&cfg, &crate::gate_review::capture(&cfg).unwrap()).unwrap();
        let sources = crate::assessment::capture(&cfg).unwrap();
        let choices = sources
            .keys()
            .map(|id| {
                (
                    id.clone(),
                    crate::config::PhaseOverride {
                        tier: Some(crate::ModelTier::Medium),
                        strategy: None,
                        reason: Some("Fixture phase".into()),
                        reviewed_sha256: None,
                    },
                )
            })
            .collect();
        crate::assessment::record(&cfg, &sources, choices).unwrap();
        cfg.phases = crate::config::load_project(&cfg.working_folder)
            .unwrap()
            .phases
            .unwrap_or_default();
        git(repo, &["add", ".koi/yokai.yml"]);
        git(
            repo,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "review gate",
                "--",
                ".koi/yokai.yml",
            ],
        );
        cfg
    }

    #[tokio::test]
    async fn step_once_drives_through_classify_retry_then_stall() {
        let dir = setup_repo();
        let mut cfg = cfg_in_repo(dir.path());
        cfg.recovery = false;
        let sup = Supervisor::new(cfg, Box::new(FakeConnector::noop()));
        let tx = event_tx();
        let mut st = LoopState::default();

        // A no-op turn leaves P0 pending → first run retries, second run stalls.
        assert!(matches!(
            sup.step_once(&mut st, false, &tx).await.unwrap(),
            StepResult::Retry
        ));
        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Halt(_, m) => assert!(m.contains("made no progress in 2 runs"), "{m}"),
            r => panic!("expected stall halt, got {r:?}"),
        }
    }

    #[tokio::test]
    async fn step_once_halts_when_the_agent_marks_done_without_committing() {
        let dir = setup_repo();
        // The "agent" marks P0 done in the backlog but makes no commit. With recovery
        // OFF this is the raw contract halt; with repair on (the default) this same
        // green-gate bookkeeping miss is instead intercepted — see the repair tests.
        let mut cfg = cfg_in_repo(dir.path());
        cfg.recovery = false;
        let sup = Supervisor::new(
            cfg,
            Box::new(FakeConnector::with_effect(|repo| {
                let wl = repo.join(".koi/BACKLOG.md");
                let done = std::fs::read_to_string(&wl)
                    .unwrap()
                    .replace("[todo]", "[done]")
                    .replace("[planning]", "[done]")
                    .replace("[building]", "[done]")
                    .replace("[sealing]", "[done]");
                std::fs::write(&wl, done).unwrap();
            })),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Halt(_, m) => assert!(m.contains("produced no commit"), "{m}"),
            r => panic!("expected no-commit halt, got {r:?}"),
        }
    }

    #[tokio::test]
    async fn a_login_error_halts_the_run_with_the_login_instruction_and_no_retry() {
        let dir = setup_repo();
        let conn = FakeConnector::noop().with_outcomes(vec![TurnSummary {
            is_error: true,
            error: Some("agent requires authentication".into()),
            error_kind: Some(tori::TurnErrorKind::AuthRequired),
            ..TurnSummary::default()
        }]);
        let turns = conn.turns.clone();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(conn));
        let mut st = LoopState::default();
        match sup.step_once(&mut st, false, &event_tx()).await.unwrap() {
            StepResult::Halt(_, m) => {
                assert!(m.contains("log in"), "{m}");
                assert!(m.contains("without retrying"), "{m}");
            }
            r => panic!("expected a login halt, got {r:?}"),
        }
        assert_eq!(
            turns.lock().unwrap().len(),
            1,
            "no retry, no walk, no recovery turn"
        );
    }

    #[tokio::test]
    async fn a_refusal_halts_with_its_reason_and_runs_no_sensors() {
        let dir = setup_repo();
        let conn = FakeConnector::noop().with_outcomes(vec![TurnSummary {
            stop_reason: Some(tori::StopReason::Refusal),
            ..TurnSummary::default()
        }]);
        let turns = conn.turns.clone();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(conn));
        let (tx, mut rx) = tokio::sync::mpsc::channel(PROGRESS_CHANNEL_CAP);
        let mut st = LoopState::default();
        let r = sup.step_once(&mut st, false, &tx).await.unwrap();
        drop(tx);
        match r {
            StepResult::Halt(_, m) => assert!(m.contains("refus"), "{m}"),
            r => panic!("expected a refusal halt, got {r:?}"),
        }
        // One candidate in the test band: one turn, never a repair turn.
        assert_eq!(turns.lock().unwrap().len(), 1);
        while let Some(ev) = rx.recv().await {
            assert!(
                !matches!(
                    ev,
                    SupervisorEvent::SensorResult { .. } | SupervisorEvent::GateStarted
                ),
                "no sensors after a refusal: {ev:?}"
            );
        }
    }

    #[tokio::test]
    async fn max_tokens_continues_the_same_session_before_the_act_moves_on() {
        let dir = setup_repo();
        let conn = FakeConnector::noop().with_outcomes(vec![
            TurnSummary {
                stop_reason: Some(tori::StopReason::MaxTokens),
                session_id: Some("s1".into()),
                ..TurnSummary::default()
            },
            TurnSummary {
                stop_reason: Some(tori::StopReason::EndTurn),
                session_id: Some("s1".into()),
                ..TurnSummary::default()
            },
        ]);
        let resume = std::sync::Arc::new(conn);
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(ArcConn(resume.clone())));
        let mut st = LoopState::default();
        let _ = sup.step_once(&mut st, false, &event_tx()).await.unwrap();
        let turns = resume.turns.lock().unwrap().clone();
        assert!(turns.len() >= 2, "{} turns", turns.len());
        // The second turn continued the first session.
        assert!(resume.calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }

    /// Shares a FakeConnector so a test can inspect it after the supervisor owns it.
    struct ArcConn(std::sync::Arc<FakeConnector>);

    #[async_trait]
    impl AgentConnector for ArcConn {
        async fn run_turn(
            &self,
            req: TurnRequest,
            events: Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            self.0.run_turn(req, events).await
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(ArcConn(self.0.clone()))
        }
    }

    #[tokio::test]
    async fn step_once_unmarks_backlog_when_gate_red_after_seal() {
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        std::fs::write(
            repo.join(".koi/sensors/ok.sh"),
            "#!/usr/bin/env bash\nif [ -e broken ]; then echo boom; exit 1; fi\n",
        )
        .unwrap();
        git(&repo, &["add", ".koi/sensors/ok.sh"]);
        git(&repo, &["commit", "-q", "-m", "conditional gate"]);
        let mut cfg = cfg_in_repo(&repo);
        cfg.recovery = false;
        // Build leaves sensors green; Seal marks [done], commits product, then
        // breaks the sensor so the supervisor gate re-runs red (ADR-0036).
        // (Plan is skipped — setup_repo already has the phase plan.)
        let sup = Supervisor::new(
            cfg,
            Box::new(FakeConnector::scripted(vec![
                TurnBehavior::effect(|_| {}), // Build coder
                TurnBehavior::effect(|repo| {
                    let wl = repo.join(".koi/BACKLOG.md");
                    let done = std::fs::read_to_string(&wl)
                        .unwrap()
                        .replace("[todo]", "[done]")
                        .replace("[planning]", "[done]")
                        .replace("[building]", "[done]")
                        .replace("[sealing]", "[done]");
                    std::fs::write(&wl, done).unwrap();
                    std::fs::write(repo.join("deliverable.txt"), "shipped\n").unwrap();
                    git(repo, &["add", "-A"]);
                    git(repo, &["commit", "-q", "-m", "P0 work"]);
                    std::fs::write(repo.join("broken"), "failure introduced after Seal\n").unwrap();
                }),
            ])),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Halt(_, m) => {
                assert!(m.contains("gate red after phase P0"), "{m}");
                assert!(m.contains("sensor ok"), "{m}");
            }
            r => panic!("expected gate-red halt, got {r:?}"),
        }
        let wl = std::fs::read_to_string(repo.join(".koi/BACKLOG.md")).unwrap();
        assert!(
            wl.contains("[todo]") && !wl.contains("[done]"),
            "backlog must be unmarked after gate red, got:\n{wl}"
        );
        assert!(
            !backlog::is_done(&backlog::parse_str(&wl), "P0"),
            "P0 must not stay done"
        );
    }

    #[tokio::test]
    async fn step_once_advances_despite_the_drivers_own_audit_logs() {
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        // The "agent" does a real phase: mark P0 [done], write a deliverable, commit it.
        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::with_effect(|repo| {
                let wl = repo.join(".koi/BACKLOG.md");
                let done = std::fs::read_to_string(&wl)
                    .unwrap()
                    .replace("[todo]", "[done]")
                    .replace("[planning]", "[done]")
                    .replace("[building]", "[done]")
                    .replace("[sealing]", "[done]");
                std::fs::write(&wl, done).unwrap();
                std::fs::write(repo.join("deliverable.txt"), "shipped\n").unwrap();
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "-q", "-m", "P0 work"]);
            })),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        // step_once itself writes .koi/sessions.jsonl (and ledger.jsonl) *after*
        // the turn; the P1 fix excludes both, so the contract reads clean and the
        // phase advances. Without the fix, sessions.jsonl trips the dirty halt.
        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance, got {r:?}"),
        }
        // Prove the log really was written (so it was excluded, not merely absent).
        assert!(
            repo.join(".koi/sessions.jsonl").is_file(),
            "the driver should have written its sessions log"
        );
        let session_rows = sessions::read(&repo.join(".koi/sessions.jsonl"));
        // Plan is skipped when the phase plan already exists (setup_repo seeds one).
        assert_eq!(
            session_rows.len(),
            2,
            "tengu records Build coder + Seal (Plan skipped)"
        );
        assert_eq!(session_rows[0].turn_label(), "Build · iter 1 · coder");
        assert_eq!(session_rows[1].turn_label(), "Seal");
        let _ledger_rows = ledger::read(&repo.join(".koi/ledger.jsonl"));
    }

    // --- Repair (ADR-0010 P3): the green-gate bookkeeping recovery, end to end ---

    /// Build-only: ship a committed deliverable and leave a second file uncommitted.
    /// Seal (the next scripted turn) marks `[done]`.
    fn phase_leaves_an_uncommitted_deliverable() -> TurnBehavior {
        TurnBehavior::effect(|repo| {
            std::fs::write(repo.join("committed.txt"), "shipped\n").unwrap();
            git(repo, &["add", "committed.txt"]);
            git(repo, &["commit", "-q", "-m", "P0 work"]);
            std::fs::write(repo.join("leftover.txt"), "forgot to commit me\n").unwrap();
        })
    }

    fn seal_marks_done() -> TurnBehavior {
        TurnBehavior::effect(|repo| {
            let wl = repo.join(".koi/BACKLOG.md");
            let done = std::fs::read_to_string(&wl)
                .unwrap()
                .replace("[todo]", "[done]")
                .replace("[planning]", "[done]")
                .replace("[building]", "[done]")
                .replace("[sealing]", "[done]");
            std::fs::write(&wl, done).unwrap();
            git(repo, &["add", ".koi/BACKLOG.md"]);
            git(repo, &["commit", "-q", "-m", "seal P0"]);
        })
    }

    #[tokio::test]
    async fn repair_commits_a_left_behind_deliverable_and_advances() {
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::scripted(vec![
                phase_leaves_an_uncommitted_deliverable(), // Build coder
                seal_marks_done(),
                // The recovery turn commits the leftover and emits a structured note.
                TurnBehavior::effect(|repo| {
                    git(repo, &["add", "-A"]);
                    git(repo, &["commit", "-q", "-m", "recover: commit leftover"]);
                })
                .with_text(
                    "{\"decision\":\"committed leftover.txt\",\"why\":\"gate green; a real deliverable\",\"pointer\":\"HEAD\"}",
                ),
            ])),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance after repair, got {r:?}"),
        }
        // The save was persisted, carrying the agent's emitted decision.
        let note = std::fs::read_to_string(repo.join(".koi/RECOVERY.md")).unwrap();
        assert!(note.contains("[0001](saves/0001.md)"), "{note}");
        assert!(note.contains("committed leftover.txt"), "{note}");
        let save = std::fs::read_to_string(repo.join(".koi/saves/0001.md")).unwrap();
        assert!(save.contains("committed leftover.txt"), "{save}");
        // The leftover really is committed now — it no longer shows as dirty.
        let dirty = vcs::dirty_paths(&repo).await.unwrap();
        assert!(
            !dirty.iter().any(|p| p.contains("leftover.txt")),
            "leftover should be committed: {dirty:?}"
        );
        let ledger_rows = ledger::read(&repo.join(".koi/ledger.jsonl"));
        let recovery = ledger_rows
            .iter()
            .rev()
            .find_map(|r| r.recovery.as_ref())
            .expect("repair ledger row");
        assert_eq!(recovery.outcome, "resolved");
    }

    #[test]
    fn contract_dirty_is_the_intersection_preserving_after_order() {
        let before = vec!["a".into(), "b".into()];
        let after = vec!["b".into(), "c".into(), "a".into()];
        assert_eq!(
            contract_dirty(&before, &after),
            vec!["b".to_string(), "a".to_string()]
        );
        assert!(contract_dirty(&[], &after).is_empty());
        assert!(contract_dirty(&before, &[]).is_empty());
    }

    #[tokio::test]
    async fn step_once_advances_when_only_the_gate_dirties_the_tree() {
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        // Tracked cache the supervisor gate will rewrite after a clean Seal.
        std::fs::write(repo.join("cache.txt"), "v1\n").unwrap();
        std::fs::create_dir_all(repo.join(".koi/sensors")).unwrap();
        std::fs::write(
            repo.join(".koi/sensors/cache.sh"),
            "#!/usr/bin/env bash\necho gate >> cache.txt\nexit 0\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(
            &repo,
            &["commit", "-q", "-m", "track cache + self-dirtying gate"],
        );

        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::scripted(vec![
                TurnBehavior::effect(|_| {}), // Build coder — sensors dirty cache.txt
                TurnBehavior::effect(|repo| {
                    // Seal adds deliverable (not present at Build fingerprint) and
                    // commits the Build sensor rewrite so the tree is clean before
                    // the supervisor gate. Fingerprints differ → gate re-runs and
                    // dirties cache.txt again (ADR-0022 / ADR-0035).
                    let wl = repo.join(".koi/BACKLOG.md");
                    let done = std::fs::read_to_string(&wl)
                        .unwrap()
                        .replace("[todo]", "[done]")
                        .replace("[planning]", "[done]")
                        .replace("[building]", "[done]")
                        .replace("[sealing]", "[done]");
                    std::fs::write(&wl, done).unwrap();
                    std::fs::write(repo.join("deliverable.txt"), "shipped\n").unwrap();
                    git(repo, &["add", "-A"]);
                    git(repo, &["commit", "-q", "-m", "P0 work"]);
                }),
            ])),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance despite gate-only dirtiness, got {r:?}"),
        }
        assert!(
            !repo.join(".koi/RECOVERY.md").is_file(),
            "gate-only dirtiness must not trigger repair"
        );
        // Porcelain still shows the gate rewrite — excluded from the contract only.
        let dirty = vcs::dirty_paths(&repo).await.unwrap();
        assert!(
            dirty.iter().any(|p| p.contains("cache.txt")),
            "gate should have dirtied cache.txt on disk: {dirty:?}"
        );
    }

    #[tokio::test]
    async fn repair_ignores_and_untracks_regenerable_noise_and_resolves() {
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        std::fs::create_dir_all(repo.join("node_modules/.cache")).unwrap();
        std::fs::write(repo.join("node_modules/.cache/results.json"), "old\n").unwrap();
        std::fs::create_dir_all(repo.join(".koi/sensors")).unwrap();
        std::fs::write(
            repo.join(".koi/sensors/cache.sh"),
            "#!/usr/bin/env bash\nprintf 'gate\\n' >> node_modules/.cache/results.json\nexit 0\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "track regenerable noise"]);

        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::scripted(vec![
                TurnBehavior::effect(|repo| {
                    std::fs::write(repo.join("deliverable.txt"), "shipped\n").unwrap();
                    git(repo, &["add", "deliverable.txt"]);
                    git(repo, &["commit", "-q", "-m", "P0 work"]);
                    // Regenerable noise left dirty (Seal slip) — also what the gate rewrites.
                    std::fs::write(repo.join("node_modules/.cache/results.json"), "mid\n").unwrap();
                }),
                seal_marks_done(),
                TurnBehavior::effect(|repo| {
                    let mut gi =
                        std::fs::read_to_string(repo.join(".gitignore")).unwrap_or_default();
                    if !gi.contains("node_modules/") {
                        if !gi.is_empty() && !gi.ends_with('\n') {
                            gi.push('\n');
                        }
                        gi.push_str("node_modules/\n");
                        std::fs::write(repo.join(".gitignore"), gi).unwrap();
                    }
                    git(repo, &["rm", "-r", "--cached", "node_modules"]);
                    git(repo, &["add", ".gitignore"]);
                    git(repo, &["commit", "-q", "-m", "chore: ignore node_modules"]);
                })
                .with_text(
                    "{\"decision\":\"ignored node_modules/\",\"why\":\"regenerable cache\",\"pointer\":\"HEAD\"}",
                ),
            ])),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance after ignore/untrack repair, got {r:?}"),
        }
        let note = std::fs::read_to_string(repo.join(".koi/RECOVERY.md")).unwrap();
        assert!(note.contains("ignored node_modules"), "{note}");
        let ledger_rows = ledger::read(&repo.join(".koi/ledger.jsonl"));
        let recovery = ledger_rows
            .iter()
            .rev()
            .find_map(|r| r.recovery.as_ref())
            .expect("repair ledger row");
        assert_eq!(recovery.outcome, "resolved");
        // Gate may rewrite the cache on disk, but ignored paths are not porcelain-dirty.
        let dirty = vcs::dirty_paths(&repo).await.unwrap();
        assert!(
            !dirty.iter().any(|p| p.contains("node_modules")),
            "ignored noise must not dirty porcelain: {dirty:?}"
        );
    }

    #[tokio::test]
    async fn failed_diagnosis_selected_repair_returns_to_diagnosis() {
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::scripted(vec![
                phase_leaves_an_uncommitted_deliverable(),
                seal_marks_done(),
                TurnBehavior::effect(|_| {}),
                TurnBehavior::effect(|_| {})
                    .with_text("{\"next\":\"repair\",\"diagnosis\":\"commit leftover\"}"),
                TurnBehavior::effect(|_| {}),
                TurnBehavior::effect(|_| {})
                    .with_text("{\"next\":\"fix\",\"diagnosis\":\"commit leftover\"}"),
                TurnBehavior::effect(|repo| {
                    git(repo, &["add", "-A"]);
                    git(repo, &["commit", "-q", "-m", "recover leftover"]);
                }),
            ])),
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            sup.step_once(&mut LoopState::default(), false, &event_tx()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(result, StepResult::Advanced(_)));
        let rows = sessions::read(&repo.join(".koi/sessions.jsonl"));
        let roles: Vec<_> = rows
            .iter()
            .filter(|r| r.act.is_none())
            .filter_map(|r| r.role.as_deref())
            .collect();
        assert_eq!(roles, ["repair", "diagnose", "repair", "diagnose", "fix"]);
    }

    #[tokio::test]
    async fn repair_then_diagnose_grant_build_clears_the_dirty_tree() {
        // Failed repair escalates into Diagnose → grant_build; the granted Build
        // commits the leftover and advances (ADR-0044).
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::scripted(vec![
                phase_leaves_an_uncommitted_deliverable(),
                seal_marks_done(),
                TurnBehavior::effect(|_repo| {}), // repair: still dirty
                TurnBehavior::effect(|_| {}).with_text(
                    "{\"next\":\"grant_build\",\"diagnosis\":\"leftover uncommitted\",\"guide\":\"commit leftover.txt\"}",
                ),
                TurnBehavior::effect(|repo| {
                    git(repo, &["add", "-A"]);
                    git(repo, &["commit", "-q", "-m", "recover: commit leftover"]);
                }),
                TurnBehavior::effect(|repo| {
                    let wl = repo.join(".koi/BACKLOG.md");
                    let done = std::fs::read_to_string(&wl)
                        .unwrap()
                        .replace("[todo]", "[done]")
                        .replace("[planning]", "[done]")
                        .replace("[building]", "[done]")
                        .replace("[sealing]", "[done]");
                    std::fs::write(&wl, done).unwrap();
                    git(repo, &["add", "-A"]);
                    let porcelain = std::process::Command::new("git")
                        .args(["status", "--porcelain"])
                        .current_dir(repo)
                        .output()
                        .unwrap();
                    if !porcelain.stdout.is_empty() {
                        git(repo, &["commit", "-q", "-m", "seal after grant"]);
                    }
                }),
            ])),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance after diagnose grant, got {r:?}"),
        }
        let note = std::fs::read_to_string(repo.join(".koi/RECOVERY.md")).unwrap();
        assert!(note.contains("[0001](saves/0001.md)"), "{note}");
        assert!(
            note.contains("grant_build") || note.contains("repair"),
            "{note}"
        );
        assert!(repo.join(".koi/saves/0001.md").is_file());
        let dirty = vcs::dirty_paths(&repo).await.unwrap();
        assert!(
            !dirty.iter().any(|p| p.contains("leftover.txt")),
            "leftover should be committed: {dirty:?}"
        );
    }

    /// Seal finds a pasted secret: it commits nothing, leaves the phase not done and
    /// records the finding in FEEDBACK.md (ADR-0074).
    fn seal_holds_the_commit() -> TurnBehavior {
        TurnBehavior::effect(|repo| {
            std::fs::write(
                repo.join(".koi/FEEDBACK.md"),
                "## Seal: possible secret\n\n- generic-api-key, config.txt:1\n",
            )
            .unwrap();
        })
    }

    #[tokio::test]
    async fn seal_holding_a_possible_secret_goes_back_to_build() {
        // Seal declines to commit and does not mark done. The phase is not treated
        // as done: the stall guard retries Seal once, then recovery's Diagnose reads
        // FEEDBACK.md and grants a Build that removes the value; the next Seal commits.
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        let connector = FakeConnector::scripted(vec![
            TurnBehavior::effect(|repo| {
                std::fs::write(repo.join("config.txt"), "token = pasted-value\n").unwrap();
            }), // Build coder
            seal_holds_the_commit(),
            seal_holds_the_commit(), // the stall guard's one retry (Seal again)
            TurnBehavior::effect(|_| {}).with_text(
                "{\"next\":\"grant_build\",\"diagnosis\":\"Seal held a possible secret in config.txt:1\",\"guide\":\"read the token from the environment\"}",
            ),
            TurnBehavior::effect(|repo| {
                std::fs::write(repo.join("config.txt"), "token = env:API_TOKEN\n").unwrap();
            }), // granted Build coder
            seal_marks_done_and_commits_all(),
        ]);
        let turns = connector.turns.clone();
        let sup = Supervisor::new(cfg_in_repo(&repo), Box::new(connector));
        let tx = event_tx();
        let mut st = LoopState::default();

        assert!(
            matches!(
                sup.step_once(&mut st, false, &tx).await.unwrap(),
                StepResult::Retry
            ),
            "a held Seal must not count as done"
        );
        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance after recovery's granted Build, got {r:?}"),
        }
        let note = std::fs::read_to_string(repo.join(".koi/RECOVERY.md")).unwrap();
        assert!(note.contains("grant_build"), "{note}");
        let committed = std::process::Command::new("git")
            .args(["show", "HEAD:config.txt"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&committed.stdout),
            "token = env:API_TOKEN\n"
        );
        let turns = turns.lock().unwrap();
        let seal = turns
            .iter()
            .find(|(p, _)| p.contains("COMPLETION steps"))
            .expect("a Seal turn ran");
        assert!(seal.0.contains(".koi/FEEDBACK.md"), "{}", seal.0);
        let coder_after_grant = turns
            .iter()
            .filter(|(p, _)| p.contains("You are the coder for one phase"))
            .nth(1)
            .expect("a granted Build coder turn ran");
        assert!(
            coder_after_grant
                .0
                .contains("read the token from the environment"),
            "{}",
            coder_after_grant.0
        );
    }

    fn seal_marks_done_and_commits_all() -> TurnBehavior {
        TurnBehavior::effect(|repo| {
            let wl = repo.join(".koi/BACKLOG.md");
            let done = std::fs::read_to_string(&wl)
                .unwrap()
                .replace("[todo]", "[done]")
                .replace("[planning]", "[done]")
                .replace("[building]", "[done]")
                .replace("[sealing]", "[done]");
            std::fs::write(&wl, done).unwrap();
            git(repo, &["add", "-A"]);
            git(repo, &["commit", "-q", "-m", "P0 work"]);
        })
    }

    #[tokio::test]
    async fn transcription_repair_marks_done_on_stall() {
        // Green gate, a commit exists, phase unmarked — stall Halt is repairable
        // transcription (ADR-0044). First miss is still Retry.
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::scripted(vec![
                TurnBehavior::effect(|repo| {
                    std::fs::write(repo.join("deliverable.txt"), "shipped\n").unwrap();
                    git(repo, &["add", "deliverable.txt"]);
                    git(repo, &["commit", "-q", "-m", "P0 work"]);
                }),
                TurnBehavior::effect(|_| {}), // Seal: does not mark [done]
                TurnBehavior::effect(|repo| {
                    let wl = repo.join(".koi/BACKLOG.md");
                    let done = std::fs::read_to_string(&wl)
                        .unwrap()
                        .replace("[todo]", "[done]")
                        .replace("[planning]", "[done]")
                        .replace("[building]", "[done]")
                        .replace("[sealing]", "[done]");
                    std::fs::write(&wl, done).unwrap();
                    git(repo, &["add", ".koi/BACKLOG.md"]);
                    git(repo, &["commit", "-q", "-m", "transcribe [done]"]);
                })
                .with_text(
                    "{\"decision\":\"transcribed [done]\",\"why\":\"commit exists; phase unmarked\"}",
                ),
            ])),
        );
        let tx = event_tx();
        let mut st = LoopState {
            stalled_phase: Some("P0".into()),
            ..Default::default()
        };

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected transcription repair to advance, got {r:?}"),
        }
        let wl = std::fs::read_to_string(repo.join(".koi/BACKLOG.md")).unwrap();
        assert!(wl.contains("[done]"), "{wl}");
        let save = std::fs::read_to_string(repo.join(".koi/saves/0001.md")).unwrap();
        assert!(
            save.contains("transcribed [done]") || save.contains("repair"),
            "{save}"
        );
    }

    // --- The run-wide cost ceiling (ADR-0010 P4): summed pre-turn from the ledger ---

    fn ledger_row(cost: Option<f64>, tokens: Option<u64>) -> RunRecord {
        RunRecord {
            phase: "P0".into(),
            agent: "claude".into(),
            tokens,
            cost_usd: cost,
            gate_passed: true,
            advanced: true,
            commit_made: true,
            ..Default::default()
        }
    }

    #[test]
    fn unset_ceilings_impose_no_limit() {
        // Nothing configured ⇒ never halt, however much the ledger shows spent.
        let rows = vec![ledger_row(Some(999.0), Some(9_000_000))];
        assert!(cost_ceiling_halt(&rows, None, None).is_none());
    }

    #[test]
    fn cost_is_preferred_then_tokens_is_the_fallback() {
        // A row with `None` meters contributes nothing (filter_map): $0.60 + $0.60.
        let rows = vec![
            ledger_row(Some(0.60), Some(400)),
            ledger_row(None, None),
            ledger_row(Some(0.60), Some(400)),
        ];

        // Cost: under the ceiling passes; at/over it halts with a "$" message.
        assert!(cost_ceiling_halt(&rows, Some(2.00), None).is_none());
        let m = cost_ceiling_halt(&rows, Some(1.00), None).expect("over the cost ceiling");
        assert!(m.contains("cost ceiling") && m.contains("$1.20"), "{m}");

        // Tokens are the fallback meter (cost unset): 400 + 400 = 800.
        assert!(cost_ceiling_halt(&rows, None, Some(1_000)).is_none());
        let m = cost_ceiling_halt(&rows, None, Some(800)).expect("at the token ceiling");
        assert!(m.contains("token ceiling") && m.contains("800"), "{m}");

        // Both set and cost reached ⇒ cost wins (the preferred meter).
        let m = cost_ceiling_halt(&rows, Some(1.00), Some(9_999)).expect("cost reached first");
        assert!(m.contains("cost ceiling"), "{m}");
    }

    #[tokio::test]
    async fn step_once_halts_pre_turn_at_the_cost_ceiling() {
        let dir = setup_repo();
        let repo = dir.path().to_path_buf();
        let mut cfg = cfg_in_repo(&repo);
        cfg.max_cost = Some(1.00);
        let ledger_path = cfg.ledger_path();

        // Seed the ledger past the $1.00 ceiling — one of them a recovery row, to
        // prove recovery spend counts toward the run-wide budget ($0.60 + $0.50).
        let mut recovered = ledger_row(Some(0.50), Some(100));
        recovered.recovery = Some(RecoveryMarker {
            mode: RecoveryMode::Repair,
            outcome: "resolved".into(),
        });
        ledger::append(&ledger_path, &ledger_row(Some(0.60), Some(100))).unwrap();
        ledger::append(&ledger_path, &recovered).unwrap();
        assert_eq!(ledger::read(&ledger_path).len(), 2, "two rows seeded");

        // A connector that *would* advance the phase if it ever ran — so a halt here
        // can only be the pre-turn ceiling, never a post-turn contract outcome.
        let sup = Supervisor::new(
            cfg,
            Box::new(FakeConnector::with_effect(|repo| {
                let wl = repo.join(".koi/BACKLOG.md");
                let done = std::fs::read_to_string(&wl)
                    .unwrap()
                    .replace("[todo]", "[done]")
                    .replace("[planning]", "[done]")
                    .replace("[building]", "[done]")
                    .replace("[sealing]", "[done]");
                std::fs::write(&wl, done).unwrap();
                std::fs::write(repo.join("deliverable.txt"), "shipped\n").unwrap();
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "-q", "-m", "P0 work"]);
            })),
        );
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Halt(_, m) => assert!(m.contains("cost ceiling"), "{m}"),
            r => panic!("expected a pre-turn cost-ceiling halt, got {r:?}"),
        }
        // Pre-turn proof: the turn never ran — the verify path always appends a
        // ledger row, so an unchanged count means no turn; and P0 is still pending.
        assert_eq!(
            ledger::read(&ledger_path).len(),
            2,
            "no turn ⇒ no new ledger row"
        );
        let wl = std::fs::read_to_string(repo.join(".koi/BACKLOG.md")).unwrap();
        assert!(
            wl.contains("[todo]"),
            "the phase turn must not have run: {wl}"
        );
    }

    // --- Diagnose cycle (ADR-0044): Build non-converge → Diagnose → grant Build ---

    /// A temp repo set up for Build-recovery tests: a committed `.koi/` with a pending
    /// P0, a pre-written phase plan (so the re-run can locate it), and the given gate.
    fn setup_tengu_repo(gate_body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        let wf = repo.join(".koi");
        std::fs::create_dir_all(wf.join("phases")).unwrap();
        std::fs::write(wf.join("BACKLOG.md"), "### [todo] P0 - Test phase\n").unwrap();
        std::fs::write(
            wf.join("phases/phase-00-test.md"),
            "# Phase 00 — Test\n\nImplement P0.\n",
        )
        .unwrap();
        std::fs::create_dir_all(wf.join("sensors")).unwrap();
        std::fs::write(wf.join("sensors/ok.sh"), gate_body).unwrap();
        std::fs::write(
            wf.join("CONTEXT.md"),
            "## Verification bar\nbash .koi/sensors/ok.sh\n",
        )
        .unwrap();
        std::fs::write(wf.join("METHOD.md"), "# how\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "init"]);
        dir
    }

    #[tokio::test]
    async fn recovery_off_halts_immediately_on_build_non_converge() {
        let dir = setup_tengu_repo("#!/usr/bin/env bash\nexit 1\n");
        let repo = dir.path().to_path_buf();
        let mut cfg = cfg_in_repo(&repo);
        cfg.recovery = false;
        let sup = Supervisor::new(
            cfg,
            Box::new(FakeConnector::scripted(vec![TurnBehavior::effect(|_| {})])),
        );
        let tx = event_tx();
        let mut st = LoopState::default();
        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Halt(_, m) => assert!(
                m.contains("did not converge")
                    || m.contains("not-converged")
                    || m.contains("Build"),
                "{m}"
            ),
            r => panic!("expected fail-fast Halt, got {r:?}"),
        }
        assert!(
            !repo.join(".koi/RECOVERY.md").is_file(),
            "recovery off must not write saves"
        );
    }

    #[tokio::test]
    async fn diagnose_grants_one_steered_rerun_then_advances() {
        // The gate is red until a `marker` file exists — the *re-run* coder writes it.
        let dir = setup_tengu_repo("#!/usr/bin/env bash\ntest -f marker\n");
        let repo = dir.path().to_path_buf();
        let connector = FakeConnector::scripted(vec![
                TurnBehavior::effect(|_| {}), // first Build coder — no marker, gate red
                TurnBehavior::effect(|_| {}).with_text(
                    "{\"next\":\"grant_build\",\"diagnosis\":\"the coder never created the marker\",\"guide\":\"create the marker file\"}",
                ),
                TurnBehavior::effect(|repo| {
                    std::fs::write(repo.join("marker"), "x\n").unwrap();
                }),
                TurnBehavior::effect(|repo| {
                    let wl = repo.join(".koi/BACKLOG.md");
                    let done = std::fs::read_to_string(&wl).unwrap().replace("[todo]", "[done]").replace("[planning]", "[done]").replace("[building]", "[done]").replace("[sealing]", "[done]");
                    std::fs::write(&wl, done).unwrap();
                    git(repo, &["add", "-A"]);
                    git(repo, &["commit", "-q", "-m", "P0 via diagnose"]);
                }),
            ]);
        let turns = connector.turns.clone();
        let sup = Supervisor::new(cfg_in_repo(&repo), Box::new(connector));
        let tx = event_tx();
        let mut st = LoopState::default();

        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance after a granted Diagnose re-run, got {r:?}"),
        }
        let note = std::fs::read_to_string(repo.join(".koi/RECOVERY.md")).unwrap();
        assert!(note.contains("grant_build"), "{note}");
        assert!(repo.join(".koi/saves/0001.md").is_file());
        let dirty = vcs::dirty_paths(&repo).await.unwrap();
        assert!(
            !dirty.iter().any(|p| p.contains("marker")),
            "marker should be committed: {dirty:?}"
        );
        // Security sensor (ADR-0066): Diagnose is read-only, every other turn here
        // (coder, re-run, seal) writes.
        let turns = turns.lock().unwrap();
        let diagnose = |p: &str| p.contains("You are DIAGNOSING");
        assert!(
            turns.iter().any(|(p, _)| diagnose(p)),
            "no Diagnose turn ran"
        );
        for (prompt, posture) in turns.iter() {
            let head = prompt.lines().next().unwrap_or("");
            if diagnose(prompt) {
                assert!(matches!(posture, PermissionMode::ApproveReads), "{head}");
            } else if !prompt.contains("code reviewer") {
                assert!(matches!(posture, PermissionMode::ApproveAll), "{head}");
            }
        }
    }

    /// The published spellings (ADR-0082). A code never changes meaning: adding one
    /// means adding a line here, and changing one fails this test on purpose.
    #[test]
    fn halt_codes_keep_their_published_spelling() {
        let spelled: Vec<&str> = HaltCode::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(
            spelled,
            [
                "gated",
                "board-action",
                "gate-review-required",
                "assessment-required",
                "budget",
                "stall",
                "contract-miss",
                "not-converged",
                "recovery-exhausted",
                "login-required",
                "refusal",
                "turn-failed",
                "aborted",
            ]
        );
    }

    #[test]
    fn an_interrupted_turn_is_aborted_or_failed() {
        assert_eq!(interrupt_code(turn_policy::ABORTED), HaltCode::Aborted);
        assert_eq!(
            interrupt_code("agent turn for P1 failed or timed out"),
            HaltCode::TurnFailed
        );
    }

    #[tokio::test]
    async fn recovery_halts_after_the_cycle_limit() {
        // The gate never turns green and Diagnose keeps granting Build.
        let dir = setup_tengu_repo("#!/usr/bin/env bash\nexit 1\n");
        let repo = dir.path().to_path_buf();
        let mut cfg = cfg_in_repo(&repo);
        cfg.recovery_cycles = Some(2);
        let connector = FakeConnector::with_effect(|_| {});
        let turns = connector.turns.clone();
        let sup = Supervisor::new(cfg, Box::new(connector));
        let tx = event_tx();
        let mut st = LoopState::default();
        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Halt(code, m) => {
                assert_eq!(code, HaltCode::RecoveryExhausted);
                assert!(m.contains("after 2 cycle(s)"), "{m}");
            }
            r => panic!("expected a Halt at the cycle limit, got {r:?}"),
        }
        let diagnoses = turns
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.0.contains("You are DIAGNOSING"))
            .count();
        assert_eq!(diagnoses, 2, "one Diagnose turn per cycle");
    }

    #[tokio::test]
    async fn diagnose_unreadable_json_still_grants_build() {
        let dir = setup_tengu_repo("#!/usr/bin/env bash\ntest -f marker\n");
        let repo = dir.path().to_path_buf();
        let sup = Supervisor::new(
            cfg_in_repo(&repo),
            Box::new(FakeConnector::scripted(vec![
                TurnBehavior::effect(|_| {}),
                TurnBehavior::effect(|_| {}).with_text("no json here"),
                TurnBehavior::effect(|repo| {
                    std::fs::write(repo.join("marker"), "x\n").unwrap();
                }),
                TurnBehavior::effect(|repo| {
                    let wl = repo.join(".koi/BACKLOG.md");
                    let done = std::fs::read_to_string(&wl)
                        .unwrap()
                        .replace("[todo]", "[done]")
                        .replace("[planning]", "[done]")
                        .replace("[building]", "[done]")
                        .replace("[sealing]", "[done]");
                    std::fs::write(&wl, done).unwrap();
                    git(repo, &["add", "-A"]);
                    git(repo, &["commit", "-q", "-m", "P0 via unreadable diagnose"]);
                }),
            ])),
        );
        let tx = event_tx();
        let mut st = LoopState::default();
        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("unreadable Diagnose must grant Build, got {r:?}"),
        }
        let note = std::fs::read_to_string(repo.join(".koi/RECOVERY.md")).unwrap();
        assert!(note.contains("grant_build"), "{note}");
    }

    /// `setup_repo` converted to a JSON-board run with an approved card.
    fn board_repo(next_action: &str) -> (tempfile::TempDir, RunConfig) {
        let dir = setup_repo();
        let repo = dir.path();
        std::fs::remove_file(repo.join(".koi/BACKLOG.md")).unwrap();
        let board = serde_json::json!({"nextAction": next_action, "owner": "kept", "tasks": [
            {"id": "P0", "title": "Test phase", "status": "todo", "description": "Scope",
             "custom": [1, 2], "yokai": {"note": "kept"}}]});
        std::fs::write(repo.join(".koi/BOARD.json"), board.to_string()).unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "board"]);
        let cfg = cfg_in_repo(repo);
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "assess"]);
        (dir, cfg)
    }

    fn seal_board(repo: &Path) {
        let path = repo.join(".koi/BOARD.json");
        let mut board: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        board["tasks"][0]["status"] = "done".into();
        board["tasks"][0]["description"] = "Verified outcome".into();
        board["nextAction"] = "/junji consolidate".into();
        std::fs::write(&path, board.to_string()).unwrap();
        std::fs::write(repo.join("deliverable.txt"), "shipped\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "P0 work"]);
    }

    fn read_board(repo: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(repo.join(".koi/BOARD.json")).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn board_step_halts_unless_next_action_is_next() {
        let (dir, cfg) = board_repo("/junji refine");
        let before = std::fs::read(dir.path().join(".koi/BOARD.json")).unwrap();
        let sup = Supervisor::new(cfg, Box::new(FakeConnector::failing()));
        match sup
            .step_once(&mut LoopState::default(), false, &event_tx())
            .await
            .unwrap()
        {
            StepResult::Halt(_, m) => assert!(m.contains("/junji refine"), "{m}"),
            r => panic!("expected halt, got {r:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join(".koi/BOARD.json")).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn board_step_advances_and_keeps_card_fields() {
        let (dir, cfg) = board_repo("/junji next");
        let repo = dir.path().to_path_buf();
        assert_eq!(
            read_board(&repo)["tasks"][0]["yokai"]["model-tier"],
            "medium"
        );
        let sup = Supervisor::new(
            cfg,
            Box::new(FakeConnector::scripted(vec![
                TurnBehavior::effect(|_| {}),
                TurnBehavior::effect(seal_board),
            ])),
        );
        match sup
            .step_once(&mut LoopState::default(), false, &event_tx())
            .await
            .unwrap()
        {
            StepResult::Advanced(id) => assert_eq!(id, "P0"),
            r => panic!("expected advance, got {r:?}"),
        }
        let board = read_board(&repo);
        assert_eq!(board["owner"], "kept");
        assert_eq!(board["nextAction"], "/junji consolidate");
        let card = &board["tasks"][0];
        assert_eq!(card["status"], "done");
        assert_eq!(card["custom"], serde_json::json!([1, 2]));
        assert_eq!(card["yokai"]["note"], "kept");
        assert_eq!(card["yokai"]["reason"], "Fixture phase");
    }

    #[tokio::test]
    async fn board_gate_red_after_seal_reopens_the_card_and_restores_next() {
        let (dir, mut cfg) = board_repo("/junji next");
        let repo = dir.path().to_path_buf();
        std::fs::write(
            repo.join(".koi/sensors/ok.sh"),
            "#!/usr/bin/env bash\nif [ -e broken ]; then echo boom; exit 1; fi\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "conditional gate"]);
        crate::gate_review::record(&cfg, &crate::gate_review::capture(&cfg).unwrap()).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "review gate"]);
        cfg.recovery = false;
        let sup = Supervisor::new(
            cfg,
            Box::new(FakeConnector::scripted(vec![
                TurnBehavior::effect(|_| {}),
                TurnBehavior::effect(|repo| {
                    seal_board(repo);
                    std::fs::write(repo.join("broken"), "after seal\n").unwrap();
                }),
            ])),
        );
        match sup
            .step_once(&mut LoopState::default(), false, &event_tx())
            .await
            .unwrap()
        {
            StepResult::Halt(_, m) => assert!(m.contains("gate red after phase P0"), "{m}"),
            r => panic!("expected gate-red halt, got {r:?}"),
        }
        let board = read_board(&repo);
        assert_eq!(board["tasks"][0]["status"], "todo");
        assert_eq!(board["nextAction"], "/junji next");
        assert_eq!(board["tasks"][0]["yokai"]["note"], "kept");
    }

    #[tokio::test]
    async fn step_once_interrupts_when_the_agent_turn_errors() {
        let dir = setup_repo();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(FakeConnector::failing()));
        let tx = event_tx();
        let mut st = LoopState::default();
        match sup.step_once(&mut st, false, &tx).await.unwrap() {
            StepResult::Interrupted(m) => assert!(m.contains("failed or timed out"), "{m}"),
            r => panic!("expected interrupt, got {r:?}"),
        }
    }

    async fn recv_until(
        rx: &mut tokio::sync::mpsc::Receiver<SupervisorEvent>,
        pred: impl Fn(&SupervisorEvent) -> bool,
    ) -> SupervisorEvent {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(ev)) if pred(&ev) => return ev,
                Ok(Some(_)) => continue,
                other => panic!("timed out waiting for supervisor event: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn preparation_waits_for_inflight_work_instead_of_aborting_it() {
        use tokio::sync::mpsc::{channel, unbounded_channel};
        let dir = setup_repo();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(FakeConnector::hanging()));
        let (ev_tx, mut ev_rx) = channel(PROGRESS_CHANNEL_CAP);
        let (ctrl_tx, ctrl_rx) = unbounded_channel();
        let drive = tokio::spawn(sup.drive(ctrl_rx, ev_tx));
        recv_until(&mut ev_rx, |event| {
            matches!(event, SupervisorEvent::PhaseStarted { .. })
        })
        .await;
        ctrl_tx.send(Control::Prepare).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !drive.is_finished(),
            "preparation must wait for the in-flight phase"
        );
        // An explicit stop reaches a safe boundary too; it must not resume another phase.
        ctrl_tx.send(Control::Abort).unwrap();
        tokio::time::timeout(Duration::from_secs(5), drive)
            .await
            .unwrap()
            .unwrap();
        while let Ok(event) = ev_rx.try_recv() {
            assert!(!matches!(event, SupervisorEvent::PhaseStarted { .. }));
        }
    }

    #[tokio::test]
    async fn abort_with_a_live_turn_sends_cancel_and_parks_cleanly() {
        use tokio::sync::mpsc::{channel, unbounded_channel};
        let dir = setup_repo();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(FakeConnector::hanging()));
        let abort = sup.abort_handle();
        let (ev_tx, mut ev_rx) = channel(PROGRESS_CHANNEL_CAP);
        let (ctrl_tx, ctrl_rx) = unbounded_channel();
        let drive = tokio::spawn(sup.drive(ctrl_rx, ev_tx));
        recv_until(&mut ev_rx, |e| {
            matches!(e, SupervisorEvent::PhaseStarted { .. })
        })
        .await;
        // Wait until the turn is live, then abort once.
        while abort.in_flight() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ctrl_tx.send(Control::Abort).unwrap();
        match recv_until(
            &mut ev_rx,
            |e| matches!(e, SupervisorEvent::Log(m) if m.starts_with("stopping")),
        )
        .await
        {
            SupervisorEvent::Log(m) => {
                assert!(m.contains("session/cancel") && m.contains("x again"), "{m}")
            }
            other => panic!("{other:?}"),
        }
        match recv_until(&mut ev_rx, |e| matches!(e, SupervisorEvent::Stopped(_))).await {
            SupervisorEvent::Stopped(m) => assert_eq!(m, turn_policy::ABORTED),
            other => panic!("{other:?}"),
        }
        // The cancelled turn is recorded, but not as an agent failure.
        let recs = sessions::read(&cfg_in_repo(dir.path()).sessions_path());
        assert!(recs
            .iter()
            .any(|r| r.stop_reason.as_deref() == Some("cancelled") && !r.is_error));
        // Resume gets a fresh token.
        ctrl_tx.send(Control::Resume).unwrap();
        recv_until(&mut ev_rx, |e| {
            matches!(e, SupervisorEvent::PhaseStarted { .. })
        })
        .await;
        assert!(!abort.is_aborted());
        ctrl_tx.send(Control::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(5), drive)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_second_abort_kills_an_agent_that_ignores_cancel() {
        use tokio::sync::mpsc::{channel, unbounded_channel};
        let dir = setup_repo();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(FakeConnector::deaf()));
        let abort = sup.abort_handle();
        let (ev_tx, mut ev_rx) = channel(PROGRESS_CHANNEL_CAP);
        let (ctrl_tx, ctrl_rx) = unbounded_channel();
        let drive = tokio::spawn(sup.drive(ctrl_rx, ev_tx));
        recv_until(&mut ev_rx, |e| {
            matches!(e, SupervisorEvent::PhaseStarted { .. })
        })
        .await;
        while abort.in_flight() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ctrl_tx.send(Control::Abort).unwrap();
        recv_until(
            &mut ev_rx,
            |e| matches!(e, SupervisorEvent::Log(m) if m.starts_with("stopping")),
        )
        .await;
        let started = std::time::Instant::now();
        ctrl_tx.send(Control::Abort).unwrap();
        match recv_until(&mut ev_rx, |e| matches!(e, SupervisorEvent::Stopped(_))).await {
            SupervisorEvent::Stopped(m) => assert_eq!(m, ABORTED_KILLED),
            other => panic!("{other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the force kill is immediate"
        );
        assert_eq!(abort.in_flight(), 0, "the dropped turn is gone");
        ctrl_tx.send(Control::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(5), drive)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn quit_with_a_live_turn_stops_it_gracefully_and_a_second_quit_forces() {
        use tokio::sync::mpsc::{channel, unbounded_channel};
        for (agent, second) in [
            (FakeConnector::hanging(), false),
            (FakeConnector::deaf(), true),
        ] {
            let dir = setup_repo();
            let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(agent));
            let abort = sup.abort_handle();
            let (ev_tx, mut ev_rx) = channel(PROGRESS_CHANNEL_CAP);
            let (ctrl_tx, ctrl_rx) = unbounded_channel();
            let drive = tokio::spawn(sup.drive(ctrl_rx, ev_tx));
            recv_until(&mut ev_rx, |e| {
                matches!(e, SupervisorEvent::PhaseStarted { .. })
            })
            .await;
            while abort.in_flight() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            ctrl_tx.send(Control::Quit).unwrap();
            recv_until(
                &mut ev_rx,
                |e| matches!(e, SupervisorEvent::Log(m) if m.contains("q again")),
            )
            .await;
            if second {
                ctrl_tx.send(Control::Quit).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(2), drive)
                .await
                .expect("quit ends the drive")
                .unwrap();
            assert!(abort.is_aborted());
        }
    }

    #[tokio::test]
    async fn drive_parks_on_abort_then_resumes() {
        use tokio::sync::mpsc::{channel, unbounded_channel};
        let dir = setup_repo();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(FakeConnector::hanging()));
        let (ev_tx, mut ev_rx) = channel(PROGRESS_CHANNEL_CAP);
        let (ctrl_tx, ctrl_rx) = unbounded_channel();
        let drive = tokio::spawn(sup.drive(ctrl_rx, ev_tx));

        recv_until(&mut ev_rx, |e| {
            matches!(e, SupervisorEvent::PhaseStarted { .. })
        })
        .await;
        ctrl_tx.send(Control::Abort).unwrap();
        match recv_until(&mut ev_rx, |e| matches!(e, SupervisorEvent::Stopped(_))).await {
            SupervisorEvent::Stopped(m) => assert!(m.contains("[r] to resume"), "{m}"),
            other => panic!("expected Stopped, got {other:?}"),
        }
        ctrl_tx.send(Control::Resume).unwrap();
        recv_until(&mut ev_rx, |e| {
            matches!(e, SupervisorEvent::PhaseStarted { .. })
        })
        .await;
        ctrl_tx.send(Control::Quit).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), drive).await;
    }

    #[tokio::test]
    async fn fake_connector_records_resume_session_id() {
        let c = FakeConnector::noop();
        let (tx, mut rx) = progress_channel();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        c.run_turn(
            TurnRequest {
                cancel: None,
                repo: PathBuf::from("."),
                agent: "claude".into(),
                model: None,
                effort: None,
                session_options: Default::default(),
                timeout: None,
                prompt: String::new(),
                permission: PermissionMode::ApproveAll,
                live_session_path: None,
                live_session_role: None,
                resume_session_id: Some("sess-1".into()),
                keep_open: None,
                images: Default::default(),
                continuation_prompt: None,
            },
            tx,
        )
        .await
        .unwrap();
        assert_eq!(c.last_resume.lock().unwrap().as_deref(), Some("sess-1"));
    }

    #[tokio::test]
    async fn drive_parks_on_interrupt_then_resumes() {
        use tokio::sync::mpsc::{channel, unbounded_channel};
        let dir = setup_repo();
        let sup = Supervisor::new(cfg_in_repo(dir.path()), Box::new(FakeConnector::failing()));
        let (ev_tx, mut ev_rx) = channel(PROGRESS_CHANNEL_CAP);
        let (ctrl_tx, ctrl_rx) = unbounded_channel();
        let drive = tokio::spawn(sup.drive(ctrl_rx, ev_tx));

        recv_until(&mut ev_rx, |e| matches!(e, SupervisorEvent::Stopped(_))).await;
        ctrl_tx.send(Control::Resume).unwrap();
        recv_until(&mut ev_rx, |e| {
            matches!(e, SupervisorEvent::PhaseStarted { .. })
        })
        .await;
        ctrl_tx.send(Control::Quit).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), drive).await;
    }
}
