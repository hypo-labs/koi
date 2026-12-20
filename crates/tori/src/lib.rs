//! The connector port. A connector runs ONE turn against a coding agent and
//! streams progress back. The native ACP client is the only implementation
//! (ADR-0003); the trait keeps callers agent-agnostic and the port open.
//!
//! Nothing a connector reports is a verdict — it runs a turn and streams what
//! the agent did; deciding "done" is the caller's job (for junji: git + the gate).

use anyhow::Result;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc::Sender;

/// Default wall-clock budget for one agent turn (30 minutes).
pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Default wall-clock budget for one computational sensor (15 minutes).
pub const DEFAULT_SENSOR_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// A normalized progress update, agent-agnostic (mapped from the agent's raw
/// output at the connector boundary so callers never see ACP specifics).
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    /// The actual ACP identity selected for this turn, before model/usage events.
    SessionOpened {
        agent: String,
        session_id: String,
        resumed: bool,
    },
    /// A failed attempt is being replaced; discard its partial structured output.
    TurnRestarted,
    AgentText(String),
    /// The agent's streaming reasoning ("thinking") — distinct from its message
    /// text. Same streaming shape as `AgentText`: raw chunks a consumer coalesces
    /// into flowing lines, never one fragment per line.
    Thought(String),
    /// One step of a tool call's life — its start (the agent's `tool_call`) or an
    /// update (`tool_call_update`), tracked by id. Carries kind, status, title,
    /// locations and bounded content (text, diffs). An edit is a tool call of kind
    /// [`ToolKind::Edit`] whose locations / diffs name the file (ADR-0069).
    /// Backpressure: coalesced per id, terminal status kept (see [`ProgressEmitter`]).
    ToolCall(ToolCallEvent),
    /// A non-text content block (image, audio, resource, resource link) in the
    /// agent's message (`thought == false`) or reasoning stream. Metadata only;
    /// binary data is never carried. Dropped when the channel is full.
    NonTextContent {
        thought: bool,
        block: NonTextBlock,
    },
    /// The agent's plan, complete (each snapshot replaces the last). Latest wins
    /// under backpressure.
    Plan(PlanSnapshot),
    /// Session metadata changed (title, updated-at). Merged under backpressure.
    SessionInfo(SessionInfo),
    /// The slash commands the agent offers now. Latest wins under backpressure.
    AvailableCommands(CommandList),
    /// The session's current mode changed (`current_mode_update`). `name` is the
    /// mode's display name when the agent listed its modes at session open.
    /// Latest wins under backpressure.
    Mode {
        id: String,
        name: Option<String>,
    },
    /// Non-model session config options whose value changed
    /// (`config_option_update`); a model change is reported as [`Self::Model`].
    /// Merged by option id under backpressure.
    ConfigChanged(Vec<ConfigValue>),
    /// The model the agent is running this turn (its ACP `Model` config option),
    /// reported once the session opens. `None`-equivalent simply never fires.
    Model(String),
    /// The session's live context-window occupancy — `used` tokens of a `size`-token
    /// window — from the ACP `usage_update` notification, emitted repeatedly as the
    /// turn runs. Side-band telemetry, not stream content: a consumer drives a gauge
    /// with it and must not fold it into the agent's text. `size` is the running
    /// model's window, so the pair is meaningful per model. Absent when the agent
    /// emits no `usage_update` (optional in ACP).
    Usage {
        used: u64,
        size: u64,
    },
    /// The running model's *declared* context-window size, read once from the model's
    /// ACP config metadata when the session opens (its id, e.g. cursor's
    /// `…[context=200k]`, or its `description`/`_meta`). The denominator without the
    /// numerator: it tells a gauge how big the window is even for an agent that never
    /// streams [`Usage`] (cursor), so the window reads as a real size rather than a
    /// blank. Side-band, like [`Usage`]; absent when no size could be parsed (claude's
    /// ids are opaque — it reports its window live via `usage_update` instead).
    ContextWindow {
        size: u64,
    },
    Notice(String),
    /// A line we couldn't classify — kept for debugging the NDJSON mapping.
    Raw(String),
}

/// How the connector answers the agent's permission requests. Internal posture
/// fixed per role by the caller — never a user setting (ADR-0066): koi is built
/// for unattended runs, so the agent acts without asking.
#[derive(Debug, Clone, Default)]
pub enum PermissionMode {
    /// Auto-approve everything. Write roles (plan, coder, seal, repair, fix).
    #[default]
    ApproveAll,
    /// Auto-approve reads, searches and fetches; deny the rest. Read-only roles
    /// (judge, diagnose, preparation) — there is no one to prompt.
    ApproveReads,
}

