//! A conversation with one coding agent over ACP (ADR-0084).
//!
//! Tori runs one turn and keeps no chat: a conversation is a loop of turns. A
//! [`Chat`] keeps that loop. It holds the transcript, retains the agent's ACP
//! session after each turn and resumes it on the next, so the agent is sent only
//! what is new. When the session cannot be resumed (another agent, an agent that
//! cannot resume or load, a session the agent lost) Tori opens a new one and the
//! full prompt, the instructions plus the whole transcript, carries the
//! conversation over.
//!
//! The caller fixes the [`Role`] in code: a read role answers and plans and may
//! only read (`ApproveReads`), a write role may change the repository
//! (`ApproveAll`). It is never a user setting (`crates/tori/SECURITY.md`,
//! ADR-0066).
//!
//! Besides the transcript (what the agent is told) a chat keeps a [`Thread`]
//! (what happened: text, thinking, tool calls with their diffs, the plan, and
//! each turn's end with its cost and the files it changed). An interface follows
//! the thread through [`Update`]s; it needs nothing else.
//!
//! For a program that puts a chat beside its own work (ADR-0085): a message can
//! bring [`Picture`]s; [`commands`] lets the agent act on the program;
//! [`confine`] keeps a read role to reading; [`store`] keeps many conversations;
//! [`team`] lets one conversation start others and all of them share a room
//! (ADR-0089).
//!
//! A `Chat` writes no file of its own. It is `Serialize`/`Deserialize`, so a
//! caller can keep it between runs where it likes. For a write role it takes a
//! snapshot of the working tree before and after each turn ([`artifacts`]).

pub mod artifacts;
pub mod commands;
pub mod confine;
pub mod diagnose;
pub mod store;
pub mod team;
pub mod thread;

pub use artifacts::{Artifact, Change};
pub use thread::{Entry, Outcome, Thread, Tool, ToolState, TurnEnd, Update};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tori::{
    AgentConnector, CancelToken, PermissionMode, ProgressEvent, PromptImage, TurnErrorKind,
    TurnRequest, TurnSummary,
};

/// What the agent may do in this conversation. Chosen by the program, never by
/// the person (ADR-0066).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    /// Reads, searches and fetches are approved; anything else is denied.
    Read,
    /// Everything is approved: the agent may edit the repository.
    Write,
}

impl Role {
    fn permission(self) -> PermissionMode {
        match self {
            Role::Read => PermissionMode::ApproveReads,
            Role::Write => PermissionMode::ApproveAll,
        }
    }
}

/// Who said a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Speaker {
    Person,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub speaker: Speaker,
    pub text: String,
    /// Pictures the person sent with it. Only their paths are kept: each file is
    /// read when a turn sends it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<Picture>,
}

impl Message {
    pub fn person(text: impl Into<String>) -> Self {
        Self {
            speaker: Speaker::Person,
            text: text.into(),
            pictures: Vec::new(),
        }
    }

    pub fn agent(text: impl Into<String>) -> Self {
        Self {
            speaker: Speaker::Agent,
            text: text.into(),
            pictures: Vec::new(),
        }
    }
}

/// A picture file sent with a message (ADR-0085). An agent that takes pictures
/// over ACP is sent its bytes; another is told only that one was attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    pub path: PathBuf,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime_type: String,
}

impl Picture {
    /// A picture by its file name's ending; `None` for a kind agents do not take.
    pub fn at(path: impl Into<PathBuf>) -> Option<Self> {
        let path = path.into();
        let ending = path.extension()?.to_str()?.to_ascii_lowercase();
        let mime_type = match ending.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => return None,
        };
        Some(Self {
            path,
            mime_type: mime_type.into(),
        })
    }

    /// The file's size and when it last changed: what tells one reading of it
    /// from the next. `None` when it cannot be read or is too large.
    fn stamp(&self) -> Option<Stamp> {
        let file = std::fs::metadata(&self.path).ok()?;
        // Base64 is four characters for every three bytes.
        if file.len() == 0 || file.len() > (tori::PROMPT_IMAGE_BYTES / 4 * 3) as u64 {
            return None;
        }
        Some((file.len(), file.modified().ok()))
    }

    /// The file as Tori sends it; `None` when it cannot be read or is too large.
    fn load(&self) -> Option<PromptImage> {
        use base64::Engine;
        self.stamp()?;
        let bytes = std::fs::read(&self.path).ok()?;
        Some(PromptImage {
            mime_type: self.mime_type.clone(),
            data: base64::engine::general_purpose::STANDARD
                .encode(bytes)
                .into(),
        })
    }
}

type Stamp = (u64, Option<std::time::SystemTime>);

/// Pictures already read and encoded, by file. One is read again only when its
/// file changed. It holds the latest [`tori::PROMPT_IMAGES`] a conversation
/// sends, and is never saved.
#[derive(Debug, Clone, Default)]
struct Encoded(BTreeMap<PathBuf, (Stamp, PromptImage)>);

