//! A read role that is kept to reading (ADR-0085, ADR-0087).
//!
//! [`Role::Read`](super::Role) answers an agent's permission requests: reads are
//! approved, the rest denied. An agent that never asks is not held by it. A
//! program that shows a chat to a person, outside a repository guarded by Git and
//! a gate, needs more: [`Confined`] wraps the caller's resolver so every agent
//! starts inside a macOS sandbox (`sandbox-exec`). There the agent, and whatever
//! it runs:
//!
//! - **writes** only its own state, a temporary folder made for this program's
//!   agents, and what the program names. Its own settings and hooks, which
//!   would run outside the sandbox the next time it is used, it cannot change;
//! - **reads** only the system, its own state, the tools it is run with, and
//!   what the program names ([`Limits::readable`]): not the rest of the home
//!   folder, and not another agent's state, where that agent's login is;
//! - cannot drive other applications.
//!
//! The network stays open: the agent needs it to reach its model. So does the
//! login keychain, where agents keep their login. `sandbox-exec` is marked
//! deprecated by Apple and is still what the system ships for this; if it goes,
//! [`available`] says so and nothing is started. On another system there is no
//! such sandbox, and [`Confined`] refuses to start the agent instead of starting
//! it loose.

use std::path::{Path, PathBuf};
use tori::{AgentLaunch, ResolveAgent, ToriError, TurnErrorKind};

const SANDBOX: &str = "/usr/bin/sandbox-exec";

/// What one agent keeps under the home folder.
struct Own {
    agent: &'static str,
    /// Its sessions, login and caches: without these it cannot sign in or
    /// resume a session. Written by this agent only, hidden from the others.
    state: &'static [&'static str],
    /// Inside its state: settings, hooks and the like, which decide what it
    /// runs. Read, never written.
    locked: &'static [&'static str],
}

const AGENTS: [Own; 7] = [
    Own {
        agent: "claude",
        state: &[".claude"],
        locked: &[
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks",
            ".claude/commands",
            ".claude/agents",
            ".claude/skills",
            ".claude/CLAUDE.md",
        ],
    },
    Own {
        agent: "codex",
        state: &[".codex"],
        locked: &[
            ".codex/config.toml",
            ".codex/AGENTS.md",
            ".codex/prompts",
            ".codex/rules",
        ],
    },
    Own {
        agent: "cursor",
        state: &[
            ".cursor",
            ".config/cursor",
            "Library/Application Support/Cursor",
        ],
        locked: &[
            ".cursor/mcp.json",
            ".cursor/hooks.json",
            ".cursor/rules",
            ".cursor/commands",
        ],
    },
    Own {
        agent: "gemini",
        state: &[".gemini"],
        locked: &[
            ".gemini/settings.json",
            ".gemini/GEMINI.md",
            ".gemini/commands",
            ".gemini/extensions",
        ],
    },
    Own {
        agent: "antigravity",
        state: &[
            ".antigravity",
            ".gemini",
            "Library/Application Support/Antigravity",
        ],
        locked: &[".gemini/settings.json", ".gemini/GEMINI.md"],
    },
    Own {
        agent: "opencode",
        state: &[".local/share/opencode", ".config/opencode"],
        locked: &[".config/opencode"],
    },
    Own {
        agent: "copilot",
        state: &[".copilot"],
        locked: &[".copilot/mcp-config.json"],
    },
];

/// Written by every agent: caches, logs, and the keychain an agent's login is in.
const SHARED: [&str; 6] = [
    ".npm",
    ".cache",
    ".local/state",
    "Library/Caches",
    "Library/Logs",
    "Library/Keychains",
];

/// Read by every agent, under the home folder: where the tools an agent is
/// run with are installed, and Git's settings (Git stops when it may not read
/// them).
const TOOLS: [&str; 12] = [
    ".local/bin",
    ".local/share/koi",
    ".local/share/cursor-agent",
    ".local/share/mise",
    ".local/share/fnm",
    ".nvm",
    ".volta",
    ".bun",
    ".asdf",
    ".cargo/bin",
    ".gitconfig",
    ".config/git",
];

