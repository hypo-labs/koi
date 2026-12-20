//! Yokai prepares and drives Junji projects; headless startup is read-only.

mod chat_cli;
mod guidance;
mod init;
mod onboarding;
mod one_turn;
mod preparation;
mod sensor_setup;
mod setup;
mod wizard;

use anyhow::{bail, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use std::io::IsTerminal;
use std::path::PathBuf;
use tokio::sync::mpsc::channel;
use tori::{AgentConnector, NativeAcpConnector, ProgressEvent, PROGRESS_CHANNEL_CAP};
use yokai::abort::{AbortHandle, AbortRequest, STOP_BOUND};
use yokai::config::{self, DEFAULT_WORKING_FOLDER};
use yokai::preflight;
use yokai::progress_line::{RowStatus, ToolRow, Tracker, Update};
#[cfg(test)]
use yokai::supervisor::{Halt, HaltCode};
use yokai::supervisor::{Outcome, Supervisor, SupervisorEvent};
use yokai::tui;

#[derive(Parser, Debug)]
#[command(
    name = "yokai",
    version,
    about = "Drive a junji project. junji is the method; yokai is the driver"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Working folder (default: .koi/run).
    #[arg(global = true, long, default_value = DEFAULT_WORKING_FOLDER)]
    working_folder: PathBuf,

    /// Git repo the agent works in (defaults to current dir).
    #[arg(global = true, long, default_value = ".")]
    repo: PathBuf,

    /// Agent to drive (claude | cursor | opencode | codex). Omit to use yokai.yml (else claude).
    #[arg(global = true, long)]
    agent: Option<String>,

    /// Model the agent should run (opaque id, e.g. `opus`). Overrides yokai.yml.
    #[arg(global = true, long)]
    model: Option<String>,

    /// Effort/reasoning level (opaque, e.g. `high`). Overrides yokai.yml.
    #[arg(global = true, long)]
    effort: Option<String>,

    /// Halt at each [gated] phase (the default; retained for existing invocations).
    #[arg(global = true, long)]
    guarded: bool,

    /// Explicitly authorize gated phases for this invocation; standing directives still apply.
    #[arg(global = true, long, conflicts_with = "guarded")]
    allow_gated: bool,

    /// Run exactly one phase, then exit (instead of looping until a halt).
    #[arg(global = true, long)]
    once: bool,

    /// Reuse planning/implementation/seal and review sessions. Review stays on.
    #[arg(global = true, long)]
    token_savings: bool,

    /// Disable saved token savings for this invocation.
    #[arg(global = true, long, conflicts_with = "token_savings")]
    no_token_savings: bool,

    /// Run-wide cost ceiling in US dollars: halt before a phase's turn once the
    /// run has spent this much (summed from the ledger, agent-reported). Omit for
    /// unbounded. The preferred meter; pairs with --max-tokens as the fallback.
    #[arg(global = true, long)]
    max_cost: Option<f64>,

    /// Run-wide token ceiling: halt before a phase's turn once the run has spent
    /// this many tokens (summed from the ledger). Omit for unbounded. The fallback
    /// meter when the agent doesn't report cost.
    #[arg(global = true, long)]
    max_tokens: Option<u64>,

    /// Stream plain text instead of the TUI (also implied when stdout isn't a TTY).
    #[arg(global = true, long)]
    headless: bool,

    /// Headless output as JSON, one object per line: text chunks, then a final
    /// `result` record with the outcome and, on a halt, its code (ADR-0082).
    /// Implies --headless.
    #[arg(global = true, long)]
    json: bool,

    /// Max Build correction iterations. Overrides yokai.yml `build.max_iters`.
    /// With neither set the limit is 3; only `max_iters: unlimited` in the YAML removes it.
    #[arg(global = true, long)]
    max_iters: Option<u32>,

    /// Compatibility flag. Preparation always ends with review and Start run.
    #[arg(global = true, long)]
    detail: bool,

    /// Cockpit theme: terminal (default) / yoru / hiru. yoi and asa alias to yoru. Overrides `YOKAI_THEME`.
    #[arg(global = true, long, value_enum, env = "YOKAI_THEME")]
    theme: Option<ThemeArg>,

    /// Force the local supervisor even when `sandbox.enabled` is true (ADR-0024 / ADR-0027).
    /// Launch-only — never written to yokai.yml.
    #[arg(global = true, long)]
    host: bool,

    /// Internal readiness pass, including the sensors, without starting a phase.
    #[arg(global = true, long, hide = true)]
    check_gate: bool,

    #[arg(global = true, long, hide = true)]
    smoke_sensors: Option<PathBuf>,

    #[arg(global = true, long, hide = true)]
    preparation_job: Option<String>,

    #[arg(global = true, long, hide = true)]
    preparation_lease: Option<PathBuf>,

    #[arg(global = true, long, hide = true)]
    preparation_return: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Configure this project, review preparation, then choose Start run or Save and exit.
    Setup,
    /// Print bundled helper guidance without project setup or installed skills.
    Guidance {
        #[arg(value_enum)]
        operation: guidance::Operation,
    },
    /// Check tools, prepared files and gate review without changing setup.
    Doctor {
        /// Also probe authentication through the configured agents.
        #[arg(long)]
        probe: bool,
    },
    /// Run one agent turn outside a run: send a prompt, print what the agent does.
    ///
    /// Needs no prepared project and changes no run file. The agent acts without
    /// asking and may edit the repository. `--repo`, `--model` and `--effort` apply.
    Turn {
        /// Agent to run (claude | cursor | opencode | codex | antigravity, or an installed id).
        #[arg(required_unless_present = "list")]
        name: Option<String>,
        /// The prompt. Omit it, or pass `-`, to read it from stdin.
        prompt: Option<String>,
        /// List instead of running: the agents a turn can use, or, with an
        /// agent, the models it offers.
        #[arg(long, conflicts_with_all = ["prompt", "wait_for"])]
        list: bool,
        /// Keep the agent open after its turn until this file exists (new or
        /// changed). For agents that finish work in the background, such as
        /// an image job. Relative to `--repo`.
        #[arg(long, value_name = "FILE")]
        wait_for: Option<PathBuf>,
        /// Longest wait for `--wait-for` once the turn has ended, in seconds.
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 300,
            requires = "wait_for"
        )]
        wait_timeout: u64,
    },
    /// Talk with one agent: a conversation, not one prompt (ADR-0084).
    ///
    /// Each line is a message; the agent's session is resumed every turn, and
    /// `/agent`, `/model` and `/effort` change it between turns (`/help`). The
    /// agent acts without asking and may edit the repository; each turn ends with
    /// the files it changed. `--repo`, `--model` and `--effort` apply.
    Chat {
        /// Agent to talk with (claude | cursor | opencode | codex | antigravity, or an installed id).
        name: String,
        /// A first message, sent before reading stdin.
        message: Option<String>,
    },
    /// Explicitly migrate legacy config.yml and sandbox.yml; keep .legacy originals.
    Migrate {
        /// Resolve conflicting values explicitly (legacy or new).
        #[arg(long, value_enum)]
        prefer: Option<MigrationPreference>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum MigrationPreference {
    Legacy,
    New,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ThemeArg {
    Terminal,
    #[value(alias = "yoi", alias = "asa")]
    Yoru,
    Hiru,
}

impl From<ThemeArg> for config::ThemeHour {
    fn from(t: ThemeArg) -> Self {
        match t {
            ThemeArg::Terminal => config::ThemeHour::Terminal,
            ThemeArg::Yoru => config::ThemeHour::Yoru,
            ThemeArg::Hiru => config::ThemeHour::Hiru,
        }
    }
}

/// The global options `yokai turn` reads. Its help hides the others.
const TURN_GLOBALS: [&str; 3] = ["repo", "model", "effort"];

/// The help of `yokai turn`, without the global options it ignores. Built on a copy of the
/// command used only for display: parsing is untouched, so those options still parse.
fn turn_help(long: bool) -> String {
    let command = Cli::command();
    // clap copies a global option into a subcommand only when the subcommand has none by
    // that id, so a hidden copy placed here first is the one the help shows.
    let ignored: Vec<clap::Arg> = command
        .get_arguments()
        .filter(|arg| arg.is_global_set() && !TURN_GLOBALS.contains(&arg.get_id().as_str()))
        .map(|arg| arg.clone().hide(true))
        .collect();
    let mut command = command.mut_subcommand("turn", |turn| turn.args(ignored));
    command.build();
    let turn = command
        .find_subcommand_mut("turn")
        .expect("turn is a subcommand");
    let help = if long {
        turn.render_long_help()
    } else {
        turn.render_help()
    };
    help.to_string()
}

/// Parse the command line. `yokai turn --help` gets [`turn_help`]; everything else is clap's.
fn parse_cli() -> Cli {
    let args: Vec<String> = std::env::args().collect();
    match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp && asks_turn_help(&args) => {
            print!("{}", turn_help(args.iter().any(|a| a == "--help")));
            std::process::exit(0);
        }
        Err(e) => e.exit(),
    }
}

/// Whether a help request is for the `turn` subcommand: `turn` comes before the help flag.
fn asks_turn_help(args: &[String]) -> bool {
    let turn = args.iter().position(|a| a == "turn");
    let help = args.iter().position(|a| a == "--help" || a == "-h");
    matches!((turn, help), (Some(turn), Some(help)) if turn < help)
}

fn main() -> Result<()> {
    // While a tryout is active its yokai runs in place of this one (framework ADR-0021). The
    // sandbox's inner yokai is a Linux build of its own and is left alone.
    if !yokai::sandbox::is_inner() {
        koi_shared::tryout::redirect("yokai", std::io::stderr().is_terminal());
    }
    drive()
}

#[tokio::main]
async fn drive() -> Result<()> {
    let a = parse_cli();
    if let Some(Command::Guidance { operation }) = a.command {
        print!("{}", operation.text());
        return Ok(());
    }
    let interactive = !a.headless
        && !a.json
        && a.preparation_job.is_none()
        && !a.check_gate
        && a.smoke_sensors.is_none()
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !yokai::sandbox::is_inner();
    let headless =
        a.headless || a.json || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal();
    if interactive && koi_shared::notify::allowed(std::io::stderr().is_terminal()) {
        // Cached and at most daily; never blocks, never installs (framework ADR-0015).
        if let Some(line) = koi_shared::notify::notice(env!("CARGO_PKG_VERSION")) {
            eprintln!("{line}");
        }
    }
    let setup = matches!(a.command, Some(Command::Setup));
    if setup && !interactive {
        bail!("`yokai setup` needs an interactive terminal on the host; no setup changes made");
    }
    let repo = std::fs::canonicalize(&a.repo)?;
    if setup && !init::is_git_repo(&repo).await {
        bail!("run `git init` in your project before `yokai setup`; no setup changes made");
    }
    if let Some(Command::Chat { name, message }) = &a.command {
        if a.agent.is_some() {
            bail!("`yokai chat` takes the agent as its first argument, not `--agent`");
        }
        let choice = yokai::chat::Choice {
            agent: name.clone(),
            model: a.model.clone(),
            effort: a.effort.clone(),
        };
        return chat_cli::run(repo, choice, message.clone()).await;
    }
    if let Some(Command::Turn {
        name,
        prompt,
        wait_for,
        wait_timeout,
        list,
    }) = &a.command
    {
        if *list {
            match name {
                None => print!("{}", one_turn::list_agents()),
                Some(agent) => match one_turn::list_models(&repo, agent).await {
                    Ok(models) => print!("{models}"),
                    Err(e) => bail!(
                        "cannot list the models of `{agent}`: {}",
                        tori::sanitize(&format!("{e:#}"))
                    ),
                },
            }
            return Ok(());
        }
        let name = name
            .as_deref()
            .expect("clap requires the agent unless --list");
        let wait = wait_for.as_deref().map(|file| {
            one_turn::FileWait::new(&repo, file, std::time::Duration::from_secs(*wait_timeout))
        });
        return run_turn(&a, repo, name, prompt.as_deref(), wait).await;
    }
    let working_folder = if a.working_folder.is_absolute() {
        a.working_folder.clone()
    } else {
        repo.join(&a.working_folder)
    };
    let migrate = matches!(a.command, Some(Command::Migrate { .. }));
    if let Some(Command::Migrate { prefer }) = a.command {
        let preference = prefer.map(|p| match p {
            MigrationPreference::Legacy => yokai::settings::Preference::Legacy,
            MigrationPreference::New => yokai::settings::Preference::New,
        });
        let conflicts = yokai::settings::migrate(&working_folder, preference)?;
        println!("✓ migration complete; recoverable originals have .legacy suffixes");
        for conflict in conflicts {
            println!("  resolved {conflict}");
        }
    }
    let doctor = matches!(a.command, Some(Command::Doctor { .. }));
    if !doctor && !migrate && !yokai::settings::legacy_paths(&working_folder)?.is_empty() {
        bail!("legacy configuration found — run `yokai migrate` (no setup changes made)");
    }
    let overrides = config::Overrides {
        token_savings: if a.token_savings {
            Some(true)
        } else if a.no_token_savings {
            Some(false)
        } else {
            None
        },
        repo,
        working_folder,
        agent: a.agent.clone(),
        model: a.model.clone(),
        effort: a.effort.clone(),
        max_iters: a.max_iters,
        allow_gated: a.allow_gated,
        run_once: a.once,
        max_cost: a.max_cost,
        max_tokens: a.max_tokens,
        theme: a.theme.map(Into::into),
    };
    let mut cfg = preparation::resolve(&overrides, a.host)?;
    if !doctor
        && a.preparation_job.is_none()
        && a.smoke_sensors.is_none()
        && !yokai::sandbox::is_inner()
    {
        // Removed keys (ADR-0066): load, ignore, and say so once per launch.
        for warning in config::removed_settings_warnings(&cfg.working_folder) {
            eprintln!("⚠ {warning}");
        }
    }
    if let Some(operation) = &a.preparation_job {
        return preparation::child_with_lease(
            &cfg,
            operation,
            a.smoke_sensors.as_deref(),
            a.preparation_lease.as_deref(),
        )
        .await;
    }
    if let Some(directory) = &a.smoke_sensors {
        return sensor_setup::smoke_inner(&cfg, directory).await;
    }
    if migrate {
        if yokai::gate_review::migrate_legacy(&cfg)? {
            println!("✓ legacy gate receipt migrated into durable settings");
        }
        return Ok(());
    }
    if let Some(Command::Doctor { probe }) = a.command {
        return onboarding::doctor(&cfg, probe).await;
    }
    if interactive && a.command.is_none() {
        // First bare run only: point at missing skills; never install them.
        if let Some(homes) = yokai::agent_skills::Homes::from_env() {
            for line in yokai::agent_skills::first_run_hint(
                &cfg.agents_in_use(),
                &cfg.repo,
                &homes,
                &yokai::sandbox::dirs_data_koi(),
            ) {
                eprintln!("{line}");
            }
        }
    }
    if !setup {
        onboarding::require_prepared(&cfg.working_folder)?;
    }
    if !interactive && preparation::needed(&cfg) {
        if let Err(reason) = yokai::gate_review::check(&cfg) {
            bail!("gate is not ready: {reason}; no setup changes made");
        }
        if let Err(reason) = yokai::assessment::check(&cfg) {
            bail!("phase assessment is not ready: {reason}; no setup changes made");
        }
        bail!("settings are missing — run `yokai setup` in a terminal; no setup changes made");
    }
    if a.check_gate {
        return onboarding::check_readiness(&cfg).await;
    }
    let mut open_preparation = interactive && (setup || preparation::needed(&cfg));
    let mut menu = setup;
    loop {
        if open_preparation {
            if !preparation::run(&overrides, a.host, menu, a.detail).await? {
                return Ok(());
            }
            cfg = preparation::resolve(&overrides, a.host)?;
        }
        onboarding::require_prepared(&cfg.working_folder)?;
        if yokai::sandbox::should_launch_sandbox(
            cfg.sandbox.enabled,
            a.host,
            yokai::sandbox::is_inner(),
        ) {
            let mut argv = supervisor_args(&a);
            // The inner cockpit can return to its host's preparation surface at a phase boundary.
            let handoff = tempfile::Builder::new()
                .prefix(".yokai-preparation-")
                .tempdir_in(&cfg.working_folder)?;
            let request = handoff.path().join("request");
            if !headless {
                argv.extend(["--preparation-return".into(), request.display().to_string()]);
            }
            yokai::sandbox::launch(&cfg, &argv)?;
            if request.is_file() && interactive {
                open_preparation = true;
                menu = true;
                continue;
            }
            return Ok(());
        }
        let fails = preflight::fail_fast(&cfg).await;
        if !fails.is_empty() {
            if interactive {
                open_preparation = true;
                menu = setup;
                continue;
            }
            for check in fails {
                eprintln!("✗ {}: {}", check.label, check.detail);
            }
            bail!("preflight failed — use `yokai setup` or `yokai doctor --probe`");
        }
        let connector: Box<dyn AgentConnector> =
            Box::new(NativeAcpConnector::new(yokai::agent_launch::shared()));
        if headless {
            return run_headless(cfg, connector, a.json).await;
        }
        match tui::run(cfg.clone(), connector).await? {
            tui::Exit::Quit => return Ok(()),
            tui::Exit::Prepare => {
                if yokai::sandbox::is_inner() {
                    let request = a.preparation_return.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("preparation requires relaunching yokai on the host")
                    })?;
                    std::fs::write(request, "prepare\n")?;
                    return Ok(());
                }
                open_preparation = true;
                menu = true;
            }
        }
    }
}