/// The agent, and optionally its model and effort, for the next turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl Choice {
    pub fn agent(agent: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            ..Self::default()
        }
    }
}

/// The agent's session this conversation can resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Session {
    agent: String,
    id: String,
    /// The instructions the session was given; a change is sent with the next turn.
    instructions: String,
    /// How many transcript messages the session has seen.
    seen: usize,
}

/// An agent started ahead of a turn by [`Chat::prepare`], for [`Chat::adopt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The session the conversation had when it was prepared.
    was: Option<String>,
    agent: String,
    session: String,
}

/// How a turn ended.
#[derive(Debug)]
pub enum Reply {
    /// The agent answered; its text is now the transcript's last message.
    Answered { text: String, summary: TurnSummary },
    /// The turn was cancelled. What the agent said is not kept; the person's
    /// message is, and the next turn answers it.
    Stopped { summary: TurnSummary },
    /// The turn failed (sign-in, quota, the agent would not start…). The person's
    /// message is kept: [`Chat::answer`] tries again.
    Failed { summary: TurnSummary },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chat {
    repo: PathBuf,
    role: Role,
    choice: Choice,
    /// What the agent is for, sent before the conversation. May change between turns.
    instructions: String,
    transcript: Vec<Message>,
    /// What happened, for an interface.
    thread: Thread,
    session: Option<Session>,
    /// Wall-clock budget of one turn; `None` is Tori's default.
    timeout: Option<Duration>,
    /// Find the files each turn changed. On for a write role.
    artifacts: bool,
    /// ACP session options set before every prompt (Tori's `session_options`).
    #[serde(default)]
    session_options: BTreeMap<String, String>,
    #[serde(skip)]
    encoded: Encoded,
}

impl Chat {
    pub fn new(repo: impl Into<PathBuf>, role: Role, choice: Choice) -> Self {
        Self {
            repo: repo.into(),
            role,
            choice,
            instructions: String::new(),
            transcript: Vec::new(),
            thread: Thread::default(),
            session: None,
            timeout: None,
            artifacts: role == Role::Write,
            session_options: BTreeMap::new(),
            encoded: Encoded::default(),
        }
    }

    /// Set an ACP session option before every prompt, by category, id or name
    /// (`Mode`, `fast`…): Tori's `session_options`. The model and the effort have
    /// their own place in [`Choice`].
    pub fn with_session_option(
        mut self,
        option: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.session_options.insert(option.into(), value.into());
        self
    }

    /// Find (or not) the files each turn changed.
    pub fn with_artifacts(mut self, on: bool) -> Self {
        self.artifacts = on;
        self
    }

    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn choice(&self) -> &Choice {
        &self.choice
    }

    pub fn transcript(&self) -> &[Message] {
        &self.transcript
    }

    pub fn thread(&self) -> &Thread {
        &self.thread
    }

