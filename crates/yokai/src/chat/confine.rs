//! A read role that is kept to reading (ADR-0085).
//!
//! [`Role::Read`](super::Role) answers an agent's permission requests: reads are
//! approved, the rest denied. An agent that never asks is not held by it. A
//! program that shows a chat to a person, outside a repository guarded by Git and
//! a gate, needs more: [`Confined`] wraps the caller's resolver so every agent
//! starts inside a macOS sandbox (`sandbox-exec`). There the agent, and whatever
//! it runs, can write only its own state and temporary files, cannot read the
//! folders a person keeps things in, and cannot drive other applications.
//!
//! The network stays open: the agent needs it to reach its model. On another
//! system there is no such sandbox, and [`Confined`] refuses to start the agent
//! instead of starting it loose ([`available`] says which).

use std::path::{Path, PathBuf};
use tori::{AgentLaunch, ResolveAgent, ToriError, TurnErrorKind};

const SANDBOX: &str = "/usr/bin/sandbox-exec";

/// Where agents keep their own sessions, settings and caches, under the home
/// folder. Without these an agent cannot sign in or resume a session.
const AGENT_STATE: [&str; 17] = [
    ".claude",
    ".codex",
    ".cursor",
    ".gemini",
    ".antigravity",
    ".copilot",
    ".npm",
    ".cache",
    ".local/share/opencode",
    ".local/state",
    ".config/opencode",
    ".config/cursor",
    "Library/Caches",
    "Library/Application Support/Cursor",
    "Library/Application Support/Antigravity",
    "Library/Logs",
    "Library/Keychains",
];

/// Where a person keeps theirs, under the home folder: neither read nor written.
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

/// What a confined agent may touch. The defaults fit a conversation that changes
/// nothing: add a folder with [`Self::writable`] only for what the program wants
/// from the agent (a scratch folder), and take one away with [`Self::hidden`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    home: PathBuf,
    writable: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
}

impl Limits {
    /// The limits for a person whose home folder is `home`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            writable: Vec::new(),
            hidden: Vec::new(),
        }
    }

    /// The limits for the person running this program (`$HOME`); `None` without one.
    pub fn from_env() -> Option<Self> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        home.is_absolute().then(|| Self::new(home))
    }

    /// Let the agent write under `path` as well.
    pub fn writable(mut self, path: impl Into<PathBuf>) -> Self {
        self.writable.push(path.into());
        self
    }

    /// Keep the agent from reading or writing under `path`. A hidden folder wins
    /// over a writable one.
    pub fn hidden(mut self, path: impl Into<PathBuf>) -> Self {
        self.hidden.push(path.into());
        self
    }

    /// The sandbox profile. Where two rules fit, the last one wins, so the order
    /// is: everything allowed, no writes, the agent's own state writable, the
    /// person's folders closed.
    pub fn profile(&self) -> String {
        let quoted = |path: &Path| {
            format!(
                "\"{}\"",
                path.to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
            )
        };
        let under = |names: &[&str], more: &[PathBuf]| {
            names
                .iter()
                .map(|name| self.home.join(name))
                .chain(more.iter().cloned())
                .map(|path| format!("(subpath {})", quoted(&path)))
                .collect::<Vec<_>>()
                .join(" ")
        };
        // Claude's settings are a file beside its folder, replaced by a rename.
        let claude = quoted(&self.home.join(".claude.json"));
        format!(
            "(version 1)(allow default)(deny file-write*)\
             (allow file-write* {} (prefix {claude}) (subpath \"/private/tmp\") \
             (subpath \"/private/var/folders\") (subpath \"/dev\"))\
             (deny file-read* file-write* {})\
             (deny appleevent-send)\
             (deny process-exec (literal \"/usr/bin/osascript\") (literal \"/usr/bin/open\") \
             (literal \"/bin/launchctl\"))",
            under(&AGENT_STATE, &self.writable),
            under(&PRIVATE, &self.hidden),
        )
    }
}

/// A resolver whose agents start confined. It wraps the caller's own resolver
/// (for yokai, [`crate::agent_launch::RegistryResolver`]) and changes nothing
/// about which agent is found: only how it is started.
pub struct Confined<R> {
    inner: R,
    limits: Limits,
}

impl<R: ResolveAgent> Confined<R> {
    pub fn new(inner: R, limits: Limits) -> Self {
        Self { inner, limits }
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
        let profile = self.limits.profile();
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
        Ok(AgentLaunch {
            program: SANDBOX.into(),
            args,
            env: own.env,
        })
    }
}

/// The agent's own mode for reading without changing anything, as the value of
/// its `Mode` session option; `None` for an agent with no such mode. Set it with
/// [`Chat::with_session_option`](super::Chat::with_session_option): it is the
/// agent's manners, where the sandbox is the wall.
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
                assert_eq!(
                    launch.args,
                    vec!["-p", &limits.profile(), "/bin/sh", "-c", "true"]
                );
                assert_eq!(launch.env.get("MARK").map(String::as_str), Some("1"));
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

    #[cfg(target_os = "macos")]
    fn confined(limits: &Limits, script: &str) -> bool {
        std::process::Command::new(SANDBOX)
            .args(["-p", &limits.profile(), "/bin/sh", "-c", script])
            // No terminal to ask: `rm` asks before deleting what it may not write.
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Security sensor (ADR-0085): what the rules promise, tried in a real sandbox.
    #[cfg(target_os = "macos")]
    #[test]
    fn it_writes_only_its_own_state_and_reads_nothing_private() {
        // Not in a temporary folder: there it may write. The name has a quote
        // and a space, which the rules must carry.
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("a \"home\"")
            .tempdir_in(base)
            .unwrap();
        let home = dir.path().canonicalize().unwrap();
        for folder in [".codex", "Documents", "work", "room", "vault"] {
            std::fs::create_dir_all(home.join(folder)).unwrap();
            std::fs::write(home.join(folder).join("a"), "fish").unwrap();
        }
        let limits = Limits::new(&home)
            .writable(home.join("room"))
            .hidden(home.join("vault"));
        let at = |path: &str| format!("'{}'", home.join(path).display());
        let can = |script: String| confined(&limits, &script);

        assert!(
            can(format!("cat {}", at("work/a"))),
            "the rules are understood"
        );
        // Its own state, the settings file beside it, and the room it was given.
        assert!(can(format!("echo b > {}", at(".codex/a"))));
        assert!(can(format!("echo b > {}", at(".claude.json.tmp"))));
        assert!(can(format!("echo b > {}", at("room/a"))));
        // The person's folders, and the one the program hid.
        assert!(!can(format!("cat {}", at("Documents/a"))));
        assert!(!can(format!("cat {}", at("vault/a"))));
        assert!(!can("/usr/bin/open -a Calculator".into()));
        // Everything else can be read and not changed.
        for script in [
            format!("echo b > {}", at("work/a")),
            format!("rm -f {}", at("work/a")),
            format!("mv {} {}", at("work/a"), at(".codex/b")),
            format!("echo b > {}", at("new")),
        ] {
            assert!(!can(script.clone()), "{script}");
        }
        assert_eq!(
            std::fs::read_to_string(home.join("work/a")).unwrap(),
            "fish"
        );
    }

    #[test]
    fn agents_have_their_own_reading_modes() {
        assert_eq!(reading_mode("codex"), Some("read-only"));
        assert_eq!(reading_mode("opencode"), None);
    }
}