/// Forward launch options, never the host-only setup command, into a sandbox.
fn supervisor_args(a: &Cli) -> Vec<String> {
    let mut args = vec![
        "yokai".into(),
        "--repo".into(),
        a.repo.display().to_string(),
        "--working-folder".into(),
        a.working_folder.display().to_string(),
    ];
    for (flag, value) in [
        ("--agent", a.agent.clone()),
        ("--model", a.model.clone()),
        ("--effort", a.effort.clone()),
        ("--max-cost", a.max_cost.map(|v| v.to_string())),
        ("--max-tokens", a.max_tokens.map(|v| v.to_string())),
        ("--max-iters", a.max_iters.map(|v| v.to_string())),
        (
            "--theme",
            a.theme
                .and_then(|v| v.to_possible_value())
                .map(|v| v.get_name().to_owned()),
        ),
    ] {
        if let Some(value) = value {
            args.extend([flag.into(), value]);
        }
    }
    for (flag, enabled) in [
        ("--guarded", a.guarded),
        ("--allow-gated", a.allow_gated),
        ("--once", a.once),
        ("--token-savings", a.token_savings),
        ("--no-token-savings", a.no_token_savings),
        ("--headless", a.headless),
        ("--json", a.json),
        ("--detail", a.detail),
        ("--host", a.host),
    ] {
        if enabled {
            args.push(flag.into());
        }
    }
    args
}

