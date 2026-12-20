//! Plan → Build → Seal for one phase. The supervisor's contract check stays the
//! arbiter of "done".
//!
//! - **Plan**: agent turn (METHOD steps 1–3).
//! - **Build**: [`crate::build::run`] converges against the gate (authoritative)
//!   and the judge (advisory). The phase plan is the spec. `not-converged` means
//!   halt before Seal.
//! - **Seal**: agent turn (METHOD steps 6–7).
//!
//! Turn prompts live in `crates/yokai/prompts/`. The loop writes only
//! `FEEDBACK.md`; on convergence we delete it before Seal, and on a halt we leave
//! it for the human.

use crate::backlog;
use crate::config::{BuildConfig, RoleKind, RunConfig};
use crate::domain::{Act, Phase, PhaseStatus};
use crate::sessions;
use crate::supervisor::SupervisorEvent;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::Sender;
use tori::{progress_channel, PROGRESS_CHANNEL_CAP};
use tori::{AgentConnector, PermissionMode, TurnRequest, TurnSummary};

/// Snapshot of a green Build sensor pass, reusable at the supervisor gate when
/// Seal left the product tree unchanged (ADR-0035).
#[derive(Debug, Clone)]
pub(crate) struct BuildGateCache {
    pub gate: crate::domain::GateOutcome,
    /// Product-tree fingerprint (worktree, excluding the working folder) after
    /// the green Build sense — compared to HEAD's product tree after Seal.
    pub product_fingerprint: Option<String>,
}

/// Result of the three acts.
#[derive(Debug)]
pub(crate) enum ActsOutcome {
    /// All three ran; carries the aggregate cost of Plan + Build + Seal for the ledger,
    /// plus an optional green Build sensor snapshot for gate reuse.
    Sealed {
        summary: TurnSummary,
        build_gate: Option<BuildGateCache>,
    },
    /// Build did not converge — halt before Seal. Carries the reason plus the cost
    /// Plan + Build already spent, so the supervisor still records it in the ledger.
    BuildHalted {
        reason: String,
        summary: TurnSummary,
    },
}

impl ActsOutcome {
    /// The aggregate turn summary either variant carries — the Build-halt cost, or the
    /// full Plan+Build+Seal. Lets a caller record what the flow spent without matching.
    pub(crate) fn summary(&self) -> &TurnSummary {
        match self {
            ActsOutcome::Sealed { summary, .. } => summary,
            ActsOutcome::BuildHalted { summary, .. } => summary,
        }
    }
}

/// Run Plan → Build → Seal for `phase`. Plan writes the phase plan, then
/// [`build_and_seal`] converges + commits, folding the Plan act's cost into the
/// ledger summary.
///
/// When exactly one matching `phases/phase-NN-*.md` already exists (e.g. a prior
/// Plan wrote the file then hung/was killed), Plan is skipped — same reuse as
/// triage's [`rerun_with_guide`]. A Plan turn that errors still proceeds when the
/// artifact is on disk; otherwise it fails closed before Build.
///
/// Worklog status tags (ADR-0040): `[planning]` before Plan, `[building]` before
/// Build (and immediately when Plan is skipped), `[sealing]` after Build
/// converges. `[sealing]` resumes at Seal only. Marks are uncommitted.
pub(crate) async fn run(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    phase: &Phase,
    acfg: &BuildConfig,
    tx: &Sender<SupervisorEvent>,
) -> Result<ActsOutcome> {
    if cfg.token_savings {
        let _ = tx.send(SupervisorEvent::Log("token savings: two reusable sessions per phase; review required; agent delegation prohibited".into())).await;
    }
    match phase.status {
        PhaseStatus::Done => anyhow::bail!("phase {} is already [done]", phase.id),
        PhaseStatus::Sealing => {
            locate_phase_plan(cfg, phase)?;
            return seal_only(cfg, connector, phase, tx).await;
        }
        PhaseStatus::Building => {
            locate_phase_plan(cfg, phase)?;
            mark_status(cfg, phase, PhaseStatus::Building)?;
            return build_and_seal(
                cfg,
                connector,
                phase,
                acfg,
                &TurnSummary::default(),
                &[],
                false,
                tx,
            )
            .await;
        }
        PhaseStatus::Planning | PhaseStatus::Todo => {}
    }

    // ── Act 1: Plan (skipped when the phase plan is already on disk) ──
    let plan_summary = match existing_phase_plan(cfg, phase)? {
        Some(path) => {
            let _ = tx
                .send(SupervisorEvent::Log(format!(
                    "reusing existing {} — skipping Plan",
                    path.display()
                )))
                .await;
            TurnSummary::default()
        }
        None => {
            mark_status(cfg, phase, PhaseStatus::Planning)?;
            let _ = tx
                .send(SupervisorEvent::ActStarted { act: Act::Plan })
                .await;
            let summary = plan(cfg, connector, phase, tx).await?;
            sessions::record(
                &cfg.sessions_path(),
                tx,
                &phase.id,
                &turn_agent(cfg, RoleKind::Plan, phase, &summary),
                Some(Act::Plan),
                None,
                None,
                &summary,
                None,
                None,
            );
            // A login error, a refusal or an abort stops here, before the
            // "plan on disk rescues an errored Plan" path (ADR-0070).
            crate::turn_policy::check(&summary)?;
            if summary.is_error {
                match existing_phase_plan(cfg, phase)? {
                    Some(path) => {
                        let _ = tx
                            .send(SupervisorEvent::Log(format!(
                                "Plan turn errored but {} is on disk — continuing to Build",
                                path.display()
                            )))
                            .await;
                        // Artifact rescues Plan: don't let the error flag poison
                        // Seal's aggregate (supervisor halts on summary.is_error).
                        TurnSummary {
                            is_error: false,
                            ..summary
                        }
                    }
                    None => {
                        anyhow::bail!(
                            "Plan act failed for {} and wrote no phases/{} — cannot build{}",
                            phase.id,
                            phase_plan_pattern(&phase.id).unwrap_or_else(|| "phase-NN-*.md".into()),
                            stray_phase_plans_hint(cfg)
                        );
                    }
                }
            } else {
                summary
            }
        }
    };
    // Plan skipped or finished — never leave this phase as [planning].
    mark_status(cfg, phase, PhaseStatus::Building)?;
    // ── Acts 2–3: Build → Seal, folding the Plan cost in, no extra guides. ──
    build_and_seal(cfg, connector, phase, acfg, &plan_summary, &[], true, tx).await
}

