# Tori — threat model

Tori runs one agent turn over ACP and streams what the agent did. It is the only
code in koi that talks to coding agents. Decision records (driver): posture and
non-retention,
[ADR-0066](../yokai/docs/adr/0066-autonomous-permission-and-non-retention.md);
the SDK and protocol version,
[ADR-0067](../yokai/docs/adr/0067-latest-acp-sdk-on-stable-protocol-v1.md);
protocol duties and graceful cancel,
[ADR-0068](../yokai/docs/adr/0068-acp-v1-correctness-graceful-cancel-and-close-policy.md);
progress events,
[ADR-0069](../yokai/docs/adr/0069-tori-progress-events-tool-call-lifecycle-bounded-and-coalesced.md);
and how an
agent is found and launched,
[ADR-0073](../yokai/docs/adr/0073-agents-from-the-acp-registry.md).
User-facing summary: the site's Security and privacy page, and "Tori, the
connector" (architecture) for protocol coverage.

## Stance

- **The agent is trusted with the repo and the user's environment.** koi is built
  for unattended runs. Write roles (and the one-off `yokai turn`, ADR-0076, and
  `yokai chat`, ADR-0084) get
  `PermissionMode::ApproveAll`; read-only roles
  (judge, diagnose, preparation) get `ApproveReads` (read, search, fetch). Neither is
  user-configurable. The safety net is the gate, Git and the optional sandbox.
- **The environment is inherited by decision.** The adapter child gets the
  caller's full environment. Tori does not filter it.
- **Tori neither stores nor filters content.** It does not persist prompts, pictures, file
  contents or the environment. The only file it writes is the live-session handle
  (session id, agent, role), mode `0600` on Unix, removed when the turn finishes
  without error (token-savings lanes keep it on purpose to resume). It relays what
  the agent says as is, except for terminal control sequences, which it strips
  (see "Output sanitizing").
- **koi creates no new leak path.** Everything Tori relays comes from the
  developer's own agent or the developer's own sensors, in the developer's own
  terminal, logs and repository. koi does not look for or mask secrets in that
  text: masking was best effort and promised more than it delivered. Keeping
  secrets out of commits is the job of a secret scanner in the developer's gate or
  CI and of the forge's secret scanning. Yokai's prompts add a layered reminder
  to the agents, outside Tori
  ([ADR-0074](../yokai/docs/adr/0074-secrets-check-in-layers-by-prompt.md)).

## Launching the agent (ADR-0073, `src/launch.rs`)

- **Tori does not choose what to run.** The caller passes a `ResolveAgent`; for
  each agent name it returns an `AgentLaunch` (absolute program, argv, extra env)
  or a typed error (`AgentNotFound` with the install command). Tori holds no
  per-agent recipe, no `PATH` lookup and no `npx` fallback.
- **The launch is checked before spawning.** The program must be absolute and
  NUL-free, argv has at most 64 entries of 4 KiB each, env names are plain and
  values NUL-free; a program that disappeared since it was resolved is
  `AgentNotFound` ("reinstall it"). The resolver's message is sanitized.
- **No network, no install.** Finding, downloading, verifying and installing
  agents is koi's (`koi agents`, `crates/koi/src/agents/`), never part of a turn.
  Yokai's resolver reads install records and takes a shared lease on the version
  it launches so `koi agents update` never deletes a running binary. The
  architecture sensors fail if Tori gains registry, archive, checksum or
  package-manager code, or if any run-time path spawns an installer.

## Output sanitizing (`src/sanitize.rs`)

`tori::sanitize` strips terminal control sequences so agent text can never drive
the developer's terminal or pollute a CI log: CSI, OSC (window titles,
hyperlinks), DCS/APC/PM/SOS strings, two-byte and nF `ESC` escapes, C1 controls
and stray C0 controls. It keeps `\n` and `\t`; `\r\n` and a lone `\r` become
`\n`. It is deterministic. It is applied at the boundary, in `ProgressEmitter` and
on the errors Tori returns, so every consumer gets text that cannot drive a
terminal:

| Covered | How |
| --- | --- |
| `AgentText`, `Thought` | Streamed through a per-stream carry: only an escape sequence left unterminated at the end of a chunk is held, at most `STREAM_HOLD_CAP` bytes, until it completes or a non-text event / `flush` releases it, so a split sequence is stripped whole |
| `Notice`, `Raw` | Sanitized whole |
| Structured events (ADR-0069): `ToolCall` (id, title, location paths, text content, diff path and old/new text), `NonTextContent` (MIME type, URI, name, text excerpt), `Plan` entries, `SessionInfo`, `AvailableCommands`, `Mode`, `ConfigChanged` | Every string sanitized **then** cut to its cap (`src/events.rs`), so a cut never leaves half a sequence |
| Adapter stderr tail | Last 12 lines, each cut to 512 bytes, sanitized |
| `TurnSummary.error`, `list_models` / `list_session_options` / `preflight::handshake` errors (`ToriError.message`, `ToriError.stderr_tail`) | Sanitized |
| Login methods from `initialize` (`AuthMethodInfo` id, name, description, terminal args) | Sanitized; a terminal method's `env` is not carried |
| `preflight::Handshake` agent name and version | Sanitized |

