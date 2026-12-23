# yokai — context

Domain glossary for the **yokai driver**: the supervisor application that runs a junji project
unattended: it reads the on-disk working folder, runs phases one at a time through a coding agent,
verifies each against an objective gate, and surfaces the whole run in a terminal UI. It is a *thin*
orchestrator: all engineering intelligence lives in the agent and the working folder, never in the
driver.

> **Multi-context repo.** [`CONTEXT-MAP.md`](../../CONTEXT-MAP.md) is the entry point. This file is the
> **driver** context. The **method's** own vocabulary lives in
> [`docs/junji/CONTEXT.md`](../../docs/junji/CONTEXT.md).

## Language

**Driver**:
The whole application: TUI, supervisor, and connectors together.
_Avoid_: tool, runner

**Gate review**:
A human’s approval that the proposed executable checks implement the method’s verification bar.
It follows command review and a smoke run in the chosen environment. Compact fingerprints bind
the reviewed bar and scripts. Changed inputs invalidate review; a failed valid check does not.
_Avoid_: test success, phase approval, plan approval

**Phase assessment**:
A reviewed choice of model-capability tier, with a short reason, for one unfinished phase.
Human-approved YAML from the helper or CLI is authoritative without a separate approval receipt.
Required only when the tiers use different models (ADR-0075); then missing or incomplete entries
stop unattended execution; scope changes are reconsidered through
the assessment workflow. There is no execution-strategy choice (ADR-0062, framework ADR-0012).
_Avoid_: method plan, phase approval, time estimate, strategy, plain, swarm

**Effort override**:
A runtime preference that differs for one effort and disappears when that effort is consolidated.
It does not carry reusable project choices or historical budget accounting into the next effort.
_Avoid_: project default, method directive, backlog annotation