/// `yokai turn`: one prompt, one agent, outside any run (ADR-0076).
async fn run_turn(
    a: &Cli,
    repo: PathBuf,
    agent: &str,
    prompt: Option<&str>,
    wait: Option<one_turn::FileWait>,
) -> Result<()> {
    if a.agent.is_some() {
        bail!("`yokai turn` takes the agent as its first argument, not `--agent`");
    }
    let prompt = one_turn::read_prompt(prompt)?;
    let mut req = one_turn::request(
        repo,
        agent.to_string(),
        a.model.clone(),
        a.effort.clone(),
        prompt,
    );
    // `--wait-for` (ADR-0078): the watcher releases the hold when the file is there.
    let watcher = wait.clone().map(|wait| {
        let hold = tori::KeepOpen::new();
        req.keep_open = Some(hold.clone());
        tokio::spawn(one_turn::watch(wait, hold))
    });
    let connector = NativeAcpConnector::new(yokai::agent_launch::shared());
    let mut out = std::io::stdout();
    match one_turn::pump(&connector, req, &mut out).await? {
        one_turn::End::Done(summary) => {
            if let Some(watcher) = watcher {
                watcher.abort();
            }
            let (mut code, line) = one_turn::verdict(agent, &summary);
            eprintln!("{line}");
            if let Some(wait) = wait.filter(|_| code == 0) {
                let file = tori::sanitize(&wait.path().display().to_string());
                if wait.fresh().is_some() {
                    eprintln!("✓ file ready: {file}");
                } else {
                    eprintln!(
                        "⚠ {file} did not appear within {}s of the turn's end",
                        wait.limit().as_secs()
                    );
                    code = one_turn::EXIT_PARTIAL;
                }
            }
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        one_turn::End::PipeClosed => std::process::exit(EXIT_PIPE_CLOSED),
    }
}

/// Exit status when the reader of headless stdout goes away (`yokai --headless | head`):
/// 128 + SIGPIPE, what a shell reports for a tool the closed pipe killed (ADR-0065).
const EXIT_PIPE_CLOSED: i32 = 141;

async fn run_headless(
    cfg: config::RunConfig,
    connector: Box<dyn AgentConnector>,
    json: bool,
) -> Result<()> {
    let sup = Supervisor::new(cfg, connector);
    let (tx, rx) = channel(PROGRESS_CHANNEL_CAP);
    let mut out = std::io::stdout();
    let format = if json { Format::Json } else { Format::Text };
    match pump_headless(sup.run(tx), rx, &mut out, sup.abort_handle(), format).await? {
        Headless::Finished(Outcome::Halt(halt)) => {
            eprintln!("\n⚠ halt — {}", tori::sanitize(&halt.reason));
            std::process::exit(2);
        }
        Headless::Finished(_) => Ok(()),
        Headless::PipeClosed => {
            // `pump_headless` already stopped the agent (gracefully when a turn was
            // live, ADR-0071) and dropped the run, which kills anything left
            // (`kill_on_drop`); drop the supervisor before exiting.
            drop(sup);
            std::process::exit(EXIT_PIPE_CLOSED);
        }
    }
}

/// How a headless run ended.
#[derive(Debug)]
enum Headless {
    Finished(Outcome),
    /// The stdout reader closed the pipe; the run was stopped and dropped.
    PipeClosed,
}

/// Drive `run` while printing its events to `out`. A closed pipe on `out` stops the
/// run, exactly like quitting the cockpit, so no agent keeps working unobserved
/// (ADR-0065): a live agent turn is cancelled with `session/cancel` and given up to
/// [`STOP_BOUND`] to stop (ADR-0071), then the run future is dropped, which kills
/// whatever is left. Other write errors fail the run.
async fn pump_headless<W: std::io::Write>(
    run: impl std::future::Future<Output = Result<Outcome>>,
    mut rx: tokio::sync::mpsc::Receiver<SupervisorEvent>,
    out: &mut W,
    abort: AbortHandle,
    format: Format,
) -> Result<Headless> {
    let mut view = HeadlessView::default();
    let outcome = {
        tokio::pin!(run);
        loop {
            tokio::select! {
                done = &mut run => break done?,
                Some(ev) = rx.recv() => {
                    if write_all_or_closed(out, &view.render(ev), format)? {
                        stop_after_closed_pipe(run.as_mut(), &mut rx, &abort).await;
                        return Ok(Headless::PipeClosed);
                    }
                }
            }
        }
    };
    while let Ok(ev) = rx.try_recv() {
        if write_all_or_closed(out, &view.render(ev), format)? {
            return Ok(Headless::PipeClosed);
        }
    }
    let last = match (format, &outcome) {
        (Format::Json, outcome) => Some(result_record(outcome)),
        (Format::Text, Outcome::Complete) => {
            Some("\n✓ complete — no runnable phases\n".to_string())
        }
        (Format::Text, Outcome::Advanced(id)) => Some(format!("\n✓ advanced phase {id}\n")),
        (Format::Text, Outcome::Halt(_)) => None,
    };
    if let Some(line) = last {
        // Already in its final form: the JSON record must not be wrapped again.
        if write_or_closed(out, &Rendered::Out(line), Format::Text)? {
            return Ok(Headless::PipeClosed);
        }
    }
    Ok(Headless::Finished(outcome))
}

/// The reader is gone: cancel a live turn and wait (bounded) for the run to
/// unwind, discarding its events; the caller then drops it.
async fn stop_after_closed_pipe(
    mut run: std::pin::Pin<&mut impl std::future::Future<Output = Result<Outcome>>>,
    rx: &mut tokio::sync::mpsc::Receiver<SupervisorEvent>,
    abort: &AbortHandle,
) {
    if abort.abort() != AbortRequest::Graceful {
        return;
    }
    {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "· stdout closed — sent session/cancel to the agent; waiting up to {}s for it to stop",
            STOP_BOUND.as_secs()
        );
    }
    let deadline = tokio::time::sleep(STOP_BOUND);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut run => return,
            _ = &mut deadline => {
                use std::io::Write;
                let _ = writeln!(std::io::stderr(), "· the agent did not stop in time — killed it");
                return;
            }
            Some(_) = rx.recv() => {}
        }
    }
}