/// Read by every agent: the system.
const SYSTEM: [&str; 13] = [
    "/System",
    "/usr",
    "/bin",
    "/sbin",
    "/Library",
    "/Applications",
    "/opt",
    "/nix",
    "/dev",
    "/private/etc",
    "/private/var/db",
    "/private/var/run",
    "/private/var/select",
];

/// Where a person keeps theirs, under the home folder: neither read nor
/// written, whatever else the program names.
const PRIVATE: [&str; 15] = [
    "Documents",
    "Desktop",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
    "Library/Mobile Documents",
    "Library/Messages",
    "Library/Mail",
    "Library/Safari",
    "Library/Calendars",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
];

/// Whether this system can confine an agent.
pub fn available() -> bool {
    cfg!(target_os = "macos") && Path::new(SANDBOX).is_file()
}

/// What a confined agent may touch besides its own state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    home: PathBuf,
    writable: Vec<PathBuf>,
    readable: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
    /// Folders whose names may be listed, and nothing under them read.
    listed: Vec<PathBuf>,
    reads_widely: bool,
}

/// A path as the sandbox sees it: with its links followed, when it is there.
fn real(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

impl Limits {
    /// The limits for a person whose home folder is `home`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: real(home.into()),
            writable: Vec::new(),
            readable: Vec::new(),
            hidden: Vec::new(),
            listed: Vec::new(),
            reads_widely: false,
        }
    }

    /// The limits for the person running this program; `None` when there is
    /// no home folder to protect. Where koi installs agents can be read.
    pub fn from_env() -> Option<Self> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let limits = home.is_absolute().then(|| Self::new(home))?;
        Some(match koi_shared::acp_agents::agents_dir() {
            Some(agents) => limits.readable(agents),
            None => limits,
        })
    }

    /// Let the agent read and write under `path`: the program's own room for it.
    pub fn writable(mut self, path: impl Into<PathBuf>) -> Self {
        self.writable.push(real(path.into()));
        self
    }

    /// Let the agent read under `path`: the folder the conversation is about.
    pub fn readable(mut self, path: impl Into<PathBuf>) -> Self {
        self.readable.push(real(path.into()));
        self
    }

    /// Keep the agent out of `path`, as it is kept out of the person's folders.
    pub fn hidden(mut self, path: impl Into<PathBuf>) -> Self {
        self.hidden.push(real(path.into()));
        self
    }

    /// Let the agent read everything but what is hidden: the person's folders,
    /// the other agents' state, and what the program hid. For a program whose
    /// agent must look around the machine. Writing is limited all the same.
    pub fn reading_widely(mut self) -> Self {
        self.reads_widely = true;
        self
    }

    /// The rules for `agent`, in the sandbox's own language. The last rule
    /// that fits a path wins. `room` is the temporary folder it may use.
    pub fn profile(&self, agent: &str, room: Option<&Path>) -> String {
        let quoted =
            |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        // `(u "/x")` is everything under `x` in the home folder.
        let u = |names: &[&str]| -> String {
            names
                .iter()
                .map(|name| format!("(u {})", quoted(&format!("/{name}"))))
                .collect::<Vec<_>>()
                .join("")
        };
        let under = |paths: &[PathBuf]| -> String {
            paths
                .iter()
                .map(|path| format!("(subpath {})", quoted(&path.to_string_lossy())))
                .collect::<Vec<_>>()
                .join("")
        };
        let own = AGENTS.iter().find(|a| a.agent == agent);
        // An agent this module does not know is given what every agent keeps,
        // since which part is its own cannot be told.
        let state: Vec<&str> = match own {
            Some(own) => own.state.to_vec(),
            None => AGENTS
                .iter()
                .flat_map(|a| a.state.iter().copied())
                .collect(),
        };
        let others: Vec<&str> = AGENTS
            .iter()
            .flat_map(|a| a.state.iter().copied())
            .filter(|theirs| !state.contains(theirs))
            .collect();
        let locked = own.map_or(&[][..], |own| own.locked);
        // Claude's settings are a file beside its folder, replaced by a rename.
        let beside = match own.map(|own| own.agent) {
            Some("claude") | None => format!(
                "(prefix {})",
                quoted(&self.home.join(".claude.json").to_string_lossy())
            ),
            _ => String::new(),
        };
        let room: Vec<PathBuf> = room
            .map(|room| real(room.to_path_buf()))
            .into_iter()
            .collect();
        let reads = match self.reads_widely {
            true => String::new(),
            false => format!(
                "(deny file-read*)(allow file-read-metadata)\
                 (allow file-read* (literal \"/\"){}{}{}{}{}{beside}{}{}{})",
                self.listed
                    .iter()
                    .map(|path| format!("(literal {})", quoted(&path.to_string_lossy())))
                    .collect::<String>(),
                under(&SYSTEM.iter().map(PathBuf::from).collect::<Vec<_>>()),
                u(&state),
                u(&SHARED),
                u(&TOOLS),
                under(&room),
                under(&self.writable),
                under(&self.readable),
            ),
        };
        format!(
            "(version 1)(define (u p) (subpath (string-append {} p)))(allow default){reads}\
             (deny file-write*)\
             (allow file-write* {}{}{beside}{}{}(subpath \"/dev\"))\
             (deny file-read* file-write* {}{}{})\
             (deny file-write* {}(literal \"/dev/zero\"))\
             (deny appleevent-send)\
             (deny process-exec (literal \"/usr/bin/osascript\")(literal \"/usr/bin/open\")(literal \"/bin/launchctl\"))",
            quoted(&self.home.to_string_lossy()),
            u(&state),
            u(&SHARED),
            under(&room),
            under(&self.writable),
            u(&others),
            u(&PRIVATE),
            under(&self.hidden),
            u(locked),
        )
    }
}