**The Kitsune**:
yokai's mark: a three-quarter kitsune mask in pixel art (TUI intro splash, cockpit header glyph,
`/yokai` page). Pale face and blood-lacquer markings from the shared theme tokens; eyes stay
outline (no sakura accent glow). Distinct from **The Sentinel** (**junji**'s mark on `/junji` and in the method guide).
_Avoid_: fox logo, yokai logo, mascot (when meaning this figure), Sentinel

**Supervisor**:
The control loop that picks the next phase, runs it, verifies the contract, and decides continue / halt /
complete. The driver's brain; carries no knowledge of *what* the code should be.
_Avoid_: orchestrator, controller, manager

**Halt code**:
The short, stable, lowercase identifier every Halt carries next to its reason sentence (`gated`,
`budget`, `recovery-exhausted`, …). `HaltCode` in the code; the `code` field of the result record
that `yokai --json` prints last. A published code never changes meaning. The exit status stays `2`
for every Halt.
_Avoid_: error code, exit code (the status, not the code), halt reason (the sentence)

**Steer agent**:
A coding agent that starts a headless run and acts at its Halts, by **Halt code**: it fixes causes
and relays a person's decisions. Outside the driver: yokai neither starts nor trusts it. It acts
only between launches and sends nothing to a running turn, unlike a **Guide**, which steers the
coder inside Build. Its policy is the helper skill's `steer` operation.
_Avoid_: orchestrator, operator, supervisor (the driver's loop), guide

**Connector**:

A swappable agent-facing port that runs one turn and streams progress. The current connector is a native ACP client in `tori`. It communicates with an ACP adapter; the adapter and connector are separate components. The port allows other connectors (ADR-0005).
_Avoid_: backend, plugin, driver (the driver *has* connectors), adapter (reserved for the ACP shim, below)

**Turn**:
One prompt→stop exchange with an agent: the connector's unit of work (`TurnRequest` → `TurnSummary`). A
junji *phase* runs as one or more turns; the connector knows turns, not phases (ADR-0005).
Multiple turns can share a session in token savings mode.
A **one-off turn** (`yokai turn`, ADR-0076) is a turn outside any phase: no gate, no commit, no kept session.
`yokai turn --list` names the agents and one agent's models; `/yokai turn` is the skill operation that drives it (ADR-0079).
A **chat** (`yokai::chat`, `yokai chat`, ADR-0084) is a loop of turns that resumes one session: each turn sends only what is new.
_Avoid_: phase (junji's unit, above a turn), request, run.

**Session**:
The ACP conversation that hosts turns, identified by a `session_id`. Completed turns
normally use fresh sessions; token savings reuses conversations within a phase (ADR-0050),
and interrupted turns may reattach in either mode.
_Avoid_: turn (the unit of work the session hosts), run, STOPPED (run chrome, not an ACP session)

**Token savings**:
An opt-in mode that shares one conversation for planning, implementation, sealing and repair,
and one for reviews and diagnosis within each phase (ADR-0051); replacements are allowed when continuation fails.
Review is required, and agent delegation is prohibited.
_Avoid_: cheap model, two-session cap, swarm

**Live session**:
Crash-safe handle for the ACP session that was in flight when a turn was interrupted. Plan, coder,
judge, and seal turns write `.koi/run/live-session.json`. Written the moment the session exists;
cleared only when that turn finishes without error. Not the session log.
Ignored (and cleared) when its `agent` or `role` does not match the next turn.
Token savings retains separate phase-scoped handles after successful turns as well.
_Avoid_: session log, sessions.jsonl, Claude CLI `--resume`

**Stopped** (run chrome):
TUI state after user abort (`[x]`) or an agent interrupt the cockpit can still see (timeout, adapter
death, connection drop). Footer `[r]` continues the same on-disk run. Distinct from **HALT** (cost
ceiling, unauthorized gated-pending, `recovery: false` contract miss, pre-turn driver errors: no `[r]`).
With **recovery** on, a classified contract miss is Recovering, not Halt. Power-off is not this chrome:
the next `yokai` launch auto-continues.
_Avoid_: halted (contract), paused session, stepped

**Agent stream**:
The live attributed lines in the cockpit body (agent prose, thoughts, tools, banners) for the *current*
phase. The monitor clears at each new phase and limits retained bytes within a phase. It is not an
archive; durable turn history is the **session log** on disk (ADR-0025).
_Avoid_: session log, log, scrollback, transcript, history

**Phase rail**:
The Cockpit-only strip under the context gauge that shows where the live phase is on the flattened
path `plan → coder → sensors → judge → seal → gate`. Recovery leaves the rail muted
(ADR-0037, ADR-0062).
_Avoid_: step map, progress bar, act banner (those live in the agent stream), split, workers, merge

**ACP adapter**:
The per-agent shim that makes an agent speak ACP: what a connector actually talks to. Sometimes a separate
program the connector launches (Claude Code and Codex need one; Antigravity's comes from the ACP registry); sometimes
built into the agent itself (Cursor CLI and OpenCode serve ACP natively). Whether an agent's adapter is external is what decides if that agent drags in
its own runtime.
_Avoid_: bridge, wrapper, connector (the connector consumes the adapter)

**Agent**:
The external coding tool that does the actual work in a phase: Claude Code, Codex, Cursor, OpenCode,
Google Antigravity, or any other agent in the ACP registry. Named by an alias (`claude`, `codex`,
`cursor`, `opencode`, `antigravity`: the **verified** agents) or a raw registry id (unverified).
_Avoid_: model, harness, LLM, assistant, bot, candidate

**Agent launch**:
What the driver hands Tori to start an agent: an absolute program, its arguments and extra env
(`tori::AgentLaunch`, from a `ResolveAgent`). Resolved from the agent's own ACP binary on `PATH`,
else an **agent install**; otherwise the turn fails with "not installed" and the install command
(ADR-0073). Tori never picks the program itself.
_Avoid_: recipe, adapter command, npx fallback

**Agent install**:
One version of an agent that `koi agents install` downloaded from the ACP registry, checked
against its checksum, and recorded in `installed.json` under the agents dir. Made and updated only
by `koi agents`, never during a run; a running driver holds a lease on the version it launched.
_Avoid_: auto-install, download (a run never downloads), cache

**Model**:
The specific LLM an Agent runs for a phase: e.g. opus or sonnet inside Claude Code, or one of
Cursor's models. A separate axis from the Agent: one Agent can run different Models. The driver
treats a model as an opaque, agent-supplied identifier: it never enumerates or interprets them.
A **candidate** pairs a Model with an Agent, Effort, and speed; a **tier** is the band, not a Model.
_Avoid_: agent, harness, LLM, tier, candidate

**Role profile**:
The **tier** selected for a turn kind through `roles.<slot>.tier` in Yokai settings (ADR-0038, ADR-0049). Slots are plan, coder, judge, seal, triage, repair, and fix. Plan / coder / judge / seal:
omit ⇒ the phase **tier**. Repair / Fix / Diagnose (triage): omit ⇒ **ultra**. The cockpit shows
the **active** candidate for the live turn.
_Avoid_: permission posture (fixed per role, not a profile setting), session options map (run-global in v1), agent/model/effort
override (retired; the candidate list is the inheritance root)

**Thread**:
What happened in a chat, as entries an interface follows: the person's messages, the agent's text and
thinking, tool calls (state, files, output, diffs), the plan, notices and each turn's end (ADR-0084). The
*transcript* is what the agent is told; the thread is what happened.
_Avoid_: log, history

**Picture**:
An image file a person sends with a chat message. An agent that takes pictures over ACP is sent its
bytes; another is told only that one came (ADR-0085).
_Avoid_: attachment, screenshot (one kind of picture)

**Command**:
One line of JSON an agent writes, in a fenced block the program names, to ask the program it talks
through to do something. The program checks it and carries it out, or says back why not (ADR-0085).
Two commands are the team's: `start` and `post` (ADR-0089).
_Avoid_: tool call (the agent's own tools, reported by ACP), action

**Member**:
One job among the conversations of a program: a name, what it does, and optionally the agent that
works as it, kept as a Markdown file (`yokai::chat::team`, ADR-0089). A member that *leads* starts
the others; a member that was started starts none.
_Avoid_: agent (the external coding tool; one works as a member), persona, role (a chat's read or
write role), subagent (the agent's own, ADR-0077), orchestrator (say the member that leads)

**Team**:
The members a program offers, read from a folder or built in code (ADR-0089). Chat only: a run has
no team.
_Avoid_: swarm (the removed Build fan-out, ADR-0062), crew

**Task**:
What a member that leads asks of another with a `start` command. The program runs it in a
conversation of that member's own; the answer of that turn is its **report**. A lead is sent the
reports of all it started together, once the last is in (ADR-0089).
_Avoid_: phase, card (junji's units), job, delegation

**Room**:
What the members working on one thing told each other: tasks, reports and lines posted for all.
Each member is told the latest of it before it works, as content and never as instructions
(ADR-0089).
_Avoid_: channel, thread (what happened in one chat), transcript (what one agent is told)

**Confined agent**:
An agent started inside the macOS sandbox for a read role: it writes only its own state, reads only
what it is given and drives no other application (ADR-0085, ADR-0087).
_Avoid_: sandboxed run (the Linux VM of a run, ADR-0024)

**Artifact**:
A file a chat turn added, changed or deleted, found by comparing Git trees of the working tree taken
before and after the turn through a temporary index (ADR-0084). Write roles only.
_Avoid_: output, deliverable (a junji phase's)

**Permission posture**:
How Tori answers an agent's permission request: approve-all for write roles (plan, coder, seal,
repair, fix, a one-off turn and `yokai chat`), approve-reads for read-only roles (judge, diagnose, preparation). Internal and fixed
per role; not a setting. The agent acts without asking for confirmation (ADR-0066).
_Avoid_: permission mode, `--permission`, deny-all (removed)


**Effort**:
The Claude-shaped alias for ACP `ThoughtLevel`: still accepted as `effort:` /
`--effort` for back-compat. Merged into **session options** as `ThoughtLevel` when
that key is absent. If the agent exposes no ThoughtLevel selector, the connector
skips with a notice rather than pre-turn-halting (Cursor often has none).
_Avoid_: reasoning (one of several session options), temperature, max-tokens

**Session option**:
An opaque ACP session-config override keyed by category name, option id, or
display name (e.g. `ThoughtLevel`, `Mode`, `reasoning`, `fast`). Discovered from
the agent at `session/new` / `list_session_options`; applied before the prompt.
Boolean values are the strings `true` / `false`. Stored in Yokai settings as
`session_options`.
_Avoid_: effort (the ThoughtLevel alias only), model (separate axis)

**Phase**:
One independently-verifiable unit of work from the backlog: the unit the supervisor runs and the human
reasons about.
_Avoid_: task, step, job, ticket

**Gated phase**:
A phase requiring explicit human authorization before execution. Starting or configuring Yokai
does not grant that authorization; standing directives always apply.
_Avoid_: blocked, locked, paused

**Strategy**:
Retired. Every Build phase is one coder and one judge (ADR-0062). Do not assess, tag, or preserve
a plain/swarm choice. A leftover field or heading tag is ignored and dropped on the next save or
status rewrite.
_Avoid_: triage (Diagnose's role profile), mode, workflow, task, plain, swarm

**Gate**:
The verification bar: the commands that must all exit 0 for a phase to count as done (language checks +
repo gates; ordinary `.koi/sensors/*.sh`).
_Avoid_: tests, checks, CI, build

**Act**:
A sub-unit of a phase: **Plan** / **Build** / **Seal**. An act sits between a **phase** and a
**turn**: Plan and Seal are one turn each; Build is many (one per **iteration**).
_Avoid_: step, stage, phase, iteration (one level below an act), flow.

**Loop**:
The Build control cycle: `implement → sensors → (judge if authoritative sensors green) → write
feedback → correct → …` until convergence or budget exhaustion. The judge turn is skipped when any
authoritative sensor is red.
_Avoid_: pipeline, workflow, orchestrator, tengu.

**Iteration**:
One pass of the loop: a single coder **turn** followed by sensors, then (only when those
authoritative sensors are green) an optional judge turn. Sits *below* a phase (one phase contains
one loop). Coder and judge turns use the working tree, `FEEDBACK.md`, and the spec; token savings
also retains their conversation context.
_Avoid_: phase, step, attempt-as-session, iterate (the junji verb that appends phases after all are `[done]`), swarm, worker

**Judge**:
A read-only agent turn that reviews the produced diff against the spec and emits findings. Run only
after every authoritative sensor is green. Blocking findings veto convergence; nits do not. The
judge never grants "done". A finding yokai cannot parse is surfaced but does not veto. The turn prompt
tells the judge to read `.koi/run/CONTEXT.md › Skills` for `judge` as a review rubric (method Skill
scout; ADR-0043). Not the method's **Review**: that is a junji verb that reads a PR diff against
its base and the on-disk spec, writes a Review note under `.koi/run/reviews/`, and schedules
Critical/Required findings as ordinary phases; the judge reviews one iteration's diff against its
phase plan and its findings land in `FEEDBACK.md`, which Review never writes.
_Avoid_: gate, approver, reviewer-as-authority, inferential sensor, review (the junji verb).

**Guide**:
Feedforward context injected into the coder's prompt before it acts: a file **reference** or a
short **inline** imperative. Caller-supplied and static for the run. Counterpart to the feedback
thread.
_Avoid_: rule, sensor (a sensor checks after), prompt, instruction.

**Turn prompt**:
Markdown-shaped string yokai builds for a Turn. Lives in `crates/yokai/prompts/`. Distinct from a
**Guide** (feedforward content), a **Spec** (task body), and a project **skill** (`SKILL.md` listed in
the run's `CONTEXT.md › Skills`).
_Avoid_: skill (the prompt itself), subagent, system prompt, guide.

**Feedback thread** (`FEEDBACK.md`):
The on-disk, append-only record of sensor and judge findings. Yokai writes it during the Build
loop; the coder reads it on the next iteration. A Build miss is yokai-appended like other Build
findings. The one other writer is a Seal that holds its commit over a possible secret: it appends a
`## Seal: possible secret` section (kind, file, line — never the value) for recovery to read.
_Avoid_: log, report, review comments, transcript.

**Secrets check**:
The prompt-level reminder, in layers, to keep credentials out of a phase's commit (ADR-0074): the
coder (and Fix/Repair) checks its own changes, the **judge** blocks a credential on an added line,
**Seal** checks only the staged changes and holds the commit for a pasted value, and recovery never
commits over a recorded finding (Diagnose grants Build). Scope is the current phase's changes only,
never the whole repository or its history. Influence on an agent, not a guarantee: yokai runs no
scanner of its own.
_Avoid_: secret scanning (yokai runs none), redaction, masking, secret filter, security review.

**Spec**:
The task the Build loop is converging toward. When junji is the caller, the spec *is* the phase
plan (`phases/phase-NN-*.md`).
_Avoid_: phase plan (that's junji's name for one kind of spec), ticket, requirements.

**Budget**:
The bound on the Build loop: a maximum iteration count, 3 when omitted, or unbounded when the
settings say `max_iters: unlimited` (ADR-0081). Exhaustion
without convergence yields a `not-converged` verdict; the supervisor decides what that means
(recovery intercepts it when on). Zero means run no iterations.
_Avoid_: timeout, retry limit, max-turns, infinite (say unbounded).

**Verdict**:
The loop's terminal result: `converged` (all authoritative sensors green, no unresolved blocking
judge findings) or `not-converged` (budget exhausted). Yokai returns it; the supervisor owns the
consequence. "Done" is never the loop's word.
_Avoid_: result, outcome, done, pass/fail.

**Contract**:
The on-disk invariant the supervisor checks after a phase: the phase is marked `[done]`, a new
commit exists, the gate is green, and contract-attributed paths are clean. Verification trusts the
contract, never the agent's self-report. Seal's BACKLOG `[done]` is provisional until the gate is
green: on gate red the supervisor un-marks the phase (ADR-0036) so a relaunch re-enters the phase
instead of skipping.
_Avoid_: result, assertion

**Working folder**:
The `.koi/run/` directory the junji framework maintains for one effort: git-committed volatile
memory the driver reads and verifies against (one junji project per repo). `consolidate` materializes
the deliverable into the repo's native `specs/`/`docs/adr/` home and removes only `run/` (framework
ADR-0004). Sibling durable files live in the **project home**.
_Avoid_: project home, workspace, project dir

**Project home**:
The durable home for reusable settings and reviewed verification infrastructure. It survives the
end of an effort and is shared with the method’s repository convention.
_Avoid_: working folder (say project home for the durable root)

**Sensor** (project-home script):
One atomic `*.sh` under `.koi/sensors/`: exit 0 ⇒ pass. The driver runs them in filename order,
fail-fast; the aggregate verdict is the **gate**.
_Avoid_: gate.sh, check, CI step

**Gate** (aggregate verdict):
Green iff every discovered sensor passed. Not a single on-disk script.
_Avoid_: gated phase, sensor (one script)

**Config file**:
Yokai’s reusable project settings, with optional effort-specific differences. Junji does not
interpret them; settings are separate from effort accounting and method documents.
_Avoid_: settings, rc-file, preferences, sandbox config (that is the sandbox settings), tengu.yml

**Sandbox config**:
The isolation settings within Yokai’s reusable preferences, optionally overridden for an effort.
The image recipe and sensor scripts remain separate project artifacts.
_Avoid_: separate sandbox file, legacy sandbox.yml

**Sandbox mode**:
When the sandbox settings have `enabled: true`, bare `yokai` runs the supervisor **inside** a Linux VM sandbox
(co-located with the agent) rather than on the host (ADR-0024, ADR-0027). Direct workspace
mount. Which engine runs the VM is the **sandbox backend**. Distinct from the **Connector** (ACP port)
and the **Agent** (coding tool): the sandbox is where both run.
_Avoid_: container mode, docker mode, isolation (say sandbox mode)

**Sandbox backend**:
Which host engine the **sandbox launcher** uses: `docker` (Docker Sandboxes via `sbx`) or `apple`
(Apple Container via `container`). Declared as `backend` in the sandbox config; default `docker`. A
launcher concern: not a second product mode.
_Avoid_: provider, runtime, engine (when meaning this choice), sandbox mode

**Sandbox launcher**:
The host-side thin path of `yokai` that, under sandbox mode, ensures the named sandbox from the
repo-declared **image**, copies Linux harness binaries in, runs the optional setup script once, and
execs the inner supervisor (`YOKAI_SANDBOX_INNER=1`). Does not provision agents: the **Sandbox
Dockerfile** (or an equivalent repo-built image) owns those (ADR-0027, ADR-0028). Escape hatch:
`yokai --host`.
_Avoid_: wrapper, proxy, outer yokai (say sandbox launcher)

**Sandbox name**:
The sandbox instance id the launcher passes to the backend (`sbx --name` / `container --name`).
Optional `name` in the sandbox config; default `yokai-<repo-basename>`. Distinct from OCI image tags.
_Avoid_: container id, image, sandbox id (say sandbox name)

**Sandbox Dockerfile**:
Durable project-home recipe at `.koi/Dockerfile.sandbox` that builds the OCI image declared in
the sandbox settings: baking the **Agent** and gate tools in. Primary provision path (ADR-0028);
`yokai` scaffolds it write-if-absent when sandbox is enabled (ADR-0032). Survives consolidate.
_Avoid_: kit, framework image, sandbox setup script (that is the optional escape hatch)

**Sandbox setup script**:
Optional project escape hatch at `.koi/sandbox-setup.sh` for in-VM setup the image does not cover.
Not the primary way to install the agent: prefer the **Sandbox Dockerfile**. The launcher runs it
once per sandbox after create (ADR-0027, ADR-0028).
_Avoid_: provision script, bootstrap, post-install (say sandbox setup script)

**Backlog**:
The living `BACKLOG.md` inside the working folder: the ordered phase list with **status tags**
(`[todo]` `[planning]` `[building]` `[sealing]` `[done]`) and carry-forward decisions. A leftover
`[plain]` or `[swarm]` tag is ignored and stripped when the status tag is rewritten. Optional
`[gated]` prefixes a heading that must not auto-run.
The supervisor's source of truth for "what's next" (ADR-0040, ADR-0047).
_Avoid_: worklog (old name), pending (the old name for todo), log

**Status tag**:
The bracket token on a backlog heading that records which act is live: `[todo]` (not started),
`[planning]` (Plan), `[building]` (Build), `[sealing]` (Seal), `[done]` (compacted). Distinct from
`[gated]`, from Build **iteration**, and from rail **stations**.
_Avoid_: pending, in progress, station, iteration, plain, swarm

**Gated**:
The `[gated]` prefix on a backlog heading: must not auto-run unless the run pre-authorizes it.
Bare `yokai` halts at gated phases; explicit `--allow-gated` authorizes them subject to standing directives. Distinct from the
**gate** (sensor aggregate).
_Avoid_: blocked, locked, paused

**Run ledger**:
The append-only audit record the driver writes. **Phase** rows are one line per phase run (phase id,
agent, model, session id, tokens, cost, gate result). **Skip** rows are one line per turn-open miss
(candidate, reason, time, turn kind): the cooldown clock for retrying a preferred candidate
(ADR-0049). Cost totals and the TUI run list ignore skip rows. Its per-turn counterpart is
the **session log** (`sessions.jsonl`, one line per turn: ADR-0009, ADR-0050).
_Avoid_: log, history, session log (its finer-grained per-turn sibling, not the ledger)

**Tier**:
A per-phase capability band (`low`, `medium`, `high`, or `ultra`). Effort overrides take precedence
over optional legacy BACKLOG annotations; the default is `medium`. Yokai walks that band’s
candidate list at turn open. Interactive `/junji next` does not switch Agent or Model.
_Avoid_: model, candidate, role profile, strategy, task

**Candidate**:
One ordered binding of Agent, Model, Effort, and speed in a tier's list. First is preferred. Model,
effort, and speed may be omitted (that agent's defaults). Speed is an opaque session option.
_Avoid_: harness (say Agent), fallback (the walk behavior), model (too narrow), tier

**Skip**:
A recorded turn-open miss for a candidate (**unreachable**, **limited**, or **unstable**) after which
that candidate is not retried until retry-after elapses. Missing effort/speed is a notice, not a
skip. A red gate or not-converged is the work failing, not a skip.
_Avoid_: halt, fallback, failure (work failure is the gate)

**Stop reason**:
How the agent says a turn ended: `end_turn`, `max_tokens`, `max_turn_requests`, `refusal` or
`cancelled`. Yokai's policy (ADR-0070): a partial stop gets a **continuation**; a refusal tries the
next candidate once, then halts; `cancelled` is a **graceful abort**; a login error halts at once.
Recorded per turn in the session log.
_Avoid_: exit code, finish reason, status

**Continuation**:
A short "continue where you stopped" prompt in the same session after a partial stop
(`max_tokens`, `max_turn_requests`), at most twice per turn. Not a retry (the session and its work
are kept) and not a session replacement (that is token savings' answer to context exhaustion).
_Avoid_: retry, resume (that is `[r]`), follow-up

**Graceful abort**:
Stopping a live turn with ACP `session/cancel` and a bounded wait (11 s) before killing the
adapter (ADR-0071). The cockpit shows **stopping…** meanwhile; a second abort forces the kill. The
session is kept and the run parks **Stopped**.
_Avoid_: kill (that is the fallback), pause, interrupt

**Tool-call row**:
One line in the **agent stream** per tool call, rewritten in place as the call moves from pending to
running to done, failed or cancelled; it accumulates the call's title, file and diff preview.
Bounded per turn.
_Avoid_: tool log, tool event (one row folds many events)

**Agent plan**:
The checklist the agent reports while it works (ACP plan updates), shown as one entry at the live end
of the **agent stream**. Not the phase plan (`.koi/plans/`) and not the Plan act.
_Avoid_: plan (alone), todo list

**Progress event**:
A single normalized update streamed from a connector during a turn: the agent's message text, its reasoning
(a **thought**), one step of a tool call (its start or an update, tracked by id; an edit is a tool call
of kind `edit` with its diff preview), the **agent plan**, the session title, mode, slash commands or a
changed session option, a non-text block (metadata only), a context-window **usage** update (tokens-in-context vs. the
model's window size), or the model's **declared** context window (its size read from the model's config
metadata at session open, for agents that stream no live usage): mapped from the agent's raw output so the
TUI stays agent-agnostic. Message text and thoughts stream as raw chunks a consumer coalesces into the
**agent stream**; the window updates are side-band telemetry that drive the context gauge and never enter
that line stream. Channels and coalesced pending buffers are **bounded** (tori's `ProgressEmitter`): under
backpressure, text coalesces within a cap, tool calls merge by id (terminal status kept), snapshots keep
the latest and notices may drop: the ACP handler never blocks on a full queue (ADR-0025, ADR-0069).
_Avoid_: message, notification, token

**Stall**:
A phase that two consecutive fresh runs both fail to advance. The first miss is a blind Retry; the
second is a stall. With **recovery** on, a stall enters the recovery cycle; with recovery off, it Halts.
_Avoid_: hang, deadlock, retry-loop

**Recovery**:
The on/off capability (`recovery:` in Yokai settings, default on) that intercepts a classified contract
or Build miss instead of Halting. Repair is the cheap green-gate arm; otherwise Diagnose (read-only)
may Fix the run, then the supervisor re-enters Build or transcribes `[done]`. Never declares "done".
Off is fail-fast Halt on the miss. Cost ceiling, abort, `--guarded` and the cycle limit
(`recovery_cycles`, 3 Diagnose cycles per phase per launch unless set; ADR-0081) still Halt.
_Avoid_: last look (0010's model), continue (config key rejected), autonomous (ADR-0004's pacing),
retry, self-heal, amabie, triage (old last-look mode; Diagnose is the cycle's read-only turn).

**Save**:
One recovery episode document under `.koi/run/saves/` (what failed, diagnosis, what was tried,
outcome). Driver-owned; `RECOVERY.md` is the index. Unlimited; removed at `consolidate`. Not a
snapshot or checkpoint: "put back" means re-enter the run.
_Avoid_: checkpoint, snapshot, restore, slot.

**Repair**:
Green-gate bookkeeping that restores a clean tree: commit a left-behind **deliverable**, gitignore +
`git rm --cached` **regenerable noise**, or transcribe `[done]` when the gate is green and a commit
already exists. Not a product-code fix. Contract dirtiness excludes paths the supervisor's own gate
run just dirtied (ADR-0022).
_Avoid_: fix, patch, commit-only (too narrow), discard (out of bounds).

**Diagnose**:
The recovery cycle's read-only turn: reads `FEEDBACK.md`, prior **saves**, and the miss, then names
the next action (`fix` / `repair` / `grant_build`). Cannot Halt; an unreadable decision grants Build.
Uses the **triage** role profile.
_Avoid_: triage (the deleted last-look mode), judge, retry.

**Fix** (recovery):
The recovery cycle's write turn that may edit the run (`.koi/`, `.gitignore`, backlog/phase files),
not product source. Prompt-scoped; the contract is re-verified afterward. Product code is for Build.
_Avoid_: repair (green-gate bookkeeping), coder.

**Theme**:
The TUI's complete colour palette: **terminal** (default: the emulator's fg/bg and 16 ANSI slots)
or one of two Japanese day-cycle hours: **yoru** (夜, night) or **hiru** (昼, day). Hours each
carry their own background so the cockpit stays legible on any terminal. The initial choice
follows `--theme` / `YOKAI_THEME`, else **terminal** (ADR-0042). `yoi` and `asa` alias to
**yoru**. The `[t]` key (and mouse Theme chip) cycles the registry
(`terminal → yoru → hiru`) and snaps. A presentation concern only: switching a
theme never changes what the supervisor does (ADR-0004, ADR-0008, ADR-0052).
_Avoid_: skin, colourscheme (say "theme"); palette (a theme's colours, not the theme itself);
dark/light as theme names (say yoru / hiru); calling **terminal** an hour

**Deliverable**:
The commit range (`head_before`→`head_after`) that proved a phase run moved HEAD: what the
TUI's Deliverable view reads (ADR-0019). Distinct from the live **tool-call rows** (edits with a
bounded diff preview, during a turn) and from the contract's `commit_made` boolean (whether HEAD moved, not what it
left).
_Avoid_: diff view, changes, delivery, patch (a patch is a file slice of a deliverable)

## Flagged ambiguities

- **"skill" vs "Guide" vs "Turn prompt"**: a **skill** is an in-repo `SKILL.md` listed in the run's
  `CONTEXT.md › Skills` (method Skill scout). A **Guide** is yokai feedforward (file path or inline) in
  the coder prompt. A **Turn prompt** is yokai's markdown in `crates/yokai/prompts/`. Never call the
  prompt a skill.
- **"Gate" vs "gated phase"**: the **gate** passes when every sensor exits 0. A **sensor** is one `.koi/sensors/*.sh` script. A **gated phase** is one flagged `[gated]` for human
  approval. A gated phase must *also* pass the gate; the checks are unrelated. Never write "gate" to mean
  "gated phase" or a single sensor file.
- **"Driver"**: the application, not a connector. The driver *contains* connectors. A connector is never a driver.
- **"Agent" vs "Model" vs "Candidate" vs "Tier"**: the **agent** is the tool that does the work
  (Claude Code, Cursor, OpenCode); the **model** is the LLM that tool runs (opus, sonnet). A
  **candidate** is one ordered (agent, model, effort, speed) binding in a tier list. A **tier** is
  the phase's capability band. One agent can run different models. Switching one never implies
  switching the others. Never say harness for the coding tool.
- **"Step"**: not a domain term, though it's natural to reach for ("which step is it on?"). The named
  sub-units of a phase are **acts** (Plan/Build/Seal) and, inside the Build act, **iterations**. The
  cockpit **phase rail** shows flattened *stations* (plan/coder/sensors/judge/seal/gate) for live
  watching: UI chrome, not a fourth domain unit. Say which one; never "step".
- **"iterate" vs "iteration"**: **iterate** is the junji *method verb* that grills a post-execution
  delta onto the backlog (headings + phase files) and then hands execution to `next` or yokai. **Iteration**
  is one Build-loop pass (coder → sensors → optional judge). Yokai never runs iterate; it only loops
  `next`. After the last `[todo]` it surfaces consolidate, mentioning iterate as the non-destructive alternative.
- **"building" vs "iteration" vs "station"**: backlog **`[building]`** is the act-level heading tag.
  A Build **iteration** is one coder→sensors→judge pass inside that act. A rail **station** is TUI
  chrome (plan/coder/sensors/judge/seal/gate), not a backlog tag.
- **"Turn" vs "Session"**: distinct concepts. A **turn** is the unit of *work* (one prompt→stop exchange);
  a **session** is the ACP *container* it runs in (its `session_id`). Finished turns normally use fresh
  sessions; token savings reuses them (ADR-0050). An interrupted turn may reattach (ADR-0041). A phase
  is several turns: exactly what the `[w]` sessions view shows, grouped under their phase (ADR-0009).
  Say "turn" for the work, "session" for the ACP identity the view and logs record. **STOPPED** is TUI run
  chrome, not a session. The `[w]` key cycles three body views: Cockpit → Sessions → Deliverable (ADR-0019).
- **"Supervisor"**: the supervisor waits for each turn. It does not fan out work. Never call it an
  orchestrator. There is no swarm and no plain/swarm strategy to assess or preserve (ADR-0062).
  Never call the recovery selector **triage**.
- **"Agent stream" vs "session log"**: the **agent stream** is the ephemeral cockpit pane (current phase,
  bounded); the **session log** is durable per-turn JSONL on disk. Do not say "session log" for live
  scrollback (ADR-0025).
- **"Deliverable" vs live edits**: a **deliverable** is the post-verify commit range on disk; live
  edit tool calls (a **tool-call row** with a bounded diff preview) are breadcrumbs during a turn, not a deliverable.
- **"Recovery" vs "Stall"**: a **stall** is a *blind* liveness miss (second consecutive no-progress);
  **recovery** is a *targeted* cycle on a *classified* contract violation. Repair pre-empts the stall for a
  green-gate bookkeeping miss. Never call a recovery a retry.
- **"Recovery" vs "Build loop"**: Diagnose sits *above* a loop: it may grant another Budget run; it is not
  an **iteration** within one. Repair is outside the loop: post-gate-green bookkeeping.
- **"Recovery" vs "Judge"**: the **judge** vetoes within a single Build **iteration**'s diff; **Diagnose**
  names the next recovery action after Build. Neither can grant "done".
- **"Save" vs snapshot**: a **save** is a written episode; it does not restore the tree. Re-entry continues
  the run from the current disk state.
- **"recovery: false" vs last look**: off means Halt immediately, not 0010's bounded last look.
- **"Dirty tree" vs gate side-effects**: the clean-tree contract only counts paths that were already dirty
  *before* the supervisor ran the gate. Files the gate itself rewrote are not a bookkeeping miss and must
  not trigger repair.

## Example dialogue

**Dev:** The supervisor picked phase 7 but it's gated: what happens?
**Expert:** Without explicit `--allow-gated`, Yokai halts so a human can decide. There's no per-phase prompt;
`--guarded` is the safer mode when you want that halt.
**Dev:** And once the agent says it's finished?
**Expert:** Doesn't matter what the agent says. The supervisor checks the contract: phase marked `[done]`, a new
commit, gate green. If the gate's red, the phase isn't done: Seal's `[done]` is provisional, and the supervisor
un-marks the backlog so a relaunch retries that phase (ADR-0036). The Seal commit stays on disk.
**Dev:** Where do I see why it stopped?
**Expert:** The run ledger: one line per run with the gate result and cost. The tool calls scrolling by
live were progress events; the ledger is the durable record.

### Preparation wizard

The shared interactive surface for project configuration and run preparation, reached through
startup, explicit setup, or the cockpit at a phase boundary. Runtime preferences can precede a
method plan; execution readiness requires the complete method handoff and reviewed checks.

**Setup review**:
The final summary of configuration, environment, checks, and phase choices before the operator starts
execution or leaves preparation. It is distinct from gate review and phase-assessment approval.
_Avoid_: phase approval, automatic start
