# 0086 — An agent kept between the turns of a conversation

Status: accepted. Builds on [ADR-0084](0084-chat-a-conversation-over-tori.md) (the chat) and
[ADR-0085](0085-a-chat-for-other-programs.md) (its pieces for other programs). Keeps
[ADR-0073](0073-agents-from-the-acp-registry.md) (the caller resolves the launch) and
[ADR-0068](0068-acp-v1-correctness-graceful-cancel-and-close-policy.md)'s stops.

## Context

Every turn started the agent's adapter, did the ACP handshake, resumed the session, and shut the
adapter down. In a run that is right: turns are minutes apart and nothing should outlive one. In
a conversation it is the wait before every answer. Measured from a canvas program's chat, with
each agent confined, the time to the first word of a second message was 4 to 20 seconds, most of
it before the prompt was even sent.

Three smaller costs grew with the conversation: every turn read and encoded every picture again,
taking an answer apart read all of it for each piece that arrived, and listing conversations
built each one in full to show its title.

## Decision

- **Tori can keep an adapter after a turn.** `NativeAcpConnector::keeping_agents(idle)` makes a
  connector that, after a turn that ended well in a session that will be continued
  (`continuation_prompt` set), keeps the adapter running with its session open. The next turn
  that resumes that session, for the same agent and folder, is sent to it: nothing is started and
  nothing is opened, and the short prompt is sent as to a resumed session. Model, effort and
  session options are set again each turn, and each turn has its own permission posture, budget
  and cancel.
- **Bounded.** At most `KEPT_AGENTS` (4) adapters are kept by a connector; one more lets the
  oldest go. One waits at most `idle` for its next turn, never more than `KEEP_IDLE_MAX` (30
  minutes). A turn that fails, is stopped or is not to be continued keeps nothing.
- **Ended like any other.** An adapter that is let go ends as at the end of a turn: its session is
  closed when that is due and the SDK shuts the process down. Dropping the connector and its
  clones lets all of them go; so does the end of the runtime. During a turn, dropping the turn's
  future still kills the adapter at once, and the hard stop still does after the grace.
- **Off unless asked for.** `NativeAcpConnector::new` is unchanged: one adapter a turn. A run
  keeps none. `yokai chat` keeps its agent for five minutes.
- **The chat's own costs.** `Chat` reads and encodes a picture once and again only when its file
  changes, off the async thread; `PromptImage.data` is shared (`Arc<str>`), not copied.
  `Commands::reader()` reads only the new lines of an answer that grows. `Store::titles()` lists
  conversations without building them.

## Why

- **In Tori, not the chat.** The connection and the process are Tori's, and so are their bounds
  and their end. A caller that held the process itself would have to repeat Tori's stops.
- **Keyed by session, agent and folder.** A kept adapter holds one open session. Handing it a
  turn of another conversation would mix them.
- **A wait, not forever.** An idle agent holds memory and a login. Five minutes covers a person
  reading an answer and typing the next message.
- **The turn's events end with the turn.** A kept adapter must not hold the events of a finished
  turn open: a caller that reads them to their end would wait for the adapter instead.

## Consequences

- With `keeping_agents`, a process started by one turn outlives it, for at most `idle`. A program
  that must leave nothing running drops its connector, or does not ask for this.
- A kept adapter is used again only on the runtime that started it. A program that makes a
  runtime for each turn keeps nothing past it: it needs one runtime for its turns.
- What comes from the adapter between two turns belongs to no turn and is dropped; a permission
  request then is answered `cancelled`.
- `PromptImage.data` is `Arc<str>`, not `String`.
- [ADR-0088](0088-an-agent-opened-ahead-of-its-first-turn.md) opens an agent ahead of its first
  turn, so the first message does not wait either.
- Measured in the same program, the first word of a second message came after 1.3 to 3.7 seconds
  (Claude, Codex, OpenCode, Antigravity), with no time spent opening the session.