/// A resolver whose agents start confined. Wrap the resolver you would hand to
/// Tori, and hand Tori this one.
pub struct Confined<R> {
    inner: R,
    limits: Limits,
    /// The temporary folder of this program's agents, removed with this value.
    room: Option<tempfile::TempDir>,
}

impl<R: ResolveAgent> Confined<R> {
    pub fn new(inner: R, limits: Limits) -> Self {
        let room = tempfile::Builder::new().prefix("confined-").tempdir().ok();
        #[cfg(unix)]
        if let Some(room) = &room {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(room.path(), std::fs::Permissions::from_mode(0o700));
        }
        Self {
            inner,
            limits,
            room,
        }
    }

    /// The temporary folder the agents are given: theirs to write, and the
    /// place for a file the program wants an agent to read.
    pub fn room(&self) -> Option<&Path> {
        self.room.as_ref().map(|room| room.path())
    }
}

fn refused(agent: &str, why: &str) -> ToriError {
    ToriError {
        kind: TurnErrorKind::StartFailed,
        message: tori::sanitize::sanitize(&format!(
            "refusing to start `{agent}` unconfined: {why}"
        )),
        stderr_tail: Vec::new(),
        auth_methods: Vec::new(),
    }
}

impl<R: ResolveAgent> ResolveAgent for Confined<R> {
    fn resolve(&self, agent: &str) -> Result<AgentLaunch, ToriError> {
        let own = self.inner.resolve(agent)?;
        if !available() {
            return Err(refused(
                agent,
                "this conversation needs the macOS sandbox, which this system does not have",
            ));
        }
        let Some(room) = self.room() else {
            return Err(refused(agent, "no temporary folder could be made for it"));
        };
        // The agent's own program is read where it really is.
        let mut limits = self.limits.clone();
        if let Some(folder) = real(own.program.clone()).parent() {
            limits = limits.readable(folder);
        }
        // Tori starts an agent in this program's own folder, and some agents
        // stop when they cannot list the folder they start in.
        if let Ok(here) = std::env::current_dir() {
            limits.listed.push(real(here));
        }
        let profile = limits.profile(agent, Some(room));
        if profile.len() > tori::LAUNCH_MAX_ARG_BYTES {
            return Err(refused(
                agent,
                "the sandbox rules are too long; name fewer or shorter folders",
            ));
        }
        let mut args = vec![
            "-p".to_string(),
            profile,
            own.program.to_string_lossy().into_owned(),
        ];
        args.extend(own.args);
        // Temporary files go to the room. Claude keeps its own in a fixed
        // folder every program shares, unless it is told another.
        let mut env = own.env;
        let room = real(room.to_path_buf()).to_string_lossy().into_owned();
        env.insert("TMPDIR".into(), room.clone());
        env.insert("CLAUDE_CODE_TMPDIR".into(), room);
        Ok(AgentLaunch {
            program: SANDBOX.into(),
            args,
            env,
        })
    }
}

