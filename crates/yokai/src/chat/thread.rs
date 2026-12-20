//! What happened in a conversation, as entries any interface can show (ADR-0084).
//!
//! The transcript is what the agent is told; the thread is what happened: the
//! person's messages, the agent's text and thinking, each tool call with its
//! state, files and diffs, the agent's plan, Tori's notices, and the end of every
//! turn with its cost and the files it changed. It is built from Tori's progress
//! events, holds no interface type, and serializes, so a window, a terminal or a
//! file can follow it.
//!
//! Each change is reported as an [`Update`]: an entry was added or changed, or
//! the entries were cut back (a failed attempt the agent restarted).

use super::artifacts::Artifact;
use super::Picture;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tori::{PlanStatus, ProgressEvent, ToolCallEvent, ToolContent, ToolStatus};

/// What changed in the thread.
#[derive(Debug, Clone)]
pub enum Update {
    /// The progress event as it arrived, before the thread took it.
    Progress(ProgressEvent),
    Added(usize),
    Changed(usize),
    /// Entries from this index on were removed.
    Cut(usize),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Entry {
    Person {
        text: String,
        /// The pictures sent with it, as the files the caller named.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pictures: Vec<PathBuf>,
    },
    /// The agent's words and its thinking, until a tool call or a plan comes between.
    Agent {
        text: String,
        thought: String,
    },
    Tool(Tool),
    /// The agent's plan, as last sent in this turn.
    Plan(Vec<PlanItem>),
    /// Something Tori said about the turn (a cancel sent, an option skipped…).
    Notice(String),
    /// A turn ended.
    End(TurnEnd),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolState {
    Pending,
    Running,
    Done,
    Failed,
    /// The turn ended before the call finished.
    Cancelled,
}

impl ToolState {
    pub fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

/// A tool call, folded from its start and every update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    pub id: String,
    pub title: String,
    /// `read`, `edit`, `execute`… (ACP's tool kind).
    pub kind: String,
    pub state: ToolState,
    /// The files the call touches.
    pub files: Vec<String>,
    /// Text the tool produced, as the agent reported it (bounded by Tori).
    pub output: String,
    pub diffs: Vec<Diff>,
}

/// A file change as the agent reported it in a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub path: String,
    /// `None` for a new file.
    pub old: Option<String>,
    pub new: String,
    pub old_lines: usize,
    pub new_lines: usize,
    /// Either side was cut by Tori.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanState {
    Pending,
    Running,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub text: String,
    pub state: PlanState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Answered,
    Stopped,
    Failed,
}

/// How a turn ended, what it cost and what it changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnEnd {
    pub outcome: Outcome,
    pub agent: String,
    pub model: Option<String>,
    pub tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub seconds: f64,
    /// The agent's error, when the turn failed.
    pub error: Option<String>,
    /// Files the turn changed in the repository (write roles only).
    pub artifacts: Vec<Artifact>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    entries: Vec<Entry>,
    /// The session's title, when the agent set one.
    title: Option<String>,
    /// Context-window occupancy as last reported: `(used, size)` tokens.
    context: Option<(u64, u64)>,
    /// The model running the current turn, as the agent reported it.
    #[serde(skip)]
    model: Option<String>,
    /// Where the current turn's entries begin.
    #[serde(skip)]
    turn_start: usize,
    /// The current turn's tool calls and plan, by entry index.
    #[serde(skip)]
    tools: HashMap<String, usize>,
    #[serde(skip)]
    plan: Option<usize>,
}

impl Thread {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn context(&self) -> Option<(u64, u64)> {
        self.context
    }