/// What headless stdout carries: the plain lines, or one JSON object per line
/// ending in a `result` record (`--json`, ADR-0082).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Json,
}

/// The last line of `--json` output: how the run ended and, on a halt, its code,
/// the phase in play and the sentence for a person.
fn result_record(outcome: &Outcome) -> String {
    let record = match outcome {
        Outcome::Complete => serde_json::json!({"type": "result", "outcome": "complete"}),
        Outcome::Advanced(id) => {
            serde_json::json!({"type": "result", "outcome": "advanced", "phase": id})
        }
        Outcome::Halt(halt) => {
            let mut record = serde_json::json!({
                "type": "result",
                "outcome": "halt",
                "code": halt.code.as_str(),
            });
            if let Some(phase) = &halt.phase {
                record["phase"] = serde_json::json!(phase);
            }
            record["reason"] = serde_json::json!(tori::sanitize(&halt.reason));
            record
        }
    };
    format!("{record}\n")
}

fn write_all_or_closed<W: std::io::Write>(
    out: &mut W,
    rs: &[Rendered],
    format: Format,
) -> Result<bool> {
    for r in rs {
        if write_or_closed(out, r, format)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Write one rendered event. `Ok(true)` means stdout's reader is gone.
fn write_or_closed<W: std::io::Write>(out: &mut W, r: &Rendered, format: Format) -> Result<bool> {
    match r {
        Rendered::Out(text) => {
            let line;
            let bytes = match format {
                Format::Text => text.as_bytes(),
                Format::Json => {
                    line = format!("{}\n", serde_json::json!({"type": "text", "text": text}));
                    line.as_bytes()
                }
            };
            match out.write_all(bytes) {
                Ok(()) => Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(true),
                Err(e) => Err(anyhow::anyhow!("writing headless output: {e}")),
            }
        }
        // Halts and stops stay on stderr; a closed stderr must not panic either.
        Rendered::Err(text) => {
            use std::io::Write;
            let _ = std::io::stderr().write_all(text.as_bytes());
            Ok(false)
        }
    }
}

/// One headless event, already formatted for its stream.
enum Rendered {
    Out(String),
    Err(String),
}

/// Format and sanitize one event. Progress text is already sanitized by Tori,
/// but logs and halts can carry sensor output (a failing check's last line), and
/// all of it may land in a terminal or a CI log: strip terminal control
/// sequences from everything headless prints (ADR-0066).
#[cfg(test)]
fn render_event(ev: SupervisorEvent) -> Rendered {
    sanitize_rendered(format_event(ev))
}

fn sanitize_rendered(r: Rendered) -> Rendered {
    match r {
        Rendered::Out(text) => Rendered::Out(tori::sanitize(&text)),
        Rendered::Err(text) => Rendered::Err(tori::sanitize(&text)),
    }
}

/// Headless output with the structured-event state of the live turn: tool calls
/// print when they finish (and when a command starts running), cancelled ones at
/// turn end, plus plan, title, mode and command-count lines. All sanitized.
#[derive(Default)]
struct HeadlessView {
    tracker: Tracker,
    /// The last stdout text ended mid-line (streamed agent text): the next
    /// line-shaped output starts on a new line.
    mid_line: bool,
}

impl HeadlessView {
    fn render(&mut self, ev: SupervisorEvent) -> Vec<Rendered> {
        let streamed = matches!(
            &ev,
            SupervisorEvent::Progress {
                event: ProgressEvent::AgentText(_) | ProgressEvent::Thought(_)
            }
        );
        let mut out = self.render_inner(ev);
        for r in &mut out {
            if let Rendered::Out(text) = r {
                if text.is_empty() {
                    continue;
                }
                if self.mid_line && !streamed && !text.starts_with('\n') {
                    text.insert(0, '\n');
                }
                self.mid_line = !text.ends_with('\n');
            }
        }
        out
    }

    fn render_inner(&mut self, ev: SupervisorEvent) -> Vec<Rendered> {
        let mut out = Vec::new();
        match &ev {
            SupervisorEvent::Progress { event } if yokai::progress_line::is_structured(event) => {
                if let Some(u) = self.tracker.apply(event) {
                    if let Some(line) = format_update(&u) {
                        out.push(Rendered::Out(line));
                    }
                }
                return out.into_iter().map(sanitize_rendered).collect();
            }
            SupervisorEvent::Progress {
                event: e @ ProgressEvent::SessionOpened { .. },
            } => {
                self.tracker.apply(e);
            }
            // The turn ended: calls that never finished were cancelled.
            SupervisorEvent::SessionRecorded(_)
            | SupervisorEvent::Stopped(_)
            | SupervisorEvent::Halted(_) => {
                for row in self.tracker.finish_turn() {
                    out.push(Rendered::Out(tool_line(&row)));
                }
            }
            _ => {}
        }
        out.push(format_event(ev));
        out.into_iter().map(sanitize_rendered).collect()
    }
}

/// `  ✓ Edit config.json · +3 −1` and the like.
fn tool_line(row: &ToolRow) -> String {
    let mark = match row.status {
        RowStatus::Done if row.is_edit() => "✎",
        s => s.mark(),
    };
    format!("  {mark} {}\n", row.text())
}

/// The headless line for one structured-event update, if it is worth one.
fn format_update(u: &Update) -> Option<String> {
    match u {
        Update::Tool {
            row,
            status_changed: true,
            ..
        } => match row.status {
            RowStatus::Running
                if matches!(
                    row.kind,
                    Some(tori::ToolKind::Execute | tori::ToolKind::Fetch)
                ) =>
            {
                Some(tool_line(row))
            }
            RowStatus::Done | RowStatus::Failed => Some(tool_line(row)),
            _ => None,
        },
        Update::Tool { .. } => None,
        Update::Plan(p) => Some(format!("  ☰ {}\n", p.summary())),
        Update::Title(Some(t)) => Some(format!("  ◆ session title: {t}\n")),
        Update::Title(None) => Some("  ◆ session title cleared\n".into()),
        Update::Commands(n) => Some(format!(
            "  … {n} command{} available\n",
            if *n == 1 { "" } else { "s" }
        )),
        Update::Mode(m) => Some(format!("  … mode: {m}\n")),
        Update::Config(t) | Update::Block(t) => Some(format!("  … {t}\n")),
    }
}

fn format_event(ev: SupervisorEvent) -> Rendered {
    let out = |s: String| Rendered::Out(format!("{s}\n"));
    match ev {
        SupervisorEvent::Log(m) => out(format!("· {m}")),
        SupervisorEvent::PhaseStarted { id, title } => out(format!("\n▶ {id} — {title}")),
        SupervisorEvent::ActStarted { act } => out(format!("\n── {} ──", act.label())),
        SupervisorEvent::IterationStarted { n, max } => out(format!(
            "  ↻ iteration {n}/{}",
            max.map(|m| m.to_string()).unwrap_or_else(|| "∞".into())
        )),
        SupervisorEvent::SensorResult { name, passed } => out(format!(
            "  {} sensor {name}",
            if passed { "✓" } else { "✗" }
        )),
        SupervisorEvent::JudgeStarted => out("  ⚖ judge starting".into()),
        SupervisorEvent::JudgeSkipped => out("  ⚖ judge skipped".into()),
        SupervisorEvent::JudgeReviewed { blocking, nits } => {
            out(format!("  ⚖ judge: {blocking} blocking, {nits} nit(s)"))
        }
        SupervisorEvent::GateStarted => out("  ▣ gate".into()),
        SupervisorEvent::SessionRecorded(r) => {
            let label = r.turn_label();
            let what = if label.is_empty() {
                r.phase.clone()
            } else {
                format!("{} · {label}", r.phase)
            };
            let model = r.model.as_deref().unwrap_or("—");
            let toks = r
                .tokens
                .map(|t| format!("{t} tok"))
                .unwrap_or_else(|| "—".into());
            out(format!("  ◆ session {what} · {model} · {toks}"))
        }
        SupervisorEvent::Progress { event } => Rendered::Out(format_progress(&event)),
        SupervisorEvent::PhaseVerified {
            id,
            gate_passed,
            advanced,
            commit_made,
            ..
        } => out(format!(
            "✔ {id} verified — advanced={advanced} commit={commit_made} gate={}",
            if gate_passed { "green" } else { "red" }
        )),
        SupervisorEvent::Recovering { phase, mode } => {
            out(format!("\n↻ recovering {phase} — {} mode", mode.as_str()))
        }
        SupervisorEvent::Halted(r) => Rendered::Err(format!("⚠ {r}\n")),
        SupervisorEvent::Stopped(r) => Rendered::Err(format!("⚠ stopped — {r}\n")),
        SupervisorEvent::Completed => out("✓ all phases done".into()),
    }
}

/// Headless progress line.
fn format_progress(p: &ProgressEvent) -> String {
    match p {
        ProgressEvent::SessionOpened {
            agent,
            session_id,
            resumed,
        } => format!(
            "  ◆ {agent} session {session_id} ({})\n",
            if *resumed { "resumed" } else { "new" }
        ),
        ProgressEvent::AgentText(t) => t.clone(),
        ProgressEvent::Thought(t) => t.clone(),
        // Structured events (ADR-0069) go through `HeadlessView`'s tracker.
        ProgressEvent::ToolCall(_)
        | ProgressEvent::NonTextContent { .. }
        | ProgressEvent::Plan(_)
        | ProgressEvent::SessionInfo(_)
        | ProgressEvent::AvailableCommands(_)
        | ProgressEvent::Mode { .. }
        | ProgressEvent::ConfigChanged(_) => String::new(),
        ProgressEvent::Model(m) => format!("  ⊙ model: {m}\n"),
        ProgressEvent::Usage { used, size } => format!("  ▒ context {used}/{size} tok\n"),
        ProgressEvent::ContextWindow { size } => format!("  ▒ context window {size} tok\n"),
        ProgressEvent::Notice(n) => format!("  … {n}\n"),
        ProgressEvent::Raw(r) => format!("  ? {r}\n"),
        ProgressEvent::TurnRestarted => "  ↻ replacing session; discarding partial output\n".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_launch_keeps_flags_and_path_values_without_forwarding_the_command() {
        let cli = Cli::try_parse_from([
            "yokai",
            "--repo",
            "setup",
            "setup",
            "--once",
            "--detail",
            "--model",
            "setup",
            "--agent",
            "opencode",
            "--max-cost",
            "4.5",
            "--max-tokens",
            "12000",
            "--theme",
            "hiru",
            "--allow-gated",
        ])
        .unwrap();
        assert!(matches!(cli.command, Some(Command::Setup)));
        let launch = Cli::try_parse_from(supervisor_args(&cli)).unwrap();
        assert!(launch.command.is_none());
        assert_eq!(launch.repo, PathBuf::from("setup"));
        assert_eq!(launch.model.as_deref(), Some("setup"));
        assert!(launch.once && launch.detail && launch.allow_gated);
        assert_eq!(launch.max_cost, Some(4.5));
        assert_eq!(launch.max_tokens, Some(12000));
        assert!(matches!(launch.theme, Some(ThemeArg::Hiru)));
    }

    #[test]
    fn turn_help_shows_only_the_global_options_it_reads() {
        for help in [turn_help(true), turn_help(false)] {
            assert!(help.contains("Usage: yokai turn"), "{help}");
            for shown in ["--repo", "--model", "--effort", "--list", "--wait-for"] {
                assert!(help.contains(shown), "{shown} missing from turn help");
            }
            for hidden in ["--working-folder", "--agent", "--max-iters", "--headless"] {
                assert!(!help.contains(hidden), "{hidden} shown in turn help");
            }
        }
        // Hidden from the help only: the options still parse with `turn`.
        assert!(
            Cli::try_parse_from(["yokai", "turn", "codex", "x", "--headless"])
                .unwrap()
                .headless
        );
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert!(asks_turn_help(&args(&["yokai", "turn", "--help"])));
        assert!(asks_turn_help(&args(&[
            "yokai", "--repo", "x", "turn", "-h"
        ])));
        assert!(!asks_turn_help(&args(&["yokai", "--help"])));
        assert!(!asks_turn_help(&args(&["yokai", "setup", "--help"])));
    }

    #[test]
    fn turn_takes_an_agent_and_an_optional_prompt() {
        let cli =
            Cli::try_parse_from(["yokai", "turn", "codex", "fix it", "--model", "m"]).unwrap();
        assert!(matches!(
            &cli.command,
            Some(Command::Turn { name, prompt, .. }) if name.as_deref() == Some("codex") && prompt.as_deref() == Some("fix it")
        ));
        assert_eq!(cli.model.as_deref(), Some("m"));
        let cli = Cli::try_parse_from(["yokai", "turn", "codex"]).unwrap();
        assert!(matches!(
            &cli.command,
            Some(Command::Turn { prompt: None, .. })
        ));
        assert!(Cli::try_parse_from(["yokai", "turn"]).is_err());
        let cli =
            Cli::try_parse_from(["yokai", "turn", "opencode", "x", "--wait-for", "a.png"]).unwrap();
        assert!(matches!(
            &cli.command,
            Some(Command::Turn { wait_for: Some(f), wait_timeout: 300, .. }) if f.to_str() == Some("a.png")
        ));
        assert!(Cli::try_parse_from(["yokai", "turn", "x", "y", "--wait-timeout", "9"]).is_err());
        for args in [
            &["yokai", "turn", "--list"][..],
            &["yokai", "turn", "--list", "codex"],
        ] {
            assert!(matches!(
                Cli::try_parse_from(args).unwrap().command,
                Some(Command::Turn { list: true, .. })
            ));
        }
        assert!(Cli::try_parse_from(["yokai", "turn", "--list", "codex", "a prompt"]).is_err());
    }

    #[test]
    fn permission_flag_is_gone() {
        // ADR-0066: the agent always acts without asking; no flag to change it.
        assert!(Cli::try_parse_from(["yokai", "--permission", "approve-all"]).is_err());
    }

    #[test]
    fn detail_compatibility_flag_is_accepted() {
        assert!(!Cli::try_parse_from(["yokai"]).unwrap().detail);
        assert!(Cli::try_parse_from(["yokai", "--detail"]).unwrap().detail);
    }

    #[test]
    fn token_savings_cli_is_opt_in() {
        assert!(!Cli::try_parse_from(["yokai"]).unwrap().token_savings);
        assert!(
            Cli::try_parse_from(["yokai", "--token-savings"])
                .unwrap()
                .token_savings
        );
    }

    fn tool(id: &str, started: bool, status: tori::ToolStatus) -> tori::ToolCallEvent {
        tori::ToolCallEvent {
            id: id.into(),
            started,
            title: started.then(|| "Read".into()),
            kind: started.then_some(tori::ToolKind::Other),
            status: Some(status),
            locations: started.then(Vec::new),
            content: started.then(Vec::new),
        }
    }

    fn shown(view: &mut HeadlessView, event: ProgressEvent) -> String {
        view.render(SupervisorEvent::Progress { event })
            .into_iter()
            .map(|r| match r {
                Rendered::Out(t) | Rendered::Err(t) => t,
            })
            .collect()
    }

    #[test]
    fn headless_prints_a_tool_call_when_it_finishes_with_its_accumulated_title() {
        let mut v = HeadlessView::default();
        // The start and an intermediate status print nothing for a read.
        assert_eq!(
            shown(
                &mut v,
                ProgressEvent::ToolCall(tool("c1", true, tori::ToolStatus::Pending))
            ),
            ""
        );
        let mut running = tool("c1", false, tori::ToolStatus::InProgress);
        running.title = Some("Read src/lib.rs".into());
        assert_eq!(shown(&mut v, ProgressEvent::ToolCall(running)), "");
        let line = shown(
            &mut v,
            ProgressEvent::ToolCall(tool("c1", false, tori::ToolStatus::Completed)),
        );
        assert_eq!(line, "  ✓ Read src/lib.rs\n");
        assert!(!line.starts_with('['), "{line}");
        // A command prints when it starts running, and again when it fails.
        let mut cmd = tool("c2", true, tori::ToolStatus::Pending);
        cmd.title = Some("cargo test".into());
        cmd.kind = Some(tori::ToolKind::Execute);
        assert_eq!(shown(&mut v, ProgressEvent::ToolCall(cmd)), "");
        assert_eq!(
            shown(
                &mut v,
                ProgressEvent::ToolCall(tool("c2", false, tori::ToolStatus::InProgress))
            ),
            "  ⚙ cargo test · execute\n"
        );
        assert_eq!(
            shown(
                &mut v,
                ProgressEvent::ToolCall(tool("c2", false, tori::ToolStatus::Failed))
            ),
            "  ✗ cargo test · execute · failed\n"
        );
    }

    #[test]
    fn headless_marks_unfinished_calls_cancelled_when_the_turn_stops() {
        let mut v = HeadlessView::default();
        let mut cmd = tool("c1", true, tori::ToolStatus::Pending);
        cmd.title = Some("cargo build".into());
        shown(&mut v, ProgressEvent::ToolCall(cmd));
        let out = v.render(SupervisorEvent::Stopped("aborted".into()));
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], Rendered::Out(t) if t == "  ⊘ cargo build · cancelled\n"));
        assert!(matches!(&out[1], Rendered::Err(_)));
    }

    #[test]
    fn headless_prints_one_line_per_other_update_and_only_changes() {
        let mut v = HeadlessView::default();
        let mode = ProgressEvent::Mode {
            id: "code".into(),
            name: Some("Code".into()),
        };
        assert_eq!(shown(&mut v, mode.clone()), "  … mode: Code\n");
        assert_eq!(shown(&mut v, mode), "");
        let mut edit = tool("e1", true, tori::ToolStatus::Pending);
        edit.kind = Some(tori::ToolKind::Edit);
        edit.title = Some("Edit".into());
        shown(&mut v, ProgressEvent::ToolCall(edit));
        let mut done = tool("e1", false, tori::ToolStatus::Completed);
        done.content = Some(vec![tori::ToolContent::Diff(tori::DiffPreview::new(
            "a.rs".into(),
            None,
            "x\n".into(),
        ))]);
        let line = shown(&mut v, ProgressEvent::ToolCall(done));
        assert_eq!(line, "  ✎ Edit · a.rs · new file +1\n");
        // Streamed text without a newline never swallows the next line.
        assert_eq!(
            shown(&mut v, ProgressEvent::AgentText("thinking".into())),
            "thinking"
        );
        let mut read = tool("r1", true, tori::ToolStatus::Pending);
        read.title = Some("Read .koi/run/FEEDBACK.md".into());
        read.kind = Some(tori::ToolKind::Read);
        read.locations = Some(vec![tori::ToolLocation {
            path: "/abs/repo/.koi/run/FEEDBACK.md".into(),
            line: None,
        }]);
        shown(&mut v, ProgressEvent::ToolCall(read));
        assert_eq!(
            shown(
                &mut v,
                ProgressEvent::ToolCall(tool("r1", false, tori::ToolStatus::Completed))
            ),
            "\n  ✓ Read .koi/run/FEEDBACK.md\n",
            "a title naming the file and the kind gets neither repeated"
        );
        assert_eq!(line.matches('\n').count(), 1, "{line:?}");
    }

    /// A writer whose reader has gone away after `ok` successful writes.
    struct ClosesAfter {
        ok: usize,
        written: String,
    }

    impl std::io::Write for ClosesAfter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.ok == 0 {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.ok -= 1;
            self.written.push_str(std::str::from_utf8(buf).unwrap());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Flags when the run future is dropped, standing in for the kill_on_drop agent.
    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn closed_stdout_stops_the_run_instead_of_panicking() {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = channel(PROGRESS_CHANNEL_CAP);
        let guard = DropFlag(dropped.clone());
        // A run that keeps logging and would never finish on its own.
        let run = async move {
            let _guard = guard;
            for n in 0..u64::MAX {
                let _ = tx.send(SupervisorEvent::Log(format!("line {n}"))).await;
                tokio::task::yield_now().await;
            }
            Ok(Outcome::Complete)
        };
        let mut out = ClosesAfter {
            ok: 3,
            written: String::new(),
        };
        let end = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pump_headless(run, rx, &mut out, AbortHandle::new(), Format::Text),
        )
        .await
        .expect("a closed pipe ends the run")
        .unwrap();
        assert!(matches!(end, Headless::PipeClosed), "{end:?}");
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(out.written, "· line 0\n· line 1\n· line 2\n");
    }

    /// An agent turn that waits for its cancel token, like Tori.
    struct WaitsForCancel(std::sync::Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl AgentConnector for WaitsForCancel {
        async fn run_turn(
            &self,
            req: tori::TurnRequest,
            _events: tokio::sync::mpsc::Sender<ProgressEvent>,
        ) -> Result<tori::TurnSummary> {
            req.cancel.expect("token").cancelled().await;
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(yokai::abort::cancelled_summary(&req.agent))
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(WaitsForCancel(self.0.clone()))
        }
    }

    #[tokio::test]
    async fn closed_stdout_cancels_a_live_turn_before_dropping_the_run() {
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let abort = AbortHandle::new();
        let conn = yokai::abort::CancellableConnector::new(
            std::sync::Arc::new(WaitsForCancel(cancelled.clone())),
            abort.clone(),
        );
        let (tx, rx) = channel(PROGRESS_CHANNEL_CAP);
        let run = async move {
            let (ptx, _prx) = tori::progress_channel();
            let turn = conn.run_turn(
                tori::TurnRequest {
                    continuation_prompt: None,
                    repo: ".".into(),
                    agent: "cursor".into(),
                    model: None,
                    effort: None,
                    session_options: Default::default(),
                    timeout: None,
                    prompt: "p".into(),
                    permission: tori::PermissionMode::ApproveAll,
                    live_session_path: None,
                    live_session_role: None,
                    resume_session_id: None,
                    keep_open: None,
                    images: Default::default(),
                    cancel: None,
                },
                ptx,
            );
            tokio::pin!(turn);
            // Keep logging while the turn is live, so the closed pipe is seen.
            loop {
                tokio::select! {
                    // Poll the turn first, so it is live before any log goes out.
                    biased;
                    s = &mut turn => {
                        let _ = s;
                        return Ok(Outcome::Halt(Halt {
                            code: HaltCode::Aborted,
                            phase: None,
                            reason: "aborted".into(),
                        }));
                    }
                    _ = tx.send(SupervisorEvent::Log("working".into())) => {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                }
            }
        };
        let mut out = ClosesAfter {
            ok: 2,
            written: String::new(),
        };
        let end = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pump_headless(run, rx, &mut out, abort, Format::Text),
        )
        .await
        .expect("a closed pipe ends the run within the bound")
        .unwrap();
        assert!(matches!(end, Headless::PipeClosed), "{end:?}");
        assert!(
            cancelled.load(std::sync::atomic::Ordering::SeqCst),
            "the turn saw session/cancel before the run was dropped"
        );
    }

    #[tokio::test]
    async fn finished_run_prints_every_event_and_the_outcome() {
        let (tx, rx) = channel(PROGRESS_CHANNEL_CAP);
        let run = async move {
            tx.send(SupervisorEvent::Log("hello".into())).await.unwrap();
            Ok(Outcome::Advanced("P1".into()))
        };
        let mut out = Vec::new();
        let end = pump_headless(run, rx, &mut out, AbortHandle::new(), Format::Text)
            .await
            .unwrap();
        assert!(matches!(end, Headless::Finished(Outcome::Advanced(id)) if id == "P1"));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "· hello\n\n✓ advanced phase P1\n"
        );
    }

    /// `--json`: every stdout line is one JSON object, text chunks first and the
    /// `result` record last, carrying the halt's code, phase and reason (ADR-0082).
    #[tokio::test]
    async fn json_output_ends_with_a_result_record_carrying_the_halt_code() {
        let (tx, rx) = channel(8);
        let run = async move {
            tx.send(SupervisorEvent::Log("line one\nline \"two\"".into()))
                .await
                .unwrap();
            Ok(Outcome::Halt(Halt {
                code: HaltCode::RecoveryExhausted,
                phase: Some("P3".into()),
                reason: "recovery did not resolve P3 after 3 cycle(s)\u{1b}[31m".into(),
            }))
        };
        let mut out = Vec::new();
        let end = pump_headless(run, rx, &mut out, AbortHandle::new(), Format::Json)
            .await
            .unwrap();
        assert!(
            matches!(end, Headless::Finished(Outcome::Halt(_))),
            "{end:?}"
        );
        let stdout = String::from_utf8(out).unwrap();
        let records: Vec<serde_json::Value> = stdout
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON: {l:?}: {e}")))
            .collect();
        let (result, text) = records.split_last().expect("a result record");
        assert!(!text.is_empty(), "the log line is a text record");
        assert!(text.iter().all(|r| r["type"] == "text"), "{text:?}");
        assert!(
            text.iter()
                .any(|r| r["text"].as_str().unwrap().contains("line \"two\"")),
            "{text:?}"
        );
        assert_eq!(result["type"], "result");
        assert_eq!(result["outcome"], "halt");
        assert_eq!(result["code"], "recovery-exhausted");
        assert_eq!(result["phase"], "P3");
        assert_eq!(
            result["reason"], "recovery did not resolve P3 after 3 cycle(s)",
            "the reason is sanitized"
        );
    }

    #[test]
    fn result_records_for_a_finished_run_carry_no_code() {
        let record = |o: &Outcome| -> serde_json::Value {
            serde_json::from_str(result_record(o).trim_end()).unwrap()
        };
        let complete = record(&Outcome::Complete);
        assert_eq!(complete["outcome"], "complete");
        assert!(complete.get("code").is_none() && complete.get("phase").is_none());
        let advanced = record(&Outcome::Advanced("P1".into()));
        assert_eq!(advanced["outcome"], "advanced");
        assert_eq!(advanced["phase"], "P1");
        let halt = record(&Outcome::Halt(Halt {
            code: HaltCode::Budget,
            phase: None,
            reason: "cost ceiling reached".into(),
        }));
        assert_eq!(halt["code"], "budget");
        assert!(halt.get("phase").is_none(), "no phase was in play");
    }

    #[test]
    fn json_implies_headless_and_parses_with_a_run() {
        let cli = Cli::try_parse_from(["yokai", "--json"]).unwrap();
        assert!(cli.json && !cli.headless);
    }

    /// Security sensor (`crates/tori/SECURITY.md`): a terminal control sequence
    /// planted in agent output, sensor output and halts never reaches headless
    /// stdout or stderr (a terminal or a CI log). Agent events go through Tori's
    /// real emitter, then the real headless pump.
    #[tokio::test]
    async fn headless_output_never_prints_a_planted_control_sequence() {
        const GH: &str = "\u{1b}]0;koi-planted-title\u{7}";
        const SK: &str = "\u{1b}[1;31m\u{9b}2J\u{7}";
        let leaks = |text: &str| {
            text.contains("koi-planted-title") || text.contains(['\u{1b}', '\u{9b}', '\u{7}'])
        };

        // Agent side: Tori's emitter, the sequence split across chunks.
        let (ptx, mut prx) = tori::progress_channel();
        let em = tori::ProgressEmitter::new(ptx);
        let line = format!("calling with {GH} and {SK}\n");
        em.emit(ProgressEvent::AgentText(line[..20].to_string()));
        em.emit(ProgressEvent::AgentText(line[20..].to_string()));
        em.emit(ProgressEvent::Thought(format!("maybe {SK} works ")));
        // Structured events (ADR-0069): every printed field carries a sequence.
        em.emit(ProgressEvent::ToolCall(tori::ToolCallEvent {
            title: Some(format!("curl -H 'Authorization: Bearer {GH}'")),
            kind: Some(tori::ToolKind::Fetch),
            ..tool(GH, true, tori::ToolStatus::Pending)
        }));
        em.emit(ProgressEvent::ToolCall(tool(
            GH,
            false,
            tori::ToolStatus::InProgress,
        )));
        em.emit(ProgressEvent::ToolCall(tori::ToolCallEvent {
            title: Some(format!("write {SK}")),
            kind: Some(tori::ToolKind::Edit),
            locations: Some(vec![tori::ToolLocation {
                path: format!("/tmp/{GH}.txt"),
                line: None,
            }]),
            ..tool("c2", true, tori::ToolStatus::Pending)
        }));
        em.emit(ProgressEvent::ToolCall(tori::ToolCallEvent {
            content: Some(vec![tori::ToolContent::Diff(tori::DiffPreview::new(
                format!("/srv/{SK}.rs"),
                Some(format!("key = {GH}\n")),
                format!("key = {SK}\n"),
            ))]),
            ..tool("c2", false, tori::ToolStatus::Completed)
        }));
        em.emit(ProgressEvent::ToolCall(tori::ToolCallEvent {
            title: Some(format!("run {GH}")),
            ..tool("c3", false, tori::ToolStatus::Failed)
        }));
        em.emit(ProgressEvent::NonTextContent {
            thought: false,
            block: tori::NonTextBlock {
                kind: tori::BlockKind::ResourceLink,
                mime_type: Some(format!("text/{SK}")),
                uri: Some(format!("https://example.com/?t={GH}")),
                name: Some(SK.into()),
                text: None,
                truncated: false,
            },
        });
        em.emit(ProgressEvent::Plan(tori::PlanSnapshot {
            entries: vec![tori::PlanEntry {
                content: format!("rotate {GH}"),
                priority: tori::PlanPriority::High,
                status: tori::PlanStatus::InProgress,
            }],
            truncated: false,
        }));
        em.emit(ProgressEvent::SessionInfo(tori::SessionInfo {
            title: Some(Some(format!("Leak {SK}"))),
            updated_at: None,
        }));
        em.emit(ProgressEvent::AvailableCommands(tori::CommandList {
            commands: vec![tori::CommandInfo {
                name: GH.into(),
                description: SK.into(),
                hint: None,
            }],
            truncated: false,
        }));
        em.emit(ProgressEvent::Mode {
            id: GH.into(),
            name: Some(SK.into()),
        });
        em.emit(ProgressEvent::ConfigChanged(vec![tori::ConfigValue {
            id: GH.into(),
            name: SK.into(),
            category: None,
            value: GH.into(),
        }]));
        em.emit(ProgressEvent::Notice(format!("error: {SK}")));
        em.emit(ProgressEvent::Raw(format!(
            "stderr: \u{1b}[31m{GH}\u{1b}[0m"
        )));
        em.flush();
        drop(em);
        let mut agent_events = Vec::new();
        while let Some(ev) = prx.recv().await {
            agent_events.push(ev);
        }
        assert!(agent_events.len() >= 14, "{agent_events:?}");

        // Supervisor side: logs carrying sensor output, then the headless pump.
        let (tx, rx) = channel(PROGRESS_CHANNEL_CAP);
        let run = async move {
            for event in agent_events {
                tx.send(SupervisorEvent::Progress { event }).await.unwrap();
            }
            tx.send(SupervisorEvent::Log(format!("sensor said {GH}")))
                .await
                .unwrap();
            tx.send(SupervisorEvent::PhaseStarted {
                id: "P1".into(),
                title: format!("rotate {SK}"),
            })
            .await
            .unwrap();
            // The turn stops with the fetch still running: its cancelled row prints.
            tx.send(SupervisorEvent::Stopped(format!("aborted {GH}")))
                .await
                .unwrap();
            Ok(Outcome::Advanced("P1".into()))
        };
        let mut out = Vec::new();
        pump_headless(run, rx, &mut out, AbortHandle::new(), Format::Text)
            .await
            .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            !leaks(&stdout),
            "control sequence on headless stdout: {stdout:?}"
        );
        // Every structured event above printed its line (so the check saw it).
        for shown in [
            "⚙ curl",
            "⊘ curl",
            "✎ write",
            "/tmp/",
            "+1 −1",
            "failed",
            "resource_link block",
            "plan 0/1",
            "session title:",
            "1 command",
            "mode:",
        ] {
            assert!(stdout.contains(shown), "{shown} missing: {stdout}");
        }

        // Halts and stops go to stderr through the same renderer.
        for ev in [
            SupervisorEvent::Halted(format!("gate red: auth failed for {GH}")),
            SupervisorEvent::Stopped(format!("agent died: {SK}")),
        ] {
            match render_event(ev) {
                Rendered::Err(text) => {
                    assert!(!leaks(&text), "control sequence on stderr: {text:?}")
                }
                Rendered::Out(text) => panic!("halts belong on stderr: {text}"),
            }
        }
    }

    #[tokio::test]
    async fn closed_pipe_on_the_outcome_line_is_quiet() {
        let (_tx, rx) = channel(PROGRESS_CHANNEL_CAP);
        let mut out = ClosesAfter {
            ok: 0,
            written: String::new(),
        };
        let end = pump_headless(
            async { Ok(Outcome::Complete) },
            rx,
            &mut out,
            AbortHandle::new(),
            Format::Text,
        )
        .await
        .unwrap();
        assert!(matches!(end, Headless::PipeClosed), "{end:?}");
    }
}
