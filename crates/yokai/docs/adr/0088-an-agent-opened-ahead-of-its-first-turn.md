# 0088 — An agent opened ahead of its first turn

Status: accepted. Builds on [ADR-0086](0086-an-agent-kept-between-turns.md) (an agent kept
between turns).

## Context

ADR-0086 made every message after the first fast: the agent is still running when it comes. The
first message of a conversation still waited for the agent to start and open its session, 2 to 9
seconds with the agents koi tests. A program knows earlier that a turn is coming: the person
opened the conversation and is typing.

## Decision

- **`AgentConnector::open_ahead(request)`** starts the agent for a request, opens its session
  (a new one, or the one the request resumes), sets its model and options, and keeps it as
  ADR-0086 keeps an agent after a turn. Nothing is sent to the agent. It gives the session the
  turn should resume. A connector that keeps no agents gives `None`, which is the trait's default;
  so does one whose agent did not start, and the turn itself then says why.
- **A session opened ahead has been told nothing.** Its first turn is sent the full prompt and
  the full pictures, and reports the session as new, though the request resumes it by id.
- **`Chat::prepare`** asks for it and **`Chat::adopt`** takes the session, only if the
  conversation is still where it was: no turn ran meanwhile and the same agent is chosen.
  Otherwise the prepared agent is left to its wait and goes when that runs out.

The bounds are ADR-0086's: an agent opened ahead counts among the kept ones and waits no longer.

## Why

- **Two steps, not one.** Starting an agent takes seconds, and a program does it in the
  background while the person can already type. `prepare` reads the chat and `adopt` changes it,
  so the program decides at the moment of the turn whether what was prepared still fits.
- **In the trait, with a default.** A chat takes any `AgentConnector`. One that keeps no agents
  has nothing to open ahead and needs no code for it.

## Consequences

- A program that prepares an agent starts a process for a turn that may never come. It ends
  after its wait like any kept agent.
- An agent's sign-in problem is not shown when the conversation is opened, only when something
  is said.
- Measured from a canvas program's chat with confined agents, the first word of a first message
  came after 1.0 to 5.9 seconds (OpenCode, Claude, Codex, Antigravity), with no time spent
  starting the agent.
- `yokai chat` does not prepare its agent: it has no moment before the first message.
