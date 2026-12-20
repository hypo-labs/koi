//! native_acp connector — drives a coding agent by speaking ACP directly through
//! the `agent-client-protocol` crate. The sole connector since ADR-0003.
//!
//! The driver *is* the ACP client: it spawns the agent's ACP adapter, runs
//! `initialize` → `session/resume` or `session/load` or `session/new` → `session/prompt`, maps `session/update`
//! notifications to our agent-agnostic [`ProgressEvent`], and answers
//! `session/request_permission` from the run's [`PermissionMode`].
//!
//! Protocol duties (ADR-0068):
//! - `initialize` sends `clientInfo` and checks the agent's `protocolVersion`;
//!   anything but v1 fails with [`TurnErrorKind::UnsupportedProtocolVersion`].
//! - Startup is a race between the handshake and the adapter exiting (the SDK
//!   supervises the child); an adapter that dies first fails with
//!   [`TurnErrorKind::ExitedDuringStartup`] and its stderr tail.
//! - Cancel (caller's [`crate::CancelToken`] or the turn timeout) sends
//!   `session/cancel`, answers permission requests with `cancelled`, waits
//!   [`CANCEL_GRACE`] for the `cancelled` stop reason, then lets the process go.
//!   Dropping the future still kills the process group at once.
//! - `session/close` is sent only for sessions nobody will reattach (see
//!   [`should_close_session`]); `-32002` counts as closed.
//!
//! Launching (ADR-0073): Tori holds no adapter recipes. The caller's
//! [`ResolveAgent`] turns the agent name into an absolute program, argv and extra
//! env (yokai: the developer's binary on PATH, else a `koi agents install`
//! record); Tori checks its shape and spawns it without a shell. Tori never
//! downloads, installs or upgrades an agent.
//!
//! Known gaps:
//! - **No `--max-turns` backstop**: ACP has no turn cap; runaway protection is
//!   the supervisor's stall guard, the wall-clock turn timeout
//!   ([`DEFAULT_TURN_TIMEOUT`](crate::DEFAULT_TURN_TIMEOUT)), plus (interactively)
//!   the human.
//! - **No fine-grained permission policy**: two internal postures — approve-all
//!   for write roles, approve-reads for read-only roles — are the whole surface;
//!   neither is user-configurable (ADR-0066). The `request_permission` decision is
//!   factored into [`decide`] so a Rust-native policy evaluator can slot in later
//!   without touching the trait.
//! - **No child cwd**: `agent-client-protocol` 5.x's `AcpAgent` / `AcpAgentConfig`
//!   expose no way to set the adapter's working directory (only command, args and
//!   env), so the child inherits the caller's; the repo reaches the agent as the
//!   canonical `session/new` cwd instead.
//! - **No startup deadline of its own**: an adapter that stays alive but never
//!   answers `initialize` is stopped by the turn timeout (or the listing timeout).
//! - **cost/tokens depend on the agent** emitting `usage_update` (standard ACP,
//!   but optional); absent it, the ledger fields stay `None`.

use crate::cancel::{CancelToken, CANCEL_GRACE, SHUTDOWN_SLACK};
use crate::events as ev;
use crate::launch::ResolveAgent;
use crate::live_session::{self, ReattachKind};
use crate::outcome::{AuthMethodInfo, AuthMethodKind, StopReason, ToriError, TurnErrorKind};
use crate::preflight::Handshake;
use crate::{
    AgentConnector, ModelInfo, ModelMenu, PermissionMode, ProgressEmitter, ProgressEvent,
    SessionOptionInfo, SessionOptionsMenu, TurnRequest, TurnSummary, DEFAULT_TURN_TIMEOUT,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthMethod, CancelNotification, ClientCapabilities, CloseSessionRequest,
    ContentBlock, IdleStopReason, ImageContent, Implementation, InitializeRequest,
    InitializeResponse, LoadSessionRequest, NewSessionRequest, PermissionOption,
    PermissionOptionId, PermissionOptionKind, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    SelectedPermissionOutcome, SessionConfigId, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionConfigValueId, SessionId, SessionNotification,
    SessionUpdate, SetSessionConfigOptionRequest, StateUpdate, StopReason as AcpStopReason,
    SubagentCapabilities, SubagentUpdate, TextContent, ToolCall, ToolCallContent, ToolCallLocation,
    ToolCallStatus, ToolCallUpdate, ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent, Client, ErrorCode, LineDirection};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;
use tokio::sync::mpsc::Sender;

type AcpError = agent_client_protocol::Error;

/// `_meta` map alias (ACP's `Meta = serde_json::Map<String, Value>`) — kept local so
/// the metadata parser doesn't depend on the crate's re-export path.
type MetaMap = serde_json::Map<String, serde_json::Value>;

/// Drives a coding agent over native ACP. What to start for an agent name comes
/// from the caller's [`ResolveAgent`] (ADR-0073): Tori keeps no launch recipes,
/// no registry and no install knowledge.
#[derive(Clone)]
pub struct NativeAcpConnector {
    resolver: Arc<dyn ResolveAgent>,
    /// Adapters kept between turns; `None` starts one for each turn.
    kept: Option<Arc<KeptAgents>>,
}

/// Most adapters kept running between turns by one connector. One more lets
/// the one kept longest go.
pub const KEPT_AGENTS: usize = 4;
/// The longest an adapter is kept waiting for its next turn.
pub const KEEP_IDLE_MAX: Duration = Duration::from_secs(30 * 60);

/// The adapters a connector keeps running between turns (ADR-0086): each with
/// the agent, session and folder of its last turn. One is used again only for
/// a turn that resumes that session, for that agent, in that folder.
struct KeptAgents {
    idle: Duration,
    live: Mutex<VecDeque<KeptAgent>>,
}

struct KeptAgent {
    agent: String,
    session: String,
    cwd: PathBuf,
    live: Parked,
}

impl KeptAgents {
    fn take(&self, agent: &str, session: &str, cwd: &Path) -> Option<Parked> {
        let mut live = self.live.lock().unwrap();
        // One that stopped waiting is of no use to any turn.
        live.retain(|k| !k.live.jobs.is_closed());
        let at = live
            .iter()
            .position(|k| k.agent == agent && k.session == session && k.cwd == cwd)?;
        live.remove(at).map(|k| k.live)
    }

    fn has(&self, agent: &str, session: &str, cwd: &Path) -> bool {
        let live = self.live.lock().unwrap();
        live.iter().any(|k| {
            k.agent == agent && k.session == session && k.cwd == cwd && !k.live.jobs.is_closed()
        })
    }

    fn put(&self, kept: KeptAgent) {
        let mut live = self.live.lock().unwrap();
        live.retain(|k| !k.live.jobs.is_closed() && k.session != kept.session);
        live.push_back(kept);
        while live.len() > KEPT_AGENTS {
            live.pop_front();
        }
    }
}

impl NativeAcpConnector {
    /// A connector that asks `resolver` how to start each agent, and starts
    /// one for each turn.
    pub fn new(resolver: Arc<dyn ResolveAgent>) -> Self {
        Self {
            resolver,
            kept: None,
        }
    }

    /// Keep an agent running after a turn that will be continued, for up to
    /// `idle` (at most [`KEEP_IDLE_MAX`]), so the next turn of that session
    /// starts nothing. At most [`KEPT_AGENTS`] are kept. They end when the
    /// connector and its clones are dropped, or with the runtime (ADR-0086).
    pub fn keeping_agents(mut self, idle: Duration) -> Self {
        self.kept = Some(Arc::new(KeptAgents {
            idle: idle.min(KEEP_IDLE_MAX),
            live: Mutex::new(VecDeque::new()),
        }));
        self
    }

    /// How many agents are kept running now.
    pub fn kept_agents(&self) -> usize {
        self.kept.as_ref().map_or(0, |k| {
            let mut live = k.live.lock().unwrap();
            live.retain(|k| !k.live.jobs.is_closed());
            live.len()
        })
    }
}

/// How the `request_permission` callback should answer, distilled from
/// [`PermissionMode`].
#[derive(Clone, Copy)]
enum Posture {
    ApproveAll,
    ApproveReads,
}

/// Most stderr lines kept from the adapter (the latest win).
const STDERR_KEEP_LINES: usize = 200;
/// Most stderr lines re-emitted when a turn fails.
const STDERR_TAIL_LINES: usize = 12;
/// Most stderr lines folded into an "exited during startup" message.
const STARTUP_MESSAGE_LINES: usize = 3;
/// Most bytes kept per stderr line; longer lines are cut with `…`.
pub(crate) const STDERR_LINE_BYTES: usize = 512;
/// How long `session/close` may take before Tori stops waiting (the session is
/// done either way; the process is shut down right after).
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the end of a turn waits for the consumer to take events still
/// parked under backpressure (e.g. a terminal tool-call status) before dropping them.
const SETTLE_WAIT: Duration = Duration::from_secs(1);
/// Most session modes remembered for naming `current_mode_update`.
const MODE_NAMES_CAP: usize = 32;

/// Cut `line` to at most `max` bytes on a char boundary, marking the cut with `…`.
fn truncate_line(line: &str, max: usize) -> String {
    if line.len() <= max {
        return line.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

/// Keep one adapter stderr line: the latest [`STDERR_KEEP_LINES`] lines win,
/// each cut to [`STDERR_LINE_BYTES`] bytes, so a chatty adapter cannot grow memory.
fn keep_stderr_line(buf: &mut VecDeque<String>, line: &str) {
    if buf.len() >= STDERR_KEEP_LINES {
        buf.pop_front();
    }
    buf.push_back(truncate_line(line, STDERR_LINE_BYTES));
}

/// The re-emitted stderr tail: the last [`STDERR_TAIL_LINES`] lines, each at most
/// [`STDERR_LINE_BYTES`] bytes and sanitized.
fn stderr_tail(lines: &VecDeque<String>) -> Vec<String> {
    let skip = lines.len().saturating_sub(STDERR_TAIL_LINES);
    lines
        .iter()
        .skip(skip)
        .map(|l| crate::sanitize::sanitize(&truncate_line(l, STDERR_LINE_BYTES)))
        .collect()
}

type StderrBuf = Arc<Mutex<VecDeque<String>>>;

/// Attach Tori's bounded stderr capture to an adapter recipe.
fn capture_stderr(agent: AcpAgent) -> (AcpAgent, StderrBuf) {
    let stderr: StderrBuf = Arc::new(Mutex::new(VecDeque::new()));
    let buf = stderr.clone();
    let agent = agent.with_debug(move |line, dir| {
        if dir == LineDirection::Stderr {
            keep_stderr_line(&mut buf.lock().unwrap(), line);
        }
    });
    (agent, stderr)
}

/// What stopped a turn early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelReason {
    /// The caller cancelled its [`CancelToken`].
    Caller,
    /// The wall-clock budget ran out.
    Timeout,
}

/// Resolves when the turn must stop: the caller cancelled or the deadline passed.
async fn cancel_trigger(token: &CancelToken, deadline: tokio::time::Instant) -> CancelReason {
    tokio::select! {
        _ = token.cancelled() => CancelReason::Caller,
        _ = tokio::time::sleep_until(deadline) => CancelReason::Timeout,
    }
}

/// Run totals and protocol facts gathered while the connection runs, then folded
/// into a [`TurnSummary`] (or a [`ToriError`]). For the ledger and UI only.
#[derive(Default)]
struct Acc {
    session_id: Option<String>,
    /// The running model id, read from the session's `Model` config option.
    model: Option<String>,
    tokens: Option<u64>,
    /// The running model's context-window size: the live `usage_update.size` if the
    /// agent streams one, else the model's *declared* window parsed at session open.
    context_size: Option<u64>,
    cost_usd: Option<f64>,
    /// `initialize` was answered (the startup race is over).
    initialized: bool,
    auth_methods: Vec<AuthMethodInfo>,
    /// A typed failure decided by Tori itself (e.g. protocol version), with its message.
    failure: Option<(TurnErrorKind, String)>,
    /// Set when the turn is being stopped; also makes the permission callback
    /// answer `cancelled` (ACP requires it once `session/cancel` is in flight).
    cancel: Option<CancelReason>,
    stop_reason: Option<StopReason>,
    /// Mode ids → display names the agent listed at session open (for
    /// `current_mode_update`), at most [`MODE_NAMES_CAP`].
    mode_names: Vec<(String, String)>,
    /// Last known value per non-model config option id, at most
    /// [`ev::CONFIG_VALUES`] ids, so `config_option_update` reports only changes.
    option_values: BTreeMap<String, String>,
    /// The session title the agent last set (sanitized, bounded); for the summary.
    session_title: Option<String>,
    /// Child sessions the agent announced (`subagent_update`, ADR-0077), by
    /// session id, at most [`SUBAGENTS_CAP`].
    children: BTreeMap<String, Child>,
    /// Signalled on every `session/update`, so the wait after the prompt
    /// response re-checks the children and restarts its quiet window.
    activity: Arc<tokio::sync::Notify>,
}

/// Most child sessions tracked in one turn; announcements past it are ignored.
const SUBAGENTS_CAP: usize = 64;
/// Once no child is working, how long the session must stay silent before the
/// turn ends: the parent may still be writing up a child's result with no
/// `session/prompt` pending, and ACP gives no signal for when it is done.
const SUBAGENT_QUIET: Duration = Duration::from_secs(2);

/// What Tori keeps about one child session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Child {
    /// Display label (sanitized, bounded).
    title: Option<String>,
    work: ChildWork,
}

/// A child's last reported foreground state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum ChildWork {
    /// No state reported (or cleared): unconfirmed, so never waited for.
    #[default]
    Unreported,
    Running,
    RequiresAction,
    /// Not working; the label is the stop reason, when one was reported.
    Idle(Option<String>),
    /// `unknown`, or a state this build does not know: not confirmed as working.
    Unknown(String),
}

impl ChildWork {
    /// The turn waits for this child before it closes the connection.
    fn is_active(&self) -> bool {
        matches!(self, ChildWork::Running | ChildWork::RequiresAction)
    }

    fn label(&self) -> String {
        match self {
            ChildWork::Unreported => "announced".into(),
            ChildWork::Running => "running".into(),
            ChildWork::RequiresAction => "requires action".into(),
            ChildWork::Idle(None) => "idle".into(),
            ChildWork::Idle(Some(reason)) => format!("idle ({reason})"),
            ChildWork::Unknown(state) => format!("state {state}"),
        }
    }
}

impl Acc {
    fn active_children(&self) -> usize {
        self.children
            .values()
            .filter(|c| c.work.is_active())
            .count()
    }

    fn summary(&self, agent: String) -> TurnSummary {
        TurnSummary {
            usage_delta: None,
            session_id: self.session_id.clone(),
            model: self.model.clone(),
            tokens: self.tokens,
            context_size: self.context_size,
            cost_usd: self.cost_usd,
            is_error: false,
            error: None,
            agent: Some(agent),
            stop_reason: self.stop_reason.clone(),
            error_kind: None,
            auth_methods: self.auth_methods.clone(),
            session_title: self.session_title.clone(),
        }
    }
}

#[async_trait]
impl AgentConnector for NativeAcpConnector {
    async fn run_turn(
        &self,
        req: TurnRequest,
        events: Sender<ProgressEvent>,
    ) -> Result<TurnSummary> {
        // session/new requires an absolute cwd; never fall back to a raw path.
        canonical_repo(&req.repo)?;
        let cmd = match resolve_agent_command(self.resolver.as_ref(), &req.agent) {
            Ok(cmd) => cmd,
            Err(e) => {
                // An agent that does not resolve (not installed, or a launch Tori
                // refuses) is a failed turn, like any other start failure.
                let Some(te) = e.downcast_ref::<ToriError>() else {
                    return Err(e);
                };
                let emitter = ProgressEmitter::new(events);
                emitter.emit(ProgressEvent::Notice(format!("error: {}", te.message)));
                emitter.flush();
                return Ok(TurnSummary {
                    is_error: true,
                    error: Some(te.message.clone()),
                    error_kind: Some(te.kind),
                    agent: Some(req.agent.clone()),
                    ..TurnSummary::default()
                });
            }
        };
        let Some(kept) = self.kept.as_ref() else {
            return run_acp_turn(cmd, req, events).await;
        };
        let cwd = canonical_repo(&req.repo)?;
        let agent = req.agent.clone();
        let parked = req
            .resume_session_id
            .as_deref()
            .and_then(|session| kept.take(&agent, session, &cwd));
        let live = match parked {
            Some(parked) => parked.wake().await,
            None => None,
        };
        let (summary, live) = run_live_turn(live, cmd, kept.idle, req, events, true, false).await?;
        if let (Some(live), Some(session)) = (live, summary.session_id.clone()) {
            kept.put(KeptAgent {
                agent,
                session,
                cwd,
                live: live.park(),
            });
        }
        Ok(summary)
    }

    async fn open_ahead(&self, mut req: TurnRequest) -> Option<String> {
        let kept = self.kept.as_ref()?;
        let cwd = canonical_repo(&req.repo).ok()?;
        let agent = req.agent.clone();
        // The one its session would resume is running already.
        if let Some(session) = req.resume_session_id.as_deref() {
            if kept.has(&agent, session, &cwd) {
                return Some(session.to_string());
            }
        }
        let cmd = resolve_agent_command(self.resolver.as_ref(), &agent).ok()?;
        // Kept for a turn to come: the session stays open.
        req.continuation_prompt.get_or_insert_with(String::new);
        // Nobody follows this: what it reports is read and let go.
        let (events, mut unread) = crate::progress_channel();
        tokio::spawn(async move { while unread.recv().await.is_some() {} });
        let (summary, live) = run_live_turn(None, cmd, kept.idle, req, events, true, true)
            .await
            .ok()?;
        let session = summary.session_id?;
        kept.put(KeptAgent {
            agent,
            session: session.clone(),
            cwd,
            live: live?.park(),
        });
        Some(session)
    }

    fn for_parallel(&self) -> Box<dyn AgentConnector> {
        Box::new(self.clone())
    }
}

/// What a connection's handlers read for the turn that is running. A kept
/// connection serves one turn after another, each with its own (ADR-0086).
#[derive(Clone)]
struct Ctx {
    events: ProgressEmitter,
    acc: Arc<Mutex<Acc>>,
    posture: Posture,
}

/// One turn handed to a connection.
struct Job {
    req: TurnRequest,
    ctx: Ctx,
    /// Lifecycle events go straight to the caller, never dropped under backpressure.
    lifecycle: Sender<ProgressEvent>,
    token: CancelToken,
    deadline: tokio::time::Instant,
    cwd: PathBuf,
    /// Open the session and stop there: no prompt is sent (ADR-0088).
    ahead: bool,
    /// How the turn ended; the connection may live on after it.
    done: tokio::sync::oneshot::Sender<Result<(), AcpError>>,
}

/// What a connection remembers about its open session, for the turns after the first.
struct Open {
    sid: SessionId,
    can_close: bool,
    sees_images: bool,
    options: Vec<SessionConfigOption>,
    modes: Vec<(String, String)>,
    auth_methods: Vec<AuthMethodInfo>,
    /// The session holds a conversation: it was resumed, or prompted here. One
    /// opened ahead of its first turn does not, and is sent the full prompt.
    knows: bool,
}

/// A running adapter, and the way to hand it a turn. Dropping it lets the
/// adapter end by itself: the connection sees there is no next turn, closes
/// the session when that is due, and the SDK shuts the process down.
struct Live {
    jobs: tokio::sync::mpsc::Sender<Job>,
    /// The connection, and the adapter child with it. Whoever holds it polls
    /// it; dropping it kills the adapter's process group at once.
    conn: Connection,
    stderr: StderrBuf,
}

type Connection = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AcpError>> + Send>>;

/// A [`Live`] adapter between two turns. A task polls its connection, so the
/// adapter is read from and its wait for the next turn runs out; the task
/// gives the connection back when asked. Dropping this lets the adapter end by
/// itself, as dropping the last sender of turns does.
struct Parked {
    jobs: tokio::sync::mpsc::Sender<Job>,
    back: tokio::sync::oneshot::Sender<()>,
    sitter: tokio::task::JoinHandle<Option<Connection>>,
    stderr: StderrBuf,
}

impl Live {
    fn park(self) -> Parked {
        let Live {
            jobs,
            mut conn,
            stderr,
        } = self;
        let (back, mut asked) = tokio::sync::oneshot::channel::<()>();
        let sitter = tokio::spawn(async move {
            tokio::select! {
                // Asked back for a turn. A dropped asker is no ask: the
                // connection is polled on, to its own end.
                Ok(()) = &mut asked => Some(conn),
                _ = &mut conn => None,
            }
        });
        Parked {
            jobs,
            back,
            sitter,
            stderr,
        }
    }
}

impl Parked {
    /// The adapter again, unless it ended while it waited.
    async fn wake(self) -> Option<Live> {
        let Parked {
            jobs,
            back,
            sitter,
            stderr,
        } = self;
        back.send(()).ok()?;
        let conn = sitter.await.ok()??;
        Some(Live { jobs, conn, stderr })
    }
}

/// The next turn for a kept connection. It waits `idle`; then it stops
/// taking turns, and takes only one that was already handed over.
async fn next_job(rx: &mut tokio::sync::mpsc::Receiver<Job>, idle: Duration) -> Option<Job> {
    tokio::select! {
        job = rx.recv() => job,
        _ = tokio::time::sleep(idle) => {
            rx.close();
            rx.recv().await
        }
    }
}