/// At most this many pictures go with one prompt; the latest are kept.
pub const PROMPT_IMAGES: usize = 8;
/// One picture's base64 text may be this long (about 3.7 MiB of image).
pub const PROMPT_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// A picture for the agent: its bytes in base64, as ACP carries them. The caller
/// encodes it; Tori reads no file. It is sent only to an agent that takes
/// pictures (`promptCapabilities.image`); otherwise it is left out with a notice.
#[derive(Clone, PartialEq, Eq)]
pub struct PromptImage {
    /// `image/png`, `image/jpeg`…
    pub mime_type: String,
    /// Shared, so a picture kept for many turns is encoded and held once.
    pub data: std::sync::Arc<str>,
}

impl std::fmt::Debug for PromptImage {
    // Never the picture itself: a debug line must not carry a person's content.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PromptImage({}, {} bytes of base64)",
            self.mime_type,
            self.data.len()
        )
    }
}

/// The pictures of a turn, one list per prompt: like the text, a new session
/// and a resumed one are sent different things.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptImages {
    /// Sent with [`TurnRequest::prompt`].
    pub full: Vec<PromptImage>,
    /// Sent with [`TurnRequest::continuation_prompt`], when that is what is sent.
    pub continuation: Vec<PromptImage>,
}

/// What a caller hands a connector to run one turn.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// Retain the session after success and use this prompt only after reattachment.
    /// `prompt` always remains the complete prompt for new/replacement sessions.
    pub continuation_prompt: Option<String>,
    pub repo: PathBuf,
    pub agent: String,
    /// Desired model id, set on the agent's `Model` config option. `None` ⇒ leave
    /// the agent's default. Opaque — the connector passes it through, never reads it.
    pub model: Option<String>,
    /// Desired ThoughtLevel value (Claude-shaped alias). Merged into
    /// [`Self::session_options`] as `ThoughtLevel` when that key is absent.
    /// If the agent exposes no ThoughtLevel selector, the connector skips with a
    /// notice rather than halting (Cursor often has no ThoughtLevel).
    pub effort: Option<String>,
    /// Opaque ACP session-config overrides keyed by category name, option id, or
    /// option name (e.g. `ThoughtLevel`, `Mode`, `reasoning`, `fast`). Discovered
    /// via [`list_session_options`]; applied before the prompt. Boolean values
    /// are the strings `true` / `false`.
    pub session_options: BTreeMap<String, String>,
    /// Wall-clock budget for this turn. `None` ⇒ [`DEFAULT_TURN_TIMEOUT`].
    pub timeout: Option<Duration>,
    pub prompt: String,
    pub permission: PermissionMode,
    /// Working-folder path for the in-flight ACP session handle (ADR-0041).
    /// The connector writes the id as soon as the session exists and clears it
    /// when this turn finishes without error, unless `continuation_prompt` is set.
    pub live_session_path: Option<PathBuf>,
    /// Caller role label (`coder`, `judge`, …) stored with the live-session handle,
    /// so a session is only reattached by the same agent *and* role. Set by
    /// [`Self::bind_live_session`].
    pub live_session_role: Option<String>,
    /// Session to reattach (`session/resume`, else `session/load`). `None` ⇒
    /// `session/new`. The caller reads this from [`live_session`] when the stored
    /// agent and role match this turn.
    pub resume_session_id: Option<String>,
    /// Graceful cancellation for this turn: cancelling the token sends ACP
    /// `session/cancel` and waits at most [`CANCEL_GRACE`] for the agent to stop
    /// (ADR-0068). `None` ⇒ only the timeout cancels. Dropping the `run_turn`
    /// future instead still kills the adapter at once.
    pub cancel: Option<CancelToken>,
    /// Keep the adapter alive after the prompt is answered until the caller
    /// releases it (ADR-0078). `None` ⇒ the turn ends with the prompt (and its
    /// child sessions, ADR-0077).
    pub keep_open: Option<KeepOpen>,
    /// Pictures sent with the prompt, after its text. Empty ⇒ text only.
    pub images: PromptImages,
}

