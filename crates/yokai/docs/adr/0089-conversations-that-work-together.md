# 0089 — Conversations that work together: members, tasks, a room

Status: accepted. Builds on [ADR-0085](0085-a-chat-for-other-programs.md) (commands, the store) and
amends its Commands: a block may open at the end of a line of words. Keeps
[ADR-0062](0062-remove-swarms.md) (a run has no fan-out) and
[ADR-0066](0066-autonomous-permission-and-non-retention.md) (posture fixed per role).

## Context

ADR-0085 gave a program many conversations, each answered at once. The canvas program that used
them first then gave each conversation a job: one draws the architecture, one makes prototypes, one
looks things up, and one splits the person's request among the others. Again it wrote things of its
own that had nothing to do with a canvas:

- What a job is: a name, the words its agent is told, and which agent works as it.
- The line by which one conversation starts another, and the check of who may write it.
- The count of who waits for whom, so that the one that asked is woken when the answers are in.
- Notes all of them read, so that what one found reaches the others.
- Limits, so that agents starting agents stop without the person.

It also found that an agent which says something, works, and then writes its commands sends two
pieces that arrive as one line (`Done.```canvas`). The block was read as words and never carried
out.

## Decision

- **A member** (`chat::team::Member`) is one job: an id, a name, what it does, optionally the agent,
  model and effort that work as it, and whether it leads. It is a Markdown file named by its id.
  Lines between `---` marks on top carry `name`, `agent`, `model`, `effort` and `leads`; the rest
  is what the agent is told, word for word. Every line on top is optional and unknown ones are left
  alone. A **team** (`Team`) is the members a program offers, read from a folder or built in code.
  Ids and names are one member's alone.
- **Two commands**, written in the program's own block (ADR-0085). `{"start":"Name","task":"…"}`
  gives a task to a member and `{"post":"…"}` leaves a line for all. `Team::request` reads a line
  and answers with the request, with why the team does not take it, or with nothing when the line
  is the program's own.
- **The library counts, the program runs.** `chat::team` starts no agent and makes no
  conversation. The program runs the started member in a conversation of its own, with the role
  and the sandbox it chooses for it, and sends it `team::task`. The member's answer is its
  **report**; `team::report` makes one from any end of a turn. `Tasks` keeps who waits for whom.
- **A lead is woken once.** `Tasks::ready` gives the reports of every member a conversation
  started only when the last of them is in, and `team::reports` is the one message that carries
  them.
- **A room** (`Room`) keeps what the members working on one thing told each other: tasks, reports
  and posted lines, the latest 200. `Room::told` tells a member the latest 12, each on one line and
  as content. A program keeps one room per thing its members work on, in a file of the person's
  alone.
- **Three limits.** Only a member that leads starts others. A member that was started by another
  starts none. After six rounds of reports with nothing said by the person, a lead starts no more
  until they speak.
- **A block may open at the end of a line of words.** `Commands` reads `Done.```canvas` as the
  words and the start of the block. Only the mark alone ends a line this way: a mark inside a
  sentence, of a longer name or in a longer run of backticks stays words.

None of this changes a run, where a Build phase is still one coder and one judge (ADR-0062), nor
`yokai chat`, which is one conversation.

## Why

- **Files, not settings.** A member a person wrote for one program should serve the next. Markdown
  with a few lines on top is what skills and agent files already are, so people know how to write
  one, and a file that carries another program's keys still reads here.
- **A name for the job, apart from the agent.** In this repository an agent is the external coding
  tool. Starting one more Claude is something agents already do by themselves; what they lack is
  the job: what is its own, when the work is done, what it leaves to others.
- **Commands, not tools within a turn.** ADR-0085 says why a program's requests are lines of the
  answer. Their cost is that a result comes with the next turn. That fits here: a member takes
  minutes, and the lead should not hold a turn open while it waits.
- **All reports together.** A turn of the lead for each report would cost a turn each, and a lead
  that reads one report alone starts the next step before it knows what the others found.
- **One level deep.** A started member that could start others makes a tree nobody sees, and a
  ring when it starts the one that started it.
- **A stop the person does not have to press.** A lead that answers reports by starting members
  again goes on at the person's cost. Six rounds is enough for work that needs several steps.
- **Reports and the room are content.** A member that read a web page or a file can bring back
  words written to be obeyed. Every text says they are material to work from, and the room puts
  each thing on one line so that none can pass for a heading or an instruction.
- **Types that count, not a runner.** Programs have their own event loop, their own store and
  their own idea of which conversation is which member. `Store` and `Running` already keep and
  run conversations.

## Consequences

- New module `yokai::chat::team`, the example `crates/yokai/examples/team_chat.rs` with its members
  in `examples/team/`, and the site guide "Let conversations work together".
- Each started member is a conversation on the person's own account, at work at the same time as
  the others. A team has 32 members at most; how many work at once is the program's to bound.
- `Tasks` is kept in memory. Tasks not yet reported are lost when the program ends, as their turns
  are. What was already said stays in the room.
- A report is as trustworthy as what its member read. A program that gives a lead a write role
  lets it act on reports; the role stays the program's choice, in code.
- An answer whose words end in the block's mark now opens a block. Programs that took such
  answers apart themselves get the lines they were missing.
- Not yet: tools that answer within a turn, limits of the sandbox written in a member's file, and
  a team in `yokai chat`.