impl Live {
    /// Start the adapter. It runs the turns it is handed, one at a time, until
    /// nobody can hand it another or it has waited `idle` for one.
    fn start(cmd: AcpAgent, idle: Duration) -> Self {
        // Capture the adapter's stderr into a bounded buffer (latest lines, each
        // byte-capped); surfaced only if a turn errors.
        let (agent, stderr) = capture_stderr(cmd);
        let (jobs, mut rx) = tokio::sync::mpsc::channel::<Job>(1);
        let current: Arc<Mutex<Option<Ctx>>> = Arc::new(Mutex::new(None));
        let n_current = current.clone();
        let p_current = current.clone();
        let skip_stream = Arc::new(AtomicBool::new(false));
        let n_skip = skip_stream.clone();

        // Drive the ACP client to completion. The connection (and the adapter
        // child) lives inside this future: dropping it kills the adapter's
        // process group rather than orphaning it.
        let conn: Connection = Box::pin(async move {
            Client
                .v1()
                .name("yokai")
                .on_receive_notification(
                    move |note: SessionNotification, _cx| {
                        let ctx = n_current.lock().unwrap().clone();
                        let skip = n_skip.clone();
                        async move {
                            if let Some(ctx) = ctx {
                                handle_notification(
                                    note,
                                    &ctx.events,
                                    &ctx.acc,
                                    skip.load(Ordering::Relaxed),
                                );
                            }
                            Ok::<(), AcpError>(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    move |req: RequestPermissionRequest,
                          responder: Responder<RequestPermissionResponse>,
                          _cx| {
                        let ctx = p_current.lock().unwrap().clone();
                        async move {
                            let outcome = match &ctx {
                                Some(c) if c.acc.lock().unwrap().cancel.is_none() => {
                                    decide(&req, c.posture)
                                }
                                // ACP: once session/cancel is in flight, every pending
                                // permission request is answered `cancelled`. So is
                                // one that arrives when no turn is running.
                                _ => RequestPermissionOutcome::Cancelled,
                            };
                            callback_ok(
                                responder.respond(RequestPermissionResponse::new(outcome)),
                                ctx.as_ref().map(|c| &c.events),
                            )
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(agent, move |conn: ConnectionTo<Agent>| async move {
                    let mut open: Option<Open> = None;
                    let mut ended: Option<(StopReason, bool)> = None;
                    let mut next = rx.recv().await;
                    // The events of the last turn, while its caller still waits.
                    let mut last_events = None;
                    while let Some(job) = next.take() {
                        let Job {
                            req,
                            ctx,
                            lifecycle,
                            token,
                            deadline,
                            cwd,
                            ahead,
                            done,
                        } = job;
                        *current.lock().unwrap() = Some(ctx.clone());
                        let retain = req.continuation_prompt.is_some();
                        let turn = one_turn(
                            &conn,
                            &mut open,
                            req,
                            &ctx,
                            lifecycle,
                            &token,
                            deadline,
                            cwd,
                            &skip_stream,
                            ahead,
                        )
                        .await;
                        // The turn is over: what comes now belongs to no turn.
                        *current.lock().unwrap() = None;
                        match turn {
                            Ok(stop) => {
                                ended = Some((stop, retain));
                                let _ = done.send(Ok(()));
                            }
                            // A turn that failed ends the connection with it.
                            Err(e) => {
                                let _ = done.send(Err(e.clone()));
                                return Err(e);
                            }
                        }
                        use tokio::sync::mpsc::error::TryRecvError;
                        match rx.try_recv() {
                            Ok(job) => next = Some(job),
                            // Nobody can hand over another turn: the caller of
                            // this one waits for the end, and hears of it.
                            Err(TryRecvError::Disconnected) => last_events = Some(ctx.events),
                            // Kept. The turn's events are let go first, so its
                            // caller sees them end.
                            Err(TryRecvError::Empty) => {
                                drop(ctx);
                                next = next_job(&mut rx, idle).await;
                            }
                        }
                    }
                    if let (Some(open), Some((stop, retain))) = (&open, &ended) {
                        if should_close_session(open.can_close, stop, *retain) {
                            close_session(&conn, &open.sid, last_events.as_ref()).await;
                        }
                    }
                    Ok::<(), AcpError>(())
                })
                .await
        });
        Self { jobs, conn, stderr }
    }
}

/// One turn on a connection: open the session (the first turn) or go on in the
/// open one, set what the turn asks for, prompt, and wait for the work to end.
#[allow(clippy::too_many_arguments)]
async fn one_turn(
    conn: &ConnectionTo<Agent>,
    open: &mut Option<Open>,
    req: TurnRequest,
    ctx: &Ctx,
    lifecycle: Sender<ProgressEvent>,
    f_token: &CancelToken,
    deadline: tokio::time::Instant,
    cwd: PathBuf,
    skip_stream: &AtomicBool,
    ahead: bool,
) -> Result<StopReason, AcpError> {
    let TurnRequest {
        agent: agent_name,
        model: want_model,
        effort: want_effort,
        session_options: want_session_options,
        prompt,
        live_session_path: persist_path,
        live_session_role,
        resume_session_id,
        continuation_prompt,
        keep_open,
        images,
        ..
    } = req;
    let retain_session = continuation_prompt.is_some();
    let c_acc = &ctx.acc;
    let c_events = &ctx.events;

    // Everything before the prompt. Nothing to cancel on the agent's
    // side yet, so a cancel here just stops.
    let setup = async {
        let resumed = match open.as_ref() {
            // The adapter is still running from the last turn: the session is
            // open, and it has everything said so far.
            Some(o) => {
                let mut a = c_acc.lock().unwrap();
                a.initialized = true;
                a.auth_methods = o.auth_methods.clone();
                a.session_id = Some(o.sid.to_string());
                a.mode_names = o.modes.clone();
                remember_options(&mut a, &o.options);
                drop(a);
                c_events.emit(ProgressEvent::Notice(
                    "the agent was already running; nothing was started".into(),
                ));
                o.knows
            }
            None => {
                let init = handshake(conn, c_acc).await?;
                let (sid, options, resumed, modes) = open_session(
                    conn,
                    cwd,
                    &init.agent_capabilities,
                    resume_session_id.as_deref(),
                    skip_stream,
                    c_events,
                )
                .await?;
                let auth_methods = {
                    let mut a = c_acc.lock().unwrap();
                    a.session_id = Some(sid.to_string());
                    a.mode_names = modes.clone();
                    remember_options(&mut a, &options);
                    if !resumed {
                        // A failed load may have replayed usage from the old session.
                        a.tokens = None;
                        a.cost_usd = None;
                    }
                    a.auth_methods.clone()
                };
                *open = Some(Open {
                    sid,
                    can_close: init.agent_capabilities.session_capabilities.close.is_some(),
                    sees_images: init.agent_capabilities.prompt_capabilities.image,
                    options,
                    modes,
                    auth_methods,
                    knows: resumed,
                });
                resumed
            }
        };
        let Some(o) = open.as_mut() else {
            return Err(AcpError::new(-32603, "no session is open"));
        };
        let sid = o.sid.clone();
        if let Some(path) = persist_path.as_ref() {
            let saved = live_session::write_atomic(
                path,
                &live_session::LiveSession {
                    session_id: sid.to_string(),
                    agent: agent_name.clone(),
                    role: live_session_role.clone(),
                },
            );
            if retain_session {
                saved.map_err(|e| AcpError::new(-32603, e.to_string()))?;
            }
        }

        // Identity is lifecycle state: never drop it under stream backpressure.
        let _ = lifecycle
            .send(ProgressEvent::SessionOpened {
                agent: agent_name.clone(),
                session_id: sid.to_string(),
                resumed,
            })
            .await;
        let replay_usage = {
            let a = c_acc.lock().unwrap();
            a.tokens.zip(a.context_size)
        };
        if let Some((used, size)) = replay_usage {
            let _ = lifecycle.send(ProgressEvent::Usage { used, size }).await;
        }

        // Report the running model, and honor model + session options
        // *before* prompting — a value the agent can't set for an
        // offered selector still halts; a missing ThoughtLevel for
        // `effort` is skipped with a notice (Cursor).
        let mut current_options = o.options.clone();
        if let Some(m) = select_config(&current_options, SessionConfigOptionCategory::Model) {
            report_model(&m.current, m.current_context, c_events, c_acc);
        }
        if let Some(after) = set_select(
            conn,
            &sid,
            &current_options,
            SessionConfigOptionCategory::Model,
            &want_model,
            "model",
            &agent_name,
        )
        .await?
        {
            current_options = after;
            remember_options(&mut c_acc.lock().unwrap(), &current_options);
            if let Some(m) = select_config(&current_options, SessionConfigOptionCategory::Model) {
                report_model(&m.current, m.current_context, c_events, c_acc);
            }
        }
        let applied = apply_session_overrides(
            conn,
            &sid,
            current_options,
            &want_effort,
            &want_session_options,
            &agent_name,
            c_events,
        )
        .await?;
        // Overrides Tori set itself are reported as Notices already; a
        // later `config_option_update` echoing them is not a change.
        remember_options(&mut c_acc.lock().unwrap(), &applied);
        o.options = applied;
        Ok::<_, AcpError>((sid, o.sees_images, resumed))
    };
    let (sid, sees_images, resumed) = tokio::select! {
        r = setup => r?,
        reason = cancel_trigger(f_token, deadline) => {
            c_acc.lock().unwrap().cancel = Some(reason);
            return Err(AcpError::new(
                ErrorCode::REQUEST_CANCELLED,
                "the turn was stopped before the prompt was sent",
            ));
        }
    };

    if ahead {
        // Opened for a turn to come: the agent waits with nothing said to it.
        return Ok(StopReason::EndTurn);
    }
    if let Some(o) = open.as_mut() {
        o.knows = true;
    }

    let images = match resumed && continuation_prompt.is_some() {
        true => images.continuation,
        false => images.full,
    };
    let prompt = session_prompt(prompt, continuation_prompt, resumed);
    let (blocks, left_out) = prompt_blocks(prompt, images, sees_images, &agent_name);
    for notice in left_out {
        c_events.emit(ProgressEvent::Notice(notice));
    }
    let request = conn
        .send_request(PromptRequest::new(sid.clone(), blocks))
        .block_task();
    tokio::pin!(request);
    let response = tokio::select! {
        r = &mut request => r?,
        reason = cancel_trigger(f_token, deadline) => {
            // Graceful stop (ADR-0068): mark the cancel in flight first so
            // permission requests from here on are answered `cancelled`.
            c_acc.lock().unwrap().cancel = Some(reason);
            c_events.emit(ProgressEvent::Notice(format!(
                "{}: sent session/cancel; waiting up to {} for the agent to stop",
                match reason {
                    CancelReason::Caller => "cancel requested",
                    CancelReason::Timeout => "turn budget spent",
                },
                format_duration(CANCEL_GRACE)
            )));
            if let Err(e) = conn.send_notification(CancelNotification::new(sid.clone())) {
                c_events.emit(ProgressEvent::Notice(format!("session/cancel failed ({e})")));
            }
            match tokio::time::timeout(CANCEL_GRACE, &mut request).await {
                Ok(r) => r?,
                Err(_) => {
                    return Err(AcpError::new(
                        ErrorCode::REQUEST_CANCELLED,
                        format!(
                            "the agent did not stop within {} of session/cancel",
                            format_duration(CANCEL_GRACE)
                        ),
                    ))
                }
            }
        }
    };
    let stop = stop_reason(response.stop_reason);
    c_events.emit(ProgressEvent::Notice(stop.notice()));
    c_acc.lock().unwrap().stop_reason = Some(stop.clone());
    // ACP: the prompt response does not mean the children stopped
    // (ADR-0077). Closing now would kill their work.
    if !stop.is_error() {
        wait_for_children(conn, &sid, c_acc, c_events, f_token, deadline).await?;
    }
    if let Some(hold) = keep_open.as_ref().filter(|_| stop.is_complete()) {
        hold_open(hold, c_acc, c_events, f_token, deadline).await?;
    }
    Ok(stop)
}

/// Run one turn against an already-resolved adapter recipe, and let the adapter
/// go after it. Tests drive it with a fake agent.
async fn run_acp_turn(
    cmd: AcpAgent,
    req: TurnRequest,
    events: Sender<ProgressEvent>,
) -> Result<TurnSummary> {
    let (summary, _) = run_live_turn(None, cmd, Duration::ZERO, req, events, false, false).await?;
    Ok(summary)
}

/// Run one turn, on the adapter `kept` from an earlier turn when it still takes
/// one, else on a new one started from `cmd`. With `keep`, an adapter whose
/// turn ended well comes back with the summary, for the next turn.
async fn run_live_turn(
    kept: Option<Live>,
    cmd: AcpAgent,
    idle: Duration,
    req: TurnRequest,
    events: Sender<ProgressEvent>,
    keep: bool,
    ahead: bool,
) -> Result<(TurnSummary, Option<Live>)> {
    let retain_session = req.continuation_prompt.is_some();
    let posture = match req.permission {
        PermissionMode::ApproveAll => Posture::ApproveAll,
        PermissionMode::ApproveReads => Posture::ApproveReads,
    };
    let budget = req.timeout.unwrap_or(DEFAULT_TURN_TIMEOUT);
    let deadline = tokio::time::Instant::now() + budget;
    let token = req.cancel.clone().unwrap_or_default();
    // session/new requires an absolute cwd; never fall back to a raw path.
    let cwd = canonical_repo(&req.repo)?;
    let live_session_path = req.live_session_path.clone();
    let agent_name = req.agent.clone();

    let emitter = ProgressEmitter::new(events.clone());
    let acc = Arc::new(Mutex::new(Acc::default()));
    let (done, answered) = tokio::sync::oneshot::channel();
    let job = Job {
        req,
        ctx: Ctx {
            events: emitter.clone(),
            acc: acc.clone(),
            posture,
        },
        lifecycle: events,
        token: token.clone(),
        deadline,
        cwd,
        ahead,
        done,
    };

    // A kept adapter that stopped taking turns hands the turn back untouched;
    // then a new one is started, as if none had been kept.
    let (live, job) = match kept {
        Some(live) => match live.jobs.send(job).await {
            Ok(()) => (live, None),
            Err(tokio::sync::mpsc::error::SendError(job)) => (Live::start(cmd, idle), Some(job)),
        },
        None => (Live::start(cmd, idle), Some(job)),
    };
    if let Some(job) = job {
        // A refusal here means the adapter is gone already; `answered` says so.
        let _ = live.jobs.send(job).await;
    }
    let Live { jobs, conn, stderr } = live;
    let mut jobs = Some(jobs);
    let mut conn = Some(conn);
    let mut answered = answered;

    // The turn's answer. An adapter that is not kept is told there is no next
    // turn, and waited for: it closes its session and winds down by itself.
    let foreground = async {
        if !keep {
            jobs = None;
        }
        let Some(running) = conn.as_mut() else {
            return Err(AcpError::new(-32603, "no connection"));
        };
        let answer = tokio::select! {
            biased;
            answer = &mut answered => Some(answer),
            ended = running.as_mut() => {
                // It ended with this turn, or before it answered.
                conn = None;
                return match (answered.try_recv(), ended) {
                    (Ok(turn), _) => turn,
                    (Err(_), Err(e)) => Err(e),
                    (Err(_), Ok(())) => Err(AcpError::new(
                        -32603,
                        "the agent's connection ended before the turn was answered",
                    )),
                };
            }
        };
        if keep && matches!(answer, Some(Ok(Ok(())))) {
            return Ok(());
        }
        jobs = None;
        let ended = running.as_mut().await;
        conn = None;
        match (answer, ended) {
            (Some(Ok(turn)), _) => turn,
            (_, ended) => ended,
        }
    };

    // Hard stop: once the turn must end, the foreground has CANCEL_GRACE to get
    // the agent's `cancelled`, and the SDK SHUTDOWN_SLACK to wind the process
    // down. After that the connection is dropped, which SIGKILLs the group.
    let hard_stop = async {
        let reason = cancel_trigger(&token, deadline).await;
        tokio::time::sleep(CANCEL_GRACE + SHUTDOWN_SLACK).await;
        reason
    };
    let result = tokio::select! {
        r = foreground => Some(r),
        reason = hard_stop => {
            acc.lock().unwrap().cancel.get_or_insert(reason);
            None
        }
    };
    if result.is_none() {
        conn = None;
    }

    let mut summary = acc.lock().unwrap().summary(agent_name.clone());
    let cancel_reason = acc.lock().unwrap().cancel;
    let failure = match &result {
        // Killed by the hard stop.
        None => Some(cancel_failure(
            cancel_reason.unwrap_or(CancelReason::Timeout),
            budget,
        )),
        Some(Err(e)) => {
            let a = acc.lock().unwrap();
            let kind = classify(e, &a);
            let tail = stderr_tail(&stderr.lock().unwrap());
            Some((
                kind,
                failure_message(kind, e, &agent_name, &a, &tail, budget),
            ))
        }
        // The agent confirmed a cancel (stop reason `cancelled`).
        Some(Ok(()))
            if summary
                .stop_reason
                .as_ref()
                .is_some_and(StopReason::is_error) =>
        {
            Some(cancel_failure(
                cancel_reason.unwrap_or(CancelReason::Caller),
                budget,
            ))
        }
        Some(Ok(())) => None,
    };
    // Kept only after a turn that ended well, in a session that will be continued.
    let kept = match (jobs, conn) {
        (Some(jobs), Some(conn))
            if keep && failure.is_none() && retain_session && summary.session_id.is_some() =>
        {
            Some(Live {
                jobs,
                conn,
                stderr: stderr.clone(),
            })
        }
        // Not kept: with nobody to hand it a turn, the adapter ends by itself.
        _ => None,
    };
    if let Some((kind, error)) = failure {
        let error = crate::sanitize::sanitize(&error);
        summary.is_error = true;
        summary.error_kind = Some(kind);
        emitter.emit(ProgressEvent::Notice(format!("error: {error}")));
        summary.error = Some(error);
        if result.is_none() {
            emitter.emit(ProgressEvent::Notice(match kind {
                TurnErrorKind::Timeout => "reaped agent adapter after turn timeout".into(),
                _ => "reaped agent adapter after cancel".into(),
            }));
        } else if !matches!(kind, TurnErrorKind::Timeout | TurnErrorKind::Cancelled) {
            // Surface the tail of the adapter's stderr — the usual place the real
            // cause hides (auth, a crashed agent process, a bad adapter version).
            let tail = stderr_tail(&stderr.lock().unwrap());
            for line in tail {
                emitter.emit(ProgressEvent::Raw(format!("stderr: {line}")));
            }
        }
    }
    if let Some(path) = live_session_path.as_ref().filter(|_| !retain_session) {
        live_session::clear_if_finished(path, summary.is_error);
    }
    emitter.emit(ProgressEvent::Notice(match kept {
        Some(_) => "agent adapter kept for the next turn".into(),
        None => "agent adapter session closed".into(),
    }));
    // Give the consumer a moment to take what backpressure parked (a terminal
    // tool-call status, the last plan) before dropping it.
    emitter.settle(SETTLE_WAIT).await;
    Ok((summary, kept))
}

/// The failure a stopped turn reports. Timeout keeps the "timed out" wording
/// callers classify on.
fn cancel_failure(reason: CancelReason, budget: Duration) -> (TurnErrorKind, String) {
    match reason {
        CancelReason::Timeout => (
            TurnErrorKind::Timeout,
            format!("agent turn timed out after {}", format_duration(budget)),
        ),
        CancelReason::Caller => (TurnErrorKind::Cancelled, "agent turn cancelled".into()),
    }
}

/// `initialize`, then the checks Tori owes the protocol: record the agent's
/// login methods and refuse a protocol version other than v1.
async fn handshake(
    conn: &ConnectionTo<Agent>,
    acc: &Mutex<Acc>,
) -> Result<InitializeResponse, AcpError> {
    let init = conn.send_request(initialize_request()).block_task().await?;
    let mut a = acc.lock().unwrap();
    a.initialized = true;
    a.auth_methods = auth_methods(&init.auth_methods);
    if let Err(version) = check_protocol_version(init.protocol_version) {
        let message = unsupported_version_message(version.to_string());
        a.failure = Some((TurnErrorKind::UnsupportedProtocolVersion, message.clone()));
        // ACP: a client that does not support the agent's version closes the
        // connection; returning ends the foreground and shuts the adapter down.
        return Err(AcpError::new(-32603, message));
    }
    Ok(init)
}

fn unsupported_version_message(agent_version: String) -> String {
    format!(
        "the agent speaks ACP protocol version {agent_version}; Tori supports version {}",
        ProtocolVersion::V1.as_u16()
    )
}

/// Tori speaks stable ACP v1 only (ADR-0067). `Err` carries the agent's version.
fn check_protocol_version(version: ProtocolVersion) -> Result<(), u16> {
    if version == ProtocolVersion::V1 {
        Ok(())
    } else {
        Err(version.as_u16())
    }
}

/// Map ACP `stopReason` to Tori's agent-neutral [`StopReason`].
fn stop_reason(reason: AcpStopReason) -> StopReason {
    match reason {
        AcpStopReason::EndTurn => StopReason::EndTurn,
        AcpStopReason::MaxTokens => StopReason::MaxTokens,
        AcpStopReason::MaxTurnRequests => StopReason::MaxTurnRequests,
        AcpStopReason::Refusal => StopReason::Refusal,
        AcpStopReason::Cancelled => StopReason::Cancelled,
        // `#[non_exhaustive]`: a reason added by a newer schema.
        other => StopReason::Other(
            serde_json::to_value(other)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| format!("{other:?}")),
        ),
    }
}

/// Map ACP `authMethods` to Tori's agent-neutral, sanitized [`AuthMethodInfo`].
/// A terminal method's env is not carried: doctor and preflight only show how to
/// log in, and Tori never runs the method itself.
fn auth_methods(methods: &[AuthMethod]) -> Vec<AuthMethodInfo> {
    let r = crate::sanitize::sanitize;
    methods
        .iter()
        .map(|m| AuthMethodInfo {
            id: r(&m.id().0),
            name: r(m.name()),
            description: m.description().map(r),
            kind: match m {
                AuthMethod::Agent(_) => AuthMethodKind::Agent,
                AuthMethod::Terminal(t) => AuthMethodKind::Terminal {
                    args: t.args.iter().map(|a| r(a)).collect(),
                },
                _ => AuthMethodKind::Other,
            },
        })
        .collect()
}

/// Close a session at the end of a turn only when nobody will reattach it.
///
/// ACP does not say a closed session can be resumed or loaded again, and yokai
/// reattaches sessions across turns: the live-session handle after an
/// interrupted or failed turn (ADR-0041), and the token-savings lanes, which
/// set `continuation_prompt` (ADR-0050/0051). So a turn closes its session only
/// when all hold: the agent advertises `session/close`, the turn ended with
/// `end_turn` (a partial stop may be continued in the same session), and the
/// caller did not ask to retain it. Failed or cancelled turns keep their
/// session for reattach. Model / option listings always close (ADR-0068).
fn should_close_session(can_close: bool, stop: &StopReason, retain_session: bool) -> bool {
    can_close && stop.is_complete() && !retain_session
}

/// `session/close`, bounded by [`CLOSE_TIMEOUT`]. `-32002` (already gone) is a
/// successful close, as ACP asks; any other failure is a notice, never a failed turn.
async fn close_session(
    conn: &ConnectionTo<Agent>,
    sid: &SessionId,
    events: Option<&ProgressEmitter>,
) {
    let closed = tokio::time::timeout(
        CLOSE_TIMEOUT,
        conn.send_request(CloseSessionRequest::new(sid.clone()))
            .block_task(),
    )
    .await;
    let problem = match closed {
        Ok(Ok(_)) => None,
        Ok(Err(e)) if close_counts_as_success(&e) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some(format!(
            "no answer within {}",
            format_duration(CLOSE_TIMEOUT)
        )),
    };
    if let (Some(problem), Some(events)) = (problem, events) {
        events.emit(ProgressEvent::Notice(format!(
            "session/close failed ({problem}); ignored"
        )));
    }
}

fn close_counts_as_success(e: &AcpError) -> bool {
    e.code == ErrorCode::RESOURCE_NOT_FOUND
}

/// The SDK's own report of an adapter that exited: `Process exited with <status>[: <stderr>]`.
/// Returns the status part.
fn sdk_process_exit(e: &AcpError) -> Option<String> {
    let text = e
        .data
        .as_ref()
        .and_then(|d| d.as_str().map(str::to_string))
        .unwrap_or_else(|| e.message.clone());
    let rest = text.strip_prefix("Process exited with ")?;
    // The status itself reads `exit status: 3` or `signal: 9 (SIGKILL)`; the
    // stderr (if any) follows the next `: `.
    let status: Vec<&str> = rest
        .lines()
        .next()
        .unwrap_or("")
        .splitn(3, ": ")
        .take(2)
        .collect();
    Some(truncate_line(&status.join(": "), 80))
}

/// The SDK itself refuses an `initialize` answer with another protocol version
/// (`required ACP protocol version 1 but peer negotiated 2`, or `unsupported ACP
/// protocol version 7`) before Tori sees it. Returns the agent's version.
fn sdk_version_mismatch(e: &AcpError) -> Option<String> {
    let text = e
        .data
        .as_ref()
        .and_then(|d| d.as_str())
        .unwrap_or(&e.message);
    let rest = text
        .split_once("peer negotiated ")
        .or_else(|| text.split_once("unsupported ACP protocol version "))?
        .1;
    let version: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    (!version.is_empty()).then_some(version)
}

/// Type a failure from the error the connection ended with and what the turn
/// had reached. Order matters: a stop Tori asked for wins, then a failure Tori
/// decided, then the agent's own `auth_required`, then the startup race.
fn classify(e: &AcpError, acc: &Acc) -> TurnErrorKind {
    if let Some(reason) = acc.cancel {
        return match reason {
            CancelReason::Timeout => TurnErrorKind::Timeout,
            CancelReason::Caller => TurnErrorKind::Cancelled,
        };
    }
    if let Some((kind, _)) = &acc.failure {
        return *kind;
    }
    if e.code == ErrorCode::AUTH_REQUIRED {
        return TurnErrorKind::AuthRequired;
    }
    if !acc.initialized && sdk_version_mismatch(e).is_some() {
        return TurnErrorKind::UnsupportedProtocolVersion;
    }
    if !acc.initialized {
        if sdk_process_exit(e).is_some()
            || agent_client_protocol::is_connection_terminated(e)
            || agent_client_protocol::is_incoming_transport_closed(e)
        {
            return TurnErrorKind::ExitedDuringStartup;
        }
        let io = e
            .data
            .as_ref()
            .and_then(|d| d.as_str())
            .filter(|d| e.code == ErrorCode::INTERNAL_ERROR && d.contains("os error"));
        if let Some(io) = io {
            // A broken pipe means the process did start and was already gone
            // when Tori wrote `initialize` (common on Linux, where the write
            // loses the race with the exit report).
            if io.contains("Broken pipe") || io.contains("os error 32") {
                return TurnErrorKind::ExitedDuringStartup;
            }
            // The SDK wraps a failed spawn as an internal error carrying the io error.
            return TurnErrorKind::StartFailed;
        }
    }
    TurnErrorKind::Other
}

/// The (unsanitized) message for a typed failure; callers sanitize it.
fn failure_message(
    kind: TurnErrorKind,
    e: &AcpError,
    agent: &str,
    acc: &Acc,
    tail: &[String],
    budget: Duration,
) -> String {
    match kind {
        TurnErrorKind::Timeout => cancel_failure(CancelReason::Timeout, budget).1,
        TurnErrorKind::Cancelled => cancel_failure(CancelReason::Caller, budget).1,
        TurnErrorKind::UnsupportedProtocolVersion => acc
            .failure
            .as_ref()
            .map(|(_, m)| m.clone())
            .or_else(|| sdk_version_mismatch(e).map(unsupported_version_message))
            .unwrap_or_else(|| e.to_string()),
        TurnErrorKind::AuthRequired => {
            let mut m = format!("`{agent}` needs a login before it can run ({e})");
            if !acc.auth_methods.is_empty() {
                let methods: Vec<String> = acc
                    .auth_methods
                    .iter()
                    .map(|a| format!("{} ({})", a.name, a.id))
                    .collect();
                m.push_str(&format!("; login methods: {}", methods.join(", ")));
            }
            m
        }
        TurnErrorKind::ExitedDuringStartup => {
            let status = sdk_process_exit(e).unwrap_or_else(|| "connection closed".into());
            let last: Vec<&str> = tail
                .iter()
                .rev()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .take(STARTUP_MESSAGE_LINES)
                .collect();
            let mut m = format!("the agent adapter for `{agent}` exited during startup ({status})");
            if !last.is_empty() {
                let last: Vec<&str> = last.into_iter().rev().collect();
                m.push_str(&format!("; stderr: {}", last.join(" | ")));
            }
            m
        }
        TurnErrorKind::StartFailed => {
            format!("could not start the agent adapter for `{agent}` ({e})")
        }
        TurnErrorKind::AgentNotFound | TurnErrorKind::Other => e.to_string(),
    }
}

/// Open a session against `agent` and read its model menu — **no prompt is sent**, so no
/// turn runs and nothing is charged; the session is closed (when the agent supports
/// `session/close`) and the adapter child dropped the moment the config is read. Powers
/// the `yokai setup` model picker. Requires the agent installed and logged in, exactly
/// like a run; it errors otherwise (a [`ToriError`] inside the `anyhow::Error`) so the
/// caller can fall back to a free-text model entry. A short timeout keeps a stuck
/// adapter from hanging the wizard.
const LIST_MODELS_TIMEOUT: Duration = Duration::from_secs(12);

pub async fn list_models(
    resolver: &dyn ResolveAgent,
    agent: &str,
    repo: &Path,
) -> Result<ModelMenu> {
    let cwd = canonical_repo(repo)?;
    let cmd = resolve_agent_command(resolver, agent)?;
    let options = read_session_config(cmd, agent, cwd, "models", LIST_MODELS_TIMEOUT).await?;
    Ok(model_menu(&options))
}

/// Open a session against `agent` and read non-Model session-config options — **no
/// prompt is sent**. Powers the `yokai setup` advanced session-options step (ThoughtLevel,
/// Mode, reasoning/fast, …). Same install/auth requirements and typed errors as
/// [`list_models`].
pub async fn list_session_options(
    resolver: &dyn ResolveAgent,
    agent: &str,
    repo: &Path,
) -> Result<SessionOptionsMenu> {
    let cwd = canonical_repo(repo)?;
    let cmd = resolve_agent_command(resolver, agent)?;
    let options =
        read_session_config(cmd, agent, cwd, "session options", LIST_MODELS_TIMEOUT).await?;
    Ok(session_options_menu(&options))
}

/// `initialize` + `session/new` to read the session's config options, then
/// `session/close` (the session exists only for this read). Same handshake
/// checks and typed errors as a turn.
async fn read_session_config(
    cmd: AcpAgent,
    agent: &str,
    cwd: PathBuf,
    what: &str,
    limit: Duration,
) -> Result<Vec<SessionConfigOption>> {
    let (cmd, stderr) = capture_stderr(cmd);
    let acc = Arc::new(Mutex::new(Acc::default()));
    let c_acc = acc.clone();
    let options = Arc::new(Mutex::new(Vec::new()));
    let o = options.clone();
    let connect =
        no_prompt_client().connect_with(cmd, move |conn: ConnectionTo<Agent>| async move {
            let init = handshake(&conn, &c_acc).await?;
            let session = conn
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            *o.lock().unwrap() = session.config_options.unwrap_or_default();
            if init.agent_capabilities.session_capabilities.close.is_some() {
                close_session(&conn, &session.session_id, None).await;
            }
            Ok::<(), AcpError>(())
        });
    finish_listing(
        tokio::time::timeout(limit, connect).await,
        agent,
        what,
        &acc,
        &stderr,
    )?;
    let options = std::mem::take(&mut *options.lock().unwrap());
    Ok(options)
}

/// A client for handshake-only connections: ignores updates and answers any
/// permission request `cancelled` (nothing is prompted, so nothing may run).
fn no_prompt_client(
) -> agent_client_protocol::v1::Builder<Client, impl agent_client_protocol::HandleDispatchFrom<Agent>>
{
    Client
        .v1()
        .name("yokai")
        .on_receive_notification(
            move |_note: SessionNotification, _cx| async move { Ok::<(), AcpError>(()) },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            move |_req: RequestPermissionRequest,
                  responder: Responder<RequestPermissionResponse>,
                  _cx| async move {
                callback_ok(
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    )),
                    None,
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
}

/// Turn a listing's (or handshake's) outcome into `Ok` or a typed [`ToriError`].
fn finish_listing(
    outcome: Result<Result<(), AcpError>, tokio::time::error::Elapsed>,
    agent: &str,
    what: &str,
    acc: &Mutex<Acc>,
    stderr: &StderrBuf,
) -> Result<()> {
    let a = acc.lock().unwrap();
    let (kind, message, tail) = match outcome {
        Ok(Ok(())) => return Ok(()),
        // Keep "timed out": callers classify on it.
        Err(_) => (
            TurnErrorKind::Timeout,
            format!("listing {what} for `{agent}` timed out"),
            Vec::new(),
        ),
        Ok(Err(e)) => {
            let kind = classify(&e, &a);
            let tail = stderr_tail(&stderr.lock().unwrap());
            let message = format!(
                "listing {what} for `{agent}`: {}",
                failure_message(kind, &e, agent, &a, &tail, LIST_MODELS_TIMEOUT)
            );
            let tail = if matches!(
                kind,
                TurnErrorKind::ExitedDuringStartup
                    | TurnErrorKind::StartFailed
                    | TurnErrorKind::Other
            ) {
                tail
            } else {
                Vec::new()
            };
            (kind, message, tail)
        }
    };
    Err(ToriError {
        kind,
        message: crate::sanitize::sanitize(&message),
        stderr_tail: tail,
        auth_methods: a.auth_methods.clone(),
    }
    .into())
}

/// How long a bare handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn handshake_facts(resolver: &dyn ResolveAgent, agent: &str) -> Result<Handshake> {
    let cmd = resolve_agent_command(resolver, agent)?;
    handshake_with(cmd, agent, HANDSHAKE_TIMEOUT).await
}

async fn handshake_with(cmd: AcpAgent, agent: &str, limit: Duration) -> Result<Handshake> {
    let (cmd, stderr) = capture_stderr(cmd);
    let acc = Arc::new(Mutex::new(Acc::default()));
    let c_acc = acc.clone();
    let facts = Arc::new(Mutex::new(None));
    let f = facts.clone();
    let connect =
        no_prompt_client().connect_with(cmd, move |conn: ConnectionTo<Agent>| async move {
            let init = handshake(&conn, &c_acc).await?;
            let caps = &init.agent_capabilities;
            let r = crate::sanitize::sanitize;
            *f.lock().unwrap() = Some(Handshake {
                protocol_version: init.protocol_version.as_u16(),
                agent_name: init.agent_info.as_ref().map(|i| r(&i.name)),
                agent_version: init.agent_info.as_ref().map(|i| r(&i.version)),
                auth_methods: c_acc.lock().unwrap().auth_methods.clone(),
                can_resume: caps.session_capabilities.resume.is_some(),
                can_load: caps.load_session,
                can_close: caps.session_capabilities.close.is_some(),
            });
            Ok::<(), AcpError>(())
        });
    finish_listing(
        tokio::time::timeout(limit, connect).await,
        agent,
        "the handshake",
        &acc,
        &stderr,
    )?;
    let facts = facts.lock().unwrap().take();
    facts.ok_or_else(|| anyhow!("`{agent}` closed the connection before answering initialize"))
}

/// The `initialize` request Tori sends: stable protocol v1 (ADR-0067), Tori's
/// `clientInfo`, and one client capability, `subagents` (ADR-0077), so an agent
/// reports the child sessions a turn must wait for. `fs/*`, `terminal/*` and
/// elicitation stay unadvertised by decision (ADR-0066); `clientInfo` is
/// identification, not a capability. The
/// `initialize_advertises_only_the_subagents_capability` test guards it.
fn initialize_request() -> InitializeRequest {
    InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(ClientCapabilities::new().subagents(SubagentCapabilities::new()))
        .client_info(
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
                .title("Tori (koi)"),
        )
}

/// The repo as an absolute, canonical path for `session/new`. A repo that cannot
/// be resolved fails the turn rather than handing the agent a relative path.
fn canonical_repo(repo: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(repo).map_err(|e| {
        anyhow!(
            "cannot resolve the repository path `{}` ({e}); the agent was not started",
            repo.display()
        )
    })
}

/// Ask the caller's resolver how to start `agent`, check the launch's shape
/// ([`crate::launch::AgentLaunch::check`]) and build the SDK's process recipe from it (argv, no
/// shell; extra env added on top of the inherited environment). Never downloads
/// or installs: an agent that does not resolve is a [`ToriError`] (usually
/// [`TurnErrorKind::AgentNotFound`], with the caller's install hint).
fn resolve_agent_command(resolver: &dyn ResolveAgent, agent: &str) -> Result<AcpAgent> {
    let launch = resolver.resolve(agent).map_err(|mut e| {
        e.message = crate::sanitize::sanitize(&e.message);
        e
    })?;
    launch.check(agent)?;
    Ok(AcpAgent::new(
        AcpAgentConfig::new(launch.program)
            .args(launch.args)
            .envs(launch.env),
    ))
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// A Select-type session-config option for some category (Model, ThoughtLevel, …),
/// distilled so the connector can report the current value and validate a requested
/// one without knowing any value names — the offered values come from the agent at
/// run time (ADR-0003).
struct SelectConfig {
    config_id: SessionConfigId,
    current: SessionConfigValueId,
    /// Every value id the agent offers for this selector.
    values: Vec<SessionConfigValueId>,
    /// The current value's declared context window, parsed from its metadata. Only
    /// ever populated for a Model selector (other categories carry no window);
    /// `None` when nothing parseable is present (e.g. claude's opaque ids).
    current_context: Option<u64>,
}

impl SelectConfig {
    /// Does the agent offer this value?
    fn has(&self, value: &str) -> bool {
        self.values.iter().any(|v| v.0.as_ref() == value)
    }

    /// The offered values, comma-joined — for the "not offered" error.
    fn available(&self) -> String {
        self.values
            .iter()
            .map(|v| v.0.as_ref())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Pull the Select option of `category` out of a session's config options. Takes a
/// slice by reference so several categories (model, effort) can be read from one
/// list. `None` if the agent offers no selector for that category.
fn select_config(
    options: &[SessionConfigOption],
    category: SessionConfigOptionCategory,
) -> Option<SelectConfig> {
    options.iter().find_map(|opt| {
        if opt.category.as_ref() != Some(&category) {
            return None;
        }
        let SessionConfigKind::Select(select) = &opt.kind else {
            return None;
        };
        let select_options = select_options(select);
        let values = select_options.iter().map(|o| o.value.clone()).collect();
        let current_context = select_options
            .iter()
            .find(|o| o.value.0.as_ref() == select.current_value.0.as_ref())
            .and_then(|o| {
                model_context_window(
                    o.value.0.as_ref(),
                    o.description.as_deref(),
                    o.meta.as_ref(),
                )
            });
        Some(SelectConfig {
            config_id: opt.id.clone(),
            current: select.current_value.clone(),
            values,
            current_context,
        })
    })
}

/// Flatten a select's options (grouped or ungrouped) into one ref list. Returns empty
/// for any future `#[non_exhaustive]` options shape we don't know how to read.
fn select_options(
    select: &agent_client_protocol::v1::schema::SessionConfigSelect,
) -> Vec<&SessionConfigSelectOption> {
    match &select.options {
        SessionConfigSelectOptions::Ungrouped(opts) => opts.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => {
            groups.iter().flat_map(|g| g.options.iter()).collect()
        }
        _ => Vec::new(),
    }
}

/// Parse a context-window size (in tokens) from a model's metadata, trying its id, then
/// its description, then its `_meta`. Prefers an explicit `context=…` pair (cursor), then
/// a bare bracket suffix like `opus[1m]` (claude), then `_meta`. A version digit in the
/// bare id (the `4` in `claude-4`) is never mistaken for a window size.
fn model_context_window(
    id: &str,
    description: Option<&str>,
    meta: Option<&MetaMap>,
) -> Option<u64> {
    window_from_pairs(id)
        .or_else(|| window_from_bracket_suffix(id))
        .or_else(|| description.and_then(window_from_pairs))
        .or_else(|| description.and_then(window_from_bracket_suffix))
        .or_else(|| meta.and_then(window_from_meta))
}

/// Read a `context=…` value from `key=value` pairs embedded in a string — the form
/// cursor bakes into its model id (`claude-sonnet-4-6[thinking=true,context=200k]`).
/// Splits on bracket/comma/space punctuation so unrelated pairs (`thinking=true`) and
/// version digits are ignored. The "strip the window from the model" the picker asks for.
fn window_from_pairs(s: &str) -> Option<u64> {
    s.split(['[', ']', ',', ';', ' ', '(', ')', '{', '}'])
        .filter_map(|kv| kv.split_once('='))
        .find_map(|(k, v)| {
            matches!(
                k.trim().to_ascii_lowercase().as_str(),
                "context" | "context_window" | "contextwindow" | "ctx" | "window"
            )
            .then(|| parse_token_count(v))
            .flatten()
        })
}

/// Claude-style window baked into the id as a bare bracket suffix: `opus[1m]`,
/// `sonnet[200k]`. Only the *last* `[…]` segment is considered, and only when it is a
/// lone token-count (no `=`), so `name[thinking=true]` and bare versioned ids stay None.
fn window_from_bracket_suffix(s: &str) -> Option<u64> {
    let start = s.rfind('[')?;
    let end = s[start + 1..].find(']')? + start + 1;
    let inner = s[start + 1..end].trim();
    if inner.is_empty() || inner.contains('=') {
        return None;
    }
    // A multi-token bracket (`1m,thinking`) is not a bare window suffix.
    if inner.contains(',') || inner.contains(';') || inner.contains(' ') {
        return None;
    }
    parse_token_count(inner)
}

/// Read a context window from an `_meta` map: the first context-ish key whose value is a
/// number (or a token-count string like `"200k"`).
fn window_from_meta(meta: &MetaMap) -> Option<u64> {
    const KEYS: &[&str] = &[
        "context_window",
        "contextWindow",
        "context",
        "window",
        "context_length",
        "contextLength",
        "max_tokens",
        "maxTokens",
    ];
    KEYS.iter().find_map(|k| {
        let v = meta.get(*k)?;
        v.as_u64()
            .filter(|n| *n > 0)
            .or_else(|| v.as_str().and_then(parse_token_count))
    })
}

/// `200k` → 200_000, `1.5M` → 1_500_000, `128000` → 128_000. `None` for anything that
/// isn't a positive number with an optional `k`/`m` suffix.
fn parse_token_count(tok: &str) -> Option<u64> {
    let tok = tok.trim();
    let (body, mult): (&str, f64) = match tok.chars().last() {
        Some('k') | Some('K') => (&tok[..tok.len() - 1], 1_000.0),
        Some('m') | Some('M') => (&tok[..tok.len() - 1], 1_000_000.0),
        _ => (tok, 1.0),
    };
    let n: f64 = body.trim().parse().ok()?;
    (n > 0.0).then_some((n * mult).round() as u64)
}

/// Every model the agent offers, distilled into the agent-agnostic [`ModelMenu`] for the
/// `init` picker — name, opaque id, and (when discoverable) its context window.
fn model_menu(options: &[SessionConfigOption]) -> ModelMenu {
    let Some(sc) = select_config(options, SessionConfigOptionCategory::Model) else {
        return ModelMenu::default();
    };
    let opt = options.iter().find(|o| {
        o.category.as_ref() == Some(&SessionConfigOptionCategory::Model)
            && matches!(o.kind, SessionConfigKind::Select(_))
    });
    let models = opt
        .and_then(|o| match &o.kind {
            SessionConfigKind::Select(select) => Some(select_options(select)),
            _ => None,
        })
        .unwrap_or_default()
        .iter()
        .map(|o| ModelInfo {
            id: o.value.0.to_string(),
            name: o.name.clone(),
            description: o.description.clone(),
            context_window: model_context_window(
                o.value.0.as_ref(),
                o.description.as_deref(),
                o.meta.as_ref(),
            ),
        })
        .collect();
    ModelMenu {
        current: Some(sc.current.0.to_string()),
        models,
    }
}

/// Set the Select option of `category` to `want` (if any), validating against what
/// the agent offers and returning the post-set options. A `want` the agent doesn't
/// offer is a pre-prompt error, so an unhonorable request halts the turn before it
/// is spent (the same discipline as `--model`, ADR-0003). `label` names the knob in
/// the error (`model`, `effort`). `Ok(None)` ⇒ nothing requested, nothing changed.
async fn set_select(
    conn: &ConnectionTo<Agent>,
    sid: &SessionId,
    options: &[SessionConfigOption],
    category: SessionConfigOptionCategory,
    want: &Option<String>,
    label: &str,
    agent_name: &str,
) -> Result<Option<Vec<SessionConfigOption>>, agent_client_protocol::Error> {
    let Some(want) = want else {
        return Ok(None);
    };
    let Some(sc) = select_config(options, category) else {
        return Err(agent_client_protocol::Error::new(
            -32602,
            format!("{label} `{want}` requested, but agent `{agent_name}` exposes no {label} selection over ACP"),
        ));
    };
    if !sc.has(want) {
        return Err(agent_client_protocol::Error::new(
            -32602,
            format!(
                "{label} `{want}` not offered by `{agent_name}`; available: {}",
                sc.available()
            ),
        ));
    }
    let resp = conn
        .send_request(SetSessionConfigOptionRequest::new(
            sid.clone(),
            sc.config_id.clone(),
            SessionConfigValueId::new(want.as_str()),
        ))
        .block_task()
        .await?;
    Ok(Some(resp.config_options))
}

/// Merge `effort` into session overrides and apply every non-Model key. Missing
/// selectors are skipped with a notice (so Cursor `effort:` does not pre-turn
/// halt); a present selector with an unoffered value still errors.
async fn apply_session_overrides(
    conn: &ConnectionTo<Agent>,
    sid: &SessionId,
    mut options: Vec<SessionConfigOption>,
    effort: &Option<String>,
    session_options: &BTreeMap<String, String>,
    agent_name: &str,
    events: &ProgressEmitter,
) -> Result<Vec<SessionConfigOption>, agent_client_protocol::Error> {
    let mut wants = session_options.clone();
    if let Some(e) = effort {
        wants
            .entry("ThoughtLevel".into())
            .or_insert_with(|| e.clone());
    }
    for (key, value) in &wants {
        match find_option(&options, key) {
            None => {
                events.emit(ProgressEvent::Notice(format!(
                    "session option `{key}` skipped — agent `{agent_name}` exposes no matching selector"
                )));
            }
            Some(opt) => match &opt.kind {
                SessionConfigKind::Select(select) => {
                    let values: Vec<_> = select_options(select)
                        .iter()
                        .map(|o| o.value.0.to_string())
                        .collect();
                    if !values.iter().any(|v| v == value) {
                        return Err(agent_client_protocol::Error::new(
                            -32602,
                            format!(
                                "session option `{key}` value `{value}` not offered by `{agent_name}`; available: {}",
                                values.join(", ")
                            ),
                        ));
                    }
                    let resp = conn
                        .send_request(SetSessionConfigOptionRequest::new(
                            sid.clone(),
                            opt.id.clone(),
                            SessionConfigValueId::new(value.as_str()),
                        ))
                        .block_task()
                        .await?;
                    options = resp.config_options;
                    events.emit(ProgressEvent::Notice(format!("{key}: {value}")));
                }
                SessionConfigKind::Boolean(_) => {
                    let b = parse_bool_option(value).ok_or_else(|| {
                        agent_client_protocol::Error::new(
                            -32602,
                            format!("session option `{key}` expects true/false, got `{value}`"),
                        )
                    })?;
                    let resp = conn
                        .send_request(SetSessionConfigOptionRequest::new(
                            sid.clone(),
                            opt.id.clone(),
                            SessionConfigOptionValue::boolean(b),
                        ))
                        .block_task()
                        .await?;
                    options = resp.config_options;
                    events.emit(ProgressEvent::Notice(format!("{key}: {b}")));
                }
                _ => {
                    events.emit(ProgressEvent::Notice(format!(
                        "session option `{key}` skipped — unsupported option kind"
                    )));
                }
            },
        }
    }
    Ok(options)
}

fn parse_bool_option(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Match a configured key against an option's category, id, or name (case-insensitive).
fn find_option<'a>(
    options: &'a [SessionConfigOption],
    key: &str,
) -> Option<&'a SessionConfigOption> {
    let needle = key.trim();
    let needle_l = needle.to_ascii_lowercase();
    // Prefer category match (ThoughtLevel, Mode, …), then id, then display name.
    options
        .iter()
        .find(|o| {
            o.category
                .as_ref()
                .is_some_and(|c| category_key(c).eq_ignore_ascii_case(needle))
        })
        .or_else(|| {
            options
                .iter()
                .find(|o| o.id.0.as_ref().eq_ignore_ascii_case(needle))
        })
        .or_else(|| {
            options.iter().find(|o| {
                o.name.eq_ignore_ascii_case(needle) || o.name.to_ascii_lowercase() == needle_l
            })
        })
}

fn category_key(c: &SessionConfigOptionCategory) -> String {
    match c {
        SessionConfigOptionCategory::Mode => "Mode".into(),
        SessionConfigOptionCategory::Model => "Model".into(),
        SessionConfigOptionCategory::ModelConfig => "ModelConfig".into(),
        SessionConfigOptionCategory::ThoughtLevel => "ThoughtLevel".into(),
        SessionConfigOptionCategory::Other(s) => s.clone(),
        _ => format!("{c:?}"),
    }
}

/// Non-Model session options for the init wizard.
fn session_options_menu(options: &[SessionConfigOption]) -> SessionOptionsMenu {
    let mut out = Vec::new();
    for opt in options {
        if opt.category.as_ref() == Some(&SessionConfigOptionCategory::Model) {
            continue;
        }
        match &opt.kind {
            SessionConfigKind::Select(select) => {
                let values: Vec<String> = select_options(select)
                    .iter()
                    .map(|o| o.value.0.to_string())
                    .collect();
                out.push(SessionOptionInfo {
                    id: opt.id.0.to_string(),
                    name: opt.name.clone(),
                    category: opt.category.as_ref().map(category_key),
                    values,
                    current: select.current_value.0.to_string(),
                    boolean: false,
                });
            }
            SessionConfigKind::Boolean(b) => {
                out.push(SessionOptionInfo {
                    id: opt.id.0.to_string(),
                    name: opt.name.clone(),
                    category: opt.category.as_ref().map(category_key),
                    values: vec!["true".into(), "false".into()],
                    current: if b.current_value { "true" } else { "false" }.into(),
                    boolean: true,
                });
            }
            _ => {}
        }
    }
    SessionOptionsMenu { options: out }
}

/// Emit the running model as a [`ProgressEvent`] and record it for the summary. When the
/// model declares a context window in its metadata (`context`), emit that too as a
/// side-band [`ProgressEvent::ContextWindow`] and seed the summary's `context_size`, so a
/// gauge has a denominator even for an agent that never streams live `usage_update`
/// (cursor). A later `usage_update.size` refines it (claude streams its window live).
fn report_model(
    value: &SessionConfigValueId,
    context: Option<u64>,
    events: &ProgressEmitter,
    acc: &Mutex<Acc>,
) {
    let model = value.0.to_string();
    acc.lock().unwrap().model = Some(model.clone());
    events.emit(ProgressEvent::Model(model));
    if let Some(size) = context {
        events.emit(ProgressEvent::ContextWindow { size });
        acc.lock().unwrap().context_size = Some(size);
    }
}

fn session_prompt(full: String, continuation: Option<String>, resumed: bool) -> String {
    if resumed {
        continuation.unwrap_or(full)
    } else {
        full
    }
}

/// The prompt as ACP content: its text, then the pictures the agent can take.
/// A picture is left out, and said so, when the agent takes none, when it is not
/// an image or is too large, and when there are more than [`crate::PROMPT_IMAGES`]
/// (the latest are kept).
fn prompt_blocks(
    prompt: String,
    images: Vec<crate::PromptImage>,
    sees_images: bool,
    agent: &str,
) -> (Vec<ContentBlock>, Vec<String>) {
    let mut blocks = vec![ContentBlock::Text(TextContent::new(prompt))];
    let mut notices = Vec::new();
    if images.is_empty() {
        return (blocks, notices);
    }
    let said = |n: usize, why: &str| match n {
        1 => format!("1 picture was not sent: {why}"),
        n => format!("{n} pictures were not sent: {why}"),
    };
    if !sees_images {
        notices.push(said(
            images.len(),
            &format!("{agent} does not take pictures"),
        ));
        return (blocks, notices);
    }
    let usable = |i: &crate::PromptImage| {
        let kind = i.mime_type.strip_prefix("image/").unwrap_or("");
        let plain = !kind.is_empty()
            && kind.len() <= 32
            && kind
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        plain && !i.data.is_empty() && i.data.len() <= crate::PROMPT_IMAGE_BYTES
    };
    let total = images.len();
    let mut good: Vec<crate::PromptImage> = images.into_iter().filter(usable).collect();
    if good.len() < total {
        notices.push(said(
            total - good.len(),
            "not an image, or larger than Tori sends",
        ));
    }
    if good.len() > crate::PROMPT_IMAGES {
        let over = good.len() - crate::PROMPT_IMAGES;
        good.drain(..over);
        notices.push(said(
            over,
            &format!("a prompt carries {} at most", crate::PROMPT_IMAGES),
        ));
    }
    blocks.extend(
        good.into_iter()
            .map(|i| ContentBlock::Image(ImageContent::new(i.data.to_string(), i.mime_type))),
    );
    (blocks, notices)
}

/// Open a session, reporting whether reattachment actually succeeded.
async fn open_session(
    conn: &ConnectionTo<Agent>,
    cwd: PathBuf,
    caps: &AgentCapabilities,
    resume_id: Option<&str>,
    skip_stream: &AtomicBool,
    events: &ProgressEmitter,
) -> Result<
    (
        SessionId,
        Vec<SessionConfigOption>,
        bool,
        Vec<(String, String)>,
    ),
    agent_client_protocol::Error,
> {
    let can_resume = caps.session_capabilities.resume.is_some();
    let can_load = caps.load_session;
    let kind = live_session::reattach_kind(resume_id, can_resume, can_load);
    if let Some(id) = resume_id {
        let sid = SessionId::new(id);
        match kind {
            ReattachKind::Resume => {
                match conn
                    .send_request(ResumeSessionRequest::new(sid.clone(), cwd.clone()))
                    .block_task()
                    .await
                {
                    Ok(resp) => {
                        events.emit(ProgressEvent::Notice(format!("resumed ACP session {id}")));
                        return Ok((
                            sid,
                            resp.config_options.unwrap_or_default(),
                            true,
                            mode_names(resp.modes.as_ref()),
                        ));
                    }
                    // A login problem would fail session/new too: report it as is.
                    Err(e) if e.code == ErrorCode::AUTH_REQUIRED => return Err(e),
                    Err(e) => {
                        events.emit(ProgressEvent::Notice(format!(
                            "session/resume failed ({e}); opening a new session"
                        )));
                    }
                }
            }
            ReattachKind::Load => {
                skip_stream.store(true, Ordering::Relaxed);
                let loaded = conn
                    .send_request(LoadSessionRequest::new(sid.clone(), cwd.clone()))
                    .block_task()
                    .await;
                skip_stream.store(false, Ordering::Relaxed);
                match loaded {
                    Ok(resp) => {
                        events.emit(ProgressEvent::Notice(format!("loaded ACP session {id}")));
                        return Ok((
                            sid,
                            resp.config_options.unwrap_or_default(),
                            true,
                            mode_names(resp.modes.as_ref()),
                        ));
                    }
                    Err(e) if e.code == ErrorCode::AUTH_REQUIRED => return Err(e),
                    Err(e) => {
                        events.emit(ProgressEvent::Notice(format!(
                            "session/load failed ({e}); opening a new session"
                        )));
                    }
                }
            }
            ReattachKind::New => {
                events.emit(ProgressEvent::Notice(
                    "agent cannot reattach this session; opening a new session".into(),
                ));
            }
        }
    }
    let session = conn
        .send_request(NewSessionRequest::new(cwd))
        .block_task()
        .await?;
    let modes = mode_names(session.modes.as_ref());
    Ok((
        session.session_id,
        session.config_options.unwrap_or_default(),
        false,
        modes,
    ))
}

/// Mode id → display name pairs from a session's mode state, capped.
fn mode_names(
    modes: Option<&agent_client_protocol::v1::schema::SessionModeState>,
) -> Vec<(String, String)> {
    modes
        .map(|m| {
            m.available_modes
                .iter()
                .take(MODE_NAMES_CAP)
                .map(|mode| (ev::short(&mode.id.0, 128), ev::short(&mode.name, 256)))
                .collect()
        })
        .unwrap_or_default()
}

/// Record the current value of every non-model config option (capped), so a
/// later `config_option_update` reports only what changed.
fn remember_options(acc: &mut Acc, options: &[SessionConfigOption]) {
    for opt in session_options_menu(options).options {
        if acc.option_values.contains_key(&opt.id) || acc.option_values.len() < ev::CONFIG_VALUES {
            acc.option_values.insert(opt.id, opt.current);
        }
    }
}

/// After the prompt response: keep the connection open while a child session
/// is working (ADR-0077). Ends when no child is `running` or `requires_action`
/// and the session has been silent for [`SUBAGENT_QUIET`]. A cancel or the turn
/// budget sends `session/cancel` for the parent, which covers the work it was
/// waiting on, gives the children [`CANCEL_GRACE`] to go idle, and fails the turn.
/// A turn with no child returns at once.
async fn wait_for_children(
    conn: &ConnectionTo<Agent>,
    sid: &SessionId,
    acc: &Mutex<Acc>,
    events: &ProgressEmitter,
    token: &CancelToken,
    deadline: tokio::time::Instant,
) -> Result<(), AcpError> {
    let activity = {
        let a = acc.lock().unwrap();
        if a.children.is_empty() {
            return Ok(());
        }
        a.activity.clone()
    };
    let mut announced = 0;
    loop {
        // Registered before the check, so an update between the two is not missed.
        let changed = activity.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let active = acc.lock().unwrap().active_children();
        if active != announced && active > 0 {
            events.emit(ProgressEvent::Notice(format!(
                "turn ended; waiting for {active} subagent{} still working",
                if active == 1 { "" } else { "s" }
            )));
        }
        announced = active;
        let quiet = async {
            if active == 0 {
                tokio::time::sleep(SUBAGENT_QUIET).await
            } else {
                std::future::pending::<()>().await
            }
        };
        tokio::select! {
            _ = &mut changed => {}
            _ = quiet => return Ok(()),
            reason = cancel_trigger(token, deadline) => {
                acc.lock().unwrap().cancel = Some(reason);
                events.emit(ProgressEvent::Notice(format!(
                    "{}: sent session/cancel; waiting up to {} for the subagents to stop",
                    match reason {
                        CancelReason::Caller => "cancel requested",
                        CancelReason::Timeout => "turn budget spent",
                    },
                    format_duration(CANCEL_GRACE)
                )));
                if let Err(e) = conn.send_notification(CancelNotification::new(sid.clone())) {
                    events.emit(ProgressEvent::Notice(format!("session/cancel failed ({e})")));
                }
                let stopped = async {
                    loop {
                        let changed = activity.notified();
                        tokio::pin!(changed);
                        changed.as_mut().enable();
                        if acc.lock().unwrap().active_children() == 0 {
                            return;
                        }
                        changed.await;
                    }
                };
                let _ = tokio::time::timeout(CANCEL_GRACE, stopped).await;
                return Err(AcpError::new(
                    ErrorCode::REQUEST_CANCELLED,
                    "the turn was stopped while subagents were still working",
                ));
            }
        }
    }
}

/// The caller asked to keep the adapter alive after the prompt (ADR-0078): wait
/// for its release. Updates the agent still sends are handled as during the
/// turn. A cancel or the turn budget fails the turn; nothing is in flight on
/// the agent's side that `session/cancel` would stop, so none is sent.
async fn hold_open(
    hold: &crate::KeepOpen,
    acc: &Mutex<Acc>,
    events: &ProgressEmitter,
    token: &CancelToken,
    deadline: tokio::time::Instant,
) -> Result<(), AcpError> {
    if hold.is_released() {
        return Ok(());
    }
    events.emit(ProgressEvent::Notice(
        "turn ended; keeping the agent open until the caller releases it".into(),
    ));
    hold.mark_started();
    tokio::select! {
        _ = hold.released() => Ok(()),
        reason = cancel_trigger(token, deadline) => {
            acc.lock().unwrap().cancel = Some(reason);
            Err(AcpError::new(
                ErrorCode::REQUEST_CANCELLED,
                "the turn was stopped while the agent was kept open",
            ))
        }
    }
}

/// Route one `session/update` by the session it belongs to. The turn's own
/// session goes to [`handle_update`]; a child session (ADR-0077) only
/// contributes its tool calls, so the developer still sees what was done.
fn handle_notification(
    note: SessionNotification,
    events: &ProgressEmitter,
    acc: &Mutex<Acc>,
    skip_stream: bool,
) {
    let SessionNotification {
        session_id, update, ..
    } = note;
    let (is_child, activity) = {
        let a = acc.lock().unwrap();
        let own = a.session_id.as_deref();
        // Before the session opens (a load replay) everything is the turn's own.
        let is_child = own.is_some_and(|own| own != &*session_id.0);
        (is_child, a.activity.clone())
    };
    if is_child {
        handle_child_update(&session_id, update, events, acc, skip_stream);
    } else if let SessionUpdate::SubagentUpdate(u) = update {
        subagent_updated(u, events, acc, skip_stream);
    } else {
        handle_update(update, events, acc, skip_stream);
    }
    activity.notify_waiters();
}

/// An update on a child session. Tool calls are relayed with the child's id in
/// front of the call id (ids are unique per session only). A nested
/// `subagent_update` registers a grandchild. Everything else stays out: a
/// child's text would garble the parent's stream, and its usage is already in
/// the parent's totals (a client must not add it again).
fn handle_child_update(
    child: &SessionId,
    update: SessionUpdate,
    events: &ProgressEmitter,
    acc: &Mutex<Acc>,
    skip_stream: bool,
) {
    if let SessionUpdate::SubagentUpdate(u) = update {
        return subagent_updated(u, events, acc, skip_stream);
    }
    if skip_stream || !acc.lock().unwrap().children.contains_key(&*child.0) {
        // A replay, or a session nobody announced: not relayed.
        return;
    }
    let mut call = match update {
        SessionUpdate::ToolCall(tc) => tool_call_started(tc),
        SessionUpdate::ToolCallUpdate(u) => tool_call_updated(u),
        _ => return,
    };
    call.id = format!("{}/{}", child.0, call.id);
    events.emit(ProgressEvent::ToolCall(call));
}

/// `subagent_update`: register or patch a child session and report a change of
/// its label or state as a notice. Patch semantics per ACP: an omitted field is
/// unchanged, `null` clears it, a value replaces it.
fn subagent_updated(u: SubagentUpdate, events: &ProgressEmitter, acc: &Mutex<Acc>, replay: bool) {
    use agent_client_protocol::schema::MaybeUndefined;
    let id = u.session_id.0.to_string();
    let (before, after) = {
        let mut a = acc.lock().unwrap();
        if !a.children.contains_key(&id) && a.children.len() >= SUBAGENTS_CAP {
            return;
        }
        let child = a.children.entry(id.clone()).or_default();
        let before = child.clone();
        match u.title {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Null => child.title = None,
            MaybeUndefined::Value(t) => child.title = Some(ev::short(&t, ev::SESSION_TITLE_BYTES)),
        }
        match u.state {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Null => child.work = ChildWork::Unreported,
            MaybeUndefined::Value(state) => child.work = child_work(state),
        }
        if replay {
            // History, not live work: never waited for.
            child.work = ChildWork::Unreported;
        }
        (before, child.clone())
    };
    if replay || before == after {
        return;
    }
    let name = after
        .title
        .clone()
        .unwrap_or_else(|| ev::short(&id, ev::SESSION_TITLE_BYTES));
    events.emit(ProgressEvent::Notice(format!(
        "subagent {name}: {}",
        after.work.label()
    )));
}

fn child_work(state: StateUpdate) -> ChildWork {
    match state {
        StateUpdate::Running(_) => ChildWork::Running,
        StateUpdate::RequiresAction(_) => ChildWork::RequiresAction,
        StateUpdate::Idle(idle) => ChildWork::Idle(idle.stop_reason.map(|r| match r {
            IdleStopReason::EndTurn => "end_turn".to_string(),
            IdleStopReason::MaxTokens => "max_tokens".to_string(),
            IdleStopReason::MaxTurnRequests => "max_turn_requests".to_string(),
            IdleStopReason::Refusal => "refusal".to_string(),
            IdleStopReason::Cancelled => "cancelled".to_string(),
            IdleStopReason::Error(e) => match e.error {
                Some(err) => ev::short(&format!("error: {}", err.message), ev::SESSION_TITLE_BYTES),
                None => "error".to_string(),
            },
            IdleStopReason::Other(o) => ev::short(&o.stop_reason, 64),
            _ => "other".to_string(),
        })),
        StateUpdate::Unknown(_) => ChildWork::Unknown("unknown".into()),
        StateUpdate::Other(o) => ChildWork::Unknown(ev::short(&o.state, 64)),
        _ => ChildWork::Unknown("other".into()),
    }
}

/// Map one ACP `session/update` to a [`ProgressEvent`] (and fold usage totals
/// into `acc`) — the normalized surface the UI and ledger consume.
fn handle_update(
    update: SessionUpdate,
    events: &ProgressEmitter,
    acc: &Mutex<Acc>,
    skip_stream: bool,
) {
    if skip_stream {
        // session/load replays history as session/update — keep it out of the
        // cockpit stream (ADR-0041). Usage still folds into the summary.
        if let SessionUpdate::UsageUpdate(u) = update {
            let mut a = acc.lock().unwrap();
            a.tokens = Some(u.used);
            a.context_size = Some(u.size);
            if let Some(cost) = &u.cost {
                a.cost_usd = Some(cost.amount);
            }
        }
        return;
    }
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => emit_chunk(chunk.content, false, events),
        // Mirror AgentMessageChunk: forward raw streaming text so the consumer
        // coalesces it into flowing lines, rather than trimming each tiny delta
        // into its own one-word line. The `Thought` kind carries the "this is
        // reasoning" signal — no marker baked into the text.
        SessionUpdate::AgentThoughtChunk(chunk) => emit_chunk(chunk.content, true, events),
        SessionUpdate::ToolCall(tc) => events.emit(ProgressEvent::ToolCall(tool_call_started(tc))),
        SessionUpdate::ToolCallUpdate(u) => {
            events.emit(ProgressEvent::ToolCall(tool_call_updated(u)))
        }
        SessionUpdate::Plan(p) => events.emit(ProgressEvent::Plan(plan_snapshot(p))),
        SessionUpdate::SessionInfoUpdate(info) => {
            let patch = |f: &agent_client_protocol::schema::MaybeUndefined<String>| {
                if f.is_undefined() {
                    None
                } else {
                    Some(f.value().cloned())
                }
            };
            let info = ev::SessionInfo {
                title: patch(&info.title),
                updated_at: patch(&info.updated_at),
            };
            if let Some(title) = &info.title {
                // Kept for the turn summary (yokai's session log): sanitized and
                // bounded exactly as the emitted event will be.
                acc.lock().unwrap().session_title = title
                    .as_deref()
                    .map(|t| ev::short(t, ev::SESSION_TITLE_BYTES));
            }
            if info.title.is_some() || info.updated_at.is_some() {
                events.emit(ProgressEvent::SessionInfo(info));
            }
        }
        SessionUpdate::AvailableCommandsUpdate(cmds) => {
            let total = cmds.available_commands.len();
            let commands = cmds
                .available_commands
                .into_iter()
                .take(ev::COMMANDS)
                .map(|c| ev::CommandInfo {
                    name: c.name,
                    description: c.description,
                    hint: match c.input {
                        Some(
                            agent_client_protocol::v1::schema::AvailableCommandInput::Unstructured(
                                i,
                            ),
                        ) => Some(i.hint),
                        _ => None,
                    },
                })
                .collect();
            events.emit(ProgressEvent::AvailableCommands(ev::CommandList {
                commands,
                truncated: total > ev::COMMANDS,
            }));
        }
        SessionUpdate::CurrentModeUpdate(m) => {
            let id = m.current_mode_id.0.to_string();
            let name = acc
                .lock()
                .unwrap()
                .mode_names
                .iter()
                .find(|(mode, _)| *mode == id)
                .map(|(_, name)| name.clone());
            events.emit(ProgressEvent::Mode { id, name });
        }
        SessionUpdate::ConfigOptionUpdate(update) => {
            config_changed(&update.config_options, events, acc);
        }
        SessionUpdate::UsageUpdate(u) => {
            // Two consumers, one notification. Fold the totals into the summary for
            // the ledger (`used` is the context total; the last update carries the
            // run total), and forward the live occupancy as a side-band event so the
            // UI can drive a context-window gauge while the turn is still running.
            {
                let mut a = acc.lock().unwrap();
                a.tokens = Some(u.used);
                // Live window size overrides any declared one seeded at session open.
                a.context_size = Some(u.size);
                if let Some(cost) = &u.cost {
                    a.cost_usd = Some(cost.amount);
                }
            }
            events.emit(ProgressEvent::Usage {
                used: u.used,
                size: u.size,
            });
        }
        // Only sent during session/load replay, which is suppressed above
        // (`skip_stream`); outside a replay it would echo Tori's own prompt.
        SessionUpdate::UserMessageChunk(_) => {}
        // Capability-gated updates Tori does not advertise (`plan`,
        // `session.notices`, `session.compaction`): an agent MUST NOT send
        // them; if one does anyway they are ignored (ADR-0069). `subagent_update`
        // is handled in `handle_notification` (ADR-0077); session-directed
        // messages are transcript views Tori does not relay.
        SessionUpdate::PlanUpdate(_)
        | SessionUpdate::PlanRemoved(_)
        | SessionUpdate::Notice(_)
        | SessionUpdate::CompactionUpdate(_)
        | SessionUpdate::CompactionSummaryChunk(_)
        | SessionUpdate::SubagentUpdate(_)
        | SessionUpdate::SessionMessage(_)
        | SessionUpdate::SessionMessageChunk(_) => {}
        // Future #[non_exhaustive] variants: protocol noise until mapped.
        _ => {}
    }
}

/// A message or thought chunk: text streams on; any other block becomes a
/// [`ProgressEvent::NonTextContent`] (metadata only) so nothing vanishes silently.
fn emit_chunk(content: ContentBlock, thought: bool, events: &ProgressEmitter) {
    match content {
        ContentBlock::Text(t) => {
            if !t.text.is_empty() {
                events.emit(if thought {
                    ProgressEvent::Thought(t.text)
                } else {
                    ProgressEvent::AgentText(t.text)
                });
            }
        }
        other => {
            if let Some(block) = non_text_block(other) {
                events.emit(ProgressEvent::NonTextContent { thought, block });
            }
        }
    }
}

/// Metadata of a non-text content block; binary data is never copied. `None`
/// for text (handled as a stream) and future block kinds.
fn non_text_block(content: ContentBlock) -> Option<ev::NonTextBlock> {
    use agent_client_protocol::v1::schema::EmbeddedResourceResource as Res;
    let block = |kind, mime_type, uri, name, text| ev::NonTextBlock {
        kind,
        mime_type,
        uri,
        name,
        text,
        truncated: false,
    };
    Some(match content {
        ContentBlock::Image(i) => block(ev::BlockKind::Image, Some(i.mime_type), i.uri, None, None),
        ContentBlock::Audio(a) => block(ev::BlockKind::Audio, Some(a.mime_type), None, None, None),
        ContentBlock::ResourceLink(l) => block(
            ev::BlockKind::ResourceLink,
            l.mime_type,
            Some(l.uri),
            Some(l.name),
            None,
        ),
        ContentBlock::Resource(r) => match r.resource {
            Res::TextResourceContents(t) => block(
                ev::BlockKind::Resource,
                t.mime_type,
                Some(t.uri),
                None,
                Some(t.text),
            ),
            Res::BlobResourceContents(b) => block(
                ev::BlockKind::Resource,
                b.mime_type,
                Some(b.uri),
                None,
                None,
            ),
            _ => block(ev::BlockKind::Resource, None, None, None, None),
        },
        _ => return None,
    })
}

fn tool_kind(kind: ToolKind) -> ev::ToolKind {
    match kind {
        ToolKind::Read => ev::ToolKind::Read,
        ToolKind::Edit => ev::ToolKind::Edit,
        ToolKind::Delete => ev::ToolKind::Delete,
        ToolKind::Move => ev::ToolKind::Move,
        ToolKind::Search => ev::ToolKind::Search,
        ToolKind::Execute => ev::ToolKind::Execute,
        ToolKind::Think => ev::ToolKind::Think,
        ToolKind::Fetch => ev::ToolKind::Fetch,
        ToolKind::SwitchMode => ev::ToolKind::SwitchMode,
        // Other + any future #[non_exhaustive] kinds.
        _ => ev::ToolKind::Other,
    }
}

fn tool_status(status: ToolCallStatus) -> ev::ToolStatus {
    match status {
        ToolCallStatus::InProgress => ev::ToolStatus::InProgress,
        ToolCallStatus::Completed => ev::ToolStatus::Completed,
        ToolCallStatus::Failed => ev::ToolStatus::Failed,
        // Pending + any future #[non_exhaustive] status: not running yet.
        _ => ev::ToolStatus::Pending,
    }
}

fn tool_locations(locations: Vec<ToolCallLocation>) -> Vec<ev::ToolLocation> {
    locations
        .into_iter()
        .take(ev::TOOL_LOCATIONS)
        .map(|l| ev::ToolLocation {
            path: l.path.display().to_string(),
            line: l.line,
        })
        .collect()
}

/// Map a tool call's content list (the whole list: an update replaces it).
/// `terminal` content cannot occur (Tori advertises no terminal) and `session`
/// references need `subagents`: both are skipped. Items past
/// [`ev::TOOL_CONTENT_ITEMS`] are only counted; the emitter applies the byte caps.
fn tool_content(items: Vec<ToolCallContent>) -> Vec<ev::ToolContent> {
    let total = items.len();
    let mut out: Vec<ev::ToolContent> = items
        .into_iter()
        .take(ev::TOOL_CONTENT_ITEMS)
        .filter_map(|c| match c {
            ToolCallContent::Content(c) => match c.content {
                ContentBlock::Text(t) => Some(ev::ToolContent::Text {
                    text: t.text,
                    truncated: false,
                }),
                other => non_text_block(other).map(ev::ToolContent::Block),
            },
            ToolCallContent::Diff(d) => Some(ev::ToolContent::Diff(ev::DiffPreview::new(
                d.path.display().to_string(),
                d.old_text,
                d.new_text,
            ))),
            // Terminal, Session, future kinds: not shown.
            _ => None,
        })
        .collect();
    if total > ev::TOOL_CONTENT_ITEMS {
        out.push(ev::ToolContent::Omitted {
            count: total - ev::TOOL_CONTENT_ITEMS,
        });
    }
    out
}

/// The agent's `tool_call`: the full state of a call (start, or re-announcement).
fn tool_call_started(tc: ToolCall) -> ev::ToolCallEvent {
    ev::ToolCallEvent {
        id: tc.tool_call_id.0.to_string(),
        started: true,
        title: Some(tc.title),
        kind: Some(tool_kind(tc.kind)),
        status: Some(tool_status(tc.status)),
        locations: Some(tool_locations(tc.locations)),
        content: Some(tool_content(tc.content)),
    }
}

/// The agent's `tool_call_update`: every field but the id is optional; a
/// present `content` / `locations` replaces the whole list.
fn tool_call_updated(u: ToolCallUpdate) -> ev::ToolCallEvent {
    let f = u.fields;
    ev::ToolCallEvent {
        id: u.tool_call_id.0.to_string(),
        started: false,
        title: f.title,
        kind: f.kind.map(tool_kind),
        status: f.status.map(tool_status),
        locations: f.locations.map(tool_locations),
        content: f.content.map(tool_content),
    }
}

fn plan_snapshot(plan: agent_client_protocol::v1::schema::Plan) -> ev::PlanSnapshot {
    use agent_client_protocol::v1::schema::{PlanEntryPriority, PlanEntryStatus};
    let total = plan.entries.len();
    ev::PlanSnapshot {
        entries: plan
            .entries
            .into_iter()
            .take(ev::PLAN_ENTRIES)
            .map(|e| ev::PlanEntry {
                content: e.content,
                priority: match e.priority {
                    PlanEntryPriority::High => ev::PlanPriority::High,
                    PlanEntryPriority::Low => ev::PlanPriority::Low,
                    _ => ev::PlanPriority::Medium,
                },
                status: match e.status {
                    PlanEntryStatus::InProgress => ev::PlanStatus::InProgress,
                    PlanEntryStatus::Completed => ev::PlanStatus::Completed,
                    _ => ev::PlanStatus::Pending,
                },
            })
            .collect(),
        truncated: total > ev::PLAN_ENTRIES,
    }
}

/// `config_option_update` carries every option. A changed model goes through
/// [`report_model`] (the existing [`ProgressEvent::Model`], never twice for the
/// same value); other options are reported only when their value changed.
fn config_changed(options: &[SessionConfigOption], events: &ProgressEmitter, acc: &Mutex<Acc>) {
    if let Some(m) = select_config(options, SessionConfigOptionCategory::Model) {
        let known = acc.lock().unwrap().model.clone();
        if known.as_deref() != Some(m.current.0.as_ref()) {
            report_model(&m.current, m.current_context, events, acc);
        }
    }
    let mut changed = Vec::new();
    {
        let mut a = acc.lock().unwrap();
        for opt in session_options_menu(options).options {
            if a.option_values.get(&opt.id) == Some(&opt.current) {
                continue;
            }
            if a.option_values.contains_key(&opt.id) || a.option_values.len() < ev::CONFIG_VALUES {
                a.option_values.insert(opt.id.clone(), opt.current.clone());
            }
            if changed.len() < ev::CONFIG_VALUES {
                changed.push(ev::ConfigValue {
                    id: opt.id,
                    name: opt.name,
                    category: opt.category,
                    value: opt.current,
                });
            }
        }
    }
    if !changed.is_empty() {
        events.emit(ProgressEvent::ConfigChanged(changed));
    }
}

/// Client callbacks must return `Ok(())`. Returning `Err` shuts the connection
/// down. Protocol failures stay on the wire (`respond`) or as a Notice.
fn callback_ok(
    respond: Result<(), agent_client_protocol::Error>,
    events: Option<&ProgressEmitter>,
) -> Result<(), agent_client_protocol::Error> {
    if let Err(e) = respond {
        if let Some(events) = events {
            events.emit(ProgressEvent::Notice(format!("ACP reply failed ({e})")));
        }
    }
    Ok(())
}

/// Decide a permission outcome from the run's posture. Factored out so a future
/// Rust-native policy evaluator can replace this without touching the trait.
fn decide(req: &RequestPermissionRequest, posture: Posture) -> RequestPermissionOutcome {
    let allow = match posture {
        Posture::ApproveAll => true,
        // Read-only roles (judge, diagnose, preparation): approve non-mutating
        // tools, deny the rest — there is no one to prompt.
        Posture::ApproveReads => matches!(
            req.tool_call.fields.kind.unwrap_or(ToolKind::Other),
            ToolKind::Read | ToolKind::Fetch | ToolKind::Search
        ),
    };
    match pick(&req.options, allow) {
        Some(id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id)),
        None => RequestPermissionOutcome::Cancelled,
    }
}

/// Pick an allow/reject option, preferring the one-shot variant over "always"
/// so an unattended run never persists a standing grant.
fn pick(options: &[PermissionOption], allow: bool) -> Option<PermissionOptionId> {
    let (once, always) = if allow {
        (
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        )
    } else {
        (
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        )
    };
    options
        .iter()
        .find(|o| o.kind == once)
        .or_else(|| options.iter().find(|o| o.kind == always))
        .map(|o| o.option_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress_channel;

    #[test]
    fn callback_ok_swallows_respond_error() {
        let err = agent_client_protocol::Error::new(-32603, "reply failed");
        assert!(callback_ok(Err(err), None).is_ok());
    }

    #[test]
    fn callback_ok_emits_notice_on_respond_error() {
        let (tx, mut rx) = progress_channel();
        let emitter = ProgressEmitter::new(tx);
        let err = agent_client_protocol::Error::new(-32603, "reply failed");
        assert!(callback_ok(Err(err), Some(&emitter)).is_ok());
        emitter.flush();
        drop(emitter);
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        assert!(
            evs.iter()
                .any(|e| matches!(e, ProgressEvent::Notice(n) if n.contains("ACP reply failed"))),
            "{evs:?}"
        );
    }

    /// Run one update through the mapper and collect what it produced.
    fn drain(update: SessionUpdate) -> (Acc, Vec<ProgressEvent>) {
        drain_with(update, false)
    }

    fn drain_with(update: SessionUpdate, skip_stream: bool) -> (Acc, Vec<ProgressEvent>) {
        let (tx, mut rx) = progress_channel();
        let emitter = ProgressEmitter::new(tx);
        let acc = Mutex::new(Acc::default());
        handle_update(update, &emitter, &acc, skip_stream);
        emitter.flush();
        drop(emitter);
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        (acc.into_inner().unwrap(), evs)
    }

    // Representative ACP v1 `session/update` payloads, parsed through the real
    // schema types (so this also pins the wire shape). Replace with lines
    // captured from a real claude/cursor run during ADR-0002 validation.
    fn upd(json: &str) -> SessionUpdate {
        serde_json::from_str(json).expect("valid ACP session update")
    }

    /// Security sensor (ADR-0066/0067): what Tori sends in `initialize` is stable
    /// protocol v1 with no client capability. `fs/*`, `terminal/*` and elicitation
    /// stay off by decision. If a later change advertises a capability on
    /// purpose (e.g. `session.notices`), add its JSON key to `DELIBERATE` with the
    /// ADR that decided it, and update the invariants in `crates/tori/SECURITY.md`.
    #[test]
    fn initialize_advertises_only_the_subagents_capability() {
        // `subagents`: ADR-0077, so a turn waits for child sessions.
        const DELIBERATE: &[&str] = &["subagents"];
        let json = serde_json::to_value(initialize_request()).unwrap();
        assert_eq!(
            json["protocolVersion"], 1,
            "Tori speaks stable ACP v1: {json}"
        );
        // clientInfo identifies Tori (ADR-0068); it is not a capability.
        assert_eq!(json["clientInfo"]["name"], "tori", "{json}");
        assert_eq!(
            json["clientInfo"]["version"],
            env!("CARGO_PKG_VERSION"),
            "{json}"
        );
        let caps = &json["clientCapabilities"];
        assert!(
            caps["subagents"].is_object(),
            "subagents not advertised: {caps}"
        );
        let off = |v: &serde_json::Value| v.is_null() || v == &serde_json::Value::Bool(false);
        assert!(
            off(&caps["fs"]["readTextFile"]),
            "fs/read_text_file advertised: {caps}"
        );
        assert!(
            off(&caps["fs"]["writeTextFile"]),
            "fs/write_text_file advertised: {caps}"
        );
        assert!(off(&caps["terminal"]), "terminal/* advertised: {caps}");
        assert!(
            caps["elicitation"].is_null(),
            "elicitation advertised: {caps}"
        );

        // Nothing else switched on either: every leaf is false, null or empty.
        fn on_leaves(path: &str, v: &serde_json::Value, out: &mut Vec<String>) {
            match v {
                serde_json::Value::Bool(true) => out.push(path.to_string()),
                serde_json::Value::Object(m) if path.is_empty() || !m.is_empty() => {
                    for (k, child) in m {
                        let p = if path.is_empty() {
                            k.clone()
                        } else {
                            format!("{path}.{k}")
                        };
                        on_leaves(&p, child, out);
                    }
                }
                serde_json::Value::Object(_) => out.push(path.to_string()),
                serde_json::Value::Null | serde_json::Value::Bool(false) => {}
                other => out.push(format!("{path}={other}")),
            }
        }
        let mut on = Vec::new();
        on_leaves("", caps, &mut on);
        on.retain(|p| {
            !DELIBERATE
                .iter()
                .any(|d| p == d || p.starts_with(&format!("{d}.")))
        });
        assert!(
            on.is_empty(),
            "initialize advertises client capabilities {on:?}; Tori offers none by decision \
             (ADR-0066). See crates/tori/SECURITY.md before changing this: {caps}"
        );
    }

    #[test]
    fn maps_agent_text() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"READY"}}"#,
        ));
        assert!(evs
            .iter()
            .any(|e| matches!(e, ProgressEvent::AgentText(t) if t == "READY")));
    }

    #[test]
    fn skip_stream_drops_replay_text_but_keeps_usage() {
        let (_a, evs) = drain_with(
            upd(
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replay"}}"#,
            ),
            true,
        );
        assert!(
            evs.iter()
                .all(|e| !matches!(e, ProgressEvent::AgentText(_))),
            "session/load replay must stay out of the cockpit: {evs:?}"
        );
        let (a, evs) = drain_with(
            upd(r#"{"sessionUpdate":"usage_update","used":9,"size":100}"#),
            true,
        );
        assert_eq!(a.tokens, Some(9));
        assert_eq!(a.context_size, Some(100));
        assert!(
            evs.iter()
                .all(|e| !matches!(e, ProgressEvent::Usage { .. })),
            "replay usage folds into the summary only: {evs:?}"
        );
    }

    /// The one tool-call event a single update produced.
    fn tool_event(evs: &[ProgressEvent]) -> &ev::ToolCallEvent {
        let calls: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                ProgressEvent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1, "{evs:?}");
        calls[0]
    }

    #[test]
    fn maps_tool_call_and_edit() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call","toolCallId":"t1","title":"Read foo.rs","kind":"read"}"#,
        ));
        let tc = tool_event(&evs);
        assert_eq!(tc.id, "t1");
        assert!(tc.started);
        assert_eq!(tc.title.as_deref(), Some("Read foo.rs"));
        assert_eq!(tc.kind, Some(ev::ToolKind::Read));
        // ACP default status for a new tool call.
        assert_eq!(tc.status, Some(ev::ToolStatus::Pending));
        assert_eq!(tc.locations.as_deref(), Some(&[][..]));
        assert_eq!(tc.content.as_deref(), Some(&[][..]));

        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call","toolCallId":"t2","title":"Edit bar.rs","kind":"edit","status":"in_progress","locations":[{"path":"bar.rs","line":7}]}"#,
        ));
        let tc = tool_event(&evs);
        assert_eq!(tc.kind, Some(ev::ToolKind::Edit));
        assert_eq!(tc.status, Some(ev::ToolStatus::InProgress));
        assert_eq!(
            tc.locations.as_deref(),
            Some(
                &[ev::ToolLocation {
                    path: "bar.rs".into(),
                    line: Some(7)
                }][..]
            )
        );
    }

    #[test]
    fn maps_failed_tool_update() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"t3","status":"failed","title":"Edit x"}"#,
        ));
        let tc = tool_event(&evs);
        assert!(!tc.started);
        assert_eq!(tc.status, Some(ev::ToolStatus::Failed));
        assert_eq!(tc.title.as_deref(), Some("Edit x"));
    }

    #[test]
    fn tool_update_with_only_an_id_and_a_status_leaves_the_rest_unchanged() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_001","status":"completed"}"#,
        ));
        let tc = tool_event(&evs);
        assert_eq!(
            tc,
            &ev::ToolCallEvent {
                id: "call_001".into(),
                started: false,
                title: None,
                kind: None,
                status: Some(ev::ToolStatus::Completed),
                locations: None,
                content: None,
            }
        );
    }

    #[test]
    fn tool_update_content_replaces_the_whole_list() {
        // The spec's example: a completed update carrying text content.
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_001","status":"completed","content":[{"type":"content","content":{"type":"text","text":"Analysis complete: Found 3 issues"}}]}"#,
        ));
        let tc = tool_event(&evs);
        assert_eq!(
            tc.content,
            Some(vec![ev::ToolContent::Text {
                text: "Analysis complete: Found 3 issues".into(),
                truncated: false
            }])
        );
        // An explicit empty list clears the content (Some(empty), not None).
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_001","content":[],"locations":[]}"#,
        ));
        let tc = tool_event(&evs);
        assert_eq!(tc.content, Some(vec![]));
        assert_eq!(tc.locations, Some(vec![]));
        assert_eq!(tc.status, None);
    }

    #[test]
    fn tool_diff_content_and_locations_are_carried() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_002","status":"completed","locations":[{"path":"/home/user/project/src/config.json"}],"content":[{"type":"diff","path":"/home/user/project/src/config.json","oldText":"{\n  \"debug\": false\n}","newText":"{\n  \"debug\": true\n}"}]}"#,
        ));
        let tc = tool_event(&evs);
        let d = tc.first_diff().expect("diff");
        assert_eq!(d.path, "/home/user/project/src/config.json");
        assert_eq!(d.old_text.as_deref(), Some("{\n  \"debug\": false\n}"));
        assert_eq!(d.new_text, "{\n  \"debug\": true\n}");
        assert_eq!((d.old_lines, d.new_lines), (3, 3));
        assert!(!d.truncated);
        // A new file has no old text.
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call","toolCallId":"c3","title":"Write","kind":"edit","content":[{"type":"diff","path":"new.rs","newText":"fn main() {}\n"}]}"#,
        ));
        assert_eq!(tool_event(&evs).first_diff().unwrap().old_text, None);
    }

    #[test]
    fn oversized_diff_is_truncated_and_flagged() {
        let big = "let x = 1;\n".repeat(20_000);
        let json = serde_json::json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "big",
            "content": [{"type": "diff", "path": "gen.rs", "oldText": big, "newText": big}]
        });
        let (_a, evs) = drain(serde_json::from_value(json).unwrap());
        let d = tool_event(&evs).first_diff().unwrap().clone();
        assert!(d.truncated);
        assert_eq!(d.new_lines, 20_000, "line counts describe the full diff");
        assert!(d.new_text.len() <= ev::DIFF_SIDE_BYTES);
        assert!(d.new_text.lines().count() <= ev::DIFF_SIDE_LINES);
        assert!(d.old_text.unwrap().len() <= ev::DIFF_SIDE_BYTES);
    }

    #[test]
    fn many_content_items_are_counted_not_carried() {
        let items: Vec<_> = (0..100)
            .map(|i| serde_json::json!({"type":"content","content":{"type":"text","text":format!("chunk {i}")}}))
            .collect();
        let json = serde_json::json!({"sessionUpdate":"tool_call_update","toolCallId":"m","content":items});
        let (_a, evs) = drain(serde_json::from_value(json).unwrap());
        let content = tool_event(&evs).content.clone().unwrap();
        assert_eq!(content.len(), ev::TOOL_CONTENT_ITEMS + 1);
        assert_eq!(
            content.last(),
            Some(&ev::ToolContent::Omitted {
                count: 100 - ev::TOOL_CONTENT_ITEMS
            })
        );
    }

    #[test]
    fn terminal_and_unknown_tool_content_are_ignored_safely() {
        // Tori advertises no terminal; an agent sending one anyway, an unknown
        // content type and unknown fields must neither fail nor show up.
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call","toolCallId":"t","title":"Run","kind":"execute","futureField":{"x":1},"content":[{"type":"terminal","terminalId":"term_1"},{"type":"hologram","data":"?"},{"type":"content","content":{"type":"text","text":"ok"},"extra":true}],"locations":[{"path":"a.rs","line":1,"column":9}]}"#,
        ));
        let tc = tool_event(&evs);
        assert_eq!(
            tc.content,
            Some(vec![ev::ToolContent::Text {
                text: "ok".into(),
                truncated: false
            }])
        );
        assert_eq!(tc.locations.as_ref().map(Vec::len), Some(1));
        // Unknown kind and status values fall back instead of failing.
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"tool_call","toolCallId":"u","title":"?","kind":"teleport","status":"exploding"}"#,
        ));
        let tc = tool_event(&evs);
        assert_eq!(tc.kind, Some(ev::ToolKind::Other));
        assert_eq!(tc.status, Some(ev::ToolStatus::Pending));
    }

    #[test]
    fn plan_becomes_a_snapshot_with_its_entries() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"plan","entries":[{"content":"Analyze the existing codebase structure","priority":"high","status":"pending"},{"content":"Identify components that need refactoring","priority":"high","status":"in_progress"},{"content":"Create unit tests for critical functions","priority":"medium","status":"completed"},{"content":"bad","priority":"urgent","status":"pending"}]}"#,
        ));
        let plan = evs
            .iter()
            .find_map(|e| match e {
                ProgressEvent::Plan(p) => Some(p),
                _ => None,
            })
            .expect("plan event");
        // The entry with an unknown priority is skipped by the schema, not fatal.
        assert_eq!(plan.entries.len(), 3);
        assert_eq!(plan.entries[1].status, ev::PlanStatus::InProgress);
        assert_eq!(plan.entries[2].priority, ev::PlanPriority::Medium);
        assert_eq!(plan.progress(), (1, 3));
        assert!(!plan.truncated);
        assert!(
            !evs.iter()
                .any(|e| matches!(e, ProgressEvent::Notice(n) if n == "plan updated")),
            "the generic notice is gone: {evs:?}"
        );
    }

    #[test]
    fn plan_entries_are_capped() {
        let entries: Vec<_> = (0..200)
            .map(|i| serde_json::json!({"content":format!("step {i}"),"priority":"low","status":"pending"}))
            .collect();
        let (_a, evs) = drain(
            serde_json::from_value(serde_json::json!({"sessionUpdate":"plan","entries":entries}))
                .unwrap(),
        );
        let ProgressEvent::Plan(plan) = &evs[0] else {
            panic!("{evs:?}")
        };
        assert_eq!(plan.entries.len(), ev::PLAN_ENTRIES);
        assert!(plan.truncated);
    }

    #[test]
    fn session_info_update_sets_clears_or_leaves_fields() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"session_info_update","title":"Implement user authentication","updatedAt":"2025-10-29T14:22:15Z","_meta":{"tags":["feature"]}}"#,
        ));
        assert!(matches!(&evs[..], [ProgressEvent::SessionInfo(i)]
            if i.title == Some(Some("Implement user authentication".into()))
                && i.updated_at == Some(Some("2025-10-29T14:22:15Z".into()))));
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"session_info_update","title":null}"#,
        ));
        assert!(matches!(&evs[..], [ProgressEvent::SessionInfo(i)]
            if i.title == Some(None) && i.updated_at.is_none()));
        // Nothing to report: no event.
        let (_a, evs) = drain(upd(r#"{"sessionUpdate":"session_info_update"}"#));
        assert!(evs.is_empty(), "{evs:?}");
    }

    #[test]
    fn available_commands_carry_names_descriptions_and_hints() {
        let (_a, evs) = drain(upd(
            r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"web","description":"Search the web for information","input":{"hint":"query to search for"}},{"name":"test","description":"Run tests for the current project"}]}"#,
        ));
        let [ProgressEvent::AvailableCommands(list)] = &evs[..] else {
            panic!("{evs:?}")
        };
        assert_eq!(list.commands.len(), 2);
        assert_eq!(list.commands[0].name, "web");
        assert_eq!(
            list.commands[0].hint.as_deref(),
            Some("query to search for")
        );
        assert_eq!(list.commands[1].hint, None);
        assert!(!list.truncated);
    }

    #[test]
    fn current_mode_update_is_named_from_the_session_modes() {
        let (tx, mut rx) = progress_channel();
        let emitter = ProgressEmitter::new(tx);
        let acc = Mutex::new(Acc {
            mode_names: vec![("code".into(), "Code".into())],
            ..Acc::default()
        });
        for json in [
            r#"{"sessionUpdate":"current_mode_update","currentModeId":"code"}"#,
            r#"{"sessionUpdate":"current_mode_update","currentModeId":"architect"}"#,
        ] {
            handle_update(upd(json), &emitter, &acc, false);
        }
        emitter.flush();
        drop(emitter);
        let mut modes = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let ProgressEvent::Mode { id, name } = e {
                modes.push((id, name));
            }
        }
        assert_eq!(
            modes,
            vec![
                ("code".to_string(), Some("Code".to_string())),
                ("architect".to_string(), None)
            ]
        );
    }

    #[test]
    fn config_option_update_reports_changes_once_and_the_model_as_model() {
        let (tx, mut rx) = progress_channel();
        let emitter = ProgressEmitter::new(tx);
        let acc = Mutex::new(Acc::default());
        let options = |model: &str, effort: &str| {
            serde_json::json!({"sessionUpdate":"config_option_update","configOptions":[
                {"id":"model","name":"Model","category":"model","type":"select","currentValue":model,
                 "options":[{"value":"opus","name":"Opus"},{"value":"sonnet","name":"Sonnet"}]},
                {"id":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":effort,
                 "options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}
            ]})
        };
        // Seen at session open.
        {
            let seed: SessionUpdate = serde_json::from_value(options("opus", "low")).unwrap();
            let SessionUpdate::ConfigOptionUpdate(u) = seed else {
                unreachable!()
            };
            let mut a = acc.lock().unwrap();
            a.model = Some("opus".into());
            remember_options(&mut a, &u.config_options);
        }
        for (model, effort) in [("opus", "low"), ("opus", "high"), ("sonnet", "high")] {
            handle_update(
                serde_json::from_value(options(model, effort)).unwrap(),
                &emitter,
                &acc,
                false,
            );
        }
        emitter.flush();
        drop(emitter);
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        let changed: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                ProgressEvent::ConfigChanged(v) => Some(v.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            changed,
            vec![vec![ev::ConfigValue {
                id: "effort".into(),
                name: "Effort".into(),
                category: Some("ThoughtLevel".into()),
                value: "high".into()
            }]],
            "{evs:?}"
        );
        let models: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                ProgressEvent::Model(m) => Some(m.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(models, vec!["sonnet"], "the model is never reported twice");
        assert_eq!(acc.lock().unwrap().model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn non_text_message_blocks_are_signalled_without_their_data() {
        let cases = [
            (
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"image","mimeType":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB"}}"#,
                ev::BlockKind::Image,
            ),
            (
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"audio","mimeType":"audio/wav","data":"UklGRiQAAABXQVZFZm10"}}"#,
                ev::BlockKind::Audio,
            ),
            (
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"resource_link","uri":"file:///home/user/document.pdf","name":"document.pdf","mimeType":"application/pdf","size":1024000}}"#,
                ev::BlockKind::ResourceLink,
            ),
            (
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"resource","resource":{"uri":"file:///home/user/script.py","mimeType":"text/x-python","text":"def hello():\n    print('Hello, world!')"}}}"#,
                ev::BlockKind::Resource,
            ),
            (
                r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"resource","resource":{"uri":"file:///blob.bin","blob":"AAECAw=="}}}"#,
                ev::BlockKind::Resource,
            ),
        ];
        for (json, kind) in cases {
            let (_a, evs) = drain(upd(json));
            let [ProgressEvent::NonTextContent { thought, block }] = &evs[..] else {
                panic!("{json}: {evs:?}")
            };
            assert_eq!(block.kind, kind);
            assert_eq!(*thought, json.contains("thought"));
            let shown = format!("{evs:?}");
            for data in ["iVBORw0KGgo", "UklGRiQ", "AAECAw=="] {
                assert!(!shown.contains(data), "binary data carried: {shown}");
            }
        }
        let (_a, evs) = drain(upd(cases[3].0));
        let [ProgressEvent::NonTextContent { block, .. }] = &evs[..] else {
            panic!()
        };
        assert_eq!(block.uri.as_deref(), Some("file:///home/user/script.py"));
        assert!(block.text.as_deref().unwrap().contains("def hello"));
        let (_a, evs) = drain(upd(cases[2].0));
        let [ProgressEvent::NonTextContent { block, .. }] = &evs[..] else {
            panic!()
        };
        assert_eq!(block.name.as_deref(), Some("document.pdf"));
        assert_eq!(block.mime_type.as_deref(), Some("application/pdf"));
    }

    #[test]
    fn gated_and_replay_only_updates_are_ignored_safely() {
        for json in [
            r#"{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"echo"}}"#,
            r#"{"sessionUpdate":"notice","severity":"warning","title":"Heads up","description":"x"}"#,
            r#"{"sessionUpdate":"plan_removed","planId":"p1"}"#,
            r#"{"sessionUpdate":"plan_update","plan":{"type":"markdown","planId":"p1","content":"Steps"}}"#,
        ] {
            // Parsing may or may not accept every gated shape; either way the
            // mapper must emit nothing for it.
            if let Ok(update) = serde_json::from_str::<SessionUpdate>(json) {
                let (_a, evs) = drain(update);
                assert!(evs.is_empty(), "{json}: {evs:?}");
            }
        }
    }

    #[test]
    fn new_fields_are_sanitized_by_the_emitter() {
        // An OSC title sequence, JSON-escaped: it must never reach a consumer.
        let t = r"\u001b]0;evil\u0007";
        for json in [
            format!(
                r#"{{"sessionUpdate":"tool_call","toolCallId":"{t}","title":"curl {t}","kind":"fetch","locations":[{{"path":"/{t}"}}],"content":[{{"type":"content","content":{{"type":"text","text":"{t}"}}}},{{"type":"diff","path":"/{t}","oldText":"{t}","newText":"{t}"}}]}}"#
            ),
            format!(r#"{{"sessionUpdate":"tool_call_update","toolCallId":"x","title":"{t}"}}"#),
            format!(
                r#"{{"sessionUpdate":"plan","entries":[{{"content":"{t}","priority":"high","status":"pending"}}]}}"#
            ),
            format!(r#"{{"sessionUpdate":"session_info_update","title":"{t}","updatedAt":"{t}"}}"#),
            format!(
                r#"{{"sessionUpdate":"available_commands_update","availableCommands":[{{"name":"{t}","description":"{t}","input":{{"hint":"{t}"}}}}]}}"#
            ),
            format!(r#"{{"sessionUpdate":"current_mode_update","currentModeId":"{t}"}}"#),
            format!(
                r#"{{"sessionUpdate":"agent_message_chunk","content":{{"type":"resource_link","uri":"https://x/{t}","name":"{t}","mimeType":"{t}"}}}}"#
            ),
            format!(
                r#"{{"sessionUpdate":"agent_message_chunk","content":{{"type":"resource","resource":{{"uri":"file:///{t}","text":"{t}"}}}}}}"#
            ),
            format!(
                r#"{{"sessionUpdate":"config_option_update","configOptions":[{{"id":"{t}","name":"{t}","category":"{t}","type":"select","currentValue":"{t}","options":[{{"value":"{t}","name":"{t}"}}]}}]}}"#
            ),
        ] {
            let (_a, evs) = drain(upd(&json));
            assert!(!evs.is_empty(), "{json}");
            let shown = format!("{evs:?}");
            assert!(
                !shown.contains("evil") && !shown.contains("\\u{1b}"),
                "{json}: {shown}"
            );
        }
    }

    #[test]
    fn session_title_reaches_the_summary_sanitized_bounded_and_clearable() {
        let t = r"\u001b[1mbold\u001b[0m";
        let (a, _) = drain(upd(&format!(
            r#"{{"sessionUpdate":"session_info_update","title":"Fix {t} {}"}}"#,
            "x".repeat(2000)
        )));
        let title = a.summary("cursor".into()).session_title.unwrap();
        assert!(!title.contains('\u{1b}'), "{title:?}");
        assert!(title.starts_with("Fix bold "), "{title}");
        assert!(title.len() <= ev::SESSION_TITLE_BYTES, "{}", title.len());
        // `updatedAt` alone leaves the title alone; an explicit null clears it.
        let acc = Mutex::new(a);
        let emitter = ProgressEmitter::new(tokio::sync::mpsc::channel(8).0);
        let update = |json: &str| handle_update(upd(json), &emitter, &acc, false);
        update(r#"{"sessionUpdate":"session_info_update","updatedAt":"now"}"#);
        assert!(acc.lock().unwrap().session_title.is_some());
        update(r#"{"sessionUpdate":"session_info_update","title":null}"#);
        assert!(acc.lock().unwrap().session_title.is_none());
    }

    #[test]
    fn maps_usage_cost_and_tokens() {
        let (a, evs) = drain(upd(
            r#"{"sessionUpdate":"usage_update","used":18007,"size":200000,"cost":{"amount":0.0682,"currency":"USD"}}"#,
        ));
        // Folded into the summary for the ledger…
        assert_eq!(a.tokens, Some(18007));
        assert_eq!(a.context_size, Some(200000)); // live window size, for the gauge denominator
        assert!((a.cost_usd.unwrap() - 0.0682).abs() < 1e-9);
        // …and forwarded live, carrying the window `size` for the gauge.
        assert!(evs
            .iter()
            .any(|e| matches!(e, ProgressEvent::Usage { used, size } if *used == 18007 && *size == 200000)));
    }

    #[test]
    fn parses_token_counts() {
        assert_eq!(parse_token_count("200k"), Some(200_000));
        assert_eq!(parse_token_count("1M"), Some(1_000_000));
        assert_eq!(parse_token_count("1.5m"), Some(1_500_000));
        assert_eq!(parse_token_count("128000"), Some(128_000));
        assert_eq!(parse_token_count(" 200K "), Some(200_000));
        assert_eq!(parse_token_count("zero"), None);
        assert_eq!(parse_token_count("0"), None);
    }

    #[test]
    fn strips_context_window_from_model_metadata() {
        // cursor packs the window into the id as a key=value pair.
        assert_eq!(
            model_context_window("claude-sonnet-4-6[thinking=true,context=200k]", None, None),
            Some(200_000)
        );
        assert_eq!(
            model_context_window("x[context=128000]", None, None),
            Some(128_000)
        );
        assert_eq!(
            model_context_window("x[context=1m]", None, None),
            Some(1_000_000)
        );
        // claude packs the window as a bare bracket suffix on the opaque id.
        assert_eq!(
            model_context_window("opus[1m]", None, None),
            Some(1_000_000)
        );
        assert_eq!(
            model_context_window("sonnet[200k]", None, None),
            Some(200_000)
        );
        assert_eq!(
            model_context_window("sonnet[1m]", None, None),
            Some(1_000_000)
        );
        // a version number in an opaque id is NOT a window (claude's ids).
        assert_eq!(model_context_window("claude-sonnet-4-6", None, None), None);
        assert_eq!(model_context_window("opus", None, None), None);
        // bracketed non-window config must not be mistaken for a size.
        assert_eq!(model_context_window("x[thinking=true]", None, None), None);
        // description and _meta fallbacks.
        assert_eq!(
            model_context_window("opus", Some("ctx=200k"), None),
            Some(200_000)
        );
        let mut meta = MetaMap::new();
        meta.insert("context_window".into(), serde_json::json!(200_000));
        assert_eq!(
            model_context_window("opus", None, Some(&meta)),
            Some(200_000)
        );
    }

    #[test]
    fn model_menu_lists_ids_names_and_windows() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "claude-sonnet-4-6[context=200k]",
            vec![
                SessionConfigSelectOption::new(
                    "claude-sonnet-4-6[context=200k]",
                    "Claude Sonnet 4.6",
                ),
                SessionConfigSelectOption::new("opus", "Claude Opus"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];

        let menu = model_menu(&options);
        assert_eq!(
            menu.current.as_deref(),
            Some("claude-sonnet-4-6[context=200k]")
        );
        assert_eq!(menu.models.len(), 2);
        assert_eq!(menu.models[0].name, "Claude Sonnet 4.6");
        assert_eq!(menu.models[0].context_window, Some(200_000));
        assert_eq!(menu.models[1].id, "opus");
        assert_eq!(menu.models[1].context_window, None);

        // The current model's window is also surfaced through select_config (the runtime
        // path that emits ProgressEvent::ContextWindow).
        let sc = select_config(&options, SessionConfigOptionCategory::Model).unwrap();
        assert_eq!(sc.current_context, Some(200_000));

        // No Model selector ⇒ empty menu, no current.
        assert!(model_menu(&[]).models.is_empty());
        assert!(model_menu(&[]).current.is_none());
    }

    fn perm_req(kind: &str) -> RequestPermissionRequest {
        serde_json::from_str(&format!(
            r#"{{"sessionId":"s","toolCall":{{"toolCallId":"t","kind":"{kind}"}},"options":[{{"optionId":"allow","name":"Allow","kind":"allow_once"}},{{"optionId":"reject","name":"Reject","kind":"reject_once"}}]}}"#
        ))
        .expect("valid permission request")
    }

    fn selected(outcome: RequestPermissionOutcome) -> String {
        match outcome {
            RequestPermissionOutcome::Selected(s) => s.option_id.to_string(),
            other => panic!("expected Selected, got {other:?}"),
        }
    }

    #[test]
    fn approve_all_selects_allow() {
        assert_eq!(
            selected(decide(&perm_req("edit"), Posture::ApproveAll)),
            "allow"
        );
    }

    #[test]
    fn approve_reads_keeps_fetch_and_search() {
        for kind in ["fetch", "search"] {
            assert_eq!(
                selected(decide(&perm_req(kind), Posture::ApproveReads)),
                "allow",
                "{kind}"
            );
        }
        assert_eq!(
            selected(decide(&perm_req("execute"), Posture::ApproveReads)),
            "reject"
        );
    }

    #[test]
    fn stderr_tail_is_bounded_by_lines_and_bytes_and_sanitized() {
        let mut lines = std::collections::VecDeque::new();
        for i in 0..40 {
            lines.push_back(format!("line {i}"));
        }
        lines.push_back("y".repeat(10_000));
        lines.push_back("title \u{1b}]0;win title\u{7}\u{1b}[31mred".to_string());
        let tail = stderr_tail(&lines);
        assert_eq!(tail.len(), STDERR_TAIL_LINES);
        assert!(tail.iter().all(|l| l.len() <= STDERR_LINE_BYTES));
        assert!(tail[tail.len() - 2].ends_with('…'));
        let last = tail.last().unwrap();
        assert!(
            !last.contains("win title") && !last.contains('\u{1b}'),
            "{last:?}"
        );
        assert!(last.ends_with("red"));
    }

    /// Security sensor (bounded buffers): the stderr capture keeps the latest
    /// lines only, each byte-capped, however much the adapter writes.
    #[test]
    fn stderr_capture_is_bounded_and_keeps_the_latest_lines() {
        let mut buf = std::collections::VecDeque::new();
        for i in 0..(STDERR_KEEP_LINES * 3) {
            keep_stderr_line(&mut buf, &format!("{i} {}", "z".repeat(2_000)));
        }
        assert_eq!(buf.len(), STDERR_KEEP_LINES);
        assert!(buf.iter().all(|l| l.len() <= STDERR_LINE_BYTES));
        let last = STDERR_KEEP_LINES * 3 - 1;
        assert!(buf.back().unwrap().starts_with(&format!("{last} ")));
    }

    #[test]
    fn truncate_line_respects_char_boundaries() {
        let s = "é".repeat(400);
        let t = truncate_line(&s, 101);
        assert!(t.len() <= 101 && t.ends_with('…'));
        assert_eq!(truncate_line("short", 10), "short");
    }

    #[test]
    fn missing_repo_fails_instead_of_using_a_raw_path() {
        let err = canonical_repo(Path::new("/definitely/not/a/koi/repo")).unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot resolve the repository path"),
            "{err}"
        );
    }

    #[test]
    fn approve_reads_allows_read_denies_edit() {
        assert_eq!(
            selected(decide(&perm_req("read"), Posture::ApproveReads)),
            "allow"
        );
        assert_eq!(
            selected(decide(&perm_req("edit"), Posture::ApproveReads)),
            "reject"
        );
    }

    #[test]
    fn select_config_reads_the_right_category() {
        use agent_client_protocol::v1::schema::SessionConfigSelectOption;

        let options = vec![
            // A Mode selector select_config must ignore when asked for model/effort.
            SessionConfigOption::select(
                "mode",
                "Mode",
                "ask",
                vec![SessionConfigSelectOption::new("ask", "Ask")],
            )
            .category(SessionConfigOptionCategory::Mode),
            // The Model selector.
            SessionConfigOption::select(
                "model",
                "Model",
                "opus",
                vec![
                    SessionConfigSelectOption::new("opus", "Claude Opus"),
                    SessionConfigSelectOption::new("sonnet", "Claude Sonnet"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            // The ThoughtLevel (effort) selector.
            SessionConfigOption::select(
                "effort",
                "Thinking",
                "high",
                vec![
                    SessionConfigSelectOption::new("low", "Low"),
                    SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        ];

        let mc =
            select_config(&options, SessionConfigOptionCategory::Model).expect("a Model option");
        assert_eq!(mc.current.0.as_ref(), "opus");
        assert!(mc.has("opus") && mc.has("sonnet"));
        assert!(!mc.has("haiku"));
        assert_eq!(mc.available(), "opus, sonnet");

        let ec = select_config(&options, SessionConfigOptionCategory::ThoughtLevel)
            .expect("a ThoughtLevel option");
        assert_eq!(ec.current.0.as_ref(), "high");
        assert!(ec.has("low") && ec.has("high") && !ec.has("medium"));

        // A category the agent doesn't offer, and an empty list, both ⇒ None.
        let model_only = vec![SessionConfigOption::select(
            "model",
            "Model",
            "opus",
            vec![SessionConfigSelectOption::new("opus", "Opus")],
        )
        .category(SessionConfigOptionCategory::Model)];
        assert!(select_config(&model_only, SessionConfigOptionCategory::ThoughtLevel).is_none());
        assert!(select_config(&[], SessionConfigOptionCategory::Model).is_none());
    }

    // ---- Protocol mappings (ADR-0068) ----

    #[test]
    fn stop_reason_maps_every_acp_reason() {
        for (wire, want) in [
            ("end_turn", StopReason::EndTurn),
            ("max_tokens", StopReason::MaxTokens),
            ("max_turn_requests", StopReason::MaxTurnRequests),
            ("refusal", StopReason::Refusal),
            ("cancelled", StopReason::Cancelled),
        ] {
            let acp: AcpStopReason = serde_json::from_value(serde_json::json!(wire)).unwrap();
            let got = stop_reason(acp);
            assert_eq!(got, want);
            assert_eq!(got.as_str(), wire);
        }
    }

    #[test]
    fn protocol_version_other_than_v1_is_refused() {
        assert_eq!(check_protocol_version(ProtocolVersion::V1), Ok(()));
        for v in [0u16, 2, 7] {
            let version: ProtocolVersion = serde_json::from_value(serde_json::json!(v)).unwrap();
            assert_eq!(check_protocol_version(version), Err(v));
        }
    }

    #[test]
    fn auth_methods_are_neutral_sanitized_and_drop_env() {
        let methods: Vec<AuthMethod> = serde_json::from_value(serde_json::json!([
            {"id": "login", "name": "Log in", "description": "run \u{1b}[1mlogin\u{1b}[0m"},
            {"id": "term", "name": "Terminal", "type": "terminal", "args": ["--login"],
             "env": {"SECRET": "hunter2hunter2"}}
        ]))
        .unwrap();
        let got = auth_methods(&methods);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "login");
        assert_eq!(got[0].kind, AuthMethodKind::Agent);
        let d = got[0].description.as_deref().unwrap();
        assert_eq!(d, "run login");
        assert_eq!(
            got[1].kind,
            AuthMethodKind::Terminal {
                args: vec!["--login".into()]
            }
        );
        assert!(
            !format!("{got:?}").contains("hunter2"),
            "terminal env is dropped"
        );
    }

    fn acc_with(initialized: bool) -> Acc {
        Acc {
            initialized,
            ..Acc::default()
        }
    }

    #[test]
    fn classify_maps_error_codes_and_startup_phase() {
        let auth = AcpError::new(-32000, "Authentication required");
        assert_eq!(
            classify(&auth, &acc_with(true)),
            TurnErrorKind::AuthRequired
        );
        assert_eq!(
            classify(&auth, &acc_with(false)),
            TurnErrorKind::AuthRequired
        );

        let exited = AcpError::internal_error().data("Process exited with exit status: 3: oops");
        assert_eq!(
            classify(&exited, &acc_with(false)),
            TurnErrorKind::ExitedDuringStartup
        );
        // After the handshake an exit is an ordinary failure.
        assert_eq!(classify(&exited, &acc_with(true)), TurnErrorKind::Other);

        let spawn = AcpError::internal_error().data("No such file or directory (os error 2)");
        assert_eq!(
            classify(&spawn, &acc_with(false)),
            TurnErrorKind::StartFailed
        );

        // The process started and died before reading `initialize`.
        let pipe = AcpError::internal_error().data("Broken pipe (os error 32)");
        assert_eq!(
            classify(&pipe, &acc_with(false)),
            TurnErrorKind::ExitedDuringStartup
        );

        let other = AcpError::new(-32603, "boom");
        assert_eq!(classify(&other, &acc_with(true)), TurnErrorKind::Other);

        // A stop Tori asked for wins over whatever error the stop produced.
        let mut a = acc_with(true);
        a.cancel = Some(CancelReason::Timeout);
        assert_eq!(classify(&auth, &a), TurnErrorKind::Timeout);
        a.cancel = Some(CancelReason::Caller);
        assert_eq!(classify(&other, &a), TurnErrorKind::Cancelled);

        // A failure Tori decided keeps its kind.
        let mut a = acc_with(true);
        a.failure = Some((TurnErrorKind::UnsupportedProtocolVersion, "v2".into()));
        assert_eq!(
            classify(&other, &a),
            TurnErrorKind::UnsupportedProtocolVersion
        );
    }

    #[test]
    fn failure_messages_carry_login_methods_and_the_stderr_tail() {
        let mut a = acc_with(true);
        a.auth_methods = vec![AuthMethodInfo {
            id: "claude-login".into(),
            name: "Log in with Claude".into(),
            description: None,
            kind: AuthMethodKind::Agent,
        }];
        let auth = AcpError::new(-32000, "Authentication required");
        let m = failure_message(
            TurnErrorKind::AuthRequired,
            &auth,
            "claude",
            &a,
            &[],
            Duration::from_secs(1),
        );
        assert!(m.contains("needs a login"), "{m}");
        assert!(m.contains("Authentication required"), "{m}");
        assert!(m.contains("Log in with Claude (claude-login)"), "{m}");

        let exited = AcpError::internal_error().data("Process exited with exit status: 3: x");
        let tail = vec![
            "one".into(),
            "".into(),
            "two".into(),
            "three".into(),
            "four".into(),
        ];
        let m = failure_message(
            TurnErrorKind::ExitedDuringStartup,
            &exited,
            "cursor",
            &acc_with(false),
            &tail,
            Duration::from_secs(1),
        );
        assert_eq!(
            m,
            "the agent adapter for `cursor` exited during startup (exit status: 3); \
             stderr: two | three | four"
        );

        // Timeout keeps the wording tier classification relies on.
        let m = failure_message(
            TurnErrorKind::Timeout,
            &auth,
            "x",
            &a,
            &[],
            Duration::from_secs(120),
        );
        assert_eq!(m, "agent turn timed out after 2m");
    }

    #[test]
    fn sdk_process_exit_reads_the_status_only() {
        let e = AcpError::internal_error().data("Process exited with exit status: 3: line\nmore");
        assert_eq!(sdk_process_exit(&e).as_deref(), Some("exit status: 3"));
        let e = AcpError::internal_error().data("Process exited with signal: 9 (SIGKILL)");
        assert_eq!(sdk_process_exit(&e).as_deref(), Some("signal: 9 (SIGKILL)"));
        assert!(sdk_process_exit(&AcpError::new(-32603, "boom")).is_none());
    }

    #[test]
    fn sdk_version_refusals_are_typed_as_unsupported_protocol() {
        let negotiated = AcpError::invalid_request().data(
            "required ACP protocol version 1 but peer negotiated 2; use a matching implementation",
        );
        let unsupported = AcpError::invalid_request()
            .data("unsupported ACP protocol version 7; this endpoint only supports ACP protocol version 1");
        for (e, v) in [(negotiated, "2"), (unsupported, "7")] {
            assert_eq!(sdk_version_mismatch(&e).as_deref(), Some(v));
            assert_eq!(
                classify(&e, &acc_with(false)),
                TurnErrorKind::UnsupportedProtocolVersion
            );
            let m = failure_message(
                TurnErrorKind::UnsupportedProtocolVersion,
                &e,
                "x",
                &acc_with(false),
                &[],
                Duration::from_secs(1),
            );
            assert_eq!(
                m,
                format!("the agent speaks ACP protocol version {v}; Tori supports version 1")
            );
        }
        assert!(sdk_version_mismatch(&AcpError::new(-32603, "boom")).is_none());
    }

    #[test]
    fn sessions_close_only_when_nobody_will_reattach_them() {
        use StopReason::*;
        // Advertised, finished, not retained: close.
        assert!(should_close_session(true, &EndTurn, false));
        // Not advertised: never call session/close.
        assert!(!should_close_session(false, &EndTurn, false));
        // Token-savings lanes retain the session for the next turn.
        assert!(!should_close_session(true, &EndTurn, true));
        // A partial or stopped turn may be continued / reattached.
        for s in [
            MaxTokens,
            MaxTurnRequests,
            Refusal,
            Cancelled,
            Other("x".into()),
        ] {
            assert!(!should_close_session(true, &s, false), "{s}");
        }
    }

    #[test]
    fn close_treats_resource_not_found_as_closed() {
        assert!(close_counts_as_success(&AcpError::new(
            -32002,
            "Resource not found"
        )));
        assert!(!close_counts_as_success(&AcpError::new(-32603, "boom")));
        assert!(!close_counts_as_success(&AcpError::new(-32000, "auth")));
    }

    /// Fake-agent tests: the adapter is `tests/fixtures/fake-acp-agent.sh`, a
    /// tiny scripted ACP agent, so the startup race, the typed errors, cancel,
    /// grace and kill run against a real child process.
    fn image_blocks(blocks: &[ContentBlock]) -> usize {
        blocks
            .iter()
            .filter(|b| matches!(b, ContentBlock::Image(_)))
            .count()
    }

    #[test]
    fn prompt_pictures_are_bounded_and_only_images() {
        let png = |data: &str| crate::PromptImage {
            mime_type: "image/png".into(),
            data: data.into(),
        };
        // Text only: one block, nothing said.
        let (blocks, notices) = prompt_blocks("hi".into(), vec![], true, "fake");
        assert_eq!((blocks.len(), notices.len()), (1, 0));
        // The text comes first; the latest pictures are kept.
        let many: Vec<_> = (0..crate::PROMPT_IMAGES + 2)
            .map(|n| png(&format!("AAAA{n}")))
            .collect();
        let (blocks, notices) = prompt_blocks("hi".into(), many, true, "fake");
        assert!(matches!(blocks[0], ContentBlock::Text(_)));
        assert_eq!(image_blocks(&blocks), crate::PROMPT_IMAGES);
        let ContentBlock::Image(last) = blocks.last().unwrap() else {
            panic!("the last block is a picture");
        };
        assert_eq!(last.data, format!("AAAA{}", crate::PROMPT_IMAGES + 1));
        assert_eq!(
            notices,
            vec!["2 pictures were not sent: a prompt carries 8 at most"]
        );
        // Not an image, a made-up type, nothing in it, too large: left out.
        let odd = vec![
            crate::PromptImage {
                mime_type: "text/html".into(),
                data: "AAAA".into(),
            },
            crate::PromptImage {
                mime_type: "image/png\u{1b}[2J".into(),
                data: "AAAA".into(),
            },
            png(""),
            png(&"A".repeat(crate::PROMPT_IMAGE_BYTES + 1)),
            png("AAAA"),
        ];
        let (blocks, notices) = prompt_blocks("hi".into(), odd, true, "fake");
        assert_eq!(image_blocks(&blocks), 1);
        assert_eq!(
            notices,
            vec!["4 pictures were not sent: not an image, or larger than Tori sends"]
        );
    }

    #[test]
    fn a_picture_is_never_printed_by_debug() {
        let image = crate::PromptImage {
            mime_type: "image/png".into(),
            data: "c2VjcmV0".into(),
        };
        assert_eq!(
            format!("{image:?}"),
            "PromptImage(image/png, 8 bytes of base64)"
        );
    }

    #[cfg(unix)]
    mod fake {
        use super::*;
        use crate::{progress_channel, CancelToken};

        struct Fake {
            dir: PathBuf,
            log: PathBuf,
        }

        impl Fake {
            fn new(name: &str) -> Self {
                let n = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let dir = std::env::temp_dir().join(format!("tori-fake-{name}-{n}"));
                std::fs::create_dir_all(&dir).unwrap();
                let log = dir.join("agent.log");
                Self { dir, log }
            }

            fn agent(&self, scenario: &str) -> AcpAgent {
                let script =
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-acp-agent.sh");
                AcpAgent::from_args([
                    "/bin/sh".to_string(),
                    script.display().to_string(),
                    scenario.to_string(),
                    self.log.display().to_string(),
                ])
                .unwrap()
            }

            fn log(&self) -> String {
                std::fs::read_to_string(&self.log).unwrap_or_default()
            }

            fn pid(&self) -> String {
                self.log()
                    .lines()
                    .find_map(|l| l.strip_prefix("pid ").map(str::to_string))
                    .expect("the fake agent logs its pid")
            }

            fn req(&self, timeout: Duration, cancel: Option<CancelToken>) -> TurnRequest {
                TurnRequest {
                    repo: self.dir.clone(),
                    agent: "fake".into(),
                    model: None,
                    effort: None,
                    session_options: Default::default(),
                    timeout: Some(timeout),
                    prompt: "do the thing".into(),
                    permission: PermissionMode::ApproveAll,
                    live_session_path: None,
                    live_session_role: None,
                    resume_session_id: None,
                    keep_open: None,
                    images: Default::default(),
                    continuation_prompt: None,
                    cancel,
                }
            }
        }

        impl Drop for Fake {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn picture() -> crate::PromptImage {
            crate::PromptImage {
                mime_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            }
        }

        /// A picture reaches an agent that takes pictures, after the text.
        #[tokio::test]
        async fn a_picture_is_sent_to_an_agent_that_takes_pictures() {
            let fake = Fake::new("images");
            let mut req = fake.req(Duration::from_secs(20), None);
            req.images.full = vec![picture()];
            let (tx, mut rx) = progress_channel();
            let drain = tokio::spawn(async move {
                let mut notices = Vec::new();
                while let Some(e) = rx.recv().await {
                    if let ProgressEvent::Notice(n) = e {
                        notices.push(n);
                    }
                }
                notices
            });
            let s = run_acp_turn(fake.agent("images"), req, tx).await.unwrap();
            let notices = drain.await.unwrap();
            assert!(!s.is_error, "{:?}", s.error);
            assert!(fake.log().contains("prompt image 1"), "{}", fake.log());
            assert!(
                !notices.iter().any(|n| n.contains("picture")),
                "{notices:?}"
            );
        }

        /// An agent that takes no pictures is sent the text alone, and the
        /// caller is told.
        #[tokio::test]
        async fn a_picture_is_left_out_for_an_agent_that_takes_none() {
            let fake = Fake::new("no-images");
            let mut req = fake.req(Duration::from_secs(20), None);
            req.images.full = vec![picture()];
            let (tx, mut rx) = progress_channel();
            let drain = tokio::spawn(async move {
                let mut notices = Vec::new();
                while let Some(e) = rx.recv().await {
                    if let ProgressEvent::Notice(n) = e {
                        notices.push(n);
                    }
                }
                notices
            });
            let s = run_acp_turn(fake.agent("end-turn"), req, tx).await.unwrap();
            let notices = drain.await.unwrap();
            assert!(!s.is_error, "{:?}", s.error);
            assert!(fake.log().contains("prompt image 0"), "{}", fake.log());
            assert!(
                notices
                    .iter()
                    .any(|n| n == "1 picture was not sent: fake does not take pictures"),
                "{notices:?}"
            );
        }

        /// The connector starts exactly what the caller's resolver returned:
        /// program, argv and the extra env (ADR-0073).
        #[tokio::test]
        async fn the_connector_starts_the_resolved_launch_with_its_env() {
            let fake = Fake::new("resolved");
            let script =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-acp-agent.sh");
            let mut launches = crate::FixedLaunches::default();
            launches.0.insert(
                "fake".into(),
                crate::AgentLaunch {
                    program: "/bin/sh".into(),
                    args: vec![
                        script.display().to_string(),
                        "end-turn".into(),
                        fake.log.display().to_string(),
                    ],
                    env: [("FAKE_ACP_MARK".to_string(), "resolved".to_string())].into(),
                },
            );
            let conn = NativeAcpConnector::new(Arc::new(launches));
            let (tx, mut rx) = progress_channel();
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            let s = conn
                .run_turn(fake.req(Duration::from_secs(20), None), tx)
                .await
                .unwrap();
            drain.await.unwrap();
            assert!(!s.is_error, "{:?}", s.error);
            assert!(fake.log().contains("mark resolved"), "{}", fake.log());
        }

        /// A connector that keeps its agents, over the fake agent.
        fn keeping(fake: &Fake, idle: Duration) -> NativeAcpConnector {
            let script =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-acp-agent.sh");
            let mut launches = crate::FixedLaunches::default();
            launches.0.insert(
                "fake".into(),
                crate::AgentLaunch {
                    program: "/bin/sh".into(),
                    args: vec![
                        script.display().to_string(),
                        "end-turn".into(),
                        fake.log.display().to_string(),
                    ],
                    env: Default::default(),
                },
            );
            NativeAcpConnector::new(Arc::new(launches)).keeping_agents(idle)
        }

        /// One turn of a conversation: every event, and the summary.
        async fn continued(
            conn: &NativeAcpConnector,
            fake: &Fake,
            session: Option<&str>,
        ) -> (TurnSummary, Vec<ProgressEvent>) {
            let mut req = fake.req(Duration::from_secs(20), None);
            req.continuation_prompt = Some("and then".into());
            req.resume_session_id = session.map(str::to_string);
            let (tx, mut rx) = progress_channel();
            let drain = tokio::spawn(async move {
                let mut all = Vec::new();
                while let Some(e) = rx.recv().await {
                    all.push(e);
                }
                all
            });
            let s = conn.run_turn(req, tx).await.unwrap();
            (s, drain.await.unwrap())
        }

        fn count(log: &str, start: &str) -> usize {
            log.lines().filter(|l| l.starts_with(start)).count()
        }

        /// The next turn of a session goes to the agent that is still running:
        /// nothing is started, nothing is opened, and the short prompt is sent.
        /// When the connector goes, so does the agent.
        #[tokio::test]
        async fn a_kept_agent_takes_the_next_turn_of_its_session() {
            let fake = Fake::new("kept");
            let conn = keeping(&fake, Duration::from_secs(60));
            let (first, _) = continued(&conn, &fake, None).await;
            assert!(!first.is_error, "{:?}", first.error);
            assert_eq!(conn.kept_agents(), 1);
            let (second, events) = continued(&conn, &fake, first.session_id.as_deref()).await;
            assert!(!second.is_error, "{:?}", second.error);
            assert_eq!(second.session_id, first.session_id);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProgressEvent::SessionOpened { resumed: true, .. })),
                "{events:?}"
            );
            let log = fake.log();
            assert_eq!(count(&log, "pid "), 1, "{log}");
            assert_eq!(count(&log, "initialize"), 1, "{log}");
            assert_eq!(count(&log, "session/new"), 1, "{log}");
            assert_eq!(count(&log, "session/prompt"), 2, "{log}");
            assert_eq!(conn.kept_agents(), 1);

            let pid = fake.pid();
            assert!(alive(&pid));
            drop(conn);
            let mut gone = false;
            for _ in 0..50 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                gone = !alive(&pid);
                if gone {
                    break;
                }
            }
            assert!(gone, "the kept agent {pid} must end with its connector");
        }

        /// An agent opened ahead of its first turn is running when the turn
        /// comes, and is sent the whole prompt, as a new session is.
        #[tokio::test]
        async fn an_agent_opened_ahead_takes_its_first_turn() {
            let fake = Fake::new("ahead");
            let conn = keeping(&fake, Duration::from_secs(60));
            let session = conn
                .open_ahead(fake.req(Duration::from_secs(20), None))
                .await
                .expect("the agent is opened and kept");
            assert_eq!(conn.kept_agents(), 1);
            let log = fake.log();
            assert_eq!(count(&log, "session/new"), 1, "{log}");
            assert_eq!(count(&log, "session/prompt"), 0, "{log}");
            // Asked again, it is the same one.
            let mut again = fake.req(Duration::from_secs(20), None);
            again.resume_session_id = Some(session.clone());
            assert_eq!(conn.open_ahead(again).await, Some(session.clone()));
            assert_eq!(count(&fake.log(), "pid "), 1);

            let (first, events) = continued(&conn, &fake, Some(&session)).await;
            assert!(!first.is_error, "{:?}", first.error);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProgressEvent::SessionOpened { resumed: false, .. })),
                "a session that was told nothing is new: {events:?}"
            );
            let (_, events) = continued(&conn, &fake, Some(&session)).await;
            assert!(events
                .iter()
                .any(|e| matches!(e, ProgressEvent::SessionOpened { resumed: true, .. })));
            let log = fake.log();
            assert_eq!(count(&log, "pid "), 1, "{log}");
            assert_eq!(count(&log, "session/prompt"), 2, "{log}");

            // A connector that keeps no agents opens none.
            let plain = NativeAcpConnector::new(Arc::new(crate::FixedLaunches::default()));
            assert_eq!(
                plain
                    .open_ahead(fake.req(Duration::from_secs(20), None))
                    .await,
                None
            );
        }

        /// A kept agent is for its own session only.
        #[tokio::test]
        async fn another_session_starts_its_own_agent() {
            let fake = Fake::new("kept-other");
            let conn = keeping(&fake, Duration::from_secs(60));
            let (first, _) = continued(&conn, &fake, None).await;
            assert!(!first.is_error, "{:?}", first.error);
            let (other, _) = continued(&conn, &fake, Some("another")).await;
            assert!(!other.is_error, "{:?}", other.error);
            assert_eq!(count(&fake.log(), "pid "), 2, "{}", fake.log());
        }

        /// An agent waits only so long for its next turn. A turn that comes
        /// later starts a new one, as if none had been kept.
        #[tokio::test]
        async fn a_kept_agent_goes_when_it_has_waited_long_enough() {
            let fake = Fake::new("kept-idle");
            let conn = keeping(&fake, Duration::from_millis(200));
            let (first, _) = continued(&conn, &fake, None).await;
            assert!(!first.is_error, "{:?}", first.error);
            let pid = fake.pid();
            let mut gone = false;
            for _ in 0..50 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                gone = !alive(&pid);
                if gone {
                    break;
                }
            }
            assert!(gone, "the agent {pid} must end after its wait");
            assert_eq!(conn.kept_agents(), 0);
            let (second, _) = continued(&conn, &fake, first.session_id.as_deref()).await;
            assert!(!second.is_error, "{:?}", second.error);
            assert_eq!(count(&fake.log(), "pid "), 2, "{}", fake.log());
        }

        /// Only a turn that will be continued keeps its agent, and no more
        /// agents are kept than the bound.
        #[tokio::test]
        async fn what_is_kept_is_bounded() {
            let fake = Fake::new("kept-bound");
            let conn = keeping(&fake, Duration::from_secs(60));
            let (tx, mut rx) = progress_channel();
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            let s = conn
                .run_turn(fake.req(Duration::from_secs(20), None), tx)
                .await
                .unwrap();
            drain.await.unwrap();
            assert!(!s.is_error, "{:?}", s.error);
            assert_eq!(
                conn.kept_agents(),
                0,
                "a turn with no next turn keeps nothing"
            );

            // The fake agent names every session `s1`: one is kept, not many.
            for _ in 0..3 {
                let (s, _) = continued(&conn, &fake, Some("fresh")).await;
                assert!(!s.is_error, "{:?}", s.error);
            }
            assert_eq!(conn.kept_agents(), 1);
            assert!(conn.kept_agents() <= KEPT_AGENTS);
        }

        /// An agent the resolver does not know is a failed turn of kind
        /// AgentNotFound carrying the resolver's message; nothing is spawned.
        #[tokio::test]
        async fn an_unresolved_agent_fails_the_turn_as_not_found() {
            let fake = Fake::new("unresolved");
            let conn = NativeAcpConnector::new(Arc::new(crate::FixedLaunches::default()));
            let (tx, mut rx) = progress_channel();
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            let s = conn
                .run_turn(fake.req(Duration::from_secs(5), None), tx)
                .await
                .unwrap();
            drain.await.unwrap();
            assert!(s.is_error);
            assert_eq!(s.error_kind, Some(TurnErrorKind::AgentNotFound));
            assert!(s
                .error
                .unwrap()
                .contains("no launch is configured for `fake`"));
            assert!(fake.log().is_empty());
        }

        /// Is `pid` still running? A killed child nobody has reaped yet is a
        /// zombie (`Z`), which counts as gone.
        fn alive(pid: &str) -> bool {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .stderr(std::process::Stdio::null())
                .output()
                .expect("ps runs");
            let stat = String::from_utf8_lossy(&out.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        }

        /// Run a turn to the end, cancelling `cancel` once the agent streams "working".
        async fn turn(
            fake: &Fake,
            scenario: &str,
            req: TurnRequest,
        ) -> (TurnSummary, Vec<ProgressEvent>) {
            let cancel = req.cancel.clone();
            let (tx, mut rx) = progress_channel();
            let task = tokio::spawn(run_acp_turn(fake.agent(scenario), req, tx));
            let mut events = Vec::new();
            while let Some(e) = rx.recv().await {
                if matches!(&e, ProgressEvent::AgentText(t) if t.contains("working")) {
                    if let Some(c) = &cancel {
                        c.cancel();
                    }
                }
                events.push(e);
            }
            (task.await.unwrap().unwrap(), events)
        }

        /// ADR-0077: the prompt response does not end a child's work. The turn
        /// stays open until the child is idle, relays the child's tool calls
        /// (id prefixed with the child session) and keeps the child's text and
        /// usage out of the parent's stream and totals.
        #[tokio::test]
        async fn a_turn_waits_for_a_working_subagent() {
            let fake = Fake::new("subagent");
            let started = std::time::Instant::now();
            let (s, events) =
                turn(&fake, "subagent", fake.req(Duration::from_secs(30), None)).await;
            assert!(!s.is_error, "{:?}", s.error);
            assert!(started.elapsed() >= Duration::from_secs(1));
            assert!(fake.log().contains("child finished"), "{}", fake.log());
            assert!(fake.log().contains("\"subagents\":{}"), "{}", fake.log());
            let notices = notices(&events);
            for want in [
                "subagent Painter: running",
                "turn ended; waiting for 1 subagent still working",
                "subagent Painter: idle (end_turn)",
            ] {
                assert!(notices.contains(&want), "missing {want:?} in {notices:?}");
            }
            let calls: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    ProgressEvent::ToolCall(c) => Some((c.id.as_str(), c.status)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                calls,
                [
                    ("c1/t1", Some(ev::ToolStatus::InProgress)),
                    ("c1/t1", Some(ev::ToolStatus::Completed)),
                ]
            );
            let text: String = events
                .iter()
                .filter_map(|e| match e {
                    ProgressEvent::AgentText(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            assert!(text.contains("child done"), "{text:?}");
            assert!(!text.contains("child chatter"), "{text:?}");
            assert_ne!(
                s.tokens,
                Some(999_999),
                "a child's usage is not the parent's"
            );
        }

        /// A cancel while a child is still working sends `session/cancel` for
        /// the parent and fails the turn as cancelled.
        #[tokio::test]
        async fn a_cancel_while_a_subagent_works_cancels_the_parent() {
            let fake = Fake::new("subagent-hang");
            let req = fake.req(Duration::from_secs(30), Some(CancelToken::new()));
            let (s, events) = turn(&fake, "subagent-hang", req).await;
            assert!(s.is_error);
            assert_eq!(
                s.error_kind,
                Some(TurnErrorKind::Cancelled),
                "{:?}",
                s.error
            );
            assert!(fake.log().contains("session/cancel"), "{}", fake.log());
            assert!(notices(&events).contains(&"subagent Painter: idle (cancelled)"));
        }

        /// ADR-0078: with `keep_open`, the adapter stays alive after the prompt
        /// is answered until the caller releases it, then closes normally.
        #[tokio::test]
        async fn keep_open_holds_the_adapter_until_released() {
            let fake = Fake::new("keep-open");
            let hold = crate::KeepOpen::new();
            let mut req = fake.req(Duration::from_secs(30), None);
            req.keep_open = Some(hold.clone());
            let (tx, mut rx) = progress_channel();
            let task = tokio::spawn(run_acp_turn(fake.agent("close"), req, tx));
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            tokio::time::timeout(Duration::from_secs(10), hold.started())
                .await
                .expect("the hold starts once the prompt is answered");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!task.is_finished(), "the turn waits for the release");
            assert!(!fake.log().contains("session/close"), "{}", fake.log());
            hold.release();
            let s = task.await.unwrap().unwrap();
            drain.await.unwrap();
            assert!(!s.is_error, "{:?}", s.error);
            assert!(fake.log().contains("session/close"), "{}", fake.log());
        }

        /// Released before the prompt is answered: no hold. A cancel during a
        /// hold fails the turn as cancelled.
        #[tokio::test]
        async fn keep_open_is_skipped_when_released_and_ends_on_cancel() {
            let fake = Fake::new("keep-open-released");
            let hold = crate::KeepOpen::new();
            hold.release();
            let mut req = fake.req(Duration::from_secs(30), None);
            req.keep_open = Some(hold.clone());
            let (s, _) = turn(&fake, "end-turn", req).await;
            assert!(!s.is_error && !hold.is_started());

            let fake = Fake::new("keep-open-cancel");
            let hold = crate::KeepOpen::new();
            let cancel = CancelToken::new();
            let mut req = fake.req(Duration::from_secs(30), Some(cancel.clone()));
            req.keep_open = Some(hold.clone());
            let (tx, mut rx) = progress_channel();
            let task = tokio::spawn(run_acp_turn(fake.agent("end-turn"), req, tx));
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            hold.started().await;
            cancel.cancel();
            let s = task.await.unwrap().unwrap();
            drain.await.unwrap();
            assert_eq!(
                s.error_kind,
                Some(TurnErrorKind::Cancelled),
                "{:?}",
                s.error
            );
        }

        /// A turn with no child session ends at once, as before.
        #[tokio::test]
        async fn a_turn_without_subagents_does_not_wait() {
            let fake = Fake::new("no-subagent");
            let started = std::time::Instant::now();
            let (s, _) = turn(&fake, "end-turn", fake.req(Duration::from_secs(30), None)).await;
            assert!(!s.is_error);
            assert!(
                started.elapsed() < SUBAGENT_QUIET,
                "{:?}",
                started.elapsed()
            );
        }

        fn notices(events: &[ProgressEvent]) -> Vec<&str> {
            events
                .iter()
                .filter_map(|e| match e {
                    ProgressEvent::Notice(n) => Some(n.as_str()),
                    _ => None,
                })
                .collect()
        }

        #[tokio::test]
        async fn adapter_dying_at_startup_is_typed_with_its_stderr_tail() {
            let fake = Fake::new("exit");
            let started = Instant::now();
            let (s, events) = turn(
                &fake,
                "exit-at-startup",
                fake.req(Duration::from_secs(60), None),
            )
            .await;
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the startup race must not wait for the turn budget"
            );
            assert!(s.is_error);
            assert_eq!(s.error_kind, Some(TurnErrorKind::ExitedDuringStartup));
            let err = s.error.unwrap();
            assert!(err.contains("exited during startup"), "{err}");
            assert!(err.contains("not logged in"), "{err}");
            assert!(s.session_id.is_none());
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProgressEvent::Raw(r) if r.contains("not logged in"))),
                "{events:?}"
            );
        }

        #[tokio::test]
        async fn unsupported_protocol_version_fails_before_any_session() {
            let fake = Fake::new("v2");
            let (s, _) = turn(&fake, "v2", fake.req(Duration::from_secs(30), None)).await;
            assert_eq!(
                s.error_kind,
                Some(TurnErrorKind::UnsupportedProtocolVersion)
            );
            assert!(s.error.unwrap().contains("protocol version 2"));
            assert!(!fake.log().contains("session/new"), "{}", fake.log());
            // The handshake itself sent clientInfo.
            assert!(
                fake.log().contains(r#""clientInfo":{"name":"tori""#),
                "{}",
                fake.log()
            );
        }

        #[tokio::test]
        async fn auth_required_is_typed_and_lists_the_login_methods() {
            let fake = Fake::new("auth");
            let (s, _) = turn(&fake, "auth", fake.req(Duration::from_secs(30), None)).await;
            assert!(s.is_error);
            assert_eq!(s.error_kind, Some(TurnErrorKind::AuthRequired));
            let err = s.error.unwrap();
            assert!(err.contains("Log in to Fake (fake-login)"), "{err}");
            assert_eq!(s.auth_methods.len(), 2);
            assert_eq!(
                s.auth_methods[1].kind,
                AuthMethodKind::Terminal {
                    args: vec!["--login".into()]
                }
            );
        }

        #[tokio::test]
        async fn refusal_is_reported_as_a_stop_reason_not_an_error() {
            let fake = Fake::new("refuse");
            let (s, events) = turn(&fake, "refuse", fake.req(Duration::from_secs(30), None)).await;
            assert!(
                !s.is_error,
                "compatibility: refusal is not is_error (Phase 5 decides)"
            );
            assert_eq!(s.stop_reason, Some(StopReason::Refusal));
            assert!(notices(&events)
                .iter()
                .any(|n| n.starts_with("stop: refusal")));
            assert!(!fake.log().contains("session/close"));
        }

        #[tokio::test]
        async fn a_tool_call_is_tracked_by_id_from_start_to_finish() {
            let fake = Fake::new("tools");
            let (s, events) = turn(&fake, "tools", fake.req(Duration::from_secs(30), None)).await;
            assert!(!s.is_error, "{:?}", s.error);
            let calls: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    ProgressEvent::ToolCall(tc) if tc.id == "call_1" => Some(tc),
                    _ => None,
                })
                .collect();
            let statuses: Vec<_> = calls.iter().map(|c| c.status).collect();
            assert_eq!(
                statuses,
                vec![
                    Some(ev::ToolStatus::Pending),
                    Some(ev::ToolStatus::InProgress),
                    Some(ev::ToolStatus::Completed)
                ],
                "{events:?}"
            );
            assert!(calls[0].started && !calls[1].started);
            assert_eq!(calls[0].kind, Some(ev::ToolKind::Edit));
            let diff = calls[2]
                .first_diff()
                .expect("the completed update carries the diff");
            assert_eq!(diff.path, "config.json");
            assert_eq!(diff.new_text, "debug: true\n");
            assert!(events.iter().any(|e| matches!(e,
                ProgressEvent::Plan(p) if p.progress() == (1, 2))));
            assert!(events.iter().any(|e| matches!(e,
                ProgressEvent::SessionInfo(i) if i.title == Some(Some("Flip the debug flag".into())))));
            assert!(events.iter().any(|e| matches!(e,
                ProgressEvent::AvailableCommands(c) if c.commands[0].name == "test")));
            assert!(
                events.iter().any(|e| matches!(e,
                ProgressEvent::NonTextContent { block, .. } if block.kind == ev::BlockKind::Image))
            );
        }

        #[tokio::test]
        async fn a_finished_turn_closes_its_session_only_when_advertised_and_not_retained() {
            let fake = Fake::new("close");
            let (s, events) = turn(&fake, "close", fake.req(Duration::from_secs(30), None)).await;
            assert!(!s.is_error);
            assert_eq!(s.stop_reason, Some(StopReason::EndTurn));
            assert!(fake.log().contains("session/close"), "{}", fake.log());
            assert!(!notices(&events)
                .iter()
                .any(|n| n.contains("session/close failed")));

            let fake = Fake::new("no-close");
            let (s, _) = turn(&fake, "end-turn", fake.req(Duration::from_secs(30), None)).await;
            assert!(!s.is_error);
            assert!(
                !fake.log().contains("session/close"),
                "not advertised: {}",
                fake.log()
            );

            let fake = Fake::new("retain");
            let mut req = fake.req(Duration::from_secs(30), None);
            req.continuation_prompt = Some("continue".into());
            let (s, _) = turn(&fake, "close", req).await;
            assert!(!s.is_error);
            assert!(
                !fake.log().contains("session/close"),
                "retained: {}",
                fake.log()
            );

            let fake = Fake::new("close-missing");
            let (s, events) = turn(
                &fake,
                "close-missing",
                fake.req(Duration::from_secs(30), None),
            )
            .await;
            assert!(!s.is_error, "-32002 on close is a successful close");
            assert!(fake.log().contains("session/close"));
            assert!(!notices(&events)
                .iter()
                .any(|n| n.contains("session/close failed")));
        }

        #[tokio::test]
        async fn caller_cancel_sends_session_cancel_and_ends_cancelled() {
            let fake = Fake::new("cancel");
            let token = CancelToken::new();
            let started = Instant::now();
            let (s, events) = turn(
                &fake,
                "cancel",
                fake.req(Duration::from_secs(60), Some(token)),
            )
            .await;
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(fake.log().contains("session/cancel"), "{}", fake.log());
            assert!(s.is_error);
            assert_eq!(s.error_kind, Some(TurnErrorKind::Cancelled));
            assert_eq!(s.stop_reason, Some(StopReason::Cancelled));
            assert_eq!(s.error.as_deref(), Some("agent turn cancelled"));
            assert!(s.session_id.is_some(), "the session stays reattachable");
            assert!(
                !fake.log().contains("session/close"),
                "a cancelled session is kept"
            );
            assert!(notices(&events)
                .iter()
                .any(|n| n.contains("sent session/cancel")));
        }

        #[tokio::test]
        async fn permission_requests_during_a_cancel_are_answered_cancelled() {
            let fake = Fake::new("cancel-perm");
            let token = CancelToken::new();
            let (s, _) = turn(
                &fake,
                "cancel-perm",
                fake.req(Duration::from_secs(60), Some(token)),
            )
            .await;
            assert!(fake.log().contains("permission "), "{}", fake.log());
            assert_eq!(
                s.stop_reason,
                Some(StopReason::Cancelled),
                "approve-all must still answer `cancelled` once cancel is in flight: {}",
                fake.log()
            );
        }

        #[tokio::test]
        async fn timeout_takes_the_graceful_path() {
            let fake = Fake::new("timeout");
            let (s, events) = turn(&fake, "cancel", fake.req(Duration::from_secs(2), None)).await;
            assert!(fake.log().contains("session/cancel"), "{}", fake.log());
            assert_eq!(s.error_kind, Some(TurnErrorKind::Timeout));
            assert_eq!(s.stop_reason, Some(StopReason::Cancelled));
            assert_eq!(s.error.as_deref(), Some("agent turn timed out after 2s"));
            assert!(notices(&events).contains(&"error: agent turn timed out after 2s"));
        }

        #[tokio::test]
        async fn an_agent_ignoring_cancel_is_killed_after_the_grace() {
            let fake = Fake::new("hang");
            let token = CancelToken::new();
            let started = Instant::now();
            let (s, _) = turn(
                &fake,
                "hang",
                fake.req(Duration::from_secs(120), Some(token)),
            )
            .await;
            let took = started.elapsed();
            assert!(
                took >= CANCEL_GRACE
                    && took < CANCEL_GRACE + SHUTDOWN_SLACK + Duration::from_secs(3),
                "bounded grace, then the process goes: {took:?}"
            );
            assert_eq!(s.error_kind, Some(TurnErrorKind::Cancelled));
            assert_eq!(s.stop_reason, None);
            let pid = fake.pid();
            let gone = (0..20).any(|_| {
                std::thread::sleep(Duration::from_millis(100));
                !alive(&pid)
            });
            assert!(gone, "the agent process {pid} must be killed");
        }

        #[tokio::test]
        async fn dropping_the_turn_still_kills_the_agent_at_once() {
            let fake = Fake::new("drop");
            let (tx, mut rx) = progress_channel();
            // Boxed so `drop(run)` really drops the future (a stack pin would not).
            let mut run = Box::pin(run_acp_turn(
                fake.agent("hang"),
                fake.req(Duration::from_secs(120), None),
                tx,
            ));
            // Drive the turn until the agent is mid-prompt, then drop it.
            loop {
                tokio::select! {
                    _ = &mut run => panic!("the hanging turn must not finish"),
                    Some(e) = rx.recv() => {
                        if matches!(&e, ProgressEvent::AgentText(t) if t.contains("working")) {
                            break;
                        }
                    }
                }
            }
            let pid = fake.pid();
            assert!(alive(&pid));
            drop(run);
            let gone = (0..20).any(|_| {
                std::thread::sleep(Duration::from_millis(100));
                !alive(&pid)
            });
            assert!(
                gone,
                "dropping the future must kill the agent {pid} right away"
            );
        }

        #[tokio::test]
        async fn listings_use_the_same_checks_and_close_their_session() {
            let fake = Fake::new("list");
            let options = read_session_config(
                fake.agent("close"),
                "fake",
                fake.dir.clone(),
                "models",
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert!(options.is_empty());
            assert!(fake.log().contains("session/close"), "{}", fake.log());

            for (scenario, kind) in [
                ("auth", TurnErrorKind::AuthRequired),
                ("v2", TurnErrorKind::UnsupportedProtocolVersion),
                ("exit-at-startup", TurnErrorKind::ExitedDuringStartup),
            ] {
                let fake = Fake::new(scenario);
                let err = read_session_config(
                    fake.agent(scenario),
                    "fake",
                    fake.dir.clone(),
                    "models",
                    Duration::from_secs(10),
                )
                .await
                .unwrap_err();
                let te = err.downcast_ref::<ToriError>().expect("a typed ToriError");
                assert_eq!(te.kind, kind, "{scenario}: {te}");
                assert!(te.message.starts_with("listing models for `fake`"), "{te}");
                if kind == TurnErrorKind::ExitedDuringStartup {
                    assert!(te.stderr_tail.iter().any(|l| l.contains("not logged in")));
                }
                if kind == TurnErrorKind::AuthRequired {
                    assert_eq!(te.auth_methods.len(), 2);
                }
            }
        }

        #[tokio::test]
        async fn handshake_reports_capabilities_and_login_methods() {
            let fake = Fake::new("hs");
            let h = handshake_with(fake.agent("close"), "fake", Duration::from_secs(10))
                .await
                .unwrap();
            assert_eq!(h.protocol_version, 1);
            assert!(h.can_close && !h.can_resume && !h.can_load);
            assert_eq!(h.auth_methods[0].name, "Log in to Fake");
            assert!(
                !fake.log().contains("session/new"),
                "a handshake opens no session"
            );
        }
    }

    // ---- Live smoke tests ----
    #[test]
    fn replacement_sessions_always_receive_full_context() {
        assert_eq!(
            session_prompt("full spec".into(), Some("continue".into()), false),
            "full spec"
        );
        assert_eq!(
            session_prompt("full spec".into(), Some("continue".into()), true),
            "continue"
        );
        assert_eq!(session_prompt("full spec".into(), None, true), "full spec");
    }

    // The live smokes (`#[ignore]`) moved to crates/yokai/tests/live_agents.rs, where
    // they resolve agents the way a run does (ADR-0073).
}
