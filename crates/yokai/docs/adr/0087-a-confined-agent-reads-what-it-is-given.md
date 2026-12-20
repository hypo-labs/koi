# 0087 — A confined agent reads what it is given, and each agent has its own state

Status: accepted. Tightens the confined read role of
[ADR-0085](0085-a-chat-for-other-programs.md). Keeps
[ADR-0073](0073-agents-from-the-acp-registry.md) (the caller resolves the launch).

## Context

ADR-0085 confined an agent with a list of what it may not do: no writes but agent state and
temporary files, no reads of fifteen named folders. Looking at it again found holes that a list
of refusals leaves open:

- Everything not named could be read: `~/.config/gh`, `~/.netrc`, shell history, browser profiles,
  other projects. With the network open, what is read can be sent.
- Every agent could write every agent's state. A confined agent could change its own settings or
  hooks, or another agent's, and those run unconfined the next time the person uses that agent.
  It could also read another agent's login.
- `/private/tmp` and the user's temporary folder were writable, and other programs keep files
  there.

## Decision

- **Reads are a list of what is allowed.** A confined agent reads the system, its own state, the
  shared caches, the folders the tools it is run with are installed in, Git's settings, the folder
  its program is in, and what the program names with `Limits::readable` or `Limits::writable`.
  File names and sizes can still be seen everywhere, since programs need them to find their way.
  `Limits::reading_widely()` is the old rule, for a program whose agent must look around: read
  everything but what is hidden.
- **Each agent has its own state.** yokai keeps, for each agent it knows, the folders that are its
  state. A confined agent writes its own and can neither read nor write another's. An agent
  yokai does not know is given what every agent keeps, since its own part cannot be told.
- **Settings are read, never written.** Inside an agent's state, the files that decide what it
  runs (settings, hooks, commands, rules, tool servers) are named and denied to writing,
  replacing and removing.
- **A temporary folder of its own.** `Confined` makes one folder for its agents, removed with it,
  and points `TMPDIR` (and Claude's `CLAUDE_CODE_TMPDIR`) at it. The temporary folders every
  program shares are not written. `Confined::room()` gives the folder, for a file the program
  wants an agent to read.
- **The folder a conversation is in is the program's to name.** Tori sends the folder to the
  agent, not to the launch, so `Confined` cannot know it: the program names it with
  `Limits::readable` or `writable`.

The person's folders, another agent's state and what the program hid stay refused whatever else
is allowed, and the refusal to start an agent loose is unchanged.

## Why

- **Allow, not refuse.** A list of refusals is only as good as the list. A list of what is allowed
  fails closed: a folder nobody thought of is not read.
- **Rules by path, in the launch.** The sandbox takes its rules as one argument, capped by Tori at
  4096 bytes. The rules define a short form for "under the home folder" to stay well inside it,
  and a sensor checks every agent's rules fit with room for the program's own folders.
- **`sandbox-exec`, though Apple marks it deprecated.** It is the only thing macOS ships that
  confines a program one does not own with rules one writes. The App Sandbox is set by
  entitlements on a signed application, Endpoint Security needs an entitlement Apple grants case
  by case, and a virtual machine has none of the agent's logins. The rules are tried in a real
  sandbox by a test, so a system where they stop holding fails the test; where the tool is gone,
  nothing is started. A virtual machine is the way out if it goes.

## Consequences

- Tried with real turns from a canvas program's chat: Claude, Codex, OpenCode and Antigravity
  answer, read a picture laid in their room, and write nothing outside it. Cursor and Copilot
  are not tried.
- A program that named no folder for its conversation must now name it, or its agent reads none
  of the program's files.
- `Limits::profile` takes the agent and the temporary folder; `Limits::readable` and
  `reading_widely` are new.
- The lists of agent state, settings files and tool folders are yokai's to keep current. An
  agent that moves a settings file is no longer protected until the list follows; one whose
  tools are installed somewhere unlisted does not start until the program names the folder.
- Known holes, kept: the network is open; the login keychain can be reached, since agents keep
  their login there; Claude's `~/.claude.json` is written by Claude all the time and can name
  tool servers; `~/.npm` and the shared caches are written by every agent.
- Inside the sandbox an agent cannot start a sandbox of its own, so Codex's own shell tool does
  not run. It reads and answers.
- Not yet: a network limited to the agent's own hosts, and Linux.