What it does **not** do: koi does not filter or mask secrets in what the agent
says or writes. A credential the agent prints reaches the developer's terminal,
and one it writes into a file is in the working tree, exactly as when the
developer runs the agent by hand. `SessionOpened` ids, `Model` ids and other
side-band fields are not free text and are not sanitized.

Yokai reuses `tori::sanitize` for agent- and sensor-derived text it commits under
`.koi/run/` (`FEEDBACK.md`, `saves/*.md`, `RECOVERY.md`, the `sessions.jsonl`
title) and for every line headless mode prints (logs and halts can carry a failing
sensor's output). Yokai's managed `.gitignore` block keeps the session handles out
of commits.

## What Tori holds in memory (ADR-0069)

Tori now carries pieces of customer code in memory, never on disk: a tool call's
diff (old and new text) and text output, and an embedded text resource's excerpt.
All of it is bounded and sanitized before it leaves the emitter:

- a diff keeps at most 8 KiB and 200 lines per side, with a `truncated` flag and the
  full line counts; tool text 4 KiB / 80 lines; a resource excerpt 2 KiB / 40 lines;
- one tool-call event carries at most 16 content items and 32 KiB of text; one-line
  fields at most 1 KiB; plans, commands and config changes 64 / 64 / 32 entries;
- text over 64 KiB is cut before sanitizing, far past what is kept;
- binary content (image or audio data, blob resources) is never copied, only its
  kind, MIME type, URI and name.

Under backpressure the emitter parks at most 32 tool calls (merged by id) plus one
snapshot per plan, session info, command list, mode and config change. The worst
case in flight is (progress channel + parked) × 32 KiB, a few MiB, and it is freed
when the consumer reads it or the turn ends (after at most 1 s of waiting).

## Pictures in a prompt (ADR-0085)

A caller can send pictures with a prompt (`TurnRequest.images`), as base64 it encoded itself.
Tori reads no file for them. It sends them only to an agent that advertises
`promptCapabilities.image`, only with an `image/*` type made of plain characters, at most
`PROMPT_IMAGES` (8, the latest) and `PROMPT_IMAGE_BYTES` (5 MiB of base64) each; what it leaves
out it says in a notice that carries a count and no content. The pictures live in memory until
the prompt is sent and are written nowhere; `PromptImage`'s `Debug` prints the type and the size,
never the data. `native_acp::tests`: `prompt_pictures_are_bounded_and_only_images`,
`a_picture_is_never_printed_by_debug`; `native_acp::tests::fake`:
`a_picture_is_sent_to_an_agent_that_takes_pictures`,
`a_picture_is_left_out_for_an_agent_that_takes_none`; `architecture.rs`:
`progress_buffers_are_bounded`.

## Transport (agent-client-protocol 5.x)

- **No line-length or queue bound.** The SDK reads the adapter's stdout line by line
  with no maximum line length, and its incoming/outgoing queues are unbounded; only
  messages parked for a not-yet-registered handler are capped (1024). A misbehaving
  adapter can grow Tori's memory. The turn timeout still bounds how long that lasts.
- **Stderr** is read by the SDK with a 64 KiB cap (whole capture and per line);
  Tori then keeps the last 200 lines, each cut to 512 bytes.
- **Child process.** The adapter is spawned without a shell, as its own process
  group. On a clean finish the SDK closes stdin, waits 1 s, then sends `SIGTERM`
  and, after 2 s, `SIGKILL` to the group; dropping the connection kills the group
  at once.
- **Stopping a turn (ADR-0068).** A caller's `CancelToken` or the turn timeout sends
  `session/cancel`; permission requests that arrive afterwards are answered
  `cancelled`; the agent gets `CANCEL_GRACE` (5 s) to end the prompt, the SDK's
  shutdown then gets `SHUTDOWN_SLACK` (4 s), and after that Tori drops the
  connection, which kills the group. A caller dropping the `run_turn` future still
  kills the group at once. The `tests::fake` unit tests prove both paths against a
  scripted agent (`tests/fixtures/fake-acp-agent.sh`).
- **Handshake.** `initialize` sends `clientInfo` (crate name and version; not a
  capability) and Tori refuses any protocol version but v1 (the SDK refuses it
  first). Tori never calls `authenticate` or runs a login. The SDK offers no way to set the child's working
  directory, so it inherits the caller's; the repo is passed as the canonical
  `session/new` cwd.

## Child sessions (ADR-0077)

Tori advertises `subagents` so an agent reports the child sessions it starts. After
the prompt is answered Tori keeps the connection open while a child is `running` or
`requires_action`, then for two seconds of silence; the turn budget and the caller's
cancel still end it (`session/cancel` for the parent, five seconds, then failure).
Tori keeps a child's title and state, for at most 64 children. It relays a child's
tool calls, bounded and sanitized like the parent's, and nothing else from a child.
It sends no request for a child session. `native_acp::tests::fake`:
`a_turn_waits_for_a_working_subagent`,
`a_cancel_while_a_subagent_works_cancels_the_parent`,
`a_turn_without_subagents_does_not_wait`.

## An agent kept between turns (ADR-0086)

A caller can ask for it with `NativeAcpConnector::keeping_agents(idle)`; without that, every
turn starts its own adapter and nothing outlives it. Asked for, an adapter is kept only after a
turn that ended well and will be continued, and is used again only for a turn that resumes its
session, for the same agent and folder. It is bounded: at most `KEPT_AGENTS` (4) adapters a
connector, each waiting at most `KEEP_IDLE_MAX` (30 minutes, less when the caller says so). It
ends as at the end of a turn when it has waited that long, when another takes its place, and
when the connector and its clones are dropped. During a turn nothing changes: dropping the turn
kills the adapter at once, and each turn has its own posture, budget and cancel. Between two
turns the adapter's events belong to no turn: they are dropped, and a permission request is
answered `cancelled`. A caller can also have an agent opened ahead of its first turn
(`open_ahead`, ADR-0088): it is started and its session opened, nothing is sent to it, and it
is kept under the same bounds. `native_acp::tests::fake`:
`an_agent_opened_ahead_takes_its_first_turn`,
`a_kept_agent_takes_the_next_turn_of_its_session`, `another_session_starts_its_own_agent`,
`a_kept_agent_goes_when_it_has_waited_long_enough`, `what_is_kept_is_bounded`,
`dropping_the_turn_still_kills_the_agent_at_once`; `architecture.rs`:
`progress_buffers_are_bounded`.

## Keeping the agent open (ADR-0078)

A caller can set `TurnRequest.keep_open`. After an `end_turn` with no child session
working, Tori then keeps the connection open until the caller releases it; the turn
budget and the caller's cancel still end it, as a failed turn. Tori reads no file
and runs no check to decide: the condition is the caller's. Only `yokai turn
--wait-for` uses it. `native_acp::tests::fake`:
`keep_open_holds_the_adapter_until_released`,
`keep_open_is_skipped_when_released_and_ends_on_cancel`.

## Out of scope by decision

Tori does not offer `fs/*`, `terminal/*` or elicitation. The first two would make
Tori read, write and run commands for the agent; they exist for editors and would
not confine an agent that keeps its own tools. Elicitation needs a human to answer
mid-turn, and an unattended run has none.

## Rules for contributors

Read this file before changing `crates/tori` (code or dependencies), a
`TurnRequest` call site, how yokai consumes `ProgressEvent` / `TurnSummary`, what
yokai writes under `.koi/run/`, or what headless prints. Each invariant names the
test that proves it; a change that breaks one changes the invariant, its test and,
where it is a decision, an ADR, in the same change. Run the whole set with
`script -q /dev/null cargo test --locked --workspace` and `cargo deny check`.
Unless a path is given, a `module::tests::name` test lives in `crates/tori/src/`.

- **No network.** No HTTP, WebSocket or socket client, telemetry or analytics in
  Tori; the agent is reached over the child's stdio only.
  `crates/tori/tests/architecture.rs`: `tori_has_no_network_client`.
- **Dependency allow-list.** A new crate in `crates/tori` carries a written
  justification, updates the allow-list and passes `cargo deny check`.
  `architecture.rs`: `tori_dependencies_match_the_allow_list`.
- **Tori writes only the live-session handle**, ids only, mode `0600`, and kept
  out of commits by yokai's `.gitignore` block. `architecture.rs`:
  `tori_writes_files_only_in_live_session`; `live_session::tests::handle_is_owner_only`;
  `crates/yokai/src/setup.rs`: `gitignore_block_keeps_session_handles_out_of_commits`.
- **Only the resolved launch.** Tori spawns the `AgentLaunch` its caller resolved
  (absolute program, argv, env), without a shell. No agent recipes, `PATH`
  lookups, downloads, installs or `npx` fallbacks in Tori; a run never installs an
  agent; `koi agents` installs are checksummed and fail closed (ADR-0073).
  `architecture.rs`: `tori_spawns_without_a_shell`,
  `tori_has_no_install_or_registry_code`, `no_agent_install_happens_during_a_run`,
  `no_unpinned_npx_yes_in_the_workspace`;
  `launch::tests::launches_must_be_absolute_programs_with_clean_argv`;
  `crates/koi-shared/src/acp_agents.rs`: `aliases_and_registry_ids_resolve_and_nothing_else_does`;
  `crates/koi/src/agents/install.rs`: `a_wrong_checksum_is_rejected_and_leaves_nothing`,
  `a_missing_checksum_is_refused_before_downloading`;
  `crates/koi/src/agents/archive.rs`: `hostile_tar_entries_are_refused`.
- **No user-facing permission option, and the autonomy notice stays.**
  `architecture.rs`: `permission_postures_are_the_two_internal_ones`;
  `crates/yokai/src/main.rs`: `permission_flag_is_gone`;
  `crates/yokai/tests/security.rs`: `autonomy_notice_stays_where_adr_0066_put_it`.
- **Read roles `ApproveReads`, write roles `ApproveAll`.** Judge, diagnose and
  preparation read; every other role writes, including the one-off `yokai turn`
  (ADR-0076), which keeps no session handle.
  `crates/yokai/src/acts.rs`: `write_roles_approve_all_and_the_judge_approves_reads`;
  `crates/yokai/src/one_turn.rs`: `a_one_off_turn_is_a_write_role_and_keeps_no_session`;
  `crates/yokai/src/supervisor.rs`: `diagnose_grants_one_steered_rerun_then_advances`;
  `native_acp::tests::approve_all_selects_allow`,
  `native_acp::tests::approve_reads_allows_read_denies_edit`.
- **A confined agent is never started loose.** A chat that asked for the macOS sandbox
  (`yokai::chat::confine`, ADR-0085) starts the agent under `sandbox-exec` or not at all.
  There it reads only what it is given, writes only its own state and a temporary folder of
  its own, and cannot change the settings that decide what it runs (ADR-0087). A new agent
  gets its state and settings named in `confine.rs` before it is offered to a confined chat.
  `crates/yokai/src/chat/confine.rs`: `a_confined_agent_starts_inside_the_sandbox_or_not_at_all`,
  `it_writes_only_its_own_state_and_reads_only_what_it_is_given`,
  `the_rules_of_every_agent_fit_in_a_launch`.
- **No trace-level `tracing` subscriber** in any crate. The ACP SDK (5.x) logs
  every JSON-RPC message at `trace`; it masks only MCP `env` and header values, so
  prompts, file contents and tool output would land in the log.
  `architecture.rs`: `no_crate_installs_a_tracing_subscriber`.
- **No unstable ACP features**, one client capability (`subagents`, ADR-0077),
  stable protocol v1 only, and Tori never authenticates for the agent. `architecture.rs`:
  `acp_sdk_enables_no_unstable_feature`,
  `no_workspace_crate_enables_unstable_acp_features`,
  `tori_never_authenticates_for_the_agent`;
  `native_acp::tests::initialize_advertises_only_the_subagents_capability`.
- **Every new text field goes through the sanitizer and a cap**: a new
  text-bearing `ProgressEvent` field or error path calls `tori::sanitize` and is
  bounded (`sanitized()` in `src/events.rs`), and is planted in the sensor; a new
  headless line goes through `sanitize_rendered`.
  `crates/tori/tests/control_sequences.rs`: `planted_control_sequences_never_appear_in_events_or_errors`;
  `architecture.rs`: `progress_buffers_are_bounded`;
  `crates/yokai/src/main.rs`: `headless_output_never_prints_a_planted_control_sequence`.
- **Reattach only for the same agent and role**, and a session that may be
  reattached is never closed. `live_session::tests::resume_id_clears_on_agent_mismatch`,
  `live_session::tests::resume_id_clears_on_role_mismatch`;
  `crates/tori/src/lib.rs`: `tests::bind_live_session_ignores_same_agent_other_role`;
  `native_acp::tests::sessions_close_only_when_nobody_will_reattach_them`.
- **Tori neither filters nor stores content.** It strips control sequences and
  nothing else; the agent inherits the environment untouched and Tori never reads
  or logs it. Do not re-add secret masking or a traffic log without a new ADR
  (ADR-0066, ADR-0072). `architecture.rs`: `tori_does_not_mask_secrets`,
  `tori_neither_filters_nor_logs_the_environment`.