fn mark_status(cfg: &RunConfig, phase: &Phase, status: PhaseStatus) -> Result<()> {
    let path = cfg.backlog_path();
    if !backlog::set_status(&path, &phase.id, status)? {
        anyhow::bail!(
            "could not set {} on {} in {} — heading missing or not a tagged phase",
            status.tag(),
            phase.id,
            path.display()
        );
    }
    Ok(())
}

/// Seal only (resume from `[sealing]`). Requires the phase plan on disk.
async fn seal_only(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    phase: &Phase,
    tx: &Sender<SupervisorEvent>,
) -> Result<ActsOutcome> {
    mark_status(cfg, phase, PhaseStatus::Sealing)?;
    let _ = tx
        .send(SupervisorEvent::ActStarted { act: Act::Seal })
        .await;
    let seal_summary = seal(cfg, connector, phase, tx).await?;
    sessions::record(
        &cfg.sessions_path(),
        tx,
        &phase.id,
        &turn_agent(cfg, RoleKind::Seal, phase, &seal_summary),
        Some(Act::Seal),
        None,
        None,
        &seal_summary,
        None,
        None,
    );
    crate::turn_policy::check(&seal_summary)?;
    Ok(ActsOutcome::Sealed {
        summary: seal_summary,
        build_gate: None,
    })
}

/// Re-enter Build → Seal for an already-planned phase, steered by `inline_guide`
/// (ADR-0010 triage's granted run). The first pass's phase plan is the spec, so no
/// Plan act runs and no prior cost is folded — the returned `ActsOutcome` carries only
/// this run's Build (+ Seal) spend. A `Sealed` here means Build *converged*; whether
/// the phase is *done* stays the supervisor's on-disk call (the gate, never `converged`).
pub(crate) async fn rerun_with_guide(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    phase: &Phase,
    acfg: &BuildConfig,
    inline_guide: String,
    tx: &Sender<SupervisorEvent>,
) -> Result<ActsOutcome> {
    mark_status(cfg, phase, PhaseStatus::Building)?;
    build_and_seal(
        cfg,
        connector,
        phase,
        acfg,
        &TurnSummary::default(),
        &[crate::build::Guide::Inline(inline_guide)],
        false,
        tx,
    )
    .await
}