    /// The agent's text of the last turn, as one string.
    pub fn last_answer(&self) -> String {
        let start = self
            .entries
            .iter()
            .rposition(|e| matches!(e, Entry::Person { .. }))
            .map_or(0, |ix| ix + 1);
        self.entries[start..]
            .iter()
            .filter_map(|e| match e {
                Entry::Agent { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn person(&mut self, text: &str, pictures: &[Picture]) -> Update {
        self.entries.push(Entry::Person {
            text: text.into(),
            pictures: pictures.iter().map(|p| p.path.clone()).collect(),
        });
        Update::Added(self.entries.len() - 1)
    }

    pub(crate) fn begin(&mut self) {
        self.turn_start = self.entries.len();
        self.tools.clear();
        self.plan = None;
        self.model = None;
    }

    pub(crate) fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Take one progress event; the updates it caused, if any.
    pub(crate) fn take(&mut self, event: &ProgressEvent) -> Vec<Update> {
        match event {
            ProgressEvent::AgentText(chunk) => self.agent(chunk, false),
            ProgressEvent::Thought(chunk) => self.agent(chunk, true),
            ProgressEvent::ToolCall(call) => vec![self.tool(call)],
            ProgressEvent::Plan(plan) => {
                let items = plan
                    .entries
                    .iter()
                    .map(|e| PlanItem {
                        text: e.content.clone(),
                        state: match e.status {
                            PlanStatus::Pending => PlanState::Pending,
                            PlanStatus::InProgress => PlanState::Running,
                            PlanStatus::Completed => PlanState::Done,
                        },
                    })
                    .collect();
                match self.plan {
                    Some(ix) => {
                        self.entries[ix] = Entry::Plan(items);
                        vec![Update::Changed(ix)]
                    }
                    None => {
                        self.plan = Some(self.entries.len());
                        vec![self.push(Entry::Plan(items))]
                    }
                }
            }
            ProgressEvent::Notice(text) => vec![self.push(Entry::Notice(text.clone()))],
            ProgressEvent::TurnRestarted => {
                // A failed attempt is replaced: what it showed is gone.
                let cut = self.turn_start;
                self.entries.truncate(cut);
                self.tools.clear();
                self.plan = None;
                vec![Update::Cut(cut)]
            }
            ProgressEvent::SessionInfo(info) => {
                if let Some(title) = &info.title {
                    self.title = title.clone();
                }
                Vec::new()
            }
            ProgressEvent::Usage { used, size } => {
                self.context = Some((*used, *size));
                Vec::new()
            }
            ProgressEvent::Model(model) => {
                self.model = Some(model.clone());
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Close the turn: calls still open were cancelled, and the end is added.
    pub(crate) fn end(&mut self, end: TurnEnd) -> Vec<Update> {
        let mut updates = Vec::new();
        for &ix in self.tools.values() {
            if let Entry::Tool(tool) = &mut self.entries[ix] {
                if !tool.state.finished() {
                    tool.state = ToolState::Cancelled;
                    updates.push(Update::Changed(ix));
                }
            }
        }
        updates.sort_by_key(|u| match u {
            Update::Changed(ix) => *ix,
            _ => 0,
        });
        updates.push(self.push(Entry::End(end)));
        updates
    }

    fn push(&mut self, entry: Entry) -> Update {
        self.entries.push(entry);
        Update::Added(self.entries.len() - 1)
    }

    fn agent(&mut self, chunk: &str, thought: bool) -> Vec<Update> {
        let last = self.entries.len().checked_sub(1);
        let open = last.filter(|&ix| ix >= self.turn_start);
        if let Some(ix) = open {
            if let Entry::Agent {
                text,
                thought: thinking,
            } = &mut self.entries[ix]
            {
                if thought { thinking } else { text }.push_str(chunk);
                return vec![Update::Changed(ix)];
            }
        }
        let (text, thinking) = if thought {
            (String::new(), chunk.to_string())
        } else {
            (chunk.to_string(), String::new())
        };
        vec![self.push(Entry::Agent {
            text,
            thought: thinking,
        })]
    }

    fn tool(&mut self, call: &ToolCallEvent) -> Update {
        let ix = match self.tools.get(&call.id) {
            Some(&ix) => ix,
            None => {
                let ix = self.entries.len();
                self.tools.insert(call.id.clone(), ix);
                self.entries.push(Entry::Tool(Tool {
                    id: call.id.clone(),
                    title: String::new(),
                    kind: "other".into(),
                    state: ToolState::Pending,
                    files: Vec::new(),
                    output: String::new(),
                    diffs: Vec::new(),
                }));
                fold(&mut self.entries[ix], call);
                return Update::Added(ix);
            }
        };
        fold(&mut self.entries[ix], call);
        Update::Changed(ix)
    }
}

/// Fold one event of a tool call into its entry: `None` fields are unchanged.
fn fold(entry: &mut Entry, call: &ToolCallEvent) {
    let Entry::Tool(tool) = entry else { return };
    if let Some(title) = &call.title {
        tool.title = title.clone();
    }
    if let Some(kind) = call.kind {
        tool.kind = kind.as_str().into();
    }
    if let Some(status) = call.status {
        tool.state = match status {
            ToolStatus::Pending => ToolState::Pending,
            ToolStatus::InProgress => ToolState::Running,
            ToolStatus::Completed => ToolState::Done,
            ToolStatus::Failed => ToolState::Failed,
        };
    }
    if let Some(locations) = &call.locations {
        tool.files = locations.iter().map(|l| l.path.clone()).collect();
    }
    if let Some(content) = &call.content {
        tool.output.clear();
        tool.diffs.clear();
        for item in content {
            match item {
                ToolContent::Text { text, .. } => {
                    if !tool.output.is_empty() {
                        tool.output.push('\n');
                    }
                    tool.output.push_str(text);
                }
                ToolContent::Diff(d) => tool.diffs.push(Diff {
                    path: d.path.clone(),
                    old: d.old_text.clone(),
                    new: d.new_text.clone(),
                    old_lines: d.old_lines,
                    new_lines: d.new_lines,
                    truncated: d.truncated,
                }),
                ToolContent::Block(_) | ToolContent::Omitted { .. } => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tori::{DiffPreview, PlanEntry, PlanPriority, PlanSnapshot, ToolKind, ToolLocation};

    fn call(id: &str, started: bool, status: ToolStatus) -> ToolCallEvent {
        ToolCallEvent {
            id: id.into(),
            started,
            title: started.then(|| "Edit".into()),
            kind: started.then_some(ToolKind::Edit),
            status: Some(status),
            locations: started.then(|| {
                vec![ToolLocation {
                    path: "src/app.ts".into(),
                    line: None,
                }]
            }),
            content: None,
        }
    }

    #[test]
    fn text_and_thinking_share_an_entry_until_a_tool_comes_between() {
        let mut thread = Thread::default();
        thread.person("hi", &[]);
        thread.begin();
        thread.take(&ProgressEvent::Thought("Let me look.".into()));
        thread.take(&ProgressEvent::AgentText("Looking".into()));
        assert_eq!(thread.entries().len(), 2);
        thread.take(&ProgressEvent::ToolCall(call(
            "t1",
            true,
            ToolStatus::InProgress,
        )));
        let after = thread.take(&ProgressEvent::AgentText("Done.".into()));
        assert!(matches!(after[..], [Update::Added(3)]));
        assert_eq!(thread.last_answer(), "LookingDone.");
    }

    #[test]
    fn a_tool_call_is_folded_by_id_with_its_diff() {
        let mut thread = Thread::default();
        thread.begin();
        thread.take(&ProgressEvent::ToolCall(call(
            "t1",
            true,
            ToolStatus::InProgress,
        )));
        let mut done = call("t1", false, ToolStatus::Completed);
        done.content = Some(vec![ToolContent::Diff(DiffPreview::new(
            "src/app.ts".into(),
            Some("a\n".into()),
            "a\nb\n".into(),
        ))]);
        let updates = thread.take(&ProgressEvent::ToolCall(done));
        assert!(matches!(updates[..], [Update::Changed(0)]));
        let Entry::Tool(tool) = &thread.entries()[0] else {
            panic!()
        };
        assert_eq!(tool.title, "Edit");
        assert_eq!(tool.kind, "edit");
        assert_eq!(tool.state, ToolState::Done);
        assert_eq!(tool.files, ["src/app.ts"]);
        assert_eq!(tool.diffs[0].new_lines, 2);
    }

    #[test]
    fn the_plan_is_replaced_within_a_turn() {
        let mut thread = Thread::default();
        thread.begin();
        let plan = |status| {
            ProgressEvent::Plan(PlanSnapshot {
                entries: vec![PlanEntry {
                    content: "Write the page".into(),
                    priority: PlanPriority::High,
                    status,
                }],
                truncated: false,
            })
        };
        assert!(matches!(
            thread.take(&plan(PlanStatus::InProgress))[..],
            [Update::Added(0)]
        ));
        assert!(matches!(
            thread.take(&plan(PlanStatus::Completed))[..],
            [Update::Changed(0)]
        ));
        assert_eq!(
            thread.entries()[0],
            Entry::Plan(vec![PlanItem {
                text: "Write the page".into(),
                state: PlanState::Done
            }])
        );
    }

    #[test]
    fn the_end_cancels_open_calls() {
        let mut thread = Thread::default();
        thread.begin();
        thread.take(&ProgressEvent::ToolCall(call(
            "t1",
            true,
            ToolStatus::InProgress,
        )));
        let updates = thread.end(TurnEnd {
            outcome: Outcome::Stopped,
            agent: "claude".into(),
            model: None,
            tokens: None,
            cost_usd: None,
            seconds: 1.0,
            error: None,
            artifacts: Vec::new(),
        });
        assert!(matches!(
            updates[..],
            [Update::Changed(0), Update::Added(1)]
        ));
        let Entry::Tool(tool) = &thread.entries()[0] else {
            panic!()
        };
        assert_eq!(tool.state, ToolState::Cancelled);
    }

    #[test]
    fn a_restarted_attempt_is_cut_back() {
        let mut thread = Thread::default();
        thread.person("hi", &[]);
        thread.begin();
        thread.take(&ProgressEvent::AgentText("half".into()));
        let updates = thread.take(&ProgressEvent::TurnRestarted);
        assert!(matches!(updates[..], [Update::Cut(1)]));
        assert_eq!(thread.entries().len(), 1);
    }
}
