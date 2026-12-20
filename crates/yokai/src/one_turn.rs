//! `yokai turn`: one agent turn outside a run (ADR-0076).
//!
//! Sends one prompt to one agent through Tori and prints what the agent does, in
//! the same lines as `--headless`. It needs no prepared project and touches no
//! run file: no phase, no gate, no ledger, no session handle. The agent may
//! write (`PermissionMode::ApproveAll`), like every write role (ADR-0066).
//!
//! `--wait-for <file>` (ADR-0078) keeps the agent open after its turn until the
//! file exists, for agents that finish work in the background without
//! reporting it over ACP.

use super::{sanitize_rendered, tool_line, write_all_or_closed, Format, HeadlessView, Rendered};
use anyhow::{bail, Context, Result};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tori::{
    AgentConnector, CancelToken, KeepOpen, PermissionMode, StopReason, TurnRequest, TurnSummary,
};
use yokai::abort::STOP_BOUND;
use yokai::supervisor::SupervisorEvent;
use yokai::turn_policy;

/// Exit status when the agent stopped before finishing (token or request limit, refusal).
pub(crate) const EXIT_PARTIAL: i32 = 2;

/// How often `--wait-for` looks at the file.
const WAIT_POLL: Duration = Duration::from_millis(500);

/// `--wait-for`: the file to wait for and how the wait ends.
#[derive(Debug, Clone)]
pub(crate) struct FileWait {
    path: PathBuf,
    /// The file as it was before the turn; only a new or changed file counts.
    before: Option<Stamp>,
    /// Longest wait once the turn has ended.
    limit: Duration,
}

/// A file's modification time and size.
type Stamp = (std::time::SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    Some((meta.modified().ok()?, meta.len()))
}