/// Acts 2–3 (Build → Seal) for an already-planned phase. `carried` is cost already
/// spent to fold into the ledger summary (the Plan act for the first pass; an empty
/// summary for a triage re-run); `extra_guides` are appended to the project's standing
/// guides (triage injects its diagnosis here). `fresh_thread` wipes `FEEDBACK.md` on a
/// new phase's first Build and keeps it on `[building]` resume / triage re-run.
/// Non-convergence returns `BuildHalted` before Seal, leaving `FEEDBACK.md` in place
/// for the human (or for triage to read).
#[expect(
    clippy::too_many_arguments,
    reason = "fresh_thread is a same-phase continuation flag, not a new concern to bundle"
)]
async fn build_and_seal(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    phase: &Phase,
    acfg: &BuildConfig,
    carried: &TurnSummary,
    extra_guides: &[crate::build::Guide],
    fresh_thread: bool,
    tx: &Sender<SupervisorEvent>,
) -> Result<ActsOutcome> {
    let plan_path = locate_phase_plan(cfg, phase)?;

    // ── Act 2: Build ──
    let _ = tx
        .send(SupervisorEvent::ActStarted { act: Act::Build })
        .await;
    let spec = build_spec(&plan_path)?;
    let verdict = build(
        cfg,
        connector,
        acfg,
        phase,
        spec,
        extra_guides,
        fresh_thread,
        tx,
    )
    .await?;
    let _ = tx
        .send(SupervisorEvent::Log(format!(
            "Build {} after {} iteration(s)",
            if verdict.converged {
                "converged"
            } else {
                "did NOT converge"
            },
            verdict.iterations
        )))
        .await;

    // The feedback thread lives in the working folder (.koi/), with the rest of
    // the project's durable memory — not loose at the repo root.
    let feedback = cfg.feedback_path();
    if !verdict.converged {
        // Leave FEEDBACK.md in place — it's where the human looks to see where it stuck.
        return Ok(ActsOutcome::BuildHalted {
            reason: format!(
                "Build did not converge for {} after {} iteration(s); see {}",
                phase.id,
                verdict.iterations,
                feedback.display()
            ),
            // Carried (Plan, or nothing for a re-run) + every Build turn spent real
            // cost; carry it up for the ledger.
            summary: TurnSummary {
                usage_delta: None,
                session_id: None,
                model: cfg.model.clone(),
                tokens: sum_u64(carried.accounted_tokens(), verdict.tokens),
                // The window size is a property of the model, not additive — carry the
                // carried reading (every act runs the same coder model).
                context_size: carried.context_size,
                cost_usd: sum_f64(carried.accounted_cost(), verdict.cost_usd),
                is_error: carried.is_error,
                error: None,
                agent: None,
                stop_reason: None,
                error_kind: None,
                auth_methods: Vec::new(),
                session_title: None,
            },
        });
    }
    // Converged: FEEDBACK.md is Build scratch; remove it so Seal commits a clean tree.
    let _ = std::fs::remove_file(&feedback);

    let build_gate = gate_from_build_sensors(&verdict.sensors);
    let wf_rel = working_folder_rel(cfg);
    let product_fingerprint = crate::vcs::product_tree_fingerprint(
        &cfg.repo,
        &wf_rel,
        crate::vcs::ProductTreeSource::Worktree,
    )
    .await
    .ok()
    .flatten();

    // ── Act 3: Seal ──
    mark_status(cfg, phase, PhaseStatus::Sealing)?;
    let _ = tx
        .send(SupervisorEvent::ActStarted { act: Act::Seal })
        .await;
    let seal_summary = seal(cfg, connector, phase, tx).await?;
    sessions::record(
        &cfg.sessions_path(),
        tx,
        &phase.id,
        &turn_agent(cfg, RoleKind::Seal, phase, &seal_summary),
        Some(Act::Seal),
        None,
        None,
        &seal_summary,
        None,
        None,
    );
    crate::turn_policy::check(&seal_summary)?;
    // The phase's ledger row is the whole flow: carried + every Build turn + Seal.
    Ok(ActsOutcome::Sealed {
        summary: TurnSummary {
            usage_delta: None,
            session_id: seal_summary.session_id.clone(),
            model: seal_summary.model.clone().or_else(|| cfg.model.clone()),
            tokens: sum_u64(
                sum_u64(carried.accounted_tokens(), verdict.tokens),
                seal_summary.accounted_tokens(),
            ),
            // The model's window size, not a sum — take any act's reading (same model).
            context_size: seal_summary.context_size.or(carried.context_size),
            cost_usd: sum_f64(
                sum_f64(carried.accounted_cost(), verdict.cost_usd),
                seal_summary.accounted_cost(),
            ),
            is_error: carried.is_error || seal_summary.is_error,
            error: None,
            agent: seal_summary.agent.clone(),
            stop_reason: None,
            error_kind: None,
            auth_methods: Vec::new(),
            session_title: None,
        },
        build_gate: build_gate.map(|gate| BuildGateCache {
            gate,
            product_fingerprint,
        }),
    })
}

/// Act 1: research + write the phase plan, then stop before implementing.
async fn plan(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    phase: &Phase,
    tx: &Sender<SupervisorEvent>,
) -> Result<TurnSummary> {
    let hww = abs(cfg.method_path());
    let file = phase_plan_pattern(&phase.id)
        .with_context(|| format!("phase id `{}` has no numeric part", phase.id))?;
    let prompt = crate::build::plan(
        &hww.display().to_string(),
        cfg.allow_gated,
        &phase.id,
        &file,
    );
    agent_turn(connector, cfg, phase, RoleKind::Plan, prompt, tx).await
}

/// Act 3: compact the backlog + the phase Outcome, then make the one commit.
async fn seal(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    phase: &Phase,
    tx: &Sender<SupervisorEvent>,
) -> Result<TurnSummary> {
    let hww = abs(cfg.method_path());
    let prompt = crate::build::seal(
        &phase.id,
        &hww.display().to_string(),
        phase.gated && cfg.allow_gated,
        &abs(cfg.feedback_path()),
    );
    agent_turn(connector, cfg, phase, RoleKind::Seal, prompt, tx).await
}