    /// The id of the agent session the next turn resumes, if any.
    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.id.as_str())
    }

    /// Change the agent, model or effort for the next turn. Another agent cannot
    /// resume this one's session: it is given the whole conversation instead.
    pub fn choose(&mut self, choice: Choice) {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.agent != choice.agent)
        {
            self.session = None;
        }
        self.choice = choice;
    }

    /// Replace the instructions. A resumed session is told they changed.
    pub fn instruct(&mut self, instructions: impl Into<String>) {
        self.instructions = instructions.into();
    }

    /// Add the person's message without running a turn (several can wait for
    /// one answer). The thread's new entry is returned, not sent to a callback.
    pub fn push(&mut self, text: impl Into<String>) -> Update {
        self.push_with(text, Vec::new())
    }

    /// [`Self::push`], with pictures for the agent to look at.
    pub fn push_with(&mut self, text: impl Into<String>, pictures: Vec<Picture>) -> Update {
        let text = text.into();
        let update = self.thread.person(&text, &pictures);
        self.transcript.push(Message {
            speaker: Speaker::Person,
            text,
            pictures,
        });
        update
    }

    /// Replace the transcript, for a conversation carried over from elsewhere.
    /// The agent session is dropped: the next turn sends the whole conversation.
    pub fn restore(&mut self, transcript: Vec<Message>) {
        self.thread = Thread::default();
        for message in &transcript {
            match message.speaker {
                Speaker::Person => {
                    self.thread.person(&message.text, &message.pictures);
                }
                Speaker::Agent => {
                    self.thread.begin();
                    self.thread
                        .take(&ProgressEvent::AgentText(message.text.clone()));
                }
            }
        }
        self.transcript = transcript;
        self.session = None;
    }

    /// Start over: no messages, no session.
    pub fn clear(&mut self) {
        self.transcript.clear();
        self.thread = Thread::default();
        self.session = None;
    }

    /// Add the person's message and run a turn to answer it.
    pub async fn say(
        &mut self,
        connector: &dyn AgentConnector,
        text: impl Into<String>,
        cancel: CancelToken,
        mut on_update: impl FnMut(&Thread, Update) + Send,
    ) -> Result<Reply> {
        let added = self.push(text);
        on_update(&self.thread, added);
        self.answer(connector, cancel, on_update).await
    }

    /// [`Self::say`], with pictures for the agent to look at.
    pub async fn say_with(
        &mut self,
        connector: &dyn AgentConnector,
        text: impl Into<String>,
        pictures: Vec<Picture>,
        cancel: CancelToken,
        mut on_update: impl FnMut(&Thread, Update) + Send,
    ) -> Result<Reply> {
        let added = self.push_with(text, pictures);
        on_update(&self.thread, added);
        self.answer(connector, cancel, on_update).await
    }

    /// Start the agent ahead of the next turn, so that turn waits for no start
    /// (ADR-0088): call it when the person opens the conversation. Nothing is
    /// sent to the agent. `None` when the connector keeps no agents or the
    /// agent did not start; the turn itself will say why. Give what comes
    /// back to [`Self::adopt`].
    pub async fn prepare(&self, connector: &dyn AgentConnector) -> Option<Prepared> {
        let request = self.request(CancelToken::new());
        let was = request.resume_session_id.clone();
        let agent = request.agent.clone();
        let session = connector.open_ahead(request).await?;
        Some(Prepared {
            was,
            agent,
            session,
        })
    }

    /// Use the agent [`Self::prepare`] started. `false` when the conversation
    /// moved on meanwhile (a turn ran, or another agent was chosen): then the
    /// prepared agent is left to its wait.
    pub fn adopt(&mut self, prepared: Prepared) -> bool {
        let now = self
            .session
            .as_ref()
            .filter(|s| s.agent == self.choice.agent)
            .map(|s| s.id.clone());
        if now != prepared.was || prepared.agent != self.choice.agent {
            return false;
        }
        if now.as_deref() != Some(prepared.session.as_str()) {
            // A session that has been told nothing yet.
            self.session = Some(Session {
                agent: prepared.agent,
                id: prepared.session,
                instructions: String::new(),
                seen: 0,
            });
        }
        true
    }

    /// Run a turn that answers the person's messages since the agent last spoke.
    /// `on_update` sees every progress event and every change to the thread as
    /// it happens; `cancel` stops the turn.
    pub async fn answer(
        &mut self,
        connector: &dyn AgentConnector,
        cancel: CancelToken,
        mut on_update: impl FnMut(&Thread, Update) + Send,
    ) -> Result<Reply> {
        let started = Instant::now();
        let before = match self.artifacts {
            true => artifacts::snapshot(&self.repo).await,
            false => None,
        };
        let (request, unread) = self.request_with_pictures(cancel).await;
        let (tx, mut rx) = tori::progress_channel();
        self.thread.begin();
        let thread = &mut self.thread;
        let mut take = |event: ProgressEvent| {
            let updates = thread.take(&event);
            on_update(thread, Update::Progress(event));
            for update in updates {
                on_update(thread, update);
            }
        };
        if unread > 0 {
            take(ProgressEvent::Notice(match unread {
                1 => "1 picture was not sent: its file could not be read, or is too large".into(),
                n => format!(
                    "{n} pictures were not sent: their files could not be read, or are too large"
                ),
            }));
        }
        let result = {
            let turn = connector.run_turn(request, tx);
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    summary = &mut turn => break summary,
                    Some(event) = rx.recv() => take(event),
                }
            }
        };
        while let Ok(event) = rx.try_recv() {
            take(event);
        }
        let summary = result?;
        let changed = match (&before, self.artifacts) {
            (Some(before), true) => match artifacts::snapshot(&self.repo).await {
                Some(after) => artifacts::changes(&self.repo, before, &after).await,
                None => Vec::new(),
            },
            _ => Vec::new(),
        };
        let text = self.thread.last_answer();
        let reply = self.settle(summary, text);
        let (outcome, summary) = match &reply {
            Reply::Answered { summary, .. } => (Outcome::Answered, summary),
            Reply::Stopped { summary } => (Outcome::Stopped, summary),
            Reply::Failed { summary } => (Outcome::Failed, summary),
        };
        let end = TurnEnd {
            outcome,
            agent: summary
                .agent
                .clone()
                .unwrap_or_else(|| self.choice.agent.clone()),
            model: summary
                .model
                .clone()
                .or_else(|| self.thread.model().map(str::to_string)),
            tokens: summary.accounted_tokens(),
            cost_usd: summary.accounted_cost(),
            seconds: started.elapsed().as_secs_f64(),
            error: summary.error.clone(),
            artifacts: changed,
        };
        for update in self.thread.end(end) {
            on_update(&self.thread, update);
        }
        Ok(reply)
    }

    /// The request for the next turn.
    fn request(&self, cancel: CancelToken) -> TurnRequest {
        let resume = self
            .session
            .as_ref()
            .filter(|s| s.agent == self.choice.agent);
        TurnRequest {
            // Always set: the session is retained for the next turn (Tori closes it otherwise).
            continuation_prompt: Some(self.continuation(resume)),
            repo: self.repo.clone(),
            agent: self.choice.agent.clone(),
            model: self.choice.model.clone(),
            effort: self.choice.effort.clone(),
            session_options: self.session_options.clone(),
            timeout: self.timeout,
            prompt: self.full_prompt(),
            permission: self.role.permission(),
            live_session_path: None,
            live_session_role: None,
            resume_session_id: resume.map(|s| s.id.clone()),
            cancel: Some(cancel),
            keep_open: None,
            images: Default::default(),
        }
    }

    /// The request with its pictures, and how many of those the next prompt
    /// would carry could not be read. A file is read and encoded once, off the
    /// async thread; after that a turn only looks at its size and date.
    async fn request_with_pictures(&mut self, cancel: CancelToken) -> (TurnRequest, usize) {
        let mut request = self.request(cancel);
        let seen = match &request.resume_session_id {
            Some(_) => self.session.as_ref().map_or(0, |s| s.seen),
            None => 0,
        };
        // The latest pictures of the conversation, and where the unseen ones begin.
        let all: Vec<(usize, Picture)> = self
            .transcript
            .iter()
            .enumerate()
            .flat_map(|(ix, m)| m.pictures.iter().map(move |p| (ix, p.clone())))
            .collect();
        let kept = all[all.len().saturating_sub(tori::PROMPT_IMAGES)..].to_vec();
        let known = std::mem::take(&mut self.encoded.0);
        let read = tokio::task::spawn_blocking(move || {
            let mut known = known;
            let mut now = BTreeMap::new();
            let images: Vec<(usize, Option<PromptImage>)> = kept
                .into_iter()
                .map(|(ix, picture)| {
                    let image = picture.stamp().and_then(|stamp| {
                        let image = match known.remove(&picture.path) {
                            Some((was, image)) if was == stamp => image,
                            _ => picture.load()?,
                        };
                        now.insert(picture.path.clone(), (stamp, image.clone()));
                        Some(image)
                    });
                    (ix, image)
                })
                .collect();
            (images, now)
        })
        .await;
        let Ok((images, now)) = read else {
            return (request, 0);
        };
        self.encoded.0 = now;
        let mut unread = 0;
        for (ix, image) in images {
            match image {
                Some(image) => {
                    if ix >= seen {
                        request.images.continuation.push(image.clone());
                    }
                    request.images.full.push(image);
                }
                None if ix >= seen => unread += 1,
                None => {}
            }
        }
        (request, unread)
    }

    /// The whole conversation, for a new session.
    fn full_prompt(&self) -> String {
        let mut prompt = String::new();
        if !self.instructions.trim().is_empty() {
            prompt.push_str(self.instructions.trim_end());
            prompt.push_str("\n\n");
        }
        prompt.push_str("## The conversation so far\n");
        for message in &self.transcript {
            prompt.push_str(match message.speaker {
                Speaker::Person => "\nThe person:\n",
                Speaker::Agent => "\nYou:\n",
            });
            prompt.push_str(message.text.trim());
            prompt.push('\n');
            prompt.push_str(&attached(&message.pictures, "\n"));
        }
        prompt.push_str("\nAnswer the person's last message now.\n");
        prompt
    }

    /// What a resumed session is sent: changed instructions, then what the person
    /// said since the agent last saw the conversation.
    fn continuation(&self, resume: Option<&Session>) -> String {
        let Some(session) = resume else {
            return self.full_prompt();
        };
        let mut prompt = String::new();
        if session.instructions != self.instructions && !self.instructions.trim().is_empty() {
            prompt.push_str("Your instructions have changed. From now on they are:\n\n");
            prompt.push_str(self.instructions.trim_end());
            prompt.push_str("\n\n---\n\n");
        }
        let new: Vec<&Message> = self
            .transcript
            .iter()
            .skip(session.seen)
            .filter(|m| m.speaker == Speaker::Person)
            .collect();
        for (ix, message) in new.iter().enumerate() {
            if ix > 0 {
                prompt.push_str("\n\n");
            }
            prompt.push_str(message.text.trim());
            prompt.push_str(&attached(&message.pictures, ""));
        }
        prompt
    }

    /// Record how the turn ended.
    fn settle(&mut self, summary: TurnSummary, text: String) -> Reply {
        let agent = summary
            .agent
            .clone()
            .unwrap_or_else(|| self.choice.agent.clone());
        let stopped = summary.error_kind == Some(TurnErrorKind::Cancelled);
        if summary.is_error || stopped {
            // The session, if one opened, is kept: Tori does not close a failed or
            // cancelled turn's session. The person's messages are sent again.
            if let Some(id) = summary.session_id.clone() {
                let seen = self.session.as_ref().map_or(0, |s| s.seen);
                self.session = Some(Session {
                    agent,
                    id,
                    instructions: self.instructions.clone(),
                    seen,
                });
            }
            return if stopped {
                Reply::Stopped { summary }
            } else {
                Reply::Failed { summary }
            };
        }
        self.transcript.push(Message::agent(text.clone()));
        self.session = summary.session_id.clone().map(|id| Session {
            agent,
            id,
            instructions: self.instructions.clone(),
            seen: self.transcript.len(),
        });
        Reply::Answered { text, summary }
    }
}