/// The session mode that keeps `agent` itself to reading, for
/// [`Chat::with_session_option`](super::Chat::with_session_option) under
/// `Mode`. The sandbox is the guard; the mode makes the agent not try.
pub fn reading_mode(agent: &str) -> Option<&'static str> {
    match agent {
        "codex" => Some("read-only"),
        "cursor" => Some("ask"),
        "claude" | "antigravity" => Some("default"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tori::FixedLaunches;

    fn launches() -> FixedLaunches {
        let mut launches = FixedLaunches::default();
        launches.0.insert(
            "fake".into(),
            AgentLaunch {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "true".into()],
                env: BTreeMap::from([("MARK".to_string(), "1".to_string())]),
            },
        );
        launches
    }

    /// Security sensor (ADR-0085): a confined agent is never started loose.
    #[test]
    fn a_confined_agent_starts_inside_the_sandbox_or_not_at_all() {
        let limits = Limits::new("/Users/someone").writable("/tmp/room");
        let confined = Confined::new(launches(), limits.clone());
        match confined.resolve("fake") {
            Ok(launch) => {
                assert!(available());
                assert_eq!(launch.program, PathBuf::from(SANDBOX));
                // Its own program can be read, and it has a room of its own.
                let room = confined.room().unwrap();
                let mut limits = limits.readable("/bin");
                limits
                    .listed
                    .push(std::env::current_dir().unwrap().canonicalize().unwrap());
                let rules = limits.profile("fake", Some(room));
                assert_eq!(launch.args, vec!["-p", &rules, "/bin/sh", "-c", "true"]);
                assert_eq!(launch.env.get("MARK").map(String::as_str), Some("1"));
                assert_eq!(
                    launch.env.get("TMPDIR").map(PathBuf::from),
                    Some(room.canonicalize().unwrap())
                );
                launch.check("fake").unwrap();
            }
            Err(e) => {
                assert!(!available());
                assert_eq!(e.kind, TurnErrorKind::StartFailed);
                assert!(e.message.contains("unconfined"), "{}", e.message);
            }
        }
        // An agent that is not installed is still "not installed".
        let missing = confined.resolve("nobody").unwrap_err();
        assert_eq!(missing.kind, TurnErrorKind::AgentNotFound);
    }

    #[test]
    fn rules_too_long_for_a_launch_are_refused() {
        if !available() {
            return;
        }
        let mut limits = Limits::new("/Users/someone");
        for n in 0..200 {
            limits = limits.hidden(format!("/Users/someone/a-long-folder-name-{n}"));
        }
        let e = Confined::new(launches(), limits)
            .resolve("fake")
            .unwrap_err();
        assert!(e.message.contains("too long"), "{}", e.message);
    }

    /// The rules of every agent fit in a launch, with room for the program's own.
    #[test]
    fn the_rules_of_every_agent_fit_in_a_launch() {
        let limits = Limits::new("/Users/a-person-with-a-long-name")
            .readable("/Users/a-person-with-a-long-name/work/some-project")
            .writable("/Users/a-person-with-a-long-name/Library/Application Support/Program");
        let room =
            Path::new("/private/var/folders/ab/0123456789abcdefghijklmnopqrstuv/T/confined-abcdef");
        for agent in AGENTS.iter().map(|a| a.agent).chain(["another"]) {
            let rules = limits.profile(agent, Some(room));
            assert!(
                rules.len() < tori::LAUNCH_MAX_ARG_BYTES - 512,
                "{agent}: {} bytes",
                rules.len()
            );
        }
    }

    #[cfg(target_os = "macos")]
    fn confined(limits: &Limits, agent: &str, room: &Path, script: &str) -> bool {
        std::process::Command::new(SANDBOX)
            .args([
                "-p",
                &limits.profile(agent, Some(room)),
                "/bin/sh",
                "-c",
                script,
            ])
            // No terminal to ask: `rm` asks before deleting what it may not write.
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Security sensor (ADR-0085, ADR-0087): what the rules promise, tried in
    /// a real sandbox.
    #[cfg(target_os = "macos")]
    #[test]
    fn it_writes_only_its_own_state_and_reads_only_what_it_is_given() {
        // Not in a temporary folder. The name has a quote and a space, which
        // the rules must carry.
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("a \"home\"")
            .tempdir_in(base)
            .unwrap();
        let home = dir.path().canonicalize().unwrap();
        for folder in [
            ".codex",
            ".claude",
            "Documents",
            "work",
            "else",
            "given",
            "vault",
            "room",
        ] {
            std::fs::create_dir_all(home.join(folder)).unwrap();
            std::fs::write(home.join(folder).join("a"), "fish").unwrap();
        }
        std::fs::write(home.join(".codex/config.toml"), "fish").unwrap();
        let limits = Limits::new(&home)
            .readable(home.join("work"))
            .writable(home.join("given"))
            .hidden(home.join("vault"));
        let room = home.join("room");
        let at = |path: &str| format!("'{}'", home.join(path).display());
        let can = |agent: &str, script: String| confined(&limits, agent, &room, &script);
        let codex = |script: String| can("codex", script);

        assert!(codex("true".into()), "the rules are understood");
        // It reads what it was given, and its own state.
        assert!(codex(format!("cat {}", at("work/a"))));
        assert!(codex(format!("cat {}", at(".codex/config.toml"))));
        // It writes its own state, its room and the folder it was given.
        assert!(codex(format!("echo b > {}", at(".codex/a"))));
        assert!(codex(format!("echo b > {}", at("room/b"))));
        assert!(codex(format!(
            "echo b > {} && cat {}",
            at("given/b"),
            at("given/b")
        )));
        // Nothing else is read: the rest of the home folder, the person's
        // folders, what the program hid, another agent's state.
        for path in ["else/a", "Documents/a", "vault/a", ".claude/a"] {
            assert!(!codex(format!("cat {}", at(path))), "{path}");
            assert!(
                !codex(format!("ls {}", at(path.split('/').next().unwrap()))),
                "{path}"
            );
        }
        // Nothing else is written: what it reads, the home folder, another
        // agent's state, the temporary folders every program shares.
        let shared = format!("/private/tmp/confined-test-{}", std::process::id());
        for script in [
            format!("echo b > {}", at("work/a")),
            format!("rm -f {}", at("work/a")),
            format!("mv {} {}", at("work/a"), at(".codex/b")),
            format!("echo b > {}", at("new")),
            format!("echo b > {}", at(".claude/b")),
            format!("echo b > {}", at(".claude.json.tmp")),
            format!("echo b > {shared}"),
        ] {
            assert!(!codex(script.clone()), "{script}");
        }
        assert!(!Path::new(&shared).exists());
        // Its settings decide what it runs outside the sandbox: read, never
        // written, replaced or removed.
        for script in [
            format!("echo b > {}", at(".codex/config.toml")),
            format!("mv {} {}", at(".codex/a"), at(".codex/config.toml")),
            format!("rm -f {}", at(".codex/config.toml")),
        ] {
            assert!(!codex(script.clone()), "{script}");
        }
        assert!(!codex("/usr/bin/open -a Calculator".into()));
        for kept in ["work/a", ".codex/config.toml"] {
            assert_eq!(std::fs::read_to_string(home.join(kept)).unwrap(), "fish");
        }

        // Each agent has its own: Claude's is not Codex's.
        assert!(can("claude", format!("echo b > {}", at(".claude/a"))));
        assert!(can(
            "claude",
            format!("echo b > {}", at(".claude.json.tmp"))
        ));
        assert!(!can("claude", format!("cat {}", at(".codex/a"))));
        // An agent this module does not know is given what every agent keeps.
        assert!(can("another", format!("echo b > {}", at(".codex/a"))));

        // Reading widely still hides what is hidden, and writes no more.
        let wide = limits.clone().reading_widely();
        let widely = |script: String| confined(&wide, "codex", &room, &script);
        assert!(widely(format!("cat {}", at("else/a"))));
        for path in ["Documents/a", "vault/a", ".claude/a"] {
            assert!(!widely(format!("cat {}", at(path))), "{path}");
        }
        assert!(!widely(format!("echo b > {}", at("else/a"))));
    }

    #[test]
    fn agents_have_their_own_reading_modes() {
        assert_eq!(reading_mode("codex"), Some("read-only"));
        assert_eq!(reading_mode("opencode"), None);
    }
}
