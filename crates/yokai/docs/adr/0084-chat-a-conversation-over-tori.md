# 0084 — Chat: a conversation over Tori

Status: accepted. Builds on [ADR-0076](0076-one-off-agent-turn.md) (`yokai turn`), which left
follow-up turns for later, and on [ADR-0066](0066-autonomous-permission-and-non-retention.md)
(posture fixed per role), [ADR-0041](0041-tui-resume-after-abort.md) and
[ADR-0050](0050-token-savings.md) (sessions Tori retains and resumes).

## Context

Tori runs one turn and has no chat: a conversation is a loop of turns. That loop existed only
inside one interface: it kept the transcript, resent all of it every turn in a new session,
streamed what the agent was doing, cancelled on request and, when a turn failed, said why and
offered ways out. None of it belonged to that interface, and none of it could be reused by
another one. Zed's ACP client (`acp_thread`) showed the other half: a thread of
entries (messages, thinking, tool calls with their state and diffs) that any interface follows,
independent of the one that draws it.

## Decision

- **`yokai::chat::Chat`** is the conversation. It keeps a transcript, the agent's session and a
  [`Thread`]. Each turn sets `continuation_prompt`, so Tori retains the session, and the next
  turn resumes it (`resume_session_id`) and sends only what the person said since, plus the
  instructions when they changed. `prompt` is always the whole conversation: when the session
  cannot be resumed (another agent, an agent that cannot resume or load, a lost session) Tori
  opens a new one with it. Another model of the same agent keeps the session; another agent
  does not.
- **The role is the program's.** `Role::Read` is `ApproveReads`, `Role::Write` is `ApproveAll`,
  chosen in code. There is no user option (ADR-0066).
- **The thread is what happened.** Entries: the person's messages, the agent's text and thinking,
  each tool call folded by id (title, kind, state, files, output, diffs), the plan, Tori's
  notices, and each turn's end (outcome, agent, model, tokens, cost, time, error, files changed).
  Changes arrive as `Update`s (`Added`, `Changed`, `Cut`, and the raw `Progress` event). It holds
  no interface type and serializes.
- **Stopped and failed turns keep the question.** What the agent said in a stopped turn is not in
  the transcript; the person's message is, and `answer` sends it again.
- **Artifacts.** For a write role, the working tree is written as a Git tree before and after each
  turn through a temporary index (`git add -A`, `git write-tree` with `GIT_INDEX_FILE`), and the
  two are compared: every file added, changed or deleted, with line counts and a sanitized patch.
  The person's index, branch and files are untouched.
- **Diagnosis.** `chat::diagnose` turns a failed turn's error (or a run's halt code and a probe
  turn) into a cause, a sentence and ways out (another model, another agent, more effort, signing
  in, trying again).
- **`yokai chat <agent> [message]`** is the terminal client: a write role like `yokai turn`; each
  line a message; `/agent`, `/model`, `/effort`, `/retry`, `/new`, `/exit`; other `/` lines go to
  the agent; Ctrl-C stops the turn. Each turn ends with the `yokai turn` verdict line and the files
  it changed; a failure prints the diagnosis with the command for each way out.

## Why

- One reusable loop for every interface: the terminal and whatever comes next follow the same
  thread instead of each folding Tori's events again.
- Resuming the session spares the agent rereading the conversation every turn; the full prompt
  keeps the conversation when it cannot be resumed.
- A Git tree per snapshot sees what a command wrote, not only what an edit tool reported, and a
  commit the agent made during the turn does not hide its changes.

## Consequences

- Sessions are retained by the agent after each turn; agents keep them in their own stores.
- A snapshot hashes changed and untracked files into Git's object store (loose objects Git
  collects as garbage). `.gitignore`d files are not seen; outside Git there are no artifacts.
- Not yet: images (sent since [ADR-0085](0085-a-chat-for-other-programs.md)) and mentions in the person's message, a live terminal
  and client file access (Tori advertises neither), asking the person for permission (ADR-0066),
  and rewinding to an earlier message.