/// The line that tells an agent a message came with pictures, so one that was
/// sent none (it takes no pictures) can say it did not see them.
fn attached(pictures: &[Picture], end: &str) -> String {
    match pictures.len() {
        0 => String::new(),
        1 => format!("\n[1 picture came with this message]{end}"),
        n => format!("\n[{n} pictures came with this message]{end}"),
    }
}

/// One line saying what the agent is doing, from its progress events: reading a
/// file, thinking, writing. At most one line every [`Activity::EVERY`], so a
/// window or a terminal is not flooded.
#[derive(Debug)]
pub struct Activity {
    agent: String,
    thought: String,
    said: Option<Instant>,
}

impl Activity {
    pub const EVERY: Duration = Duration::from_millis(400);

    pub fn new(agent: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            thought: String::new(),
            said: None,
        }
    }

    fn due(&mut self) -> bool {
        let due = self.said.is_none_or(|said| said.elapsed() >= Self::EVERY);
        if due {
            self.said = Some(Instant::now());
        }
        due
    }

    /// The line for this event, when there is a new one to show.
    pub fn take(&mut self, event: &ProgressEvent) -> Option<String> {
        let agent = &self.agent;
        match event {
            ProgressEvent::AgentText(_) => {
                self.thought.clear();
                self.due().then(|| format!("{} is writing", self.agent))
            }
            ProgressEvent::Thought(chunk) => {
                self.thought.push_str(chunk);
                if !self.due() {
                    return None;
                }
                Some(format!(
                    "{} is thinking: {}",
                    self.agent,
                    last_words(&self.thought, 70)
                ))
            }
            ProgressEvent::ToolCall(call) if call.started => {
                let title = call.title.clone()?;
                self.said = Some(Instant::now());
                // A bare "Read" says more with the file it reads.
                let file = call
                    .locations
                    .as_ref()
                    .and_then(|locations| locations.first())
                    .and_then(|location| std::path::Path::new(&location.path).file_name())
                    .map(|name| name.to_string_lossy().into_owned());
                Some(match file {
                    Some(file) if !title.contains(&file) => format!("{agent}: {title} {file}"),
                    _ => format!("{agent}: {title}"),
                })
            }
            _ => None,
        }
    }
}