impl FileWait {
    /// `path` is taken relative to `repo` unless absolute.
    pub(crate) fn new(repo: &Path, path: &Path, limit: Duration) -> Self {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            repo.join(path)
        };
        let before = stamp(&path);
        Self {
            path,
            before,
            limit,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn limit(&self) -> Duration {
        self.limit
    }

    /// The file's stamp when it is non-empty and new or changed since the turn began.
    pub(crate) fn fresh(&self) -> Option<Stamp> {
        stamp(&self.path).filter(|s| s.1 > 0 && Some(*s) != self.before)
    }
}

/// The line shown when the turn has ended and the file is not there yet.
fn waiting_line(wait: &FileWait) -> String {
    format!(
        "· turn ended; waiting for {} (up to {}s)",
        tori::sanitize(&wait.path.display().to_string()),
        wait.limit.as_secs()
    )
}

/// Watch for the file and release `hold` when it is there (same size and time
/// on two looks, so a file still being written is not taken), or when the
/// limit runs out after the turn ended. Says once, on stderr, that it is
/// waiting. Returns whether the file appeared.
pub(crate) async fn watch(wait: FileWait, hold: KeepOpen) -> bool {
    let mut seen = None;
    let mut deadline = None;
    loop {
        let now = wait.fresh();
        if now.is_some() && now == seen {
            hold.release();
            return true;
        }
        seen = now;
        if deadline.is_none() && hold.is_started() {
            deadline = Some(tokio::time::Instant::now() + wait.limit);
            if now.is_none() {
                eprintln!("{}", waiting_line(&wait));
            }
        }
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            hold.release();
            return false;
        }
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// `yokai turn --list`: the agents a turn can use, one per line, without
/// starting any of them. `installed` means the agent resolves (on `PATH` or a
/// `koi agents` install); it says nothing about being logged in.
pub(crate) fn list_agents() -> String {
    use tori::ResolveAgent;
    let resolver = yokai::agent_launch::resolver();
    let names = yokai::agent_launch::offered();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    let mut out = String::from("agents:\n");
    for name in &names {
        let state = match resolver.resolve(name) {
            Ok(_) => "installed".to_string(),
            Err(_) => format!("not installed (koi agents install {name})"),
        };
        out.push_str(&format!("  {name:width$}  {state}\n"));
    }
    out.push_str("models of one agent: yokai turn --list <agent>\n");
    tori::sanitize(&out)
}

/// `yokai turn --list <agent>`: the models the agent offers, one per line, the
/// default marked with `*`. Starts the adapter for the listing only: no prompt,
/// nothing charged.
pub(crate) async fn list_models(repo: &Path, agent: &str) -> Result<String> {
    let resolver = yokai::agent_launch::shared();
    let menu = tori::list_models(resolver.as_ref(), agent, repo).await?;
    Ok(format_models(agent, &menu))
}

fn format_models(agent: &str, menu: &tori::ModelMenu) -> String {
    if menu.models.is_empty() {
        return tori::sanitize(&format!(
            "{agent} models: none listed; the agent uses its own default\n"
        ));
    }
    let width = menu.models.iter().map(|m| m.id.len()).max().unwrap_or(0);
    let mut out = format!("{agent} models (* = default):\n");
    for m in &menu.models {
        let mark = if menu.current.as_deref() == Some(m.id.as_str()) {
            '*'
        } else {
            ' '
        };
        let name = if m.name == m.id { "" } else { m.name.as_str() };
        out.push_str(format!("{mark} {:width$}  {name}", m.id).trim_end());
        out.push('\n');
    }
    tori::sanitize(&out)
}

/// The prompt from the argument, or from stdin when it is absent or `-`.
pub(crate) fn read_prompt(arg: Option<&str>) -> Result<String> {
    let prompt = match arg {
        Some(text) if text != "-" => text.to_string(),
        _ => {
            if std::io::stdin().is_terminal() {
                bail!("`yokai turn` needs a prompt: pass it as an argument or pipe it on stdin");
            }
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("reading the prompt from stdin")?;
            text
        }
    };
    if prompt.trim().is_empty() {
        bail!("`yokai turn` needs a prompt: the one given is empty");
    }
    Ok(prompt)
}

/// The request for a one-off turn: a new session, nothing kept, the agent may write.
pub(crate) fn request(
    repo: PathBuf,
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    prompt: String,
) -> TurnRequest {
    TurnRequest {
        continuation_prompt: None,
        repo,
        agent,
        model,
        effort,
        session_options: Default::default(),
        timeout: None,
        prompt,
        permission: PermissionMode::ApproveAll,
        live_session_path: None,
        live_session_role: None,
        resume_session_id: None,
        keep_open: None,
        images: Default::default(),
        cancel: None,
    }
}

/// How a one-off turn ended.
#[derive(Debug)]
pub(crate) enum End {
    Done(Box<TurnSummary>),
    /// The stdout reader closed the pipe; the turn was cancelled (ADR-0065, ADR-0071).
    PipeClosed,
}

/// Run the turn and print its progress to `out`. A closed pipe cancels the turn
/// with `session/cancel`, waits at most [`STOP_BOUND`], then drops it.
pub(crate) async fn pump<W: Write>(
    connector: &dyn AgentConnector,
    mut req: TurnRequest,
    out: &mut W,
) -> Result<End> {
    let cancel = CancelToken::new();
    req.cancel = Some(cancel.clone());
    let (tx, mut rx) = tori::progress_channel();
    let turn = connector.run_turn(req, tx);
    tokio::pin!(turn);
    let mut view = HeadlessView::default();
    let summary = loop {
        tokio::select! {
            done = &mut turn => break done?,
            Some(event) = rx.recv() => {
                let lines = view.render(SupervisorEvent::Progress { event });
                if write_all_or_closed(out, &lines, Format::Text)? {
                    cancel.cancel();
                    let stopped = async {
                        loop {
                            tokio::select! {
                                _ = &mut turn => return,
                                Some(_) = rx.recv() => {}
                            }
                        }
                    };
                    let _ = tokio::time::timeout(STOP_BOUND, stopped).await;
                    return Ok(End::PipeClosed);
                }
            }
        }
    };
    let mut tail = Vec::new();
    while let Ok(event) = rx.try_recv() {
        tail.extend(view.render(SupervisorEvent::Progress { event }));
    }
    // Streamed agent text may end mid-line.
    if view.mid_line {
        tail.push(Rendered::Out("\n".into()));
    }
    // Calls that never finished were cancelled.
    for row in view.tracker.finish_turn() {
        tail.push(sanitize_rendered(Rendered::Out(tool_line(&row))));
    }
    if write_all_or_closed(out, &tail, Format::Text)? {
        return Ok(End::PipeClosed);
    }
    Ok(End::Done(Box::new(summary)))
}

/// The exit status and the closing stderr line for a finished turn.
pub(crate) fn verdict(agent: &str, s: &TurnSummary) -> (i32, String) {
    let line = if s.error_kind == Some(tori::TurnErrorKind::AuthRequired) {
        (1, format!("✗ {}", turn_policy::login_message(s)))
    } else if s.is_error {
        let why = s.error.as_deref().unwrap_or("the agent turn failed");
        let hint = s
            .error_kind
            .and_then(turn_policy::startup_hint)
            .map(|h| format!(" · {h}"))
            .unwrap_or_default();
        (1, format!("✗ {agent}: {why}{hint}"))
    } else {
        match &s.stop_reason {
            Some(reason) if !reason.is_complete() => (
                EXIT_PARTIAL,
                format!(
                    "⚠ {agent} stopped early ({}); the work may be partial",
                    reason.as_str()
                ),
            ),
            reason => {
                let mut parts = vec![format!("✓ {agent}")];
                parts.push(
                    reason
                        .as_ref()
                        .map_or(StopReason::EndTurn.as_str(), StopReason::as_str)
                        .to_string(),
                );
                if let Some(model) = &s.model {
                    parts.push(format!("model {model}"));
                }
                if let Some(tokens) = s.accounted_tokens() {
                    parts.push(format!("{tokens} tok"));
                }
                if let Some(cost) = s.accounted_cost() {
                    parts.push(format!("${cost:.2}"));
                }
                (0, parts.join(" · "))
            }
        }
    };
    (line.0, tori::sanitize(&line.1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tori::{ProgressEvent, TurnErrorKind};

    /// Streams fixed events, then ends; with `wait` it ends only when cancelled.
    struct Scripted {
        events: Vec<ProgressEvent>,
        wait: bool,
        seen: std::sync::Arc<std::sync::Mutex<Option<TurnRequest>>>,
    }

    impl Scripted {
        fn new(events: Vec<ProgressEvent>, wait: bool) -> Self {
            Self {
                events,
                wait,
                seen: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentConnector for Scripted {
        async fn run_turn(
            &self,
            req: TurnRequest,
            events: tokio::sync::mpsc::Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            *self.seen.lock().unwrap() = Some(req.clone());
            for event in self.events.clone() {
                let _ = events.send(event).await;
            }
            if self.wait {
                req.cancel.expect("token").cancelled().await;
                return Ok(yokai::abort::cancelled_summary(&req.agent));
            }
            Ok(TurnSummary {
                stop_reason: Some(StopReason::EndTurn),
                ..TurnSummary::default()
            })
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            unreachable!("a one-off turn runs alone")
        }
    }

    fn req() -> TurnRequest {
        request(".".into(), "codex".into(), None, None, "do it".into())
    }

    /// Security sensor (`crates/tori/SECURITY.md`, "Read roles `ApproveReads`,
    /// write roles `ApproveAll`"): a one-off turn is a write role, and it keeps
    /// no session handle.
    #[test]
    fn a_one_off_turn_is_a_write_role_and_keeps_no_session() {
        let r = req();
        assert!(matches!(r.permission, PermissionMode::ApproveAll));
        assert!(r.live_session_path.is_none() && r.resume_session_id.is_none());
        assert!(r.continuation_prompt.is_none());
    }

    #[tokio::test]
    async fn agent_text_is_printed_and_ends_with_a_newline() {
        let conn = Scripted::new(
            vec![
                ProgressEvent::AgentText("done: ".into()),
                ProgressEvent::AgentText("two files".into()),
            ],
            false,
        );
        let mut out = Vec::new();
        let end = pump(&conn, req(), &mut out).await.unwrap();
        assert!(matches!(end, End::Done(_)));
        assert_eq!(String::from_utf8(out).unwrap(), "done: two files\n");
        let seen = conn.seen.lock().unwrap().clone().unwrap();
        assert!(seen.cancel.is_some(), "the turn can be cancelled");
    }

    #[tokio::test]
    async fn planted_control_sequences_are_stripped() {
        let conn = Scripted::new(vec![ProgressEvent::Notice("a\u{1b}[31mb".into())], false);
        let mut out = Vec::new();
        pump(&conn, req(), &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }

    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_closed_pipe_cancels_the_turn() {
        let conn = Scripted::new(vec![ProgressEvent::AgentText("working".into())], true);
        let end = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pump(&conn, req(), &mut Closed),
        )
        .await
        .expect("a closed pipe ends the turn within the bound")
        .unwrap();
        assert!(matches!(end, End::PipeClosed));
        let seen = conn.seen.lock().unwrap().clone().unwrap();
        assert!(seen.cancel.unwrap().is_cancelled());
    }

    #[test]
    fn the_verdict_separates_done_partial_and_failed() {
        let done = TurnSummary {
            stop_reason: Some(StopReason::EndTurn),
            tokens: Some(1200),
            ..TurnSummary::default()
        };
        let (code, line) = verdict("codex", &done);
        assert_eq!(code, 0);
        assert_eq!(line, "✓ codex · end_turn · 1200 tok");

        let partial = TurnSummary {
            stop_reason: Some(StopReason::MaxTokens),
            ..TurnSummary::default()
        };
        assert_eq!(verdict("codex", &partial).0, EXIT_PARTIAL);

        let failed = TurnSummary {
            is_error: true,
            error: Some("adapter died\u{1b}[2J".into()),
            error_kind: Some(TurnErrorKind::StartFailed),
            ..TurnSummary::default()
        };
        let (code, line) = verdict("codex", &failed);
        assert_eq!(code, 1);
        assert!(line.contains("adapter died") && !line.contains('\u{1b}'));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("yokai-turn-{name}-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn wait_for_releases_when_the_file_appears() {
        let dir = temp_dir("appears");
        let wait = FileWait::new(&dir, Path::new("out.png"), Duration::from_secs(30));
        let hold = KeepOpen::new();
        let watcher = tokio::spawn(watch(wait.clone(), hold.clone()));
        hold.mark_started();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!hold.is_released());
        std::fs::write(dir.join("out.png"), b"png").unwrap();
        let found = tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .expect("the watcher sees the file")
            .unwrap();
        assert!(found && hold.is_released());
        assert_eq!(wait.path(), dir.join("out.png"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wait_for_ignores_an_old_file_and_gives_up_at_the_limit() {
        let dir = temp_dir("old");
        std::fs::write(dir.join("out.png"), b"old").unwrap();
        let wait = FileWait::new(&dir, Path::new("out.png"), Duration::from_millis(200));
        assert!(wait.fresh().is_none(), "unchanged since before the turn");
        let hold = KeepOpen::new();
        hold.mark_started();
        let found = tokio::time::timeout(Duration::from_secs(5), watch(wait, hold.clone()))
            .await
            .expect("the limit ends the wait");
        assert!(!found && hold.is_released());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn models_are_listed_one_per_line_with_the_default_marked() {
        let model = |id: &str, name: &str| tori::ModelInfo {
            id: id.into(),
            name: name.into(),
            description: None,
            context_window: None,
        };
        let menu = tori::ModelMenu {
            current: Some("b".into()),
            models: vec![model("a-long-id", "A\u{1b}[31m"), model("b", "b")],
        };
        assert_eq!(
            format_models("codex", &menu),
            "codex models (* = default):\n  a-long-id  A\n* b\n"
        );
        assert!(format_models("x", &tori::ModelMenu::default()).contains("none listed"));
    }

    #[test]
    fn agents_are_listed_without_starting_any() {
        let out = list_agents();
        assert!(out.starts_with("agents:\n"), "{out}");
        for name in ["claude", "codex", "cursor", "opencode", "antigravity"] {
            assert!(out.contains(&format!("  {name}")), "{out}");
        }
    }

    #[test]
    fn an_empty_prompt_is_refused() {
        assert!(read_prompt(Some("  ")).is_err());
        assert_eq!(read_prompt(Some("fix it")).unwrap(), "fix it");
    }

    #[test]
    fn the_waiting_line_names_the_file_and_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let wait = FileWait::new(dir.path(), Path::new("koi.png"), Duration::from_secs(300));
        let line = waiting_line(&wait);
        assert!(line.starts_with("· turn ended; waiting for "), "{line}");
        assert!(line.ends_with("koi.png (up to 300s)"), "{line}");
    }
}