/// Act 2: converge the implementation — gate authoritative, judge
/// advisory, guided by CONTEXT/METHOD, spec = the phase plan.
#[expect(
    clippy::too_many_arguments,
    reason = "fresh_thread is a same-phase continuation flag, not a new concern to bundle"
)]
async fn build(
    cfg: &RunConfig,
    connector: &dyn AgentConnector,
    acfg: &BuildConfig,
    phase: &Phase,
    spec: String,
    extra_guides: &[crate::build::Guide],
    fresh_thread: bool,
    tx: &Sender<SupervisorEvent>,
) -> Result<crate::build::Verdict> {
    let scripts = crate::sensors::discover(&cfg.sensors_dir())?;
    let sensors: Vec<crate::build::Sensor> = scripts
        .into_iter()
        .map(|s| crate::build::Sensor {
            name: s.name,
            command: format!(
                "bash '{}'",
                abs(s.path).to_string_lossy().replace('\'', "'\"'\"'")
            ),
            authoritative: true,
        })
        .collect();
    // Feedforward: the project's CONTEXT/METHOD, plus any guides from config.yml `build:`.
    let mut guides: Vec<crate::build::Guide> = [cfg.context_path(), cfg.method_path()]
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| crate::build::Guide::File(abs(p)))
        .collect();
    guides.extend(
        acfg.guides
            .iter()
            .map(|p| {
                if p.is_absolute() {
                    p.clone()
                } else {
                    cfg.repo.join(p)
                }
            })
            .filter(|p| p.is_file())
            .map(|p| crate::build::Guide::File(abs(p))),
    );
    // Caller-supplied guides (triage injects its diagnosis as an inline steer).
    guides.extend(extra_guides.iter().cloned());
    // The judge stays advisory-only — its authority is junji's contract, not config;
    // config.yml `build.judge` toggles whether it runs; roles.judge (ADR-0049) lifts the band.
    let judge = (cfg.token_savings || acfg.judge).then(|| crate::build::Judge {
        agent: Some(cfg.display_agent(RoleKind::Judge, phase.tier).to_string()),
        model: None,
        effort: None,
    });

    let walk = crate::tiers::WalkCtx::from_run(cfg, &phase.id, phase.tier);
    let req = crate::build::LoopRequest {
        reviewed_gate: Some(cfg.working_folder.clone()),
        repo: cfg.repo.clone(),
        // FEEDBACK.md goes in the working folder, not loose at the repo root.
        feedback_dir: cfg.working_folder.clone(),
        agent: cfg.display_agent(RoleKind::Coder, phase.tier).to_string(),
        model: None,
        effort: None,
        session_options: cfg.session_options.clone(),
        turn_timeout: cfg.agent_timeout,
        sensor_timeout: cfg.sensor_timeout,
        spec,
        sensors,
        judge,
        guides,
        budget: crate::build::Budget {
            max_iters: acfg.max_iters,
        },
        fresh_thread,
        live_session_path: Some(cfg.live_session_path()),
        walk: Some(walk),
    };

    // Forward Build loop events to the supervisor's stream. Each loop concept
    // gets a structured lifecycle variant so consumers attribute output to the live
    // iteration instead of parsing log copy (ADR-0008). A finished coder/judge turn
    // is *recorded* as a session (appended + emitted) rather than mapped, since each
    // is its own ACP session (ADR-0009); recording needs file IO, so it happens here
    // in the async forwarder, not in a pure mapper.
    let (ltx, mut lrx) = tokio::sync::mpsc::channel(PROGRESS_CHANNEL_CAP);
    let fwd = {
        let tx = tx.clone();
        let sessions_path = cfg.sessions_path();
        let phase_id = phase.id.clone();
        let coder_agent = cfg.display_agent(RoleKind::Coder, phase.tier).to_string();
        let judge_agent = cfg.display_agent(RoleKind::Judge, phase.tier).to_string();
        tokio::spawn(async move {
            while let Some(ev) = lrx.recv().await {
                match ev {
                    crate::build::LoopEvent::TurnCompleted {
                        iter,
                        role,
                        summary,
                    } => {
                        let agent = summary.agent.clone().unwrap_or_else(|| match role {
                            crate::build::TurnRole::Coder => coder_agent.clone(),
                            crate::build::TurnRole::Judge => judge_agent.clone(),
                        });
                        sessions::record(
                            &sessions_path,
                            &tx,
                            &phase_id,
                            &agent,
                            Some(Act::Build),
                            Some(iter),
                            Some(role.as_str()),
                            &summary,
                            None,
                            None,
                        );
                    }
                    crate::build::LoopEvent::Progress { event } => {
                        let _ = tx.send(SupervisorEvent::Progress { event }).await;
                    }
                    crate::build::LoopEvent::IterationStarted { n, max } => {
                        let _ = tx.send(SupervisorEvent::IterationStarted { n, max }).await;
                    }
                    crate::build::LoopEvent::SensorResult(o) => {
                        let _ = tx
                            .send(SupervisorEvent::SensorResult {
                                name: o.name,
                                passed: o.passed,
                            })
                            .await;
                    }
                    crate::build::LoopEvent::JudgeStarted => {
                        let _ = tx.send(SupervisorEvent::JudgeStarted).await;
                    }
                    crate::build::LoopEvent::JudgeSkipped => {
                        let _ = tx.send(SupervisorEvent::JudgeSkipped).await;
                    }
                    crate::build::LoopEvent::JudgeReviewed { blocking, nits } => {
                        let _ = tx
                            .send(SupervisorEvent::JudgeReviewed { blocking, nits })
                            .await;
                    }
                }
            }
        })
    };
    let verdict = crate::build::run(req, connector, ltx).await;
    // Let the forwarder record the last turn even when the loop stopped the run.
    let _ = fwd.await;
    verdict
}

/// Agent string for a recorded session: walk result, else the preferred candidate.
fn turn_agent(cfg: &RunConfig, role: RoleKind, phase: &Phase, summary: &TurnSummary) -> String {
    summary
        .agent
        .clone()
        .unwrap_or_else(|| cfg.display_agent(role, phase.tier).to_string())
}

/// Run one agent turn, walking the role's band at session open (ADR-0049).
async fn agent_turn(
    connector: &dyn AgentConnector,
    cfg: &RunConfig,
    phase: &Phase,
    role: RoleKind,
    prompt: String,
    tx: &Sender<SupervisorEvent>,
) -> Result<TurnSummary> {
    let (ptx, mut prx) = progress_channel();
    let fwd = {
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = prx.recv().await {
                let _ = tx.send(SupervisorEvent::Progress { event: ev }).await;
            }
        })
    };
    let req = TurnRequest {
        cancel: None,
        repo: cfg.repo.clone(),
        agent: cfg.display_agent(role, phase.tier).to_string(),
        model: None,
        effort: None,
        session_options: cfg.session_options.clone(),
        timeout: cfg.agent_timeout,
        prompt,
        permission: PermissionMode::ApproveAll,
        live_session_path: None,
        live_session_role: None,
        resume_session_id: None,
        keep_open: None,
        images: Default::default(),
        continuation_prompt: None,
    }
    .bind_live_session(Some(&cfg.live_session_path()), role.as_str());
    let ctx = crate::tiers::WalkCtx::from_run(cfg, &phase.id, phase.tier);
    let summary = crate::tiers::run_turn(connector, &ctx, role, req, ptx).await?;
    let _ = fwd.await;
    Ok(summary)
}