/// The end of `text`, at most `max` characters, starting on a word.
pub fn last_words(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = flat.chars().count();
    if count <= max {
        return flat;
    }
    let tail: String = flat.chars().skip(count - max).collect();
    match tail.split_once(' ') {
        Some((_, rest)) if !rest.is_empty() => format!("…{rest}"),
        _ => format!("…{tail}"),
    }
}

/// The body of the first fenced block named `name` (```` ```name ````) in an
/// answer, for agents asked to answer with structured blocks.
pub fn fenced<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("```{name}");
    let mut start = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        match start {
            None if trimmed == open => start = Some(offset + line.len()),
            Some(body) if trimmed == "```" => return Some(&text[body..offset]),
            _ => {}
        }
        offset += line.len();
    }
    start.map(|body| &text[body..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tori::StopReason;

    /// Answers each turn from a list and records the requests it was sent.
    #[derive(Default, Clone)]
    struct Agent {
        replies: Arc<Mutex<Vec<TurnSummary>>>,
        text: Arc<Mutex<Vec<String>>>,
        seen: Arc<Mutex<Vec<TurnRequest>>>,
        wait: bool,
        /// The session it opens ahead of a turn, when it keeps agents.
        ahead: Option<String>,
    }

    impl Agent {
        fn answering(answers: &[(&str, &str)]) -> Self {
            let agent = Self::default();
            for (session, text) in answers.iter().rev() {
                agent.replies.lock().unwrap().push(TurnSummary {
                    session_id: Some(session.to_string()),
                    stop_reason: Some(StopReason::EndTurn),
                    ..TurnSummary::default()
                });
                agent.text.lock().unwrap().push(text.to_string());
            }
            agent
        }
        fn requests(&self) -> Vec<TurnRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl AgentConnector for Agent {
        async fn run_turn(
            &self,
            req: TurnRequest,
            events: tokio::sync::mpsc::Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            self.seen.lock().unwrap().push(req.clone());
            if self.wait {
                let _ = events
                    .send(ProgressEvent::AgentText("half an".into()))
                    .await;
                req.cancel.expect("token").cancelled().await;
                return Ok(TurnSummary {
                    is_error: true,
                    error_kind: Some(TurnErrorKind::Cancelled),
                    session_id: Some("s-cancelled".into()),
                    ..TurnSummary::default()
                });
            }
            let text = self.text.lock().unwrap().pop().unwrap_or_default();
            for word in text.split_inclusive(' ') {
                let _ = events.send(ProgressEvent::AgentText(word.into())).await;
            }
            Ok(self.replies.lock().unwrap().pop().unwrap_or_default())
        }
        async fn open_ahead(&self, _req: TurnRequest) -> Option<String> {
            self.ahead.clone()
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(self.clone())
        }
    }

    #[tokio::test]
    async fn a_prepared_agent_is_the_one_the_first_turn_uses() {
        // A connector that keeps no agents prepares nothing.
        let plain = Agent::answering(&[("s1", "Hello.")]);
        assert_eq!(chat(Role::Read).prepare(&plain).await, None);

        let mut agent = Agent::answering(&[("s7", "Hello."), ("s7", "Yes.")]);
        agent.ahead = Some("s7".into());
        let mut chat = chat(Role::Read);
        let prepared = chat.prepare(&agent).await.unwrap();
        assert!(chat.adopt(prepared.clone()));
        assert_eq!(chat.session_id(), Some("s7"));
        say(&mut chat, &agent, "Hi").await;
        let sent = agent.requests();
        // The turn resumes the prepared session, and still carries everything:
        // the session has been told nothing.
        assert_eq!(sent[0].resume_session_id.as_deref(), Some("s7"));
        assert!(sent[0].prompt.contains("You help plan.") && sent[0].prompt.contains("Hi"));
        let short = sent[0].continuation_prompt.clone().unwrap();
        assert!(
            short.contains("You help plan.") && short.contains("Hi"),
            "{short}"
        );

        // Prepared again, it is the same session, and nothing is said twice.
        let again = chat.prepare(&agent).await.unwrap();
        assert!(chat.adopt(again));
        say(&mut chat, &agent, "Sure?").await;
        assert_eq!(
            agent.requests()[1].continuation_prompt.as_deref(),
            Some("Sure?")
        );

        // A conversation that moved on does not take what was prepared before.
        assert!(!chat.adopt(prepared));
        chat.choose(Choice::agent("codex"));
        let late = Prepared {
            was: None,
            agent: "claude".into(),
            session: "s9".into(),
        };
        assert!(!chat.adopt(late));
    }

    fn chat(role: Role) -> Chat {
        Chat::new(".", role, Choice::agent("claude")).with_instructions("You help plan.")
    }

    async fn say(chat: &mut Chat, agent: &Agent, text: &str) -> Reply {
        chat.say(agent, text, CancelToken::new(), |_, _| {})
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn pictures_go_with_the_message_that_brought_them() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.PNG");
        std::fs::write(&png, b"\x89PNG").unwrap();
        let gone = dir.path().join("gone.jpg");
        assert!(Picture::at(dir.path().join("notes.txt")).is_none());
        let pictures = vec![Picture::at(&png).unwrap(), Picture::at(&gone).unwrap()];

        let agent = Agent::answering(&[("s1", "A fish."), ("s1", "Yes."), ("s1", "Still.")]);
        let mut chat = chat(Role::Read);
        let mut notices = Vec::new();
        chat.say_with(
            &agent,
            "What is this?",
            pictures,
            CancelToken::new(),
            |t, u| {
                if let Update::Added(ix) = u {
                    if let Entry::Notice(n) = &t.entries()[ix] {
                        notices.push(n.clone());
                    }
                }
            },
        )
        .await
        .unwrap();
        say(&mut chat, &agent, "Sure?").await;

        let sent = agent.requests();
        // A new session: the picture, as base64, and a line that says it came.
        assert_eq!(sent[0].images.full.len(), 1);
        assert_eq!(sent[0].images.full[0].mime_type, "image/png");
        assert_eq!(&*sent[0].images.full[0].data, "iVBORw==");
        assert!(sent[0]
            .prompt
            .contains("What is this?\n\n[2 pictures came with this message]"));
        assert_eq!(
            notices,
            vec!["1 picture was not sent: its file could not be read, or is too large"]
        );
        // The resumed session has seen it; a replacement session would get it again.
        assert!(sent[1].images.continuation.is_empty());
        assert_eq!(sent[1].images.full.len(), 1);
        // It was read and encoded once: the second turn sends the same bytes.
        assert!(std::sync::Arc::ptr_eq(
            &sent[0].images.full[0].data,
            &sent[1].images.full[0].data
        ));
        // A file that changed is read again.
        std::fs::write(&png, b"\x89PNG-new").unwrap();
        say(&mut chat, &agent, "And now?").await;
        let sent = agent.requests();
        assert_ne!(sent[2].images.full[0].data, sent[1].images.full[0].data);
        // The thread and the kept chat name the files, not their bytes.
        assert!(matches!(
            &chat.thread().entries()[0],
            Entry::Person { pictures, .. } if pictures == &vec![png.clone(), gone.clone()]
        ));
        let kept = serde_json::to_string(&chat).unwrap();
        assert!(kept.contains("shot.PNG") && !kept.contains("iVBORw"));
        // A chat kept before pictures existed still opens.
        let old = r#"{"speaker":"Person","text":"hi"}"#;
        assert!(serde_json::from_str::<Message>(old)
            .unwrap()
            .pictures
            .is_empty());
    }

    /// Security sensor (`crates/tori/SECURITY.md`): the permission follows the
    /// role the program chose, and nothing else.
    #[test]
    fn the_role_decides_the_permission() {
        let read = chat(Role::Read).request(CancelToken::new());
        assert!(matches!(read.permission, PermissionMode::ApproveReads));
        let write = chat(Role::Write).request(CancelToken::new());
        assert!(matches!(write.permission, PermissionMode::ApproveAll));
        assert!(read.live_session_path.is_none(), "a chat writes no file");
    }

    #[tokio::test]
    async fn the_first_turn_sends_everything_and_keeps_the_session() {
        let agent = Agent::answering(&[("s1", "Hello there.")]);
        let mut chat = chat(Role::Read);
        let reply = say(&mut chat, &agent, "Hi").await;
        let Reply::Answered { text, .. } = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(text, "Hello there.");
        let sent = &agent.requests()[0];
        assert!(sent.resume_session_id.is_none());
        assert!(sent.prompt.starts_with("You help plan."));
        assert!(sent.prompt.contains("The person:\nHi\n"));
        assert!(
            sent.continuation_prompt.is_some(),
            "the session is retained for the next turn"
        );
        assert_eq!(chat.session_id(), Some("s1"));
        assert_eq!(chat.transcript().len(), 2);
    }

    #[tokio::test]
    async fn a_later_turn_resumes_and_sends_only_what_is_new() {
        let agent = Agent::answering(&[("s1", "One."), ("s1", "Two.")]);
        let mut chat = chat(Role::Read);
        say(&mut chat, &agent, "first").await;
        chat.push("second");
        say(&mut chat, &agent, "third").await;
        let sent = &agent.requests()[1];
        assert_eq!(sent.resume_session_id.as_deref(), Some("s1"));
        assert_eq!(sent.continuation_prompt.as_deref(), Some("second\n\nthird"));
        // If the agent lost the session, the full prompt carries the conversation.
        assert!(sent.prompt.contains("first") && sent.prompt.contains("You:\nOne."));
    }

    #[tokio::test]
    async fn changed_instructions_are_sent_to_a_resumed_session() {
        let agent = Agent::answering(&[("s1", "One."), ("s1", "Two.")]);
        let mut chat = chat(Role::Read);
        say(&mut chat, &agent, "first").await;
        chat.instruct("You now build.");
        say(&mut chat, &agent, "go").await;
        let sent = agent.requests()[1].continuation_prompt.clone().unwrap();
        assert!(sent.starts_with("Your instructions have changed"), "{sent}");
        assert!(sent.contains("You now build.") && sent.ends_with("go"));
    }

    #[tokio::test]
    async fn another_agent_gets_the_whole_conversation() {
        let agent = Agent::answering(&[("s1", "One."), ("s9", "Two.")]);
        let mut chat = chat(Role::Read);
        say(&mut chat, &agent, "first").await;
        chat.choose(Choice::agent("codex"));
        assert_eq!(chat.session_id(), None);
        say(&mut chat, &agent, "again").await;
        let sent = &agent.requests()[1];
        assert_eq!(sent.agent, "codex");
        assert!(sent.resume_session_id.is_none());
        assert_eq!(sent.continuation_prompt.as_ref(), Some(&sent.prompt));
        assert!(sent.prompt.contains("You:\nOne.") && sent.prompt.contains("again"));
    }

    #[tokio::test]
    async fn another_model_of_the_same_agent_keeps_the_session() {
        let agent = Agent::answering(&[("s1", "One."), ("s1", "Two.")]);
        let mut chat = chat(Role::Read);
        say(&mut chat, &agent, "first").await;
        chat.choose(Choice {
            agent: "claude".into(),
            model: Some("haiku".into()),
            effort: None,
        });
        say(&mut chat, &agent, "faster").await;
        let sent = &agent.requests()[1];
        assert_eq!(sent.resume_session_id.as_deref(), Some("s1"));
        assert_eq!(sent.model.as_deref(), Some("haiku"));
    }

    #[tokio::test]
    async fn a_stopped_turn_keeps_the_question_and_sends_it_again() {
        let waiting = Agent {
            wait: true,
            ..Agent::default()
        };
        let mut chat = chat(Role::Read);
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let reply = tokio::join!(chat.say(&waiting, "slow one", cancel, |_, _| {}), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stop.cancel();
        })
        .0
        .unwrap();
        assert!(matches!(reply, Reply::Stopped { .. }), "{reply:?}");
        assert_eq!(chat.transcript().len(), 1, "half an answer is not kept");
        assert_eq!(chat.session_id(), Some("s-cancelled"));

        let agent = Agent::answering(&[("s-cancelled", "Done.")]);
        let reply = chat
            .answer(&agent, CancelToken::new(), |_, _| {})
            .await
            .unwrap();
        assert!(matches!(reply, Reply::Answered { .. }));
        let sent = &agent.requests()[0];
        assert_eq!(sent.continuation_prompt.as_deref(), Some("slow one"));
    }

    #[tokio::test]
    async fn a_failed_turn_is_reported_and_kept_for_a_retry() {
        let agent = Agent::default();
        agent.replies.lock().unwrap().push(TurnSummary {
            is_error: true,
            error: Some("Free usage limit reached".into()),
            ..TurnSummary::default()
        });
        let mut chat = chat(Role::Write);
        let reply = say(&mut chat, &agent, "build it").await;
        let Reply::Failed { summary } = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(summary.error.as_deref(), Some("Free usage limit reached"));
        assert_eq!(chat.transcript().len(), 1);
        assert_eq!(chat.session_id(), None);
    }

    #[tokio::test]
    async fn the_thread_follows_the_turn_and_its_end() {
        let agent = Agent::answering(&[("s1", "Hello there.")]);
        let mut chat = chat(Role::Read);
        let mut seen = Vec::new();
        chat.say(&agent, "Hi", CancelToken::new(), |thread, update| {
            if !matches!(update, Update::Progress(_)) {
                seen.push((format!("{update:?}"), thread.entries().len()));
            }
        })
        .await
        .unwrap();
        let entries = chat.thread().entries();
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert!(matches!(&entries[0], Entry::Person { text, .. } if text == "Hi"));
        assert!(matches!(&entries[1], Entry::Agent { text, .. } if text == "Hello there."));
        let Entry::End(end) = &entries[2] else {
            panic!("{entries:?}")
        };
        assert_eq!(end.outcome, Outcome::Answered);
        assert!(end.artifacts.is_empty(), "a read role takes no snapshot");
        assert_eq!(seen.first().unwrap().0, "Added(0)");
        assert_eq!(seen.last().unwrap().0, "Added(2)");
    }

    /// Writes a file during its turn, like an agent with an edit tool.
    struct Writer(PathBuf);

    #[async_trait::async_trait]
    impl AgentConnector for Writer {
        async fn run_turn(
            &self,
            _req: TurnRequest,
            events: tokio::sync::mpsc::Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            std::fs::write(self.0.join("page.html"), "<h1>hi</h1>\n").unwrap();
            let _ = events
                .send(ProgressEvent::AgentText("Wrote the page.".into()))
                .await;
            Ok(TurnSummary {
                session_id: Some("s1".into()),
                stop_reason: Some(StopReason::EndTurn),
                ..TurnSummary::default()
            })
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(Writer(self.0.clone()))
        }
    }

    #[tokio::test]
    async fn a_write_turn_ends_with_the_files_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-q"]);
        let mut chat = Chat::new(dir.path(), Role::Write, Choice::agent("claude"));
        chat.say(
            &Writer(dir.path().into()),
            "make a page",
            CancelToken::new(),
            |_, _| {},
        )
        .await
        .unwrap();
        let Some(Entry::End(end)) = chat.thread().entries().last() else {
            panic!()
        };
        assert_eq!(end.artifacts.len(), 1, "{:?}", end.artifacts);
        assert_eq!(end.artifacts[0].path, "page.html");
        assert_eq!(end.artifacts[0].change, Change::Added);
    }

    #[test]
    fn a_chat_is_kept_and_read_back() {
        let mut chat = chat(Role::Read);
        chat.push("hello");
        let json = serde_json::to_string(&chat).unwrap();
        let back: Chat = serde_json::from_str(&json).unwrap();
        assert_eq!(back.transcript(), chat.transcript());
        assert_eq!(back.role(), Role::Read);
    }

    #[test]
    fn activity_names_the_file_and_the_last_thought() {
        let mut activity = Activity::new("claude");
        let line = activity.take(&ProgressEvent::Thought(
            "I should look at the routes before I answer".into(),
        ));
        assert_eq!(
            line.as_deref(),
            Some("claude is thinking: I should look at the routes before I answer")
        );
        // Within the interval nothing new is said.
        assert!(activity
            .take(&ProgressEvent::AgentText("x".into()))
            .is_none());
    }

    #[test]
    fn a_fenced_block_is_found_by_name() {
        let text = "Here.\n```koi-plan\n- one\n- two\n```\nAfter.";
        assert_eq!(fenced(text, "koi-plan"), Some("- one\n- two\n"));
        assert_eq!(fenced(text, "koi-other"), None);
        assert_eq!(fenced("```koi-plan\nhalf", "koi-plan"), Some("half"));
    }

    #[test]
    fn last_words_starts_on_a_word() {
        assert_eq!(last_words("short", 70), "short");
        assert_eq!(last_words("one two three four", 9), "…four");
        assert_eq!(last_words("short\nthought", 70), "short thought");
        assert_eq!(
            last_words("I will read the template first and then the routes", 20),
            "…and then the routes"
        );
    }
}