impl TurnRequest {
    /// Fill [`Self::live_session_path`] / [`Self::live_session_role`] /
    /// [`Self::resume_session_id`] from `path` when the stored agent **and role**
    /// match this turn. A handle for another agent or role (or an old handle with
    /// no role) is stale: it is cleared and a new session opens.
    pub fn bind_live_session(mut self, path: Option<&std::path::Path>, role: &str) -> Self {
        if let Some(p) = path {
            self.resume_session_id = live_session::resume_id_for(p, &self.agent, role);
            self.live_session_path = Some(p.to_path_buf());
            self.live_session_role = Some(role.to_string());
        }
        self
    }
}

/// What a connector reports after a turn — for the caller's ledger/UI only.
#[derive(Debug, Clone, Default)]
pub struct TurnSummary {
    /// Incremental accounting for a reused conversation; occupancy stays in `tokens`.
    pub usage_delta: Option<UsageDelta>,
    pub session_id: Option<String>,
    /// The model actually running, read from the session's `Model` config option.
    pub model: Option<String>,
    pub tokens: Option<u64>,
    /// The running model's context-window size, in tokens — the last `usage_update.size`
    /// the agent reported, else its *declared* window from the model's config metadata
    /// (so a session has a window size on record even when the agent streams no usage).
    /// `None` when neither is known.
    pub context_size: Option<u64>,
    pub cost_usd: Option<f64>,
    pub is_error: bool,
    /// Set when the turn failed; used to classify a session-open skip.
    pub error: Option<String>,
    /// Agent the connector actually ran (filled after a candidate walk).
    pub agent: Option<String>,
    /// Why the agent ended the prompt, when it answered one. `EndTurn` is the only
    /// complete stop; see [`StopReason`] for what each means for `is_error`.
    pub stop_reason: Option<StopReason>,
    /// Typed cause when the turn failed (`is_error`); `None` on success.
    pub error_kind: Option<TurnErrorKind>,
    /// Login methods the agent advertised in `initialize` (empty if it never
    /// answered or offers none). For doctor / preflight display only.
    pub auth_methods: Vec<AuthMethodInfo>,
    /// The session title the agent last set (`session_info_update`), sanitized and
    /// bounded like [`SessionInfo`]'s; `None` when it set none or cleared it.
    pub session_title: Option<String>,
}

/// Per-turn deltas of session totals. Token occupancy is only a fallback estimate.
#[derive(Debug, Clone, Default)]
pub struct UsageDelta {
    pub tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

impl TurnSummary {
    pub fn accounted_tokens(&self) -> Option<u64> {
        self.usage_delta.as_ref().map_or(self.tokens, |u| u.tokens)
    }

    pub fn accounted_cost(&self) -> Option<f64> {
        self.usage_delta
            .as_ref()
            .map_or(self.cost_usd, |u| u.cost_usd)
    }
}

/// One model the agent offers, distilled from its ACP `Model` config option for the
/// `init` picker. Agent-agnostic: the connector parses the agent's metadata into this
/// shape so callers never touch ACP types.
#[derive(Debug, Clone)]
pub struct ModelInfo {
    /// The opaque id to set on the `Model` config option (what `--model` / config takes).
    pub id: String,
    /// Human-readable label the agent supplies (e.g. "Claude Opus 4").
    pub name: String,
    /// The agent's optional description for the model.
    pub description: Option<String>,
    /// The model's context-window size in tokens, parsed from its id / description /
    /// `_meta` when discoverable; `None` when the agent doesn't expose one.
    pub context_window: Option<u64>,
}

/// The agent's model menu: every model it offers plus which one is current. Returned
/// by [`list_models`] for the `init` wizard.
#[derive(Debug, Clone, Default)]
pub struct ModelMenu {
    /// The id the agent has selected by default (the current `Model` value).
    pub current: Option<String>,
    pub models: Vec<ModelInfo>,
}

/// One non-Model ACP session-config option for the init wizard / runtime overrides.
#[derive(Debug, Clone)]
pub struct SessionOptionInfo {
    /// Opaque option id (what `session/set_config_option` takes).
    pub id: String,
    /// Human-readable label.
    pub name: String,
    /// Category string when known (`ThoughtLevel`, `Mode`, `ModelConfig`, or a
    /// custom name). `None` when the agent left category unset.
    pub category: Option<String>,
    /// `select` value ids, or empty when this is a boolean toggle.
    pub values: Vec<String>,
    /// Current value (select id, or `"true"` / `"false"` for booleans).
    pub current: String,
    pub boolean: bool,
}

/// Non-Model session-config options an agent advertises at `session/new`.
#[derive(Debug, Clone, Default)]
pub struct SessionOptionsMenu {
    pub options: Vec<SessionOptionInfo>,
}

#[allow(unknown_lints, clippy::double_must_use)]
#[async_trait]
pub trait AgentConnector: Send + Sync {
    /// Run one turn, streaming progress on a **bounded** channel.
    /// Prefer [`progress_channel`] to create `(tx, rx)` at [`PROGRESS_CHANNEL_CAP`].
    /// The connector never blocks on a full channel — see [`ProgressEmitter`].
    async fn run_turn(
        &self,
        req: TurnRequest,
        events: Sender<ProgressEvent>,
    ) -> Result<TurnSummary>;

