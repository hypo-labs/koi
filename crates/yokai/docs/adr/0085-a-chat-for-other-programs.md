# 0085 — A chat for other programs: pictures, commands, a confined read role, a store

Status: accepted. Builds on [ADR-0084](0084-chat-a-conversation-over-tori.md) (the chat) and amends
its "not yet" list: pictures in the person's message are now sent. Keeps
[ADR-0066](0066-autonomous-permission-and-non-retention.md) (posture fixed per role) and
[ADR-0073](0073-agents-from-the-acp-registry.md) (the caller resolves the launch).

## Context

ADR-0084 made the conversation reusable. The first program to use it outside yokai, a canvas with
a chat beside it, still wrote four things of its own that had nothing to do with a canvas:

- The agent could not see a picture. The program copied each one into a folder the agent could
  read and told it the path.
- The agent could not act on the program's work. The program told it to answer with lines of JSON
  in a fenced block and took the answer apart itself.
- `Role::Read` did not hold an agent that never asks for permission. The program wrapped every
  agent in a macOS sandbox.
- A `Chat` is one conversation in memory. The program kept many, saved them and ran several at
  once.

## Decision

- **Pictures.** `TurnRequest.images` carries base64 pictures for the prompt: one list for the full
  prompt and one for the continuation, like the text. Tori sends them after the text only to an
  agent that advertises `promptCapabilities.image`; otherwise it leaves them out and says so in a
  notice. It sends at most 8 a prompt (the latest), each at most 5 MiB of base64, each an
  `image/*` type. Tori reads no file: `Chat::say_with` / `push_with` take `Picture`s (a path and a
  type), and the chat reads each file when a turn sends it. A resumed session is sent only the
  pictures it has not seen; a new one the latest of the whole conversation. A kept chat and the
  thread hold the paths, never the bytes. Every message that brought pictures says so in its text,
  so an agent that was sent none can say it did not see them.
- **Commands** (`chat::commands`). An agent acts on the program by writing one fenced block named
  by the program, one JSON object to a line. `Commands` gives the paragraph that tells the agent
  so and takes an answer apart, also while it is still being written. `Hand` carries each line out
  once through a function of the program's and keeps what could not be done, as a report for the
  agent's next turn. A line is a request the program checks, never an order.
- **A confined read role** (`chat::confine`). `Confined` wraps the caller's resolver and starts
  every agent under `sandbox-exec`: no writes but the agent's own state and temporary files, no
  reads of the folders a person keeps things in, no driving other applications; the network stays
  open. `Limits` adds a writable or a hidden folder. Where there is no such sandbox the agent is
  not started. `Chat::with_session_option` sets an ACP session option every turn, and
  `confine::reading_mode` names each agent's own read-only mode for it.
- **A store** (`chat::store`). `Store` keeps conversations in a folder the program chooses: one
  JSON file each (`0600`, folder `0700`), written whole or not at all, with a title made from the
  person's first message, when it was made and last used, and whether it was put away. `Running`
  holds the turns at work: one per conversation, any number of conversations at once.

None of this changes `yokai chat` or a run. A `Chat` still writes no file unless a program puts it
in a store, and the role is still the program's.

## Why

- **Not MCP for the program's tools, yet.** An ACP session can be given MCP servers, and that is
  the proper home for tools with results in the same turn. It needs a server process the agent
  starts, or a socket the program listens on, and the read role would have to judge each tool
  call. Commands in the answer work today with every agent, inside the sandbox, with nothing to
  start and nothing to listen on. Their cost: the agent learns the result only in its next turn.
- **Pictures as ACP content, not files.** The agent needs no read access to wherever the picture
  lives, which a confined agent does not have.
- **The sandbox in yokai, not Tori.** Tori starts what its caller resolved and holds no recipe
  (ADR-0073). Confinement is one more thing the caller decides about the launch.
- **Refuse instead of starting loose.** A program that asked for a confined agent must not get an
  unconfined one on a system without the sandbox.

## Consequences

- Tori holds a prompt's pictures in memory until the prompt is sent: at most 40 MiB of base64.
  `crates/tori/SECURITY.md` and its bounds sensor say so.
- `TurnRequest` has a new field, `images`; `Message` has `pictures` and `Entry::Person` has
  `pictures`. Chats kept before this still open.
- The sandbox is macOS only (`sandbox-exec`, which Apple marks as deprecated but ships and uses).
  The list of agent state folders is yokai's to keep current as agents move their files.
- Not yet: MCP servers for a session, audio, and a sandbox on Linux.
- [ADR-0086](0086-an-agent-kept-between-turns.md) keeps the agent running between turns.
- [ADR-0087](0087-a-confined-agent-reads-what-it-is-given.md) tightens what a confined agent reads
  and writes.