/// The Build spec: the phase plan, scoped to implementation only (no backlog edit,
/// no commit — those are Seal's job).
fn build_spec(plan_path: &Path) -> Result<String> {
    let plan = std::fs::read_to_string(plan_path)
        .with_context(|| format!("reading phase plan {}", plan_path.display()))?;
    Ok(crate::build::build_spec(&plan))
}

/// Exactly one matching `phases/phase-NN-*.md`, or `None` when the dir is missing
/// / empty for this phase. Multiple matches fail closed (ambiguous spec).
pub(crate) fn existing_phase_plan(cfg: &RunConfig, phase: &Phase) -> Result<Option<PathBuf>> {
    let matches = find_phase_plans(cfg, phase)?;
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.into_iter().next().unwrap())),
        n => anyhow::bail!(
            "{n} phase plans match {} ({matches:?}) — expected exactly one",
            phase.id
        ),
    }
}

/// Collect `phases/phase-NN-*.md` matches for `phase` (by numeric id, padding-robust).
/// Missing `phases/` ⇒ empty vec (Plan still needs to run).
fn find_phase_plans(cfg: &RunConfig, phase: &Phase) -> Result<Vec<PathBuf>> {
    let num = phase_number(&phase.id)
        .with_context(|| format!("phase id `{}` has no numeric part", phase.id))?;
    let dir = cfg.working_folder.join("phases");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if phase_plan_number(name) == Some(num) {
            matches.push(path);
        }
    }
    Ok(matches)
}

/// Find the `phases/phase-NN-*.md` the Plan act wrote for this phase, matching by
/// phase number (robust to zero-padding). Halts on zero or multiple matches.
fn locate_phase_plan(cfg: &RunConfig, phase: &Phase) -> Result<PathBuf> {
    let num = phase_number(&phase.id)
        .with_context(|| format!("phase id `{}` has no numeric part", phase.id))?;
    match existing_phase_plan(cfg, phase)? {
        Some(path) => Ok(path),
        None => anyhow::bail!(
            "Plan act wrote no phases/phase-{num:02}-*.md for {} — cannot build{}",
            phase.id,
            stray_phase_plans_hint(cfg)
        ),
    }
}

/// Prompt pattern for this phase's plan file: `P0` → `phase-00-<slug>.md`.
fn phase_plan_pattern(id: &str) -> Option<String> {
    let num = phase_number(id)?;
    Some(format!("phase-{num:02}-<slug>.md"))
}

/// Other `phase-*.md` names already in `phases/` — for halt copy when the
/// expected glob is empty (e.g. the agent wrote `phase-01` for P0).
fn stray_phase_plans_hint(cfg: &RunConfig) -> String {
    let names = list_phase_plan_filenames(cfg);
    if names.is_empty() {
        return String::new();
    }
    format!(" (found {})", names.join(", "))
}