    /// Start the agent for `req` ahead of its turn and keep it, with its session
    /// open and nothing sent: the turn then waits for no start (ADR-0088). Gives
    /// the session to resume in that turn; `None` when this connector keeps no
    /// agents, or the agent did not start (the turn itself will say why). The
    /// prompt of `req` is not used.
    async fn open_ahead(&self, _req: TurnRequest) -> Option<String> {
        None
    }

    /// Independent connector that does not share an ACP pipe with an in-flight `run_turn`.
    fn for_parallel(&self) -> Box<dyn AgentConnector>;
}

pub mod cancel;
pub mod events;
pub mod launch;
pub mod live_session;
pub mod native_acp;
pub mod outcome;
pub mod preflight;
pub mod progress;
pub mod sanitize;
pub use cancel::{CancelToken, KeepOpen, CANCEL_GRACE, SHUTDOWN_SLACK};
pub use events::{
    BlockKind, CommandInfo, CommandList, ConfigValue, DiffPreview, NonTextBlock, PlanEntry,
    PlanPriority, PlanSnapshot, PlanStatus, SessionInfo, ToolCallEvent, ToolContent, ToolKind,
    ToolLocation, ToolStatus,
};
pub use launch::{AgentLaunch, FixedLaunches, ResolveAgent, LAUNCH_MAX_ARG_BYTES};
pub use native_acp::{
    list_models, list_session_options, NativeAcpConnector, KEEP_IDLE_MAX, KEPT_AGENTS,
};
pub use outcome::{AuthMethodInfo, AuthMethodKind, StopReason, ToriError, TurnErrorKind};
pub use progress::{
    progress_channel, ProgressEmitter, PENDING_TEXT_CAP, PROGRESS_CHANNEL_CAP, STREAM_HOLD_CAP,
};
pub use sanitize::sanitize;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp(name: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("koi-turn-live-{name}-{n}.json"))
    }

    fn req(agent: &str) -> TurnRequest {
        TurnRequest {
            repo: PathBuf::from("."),
            agent: agent.into(),
            model: None,
            effort: None,
            session_options: BTreeMap::new(),
            timeout: None,
            prompt: String::new(),
            permission: PermissionMode::ApproveAll,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
            continuation_prompt: None,
            cancel: None,
        }
    }

    fn handle(agent: &str, role: Option<&str>) -> live_session::LiveSession {
        live_session::LiveSession {
            session_id: "s1".into(),
            agent: agent.into(),
            role: role.map(str::to_string),
        }
    }

    #[test]
    fn bind_live_session_reads_matching_agent_and_role() {
        let path = tmp("match");
        live_session::write_atomic(&path, &handle("claude", Some("coder"))).unwrap();
        let t = req("claude").bind_live_session(Some(&path), "coder");
        assert_eq!(t.resume_session_id.as_deref(), Some("s1"));
        assert_eq!(t.live_session_path.as_deref(), Some(path.as_path()));
        assert_eq!(t.live_session_role.as_deref(), Some("coder"));
        live_session::clear(&path);
    }

    #[test]
    fn bind_live_session_ignores_same_agent_other_role() {
        let path = tmp("role");
        live_session::write_atomic(&path, &handle("claude", Some("coder"))).unwrap();
        let t = req("claude").bind_live_session(Some(&path), "judge");
        assert!(t.resume_session_id.is_none());
        assert_eq!(t.live_session_role.as_deref(), Some("judge"));
        assert!(!path.is_file(), "another role's handle must be cleared");
    }

    #[test]
    fn bind_live_session_ignores_wrong_agent() {
        let path = tmp("mismatch");
        live_session::write_atomic(&path, &handle("claude", Some("coder"))).unwrap();
        let t = req("cursor").bind_live_session(Some(&path), "coder");
        assert!(t.resume_session_id.is_none());
        assert_eq!(t.live_session_path.as_deref(), Some(path.as_path()));
        assert!(!path.is_file(), "stale handle must be cleared");
    }
}