fn list_phase_plan_filenames(cfg: &RunConfig) -> Vec<String> {
    let dir = cfg.working_folder.join("phases");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let name = name.to_str()?;
            if name.starts_with("phase-") && name.ends_with(".md") {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

/// Numeric part of a backlog phase id: `P0` → 0, `P12` → 12.
fn phase_number(id: &str) -> Option<u32> {
    id.strip_prefix('P').and_then(|s| s.parse().ok())
}

/// Working folder relative to the repo root (for product-fingerprint exclude).
fn working_folder_rel(cfg: &RunConfig) -> String {
    cfg.working_folder
        .strip_prefix(&cfg.repo)
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::config::DEFAULT_WORKING_FOLDER.to_string())
}

/// Leading number of a phase-plan filename: `phase-00-slug.md` → 0, `phase-7-x.md` → 7.
fn phase_plan_number(filename: &str) -> Option<u32> {
    let digits: String = filename
        .strip_prefix("phase-")?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Canonicalize for use in a prompt (the agent's cwd = repo, which may differ from
/// ours); fall back to the path as-given if it doesn't resolve.
fn abs(p: PathBuf) -> PathBuf {
    std::fs::canonicalize(&p).unwrap_or(p)
}

/// Convert Build's last sensor pass into a supervisor [`GateOutcome`].
/// Only when every authoritative sensor passed (Build already required that to
/// converge). Returns `None` when there were no sensors to reuse.
fn gate_from_build_sensors(
    sensors: &[crate::build::SensorOutcome],
) -> Option<crate::domain::GateOutcome> {
    if sensors.is_empty() {
        return None;
    }
    if sensors.iter().any(|s| s.authoritative && !s.passed) {
        return None;
    }
    let mut tail = String::new();
    for s in sensors {
        if !tail.is_empty() {
            tail.push('\n');
        }
        tail.push_str(&format!("── {} ──\n", s.name));
        tail.push_str(&s.output_tail);
    }
    Some(crate::domain::GateOutcome {
        passed: true,
        code: Some(0),
        output_tail: tail,
        failed_sensor: None,
    })
}

/// True when every path Seal committed (relative to `head_before`) lives under the
/// volatile working folder — so Build's green sensors still apply to the tree.
/// Kept for unit coverage of the path-prefix rule; gate reuse uses product
/// fingerprints (ADR-0035).
#[cfg(test)]
pub(crate) fn seal_only_touched_working_folder(
    changed: &[String],
    working_folder_rel: &str,
) -> bool {
    if changed.is_empty() {
        return true;
    }
    let prefix = working_folder_rel.trim_end_matches('/');
    changed
        .iter()
        .all(|p| p == prefix || p.starts_with(&format!("{prefix}/")) || p.starts_with(".koi/run/"))
}

/// Sum two optional totals; `None` + `None` stays `None` so "nothing reported" is
/// never recorded as a real zero (used to roll act costs into one ledger row).
fn sum_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        _ => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    }
}

fn sum_f64(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (None, None) => None,
        _ => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BuildConfig, RunConfig};
    use crate::domain::{Phase, PhaseStatus};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tori::{ProgressEvent, PROGRESS_CHANNEL_CAP};

    fn phase_p0() -> Phase {
        Phase {
            id: "P0".into(),
            title: "Test".into(),
            status: PhaseStatus::Todo,
            gated: false,
            tier: crate::domain::ModelTier::Medium,
        }
    }

    fn cfg_with_wf(repo: &Path, wf: PathBuf) -> RunConfig {
        let mut cfg = RunConfig::for_tests("claude");
        cfg.repo = repo.to_path_buf();
        cfg.working_folder = wf;
        cfg.build = BuildConfig {
            max_iters: Some(1),
            judge: false,
            judge_model: None,
            guides: vec![],
        };
        cfg
    }

    fn event_tx() -> Sender<SupervisorEvent> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(PROGRESS_CHANNEL_CAP);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        tx
    }

    /// Scripted connector: each turn runs an optional side effect and returns a
    /// canned summary (optionally `is_error`). Last behavior repeats.
    type TurnEffect = Box<dyn Fn(&Path) + Send + Sync>;
    type TurnBehavior = (Option<TurnEffect>, TurnSummary);

    struct FakeConnector {
        behaviors: Vec<TurnBehavior>,
        calls: AtomicUsize,
    }

    impl FakeConnector {
        fn with_summaries(summaries: Vec<TurnSummary>) -> Self {
            Self {
                behaviors: summaries.into_iter().map(|s| (None, s)).collect(),
                calls: AtomicUsize::new(0),
            }
        }

        fn scripted(behaviors: Vec<TurnBehavior>) -> Self {
            Self {
                behaviors,
                calls: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl AgentConnector for FakeConnector {
        async fn run_turn(
            &self,
            req: TurnRequest,
            _events: Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            let i = self.calls.fetch_add(1, Ordering::SeqCst);
            let (effect, summary) = &self.behaviors[i.min(self.behaviors.len() - 1)];
            if let Some(f) = effect {
                f(&req.repo);
            }
            Ok(summary.clone())
        }

        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(Self::with_summaries(vec![TurnSummary::default()]))
        }
    }

    #[test]
    fn phase_number_parses_backlog_ids() {
        assert_eq!(phase_number("P0"), Some(0));
        assert_eq!(phase_number("P12"), Some(12));
        assert_eq!(phase_number("X1"), None);
    }

    #[test]
    fn phase_plan_number_handles_padding() {
        assert_eq!(phase_plan_number("phase-00-setup.md"), Some(0));
        assert_eq!(phase_plan_number("phase-7-thing.md"), Some(7));
        assert_eq!(phase_plan_number("phase-12-wire-it.md"), Some(12));
        assert_eq!(phase_plan_number("notes.md"), None);
    }

    #[test]
    fn id_and_filename_numbers_match_across_padding() {
        // The glob matches P0 against phase-00-*.md and P7 against phase-7-*.md.
        assert_eq!(phase_number("P0"), phase_plan_number("phase-00-setup.md"));
        assert_eq!(phase_number("P7"), phase_plan_number("phase-7-repl.md"));
    }

    #[test]
    fn phase_plan_pattern_zero_pads() {
        assert_eq!(
            phase_plan_pattern("P0").as_deref(),
            Some("phase-00-<slug>.md")
        );
        assert_eq!(
            phase_plan_pattern("P12").as_deref(),
            Some("phase-12-<slug>.md")
        );
    }

    #[test]
    fn locate_phase_plan_lists_stray_files_when_p0_missing() {
        let dir = tempfile::tempdir().unwrap();
        let wf = dir.path().join(".koi");
        std::fs::create_dir_all(wf.join("phases")).unwrap();
        std::fs::write(wf.join("phases/phase-01-foo.md"), "# wrong number\n").unwrap();
        let cfg = cfg_with_wf(dir.path(), wf);
        let err = locate_phase_plan(&cfg, &phase_p0())
            .unwrap_err()
            .to_string();
        assert!(err.contains("P0"), "{err}");
        assert!(err.contains("phase-00"), "{err}");
        assert!(err.contains("phase-01-foo.md"), "{err}");
    }

    #[test]
    fn seal_only_working_folder_paths_reuse() {
        assert!(seal_only_touched_working_folder(
            &[
                ".koi/run/BACKLOG.md".into(),
                ".koi/run/phases/phase-00.md".into()
            ],
            ".koi/run"
        ));
        assert!(!seal_only_touched_working_folder(
            &[".koi/run/BACKLOG.md".into(), "src/main.rs".into()],
            ".koi/run"
        ));
        assert!(seal_only_touched_working_folder(&[], ".koi/run"));
    }

    #[test]
    fn existing_phase_plan_none_when_missing_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let wf = dir.path().join(".koi");
        std::fs::create_dir_all(wf.join("phases")).unwrap();
        let cfg = cfg_with_wf(dir.path(), wf);
        assert!(existing_phase_plan(&cfg, &phase_p0()).unwrap().is_none());
    }

    #[test]
    fn existing_phase_plan_some_when_exactly_one() {
        let dir = tempfile::tempdir().unwrap();
        let wf = dir.path().join(".koi");
        std::fs::create_dir_all(wf.join("phases")).unwrap();
        let plan = wf.join("phases/phase-00-test.md");
        std::fs::write(&plan, "# plan\n").unwrap();
        let cfg = cfg_with_wf(dir.path(), wf);
        let got = existing_phase_plan(&cfg, &phase_p0()).unwrap().unwrap();
        assert_eq!(got, plan);
    }

    #[test]
    fn existing_phase_plan_errors_on_ambiguous_matches() {
        let dir = tempfile::tempdir().unwrap();
        let wf = dir.path().join(".koi");
        std::fs::create_dir_all(wf.join("phases")).unwrap();
        std::fs::write(wf.join("phases/phase-00-a.md"), "# a\n").unwrap();
        std::fs::write(wf.join("phases/phase-00-b.md"), "# b\n").unwrap();
        let cfg = cfg_with_wf(dir.path(), wf);
        let err = existing_phase_plan(&cfg, &phase_p0())
            .unwrap_err()
            .to_string();
        assert!(err.contains("2 phase plans match"), "{err}");
    }

    /// Repo scaffold for `run()`: phase plan optional, green sensor, METHOD.
    fn setup_run_repo(with_plan: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let wf = repo.join(".koi");
        std::fs::create_dir_all(wf.join("phases")).unwrap();
        std::fs::create_dir_all(wf.join("sensors")).unwrap();
        std::fs::write(wf.join("sensors/ok.sh"), "#!/usr/bin/env bash\nexit 0\n").unwrap();
        std::fs::write(wf.join("METHOD.md"), "# how\n").unwrap();
        std::fs::write(
            wf.join("CONTEXT.md"),
            "## Verification bar\nbash .koi/sensors/ok.sh\n",
        )
        .unwrap();
        let cfg = cfg_with_wf(repo, wf.clone());
        crate::gate_review::record(&cfg, &crate::gate_review::capture(&cfg).unwrap()).unwrap();
        std::fs::write(wf.join("BACKLOG.md"), "### [todo] P0 - Test\n").unwrap();
        if with_plan {
            std::fs::write(wf.join("phases/phase-00-test.md"), "# Phase 00\n").unwrap();
        }
        // git init so Build's product fingerprint / Seal paths don't trip
        let _ = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo)
            .status();
        dir
    }

    #[tokio::test]
    async fn run_skips_plan_when_artifact_exists() {
        let dir = setup_run_repo(true);
        let cfg = cfg_with_wf(dir.path(), dir.path().join(".koi"));
        let connector = FakeConnector::with_summaries(vec![TurnSummary::default()]);
        let tx = event_tx();
        let _ = run(&cfg, &connector, &phase_p0(), &cfg.build, &tx).await;
        assert!(
            connector.call_count() >= 1,
            "Build should run after skipping Plan"
        );
        let sessions = crate::sessions::read(&cfg.sessions_path());
        assert!(
            sessions.iter().all(|s| s.act != Some(Act::Plan)),
            "Plan session must not be recorded when skipped: {sessions:?}"
        );
    }

    #[derive(Default)]
    struct ReusingConnector {
        calls: std::sync::Mutex<Vec<TurnRequest>>,
        reviews: AtomicUsize,
    }

    #[async_trait]
    impl AgentConnector for ReusingConnector {
        async fn run_turn(
            &self,
            req: TurnRequest,
            events: Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            let (id, count) = {
                let mut calls = self.calls.lock().unwrap();
                let id = req
                    .resume_session_id
                    .clone()
                    .unwrap_or_else(|| format!("session-{}", calls.len()));
                let count = calls
                    .iter()
                    .filter(|c| c.live_session_path == req.live_session_path)
                    .count()
                    + 1;
                calls.push(req.clone());
                (id, count)
            };
            if req.prompt.contains("PLANNING steps only") {
                std::fs::write(
                    req.repo.join(".koi/phases/phase-00-test.md"),
                    "# Phase 00\nImplement the marker.\n",
                )?;
            } else if req.prompt.contains("code reviewer") {
                assert!(matches!(req.permission, tori::PermissionMode::ApproveReads));
                let first = self.reviews.fetch_add(1, Ordering::SeqCst) == 0;
                let response = if first {
                    r#"[{"severity":"blocking","file":null,"line":null,"message":"Correct the marker"}]"#
                } else {
                    "[]"
                };
                let _ = events.send(ProgressEvent::AgentText(response.into())).await;
            } else if req.prompt.contains("You are the coder for one phase") {
                assert!(matches!(req.permission, tori::PermissionMode::ApproveAll));
                std::fs::write(req.repo.join("marker"), count.to_string())?;
            }
            Ok(TurnSummary {
                session_id: Some(id),
                tokens: Some(count as u64 * 100),
                cost_usd: Some(count as f64),
                ..Default::default()
            })
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            panic!("this test connector is sequential")
        }
    }

    /// Write roles get `ApproveAll`, the read-only judge `ApproveReads` (ADR-0066),
    /// and every turn keys its live-session handle on its role.
    fn assert_role_postures(connector: &ReusingConnector, want_roles: &[&str]) {
        let calls = connector.calls.lock().unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for call in calls.iter() {
            let role = call
                .live_session_role
                .as_deref()
                .expect("role-keyed handle");
            seen.insert(role.to_string());
            if role == "judge" {
                assert!(
                    matches!(call.permission, PermissionMode::ApproveReads),
                    "{role}"
                );
            } else {
                assert!(
                    matches!(call.permission, PermissionMode::ApproveAll),
                    "{role}"
                );
            }
        }
        let want: std::collections::BTreeSet<String> =
            want_roles.iter().map(|r| r.to_string()).collect();
        assert_eq!(seen, want);
    }

    #[tokio::test]
    async fn write_roles_approve_all_and_the_judge_approves_reads() {
        let dir = setup_run_repo(false);
        let mut cfg = cfg_with_wf(dir.path(), dir.path().join(".koi"));
        cfg.build.max_iters = Some(2);
        cfg.build.judge = true;
        let connector = ReusingConnector::default();
        let outcome = run(&cfg, &connector, &phase_p0(), &cfg.build, &event_tx())
            .await
            .unwrap();
        assert!(matches!(outcome, ActsOutcome::Sealed { .. }));
        assert_role_postures(&connector, &["plan", "coder", "judge", "seal"]);
    }

    #[tokio::test]
    async fn token_savings_full_phase_reuses_plan_and_review_and_forces_the_judge() {
        let dir = setup_run_repo(false);
        let mut cfg = cfg_with_wf(dir.path(), dir.path().join(".koi"));
        cfg.token_savings = true;
        cfg.build.max_iters = Some(2);
        cfg.build.judge = false;
        let mut phase = phase_p0();
        let connector = ReusingConnector::default();
        let outcome = run(&cfg, &connector, &phase, &cfg.build, &event_tx())
            .await
            .unwrap();
        assert!(matches!(outcome, ActsOutcome::Sealed { .. }));
        // Lanes key reattach on the session role: plan/coder/seal share "coder".
        assert_role_postures(&connector, &["coder", "judge"]);
        assert_eq!(outcome.summary().tokens, Some(600));
        assert_eq!(outcome.summary().cost_usd, Some(6.0));
        let records = crate::sessions::read(&cfg.sessions_path());
        let ids: Vec<_> = records
            .iter()
            .map(|r| r.session_id.as_deref().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "session-0",
                "session-0",
                "session-2",
                "session-0",
                "session-2",
                "session-0"
            ]
        );
        assert_eq!(crate::sessions::unique_totals(&records), (2, 6.0));
        // A restart from [sealing] must reattach coder, ignoring legacy seal state.
        let coder_path = connector
            .calls
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .live_session_path
            .clone()
            .unwrap();
        let legacy_dir = coder_path.parent().unwrap().parent().unwrap().join("seal");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_path = legacy_dir.join("live-session.json");
        std::fs::write(&legacy_path, "legacy seal state must remain untouched").unwrap();
        phase.status = PhaseStatus::Sealing;
        let resumed = run(&cfg, &connector, &phase, &cfg.build, &event_tx())
            .await
            .unwrap();
        assert_eq!(resumed.summary().accounted_cost(), Some(1.0));
        assert_eq!(
            std::fs::read_to_string(&legacy_path).unwrap(),
            "legacy seal state must remain untouched"
        );
        assert_eq!(
            connector
                .calls
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .resume_session_id
                .as_deref(),
            Some("session-0")
        );
    }

    #[tokio::test]
    async fn run_halts_when_plan_errors_without_artifact() {
        let dir = setup_run_repo(false);
        let cfg = cfg_with_wf(dir.path(), dir.path().join(".koi"));
        let connector = FakeConnector::with_summaries(vec![TurnSummary {
            is_error: true,
            session_id: Some("plan-err".into()),
            ..TurnSummary::default()
        }]);
        let tx = event_tx();
        let err = run(&cfg, &connector, &phase_p0(), &cfg.build, &tx)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Plan act failed") && err.contains("wrote no"),
            "{err}"
        );
        assert_eq!(connector.call_count(), 1, "only the Plan turn should run");
    }

    #[tokio::test]
    async fn run_continues_when_plan_errors_but_artifact_present() {
        let dir = setup_run_repo(false);
        let wf = dir.path().join(".koi");
        let cfg = cfg_with_wf(dir.path(), wf.clone());
        // Plan turn errors *after* writing the artifact (wrote-then-timeout).
        let connector = FakeConnector::scripted(vec![
            (
                Some(Box::new(move |repo: &Path| {
                    let p = repo.join(".koi/phases/phase-00-late.md");
                    std::fs::write(p, "# Phase 00 — late write\n").unwrap();
                })),
                TurnSummary {
                    is_error: true,
                    session_id: Some("plan-late".into()),
                    ..TurnSummary::default()
                },
            ),
            // Subsequent Build/Seal turns succeed.
            (None, TurnSummary::default()),
        ]);
        let tx = event_tx();
        let outcome = run(&cfg, &connector, &phase_p0(), &cfg.build, &tx).await;
        // Must not fail closed on Plan is_error — artifact rescues the flow.
        assert!(
            outcome.is_ok(),
            "expected continue to Build, got {outcome:?}"
        );
        assert!(
            connector.call_count() >= 2,
            "Plan + at least Build should have run"
        );
        let sessions = crate::sessions::read(&cfg.sessions_path());
        assert!(
            sessions
                .iter()
                .any(|s| s.act == Some(Act::Plan) && s.is_error),
            "Plan session should be recorded as error: {sessions:?}"
        );
    }

    #[tokio::test]
    async fn run_skips_build_when_sealing() {
        let dir = setup_run_repo(true);
        let cfg = cfg_with_wf(dir.path(), dir.path().join(".koi"));
        let connector = FakeConnector::with_summaries(vec![TurnSummary::default()]);
        let tx = event_tx();
        let mut phase = phase_p0();
        phase.status = PhaseStatus::Sealing;
        let _ = run(&cfg, &connector, &phase, &cfg.build, &tx).await;
        assert_eq!(
            connector.call_count(),
            1,
            "only Seal should run when status is [sealing]"
        );
        let sessions = crate::sessions::read(&cfg.sessions_path());
        assert!(
            sessions.iter().all(|s| s.act != Some(Act::Build)),
            "Build session must not be recorded when sealing: {sessions:?}"
        );
    }
}
