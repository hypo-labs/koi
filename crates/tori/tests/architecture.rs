//! Security sensors for Tori's architecture. Each test guards one invariant in
//! `crates/tori/SECURITY.md` ("Rules for contributors"); read it before changing
//! an allow-list here. The scans are plain text: they
//! drop comments and `#[cfg(test)]` items, so test code may use what product
//! code may not.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const POLICY: &str = "crates/tori/SECURITY.md";

/// Tori's direct dependencies, per Cargo.toml section. A new entry needs a
/// justification in the change and a clean `cargo deny check`; no HTTP or
/// WebSocket client, no telemetry or analytics crate.
const ALLOWED_DEPENDENCIES: &[(&str, &[&str])] = &[(
    "dependencies",
    &[
        "agent-client-protocol",
        "anyhow",
        "async-trait",
        "serde",
        "serde_json",
        "tokio",
    ],
)];

/// The only SDK features Tori enables (ADR-0067: no `unstable_*`).
const ACP_FEATURES: &[&str] = &["process"];

/// The one module allowed to write files: the live-session handle (ids only, 0600).
const FILE_WRITER: &str = "live_session.rs";

fn tori_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn workspace_root() -> PathBuf {
    tori_dir().join("../..").canonicalize().unwrap()
}

// ---------------------------------------------------------------------------
// Cargo.toml

/// `section -> dependency names` for every `*dependencies` table, including
/// `[target.'…'.dependencies]` and dotted `[dependencies.name]` tables.
fn dependency_tables(manifest: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut section: Option<String> = None;
    for raw in manifest.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            let name = line.trim_matches(|c| c == '[' || c == ']').trim();
            section = None;
            if let Some((table, dep)) = name
                .rsplit_once('.')
                .filter(|(t, _)| t.ends_with("dependencies"))
            {
                out.entry(table.to_string())
                    .or_default()
                    .push(dep.to_string());
            } else if name.ends_with("dependencies") {
                out.entry(name.to_string()).or_default();
                section = Some(name.to_string());
            }
            continue;
        }
        if let (Some(s), Some((key, _))) = (&section, line.split_once('=')) {
            let key = key.trim().trim_matches('"');
            let dep = key.split('.').next().unwrap_or(key).to_string();
            let deps = out.get_mut(s).unwrap();
            if !deps.contains(&dep) {
                deps.push(dep);
            }
        }
    }
    for deps in out.values_mut() {
        deps.sort();
    }
    out
}

#[test]
fn tori_dependencies_match_the_allow_list() {
    let manifest = std::fs::read_to_string(tori_dir().join("Cargo.toml")).unwrap();
    let got = dependency_tables(&manifest);
    let want: BTreeMap<String, Vec<String>> = ALLOWED_DEPENDENCIES
        .iter()
        .map(|(s, deps)| {
            let mut d: Vec<String> = deps.iter().map(|x| x.to_string()).collect();
            d.sort();
            (s.to_string(), d)
        })
        .collect();
    assert_eq!(
        got, want,
        "crates/tori/Cargo.toml dependencies changed. A new dependency in Tori needs a \
         written justification and a clean `cargo deny check`, and must not add network, \
         telemetry or a tracing subscriber. If it is justified, update \
         ALLOWED_DEPENDENCIES in crates/tori/tests/architecture.rs and the invariants in {POLICY}."
    );
}

#[test]
fn acp_sdk_enables_no_unstable_feature() {
    let manifest = std::fs::read_to_string(tori_dir().join("Cargo.toml")).unwrap();
    let line = manifest
        .lines()
        .find(|l| l.trim_start().starts_with("agent-client-protocol"))
        .expect("agent-client-protocol is declared inline in [dependencies]");
    assert!(
        !line.contains("unstable"),
        "Tori speaks stable ACP v1 only (ADR-0067); remove the unstable feature: {line}"
    );
    let features: Vec<&str> = line
        .split_once("features")
        .and_then(|(_, rest)| rest.split_once('[').map(|(_, r)| r))
        .and_then(|rest| rest.split_once(']').map(|(f, _)| f))
        .map(|f| {
            f.split(',')
                .map(|x| x.trim().trim_matches('"'))
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        features, ACP_FEATURES,
        "agent-client-protocol features changed (ADR-0067 enables only what Tori uses). \
         A new feature needs its own decision record; see {POLICY}: {line}"
    );
    assert!(
        !line.contains("default-features = false") || ACP_FEATURES.is_empty(),
        "unexpected default-features change: {line}"
    );
}

/// No crate in the workspace may turn on an unstable ACP feature either: Cargo
/// unifies features, so one would reach Tori.
#[test]
fn no_workspace_crate_enables_unstable_acp_features() {
    for (path, text) in workspace_files(|p| p.file_name().is_some_and(|n| n == "Cargo.toml")) {
        for (n, line) in text.lines().enumerate() {
            if line.contains("agent-client-protocol") && line.contains("unstable") {
                panic!(
                    "{}:{}: enables an unstable ACP feature; Tori speaks stable v1 only \
                     (ADR-0067, {POLICY}): {line}",
                    path.display(),
                    n + 1
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Source scan

/// Source with comments blanked (`code` also blanks string and char literals),
/// byte offsets preserved so line numbers stay true.
struct Cleaned {
    code: Vec<u8>,
    /// String literals as `(start offset, contents)`.
    strings: Vec<(usize, String)>,
}

fn clean(src: &str) -> Cleaned {
    let b = src.as_bytes();
    let mut code = b.to_vec();
    let mut strings = Vec::new();
    let blank = |code: &mut Vec<u8>, from: usize, to: usize| {
        for c in &mut code[from..to] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = b[i..]
                .iter()
                .position(|&x| x == b'\n')
                .map_or(b.len(), |p| i + p);
            blank(&mut code, i, end);
            i = end;
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 0;
            let mut j = i;
            while j < b.len() {
                if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(&mut code, i, j);
            i = j;
        } else if (c == b'r' || (c == b'b' && b.get(i + 1) == Some(&b'r')))
            && !prev_is_ident(b, i)
            && raw_string_start(b, i + usize::from(c == b'b')).is_some()
        {
            let at = i + usize::from(c == b'b');
            let (hashes, body) = raw_string_start(b, at).unwrap();
            let close: Vec<u8> = std::iter::once(b'"')
                .chain(std::iter::repeat_n(b'#', hashes))
                .collect();
            let end = b[body..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map_or(b.len(), |p| body + p);
            strings.push((i, src[body..end].to_string()));
            let stop = (end + close.len()).min(b.len());
            blank(&mut code, i, stop);
            i = stop;
        } else if c == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            let end = j.min(b.len());
            strings.push((i, src[i + 1..end].to_string()));
            blank(&mut code, i, (end + 1).min(b.len()));
            i = end + 1;
        } else if c == b'\'' {
            // Char literal, or a lifetime / label (left alone).
            let len = if b.get(i + 1) == Some(&b'\\') {
                b[i + 2..].iter().position(|&x| x == b'\'').map(|p| p + 3)
            } else {
                let w = utf8_width(b.get(i + 1).copied().unwrap_or(0));
                (b.get(i + 1 + w) == Some(&b'\'')).then_some(w + 2)
            };
            match len {
                Some(n) => {
                    blank(&mut code, i, i + n);
                    i += n;
                }
                None => i += 1,
            }
        } else {
            i += 1;
        }
    }
    Cleaned { code, strings }
}

fn prev_is_ident(b: &[u8], i: usize) -> bool {
    i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')
}

/// At `b[i] == 'r'`: `Some((hash count, body start))` when a raw string opens here.
fn raw_string_start(b: &[u8], i: usize) -> Option<(usize, usize)> {
    if b.get(i) != Some(&b'r') {
        return None;
    }
    let hashes = b[i + 1..].iter().take_while(|&&x| x == b'#').count();
    (b.get(i + 1 + hashes) == Some(&b'"')).then_some((hashes, i + 2 + hashes))
}

fn utf8_width(lead: u8) -> usize {
    match lead {
        0xF0..=0xFF => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

/// Byte ranges of items behind `#[cfg(test)]` (in comment- and string-free code).
fn test_ranges(code: &[u8]) -> Vec<(usize, usize)> {
    let attr = b"#[cfg(test)]";
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(p) = code[i..].windows(attr.len()).position(|w| w == attr) {
        let start = i + p;
        let mut j = start + attr.len();
        let mut depth = 0i32;
        let mut end = code.len();
        while j < code.len() {
            match code[j] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b';' if depth == 0 => {
                    end = j + 1;
                    break;
                }
                b'{' if depth == 0 => {
                    let mut braces = 0i32;
                    while j < code.len() {
                        match code[j] {
                            b'{' => braces += 1,
                            b'}' => {
                                braces -= 1;
                                if braces == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    end = (j + 1).min(code.len());
                    break;
                }
                _ => {}
            }
            j += 1;
        }
        out.push((start, end));
        i = end;
    }
    out
}

/// One product source file: code without comments and test items, plus its
/// string literals outside test items.
struct ProductSource {
    path: PathBuf,
    original: String,
    code: String,
    strings: Vec<(usize, String)>,
}

impl ProductSource {
    fn load(path: &Path) -> Self {
        let original = std::fs::read_to_string(path).unwrap();
        let Cleaned { mut code, strings } = clean(&original);
        let ranges = test_ranges(&code);
        for &(s, e) in &ranges {
            for c in &mut code[s..e] {
                if *c != b'\n' {
                    *c = b' ';
                }
            }
        }
        let strings = strings
            .into_iter()
            .filter(|(at, _)| !ranges.iter().any(|&(s, e)| (s..e).contains(at)))
            .collect();
        Self {
            path: path.to_path_buf(),
            code: String::from_utf8_lossy(&code).into_owned(),
            original,
            strings,
        }
    }

    fn line_of(&self, at: usize) -> usize {
        self.original[..at.min(self.original.len())]
            .matches('\n')
            .count()
            + 1
    }

    fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    /// `(line, needle)` for each needle found in the code as a whole path/word.
    fn find(&self, needles: &[&str]) -> Vec<(usize, String)> {
        let b = self.code.as_bytes();
        let mut hits = Vec::new();
        for needle in needles {
            let mut from = 0;
            while let Some(p) = self.code[from..].find(needle) {
                let at = from + p;
                let end = at + needle.len();
                let word =
                    |x: Option<&u8>| x.is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
                if !word(at.checked_sub(1).and_then(|k| b.get(k))) && !word(b.get(end)) {
                    hits.push((self.line_of(at), needle.to_string()));
                }
                from = end;
            }
        }
        hits
    }
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.file_name()
                .is_some_and(|n| n != "target" && n != "node_modules")
            {
                rs_files(&p, out);
            }
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

fn tori_sources() -> Vec<ProductSource> {
    let mut files = Vec::new();
    rs_files(&tori_dir().join("src"), &mut files);
    files.sort();
    assert!(!files.is_empty(), "no sources found under crates/tori/src");
    files.iter().map(|p| ProductSource::load(p)).collect()
}

fn report(what: &str, todo: &str, hits: Vec<String>) {
    assert!(
        hits.is_empty(),
        "{what}:\n  {}\n{todo} See {POLICY}.",
        hits.join("\n  ")
    );
}

const WRITE_APIS: &[&str] = &[
    "fs::write",
    "File::create",
    "OpenOptions",
    "fs::rename",
    "fs::copy",
    "fs::create_dir",
    "fs::create_dir_all",
    "set_permissions",
];

#[test]
fn tori_writes_files_only_in_live_session() {
    let mut hits = Vec::new();
    for src in tori_sources().iter().filter(|s| s.name() != FILE_WRITER) {
        for (line, n) in src.find(WRITE_APIS) {
            hits.push(format!("crates/tori/src/{}:{line}: {n}", src.name()));
        }
    }
    report(
        "Tori writes a file outside live_session.rs",
        "Tori retains nothing: the only file it writes is the live-session handle. \
         Keep prompts, file contents, env and transcripts off disk.",
        hits,
    );
}

#[test]
fn tori_has_no_network_client() {
    let mut hits = Vec::new();
    for src in tori_sources() {
        for (line, n) in src.find(&[
            "reqwest",
            "hyper",
            "ureq",
            "surf",
            "isahc",
            "curl",
            "tungstenite",
            "tokio_tungstenite",
            "websocket",
            "TcpStream",
            "TcpListener",
            "UdpSocket",
            "std::net",
            "tokio::net",
        ]) {
            hits.push(format!("crates/tori/src/{}:{line}: {n}", src.name()));
        }
    }
    report(
        "Tori uses a network API",
        "Tori talks to the agent over the child's stdio only: no HTTP, WebSocket, \
         telemetry or analytics.",
        hits,
    );
}

#[test]
fn tori_spawns_without_a_shell() {
    const SHELLS: &[&str] = &[
        "sh",
        "bash",
        "zsh",
        "dash",
        "fish",
        "ksh",
        "cmd",
        "cmd.exe",
        "powershell",
        "pwsh",
    ];
    let mut hits = Vec::new();
    for src in tori_sources() {
        for (at, s) in &src.strings {
            let first = s.split_whitespace().next().unwrap_or("");
            let program = first.rsplit('/').next().unwrap_or(first);
            if SHELLS.contains(&program) || s.trim() == "-c" || s.trim() == "/C" {
                hits.push(format!(
                    "crates/tori/src/{}:{}: \"{s}\"",
                    src.name(),
                    src.line_of(*at)
                ));
            }
        }
    }
    report(
        "Tori names a shell or passes `-c`",
        "Spawn the resolved AgentLaunch directly (absolute program + argv, no shell); never \
         interpolate the agent name or any input into a command line.",
        hits,
    );
}

#[test]
fn tori_neither_filters_nor_logs_the_environment() {
    let mut hits = Vec::new();
    for src in tori_sources() {
        for (line, n) in src.find(&["env_clear", "env_remove"]) {
            hits.push(format!(
                "crates/tori/src/{}:{line}: {n} (the agent inherits the env by decision)",
                src.name()
            ));
        }
        for (line, n) in src.find(&["env::vars", "env::vars_os", "env::var", "env::var_os"]) {
            hits.push(format!(
                "crates/tori/src/{}:{line}: {n} (Tori never reads the environment)",
                src.name()
            ));
        }
        for (line, n) in src.find(&["println!", "eprintln!", "print!", "eprint!", "dbg!"]) {
            hits.push(format!("crates/tori/src/{}:{line}: {n} (Tori emits only through the sanitized progress channel)", src.name()));
        }
    }
    report(
        "Tori touches the environment or prints directly",
        "The agent inherits the developer's env untouched; Tori never logs it or prints \
         outside ProgressEmitter.",
        hits,
    );
}

// ---------------------------------------------------------------------------
// Workspace

/// Every file under `crates/` (skipping build output) that matches `keep`.
fn workspace_files(keep: impl Fn(&Path) -> bool) -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() {
                if p.file_name()
                    .is_some_and(|n| n != "target" && n != "node_modules")
                {
                    walk(&p, out);
                }
            } else {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(&workspace_root().join("crates"), &mut files);
    files.push(workspace_root().join("Cargo.toml"));
    files.sort();
    files
        .into_iter()
        .filter(|p| keep(p))
        .filter_map(|p| std::fs::read_to_string(&p).ok().map(|t| (p, t)))
        .collect()
}

/// The ACP SDK logs every JSON-RPC message (prompts, file contents, tool output)
/// at `trace`. No crate in the workspace installs a `tracing` subscriber.
#[test]
fn no_crate_installs_a_tracing_subscriber() {
    // Built from pieces so this file does not match itself.
    let needles = [
        concat!("tracing", "_subscriber"),
        concat!("tracing", "-subscriber"),
        concat!("subscriber::", "set_global_default"),
        concat!("subscriber::", "set_default"),
        concat!("subscriber::", "with_default"),
        concat!("tracing", "_log"),
        concat!("tracing", "-log"),
    ];
    let me = Path::new(file!()).file_name().unwrap().to_owned();
    let mut hits = Vec::new();
    let files = workspace_files(|p| {
        p.file_name().is_some_and(|n| {
            n == "Cargo.toml" || (n != me && p.extension().is_some_and(|e| e == "rs"))
        })
    });
    assert!(
        files.len() > 5,
        "workspace scan found too few files: {}",
        files.len()
    );
    for (path, text) in files {
        for (n, line) in text.lines().enumerate() {
            if let Some(needle) = needles.iter().find(|x| line.contains(**x)) {
                hits.push(format!("{}:{}: {needle}", path.display(), n + 1));
            }
        }
    }
    report(
        "a crate installs or depends on a tracing subscriber",
        "The ACP SDK logs every message at trace; a subscriber would put prompts and file \
         contents in logs. Do not add one.",
        hits,
    );
}

// ---------------------------------------------------------------------------
// Permission

/// Two internal postures, nothing user-facing (ADR-0066). The exhaustive match
/// stops compiling if a posture (a deny-all or "ask" mode) is added back.
#[test]
fn permission_postures_are_the_two_internal_ones() {
    fn label(m: &tori::PermissionMode) -> &'static str {
        match m {
            tori::PermissionMode::ApproveAll => "write roles",
            tori::PermissionMode::ApproveReads => "read-only roles",
        }
    }
    assert_eq!(label(&tori::PermissionMode::default()), "write roles");
    assert_eq!(
        label(&tori::PermissionMode::ApproveReads),
        "read-only roles"
    );
}

// ---------------------------------------------------------------------------
// Bounded buffers

/// What Tori holds from the agent stays bounded: the progress channel, the
/// pending text under backpressure and the per-stream hold. (The stderr capture
/// is guarded by `native_acp::tests::stderr_capture_is_bounded_and_keeps_the_latest_lines`.)
#[test]
fn progress_buffers_are_bounded() {
    use tori::events as ev;
    let (tx, _rx) = tori::progress_channel();
    assert_eq!(tx.max_capacity(), tori::PROGRESS_CHANNEL_CAP);
    // Compile-time: raising a cap past these limits fails the build of this test.
    const {
        assert!(
            tori::PROGRESS_CHANNEL_CAP <= 1024,
            "progress channel cap grew past 1024"
        );
        assert!(
            tori::PENDING_TEXT_CAP <= 1024 * 1024,
            "pending text cap grew past 1 MiB"
        );
        assert!(
            tori::STREAM_HOLD_CAP <= 64 * 1024,
            "stream hold cap grew past 64 KiB"
        );
        // ADR-0069: what one structured event may carry, and how many tool calls
        // the emitter parks under backpressure. Worst case in memory stays a few
        // MiB: (channel + parked) events × the per-event content budget.
        assert!(
            tori::progress::PENDING_TOOL_CALLS <= 64,
            "parked tool calls grew past 64"
        );
        assert!(
            ev::TOOL_CONTENT_BYTES <= 64 * 1024,
            "tool content budget grew past 64 KiB per event"
        );
        assert!(ev::DIFF_SIDE_BYTES <= ev::TOOL_CONTENT_BYTES / 2);
        assert!(ev::TOOL_TEXT_BYTES <= ev::TOOL_CONTENT_BYTES);
        assert!(ev::RESOURCE_TEXT_BYTES <= ev::TOOL_CONTENT_BYTES);
        assert!(ev::SHORT_FIELD_BYTES <= 4 * 1024);
        assert!(ev::TOOL_CONTENT_ITEMS <= 64);
        assert!(ev::TOOL_LOCATIONS <= 256);
        assert!(ev::PLAN_ENTRIES <= 256);
        assert!(ev::SESSION_TITLE_BYTES <= ev::SHORT_FIELD_BYTES);
        assert!(ev::COMMANDS <= 256);
        assert!(ev::CONFIG_VALUES <= 256);
        assert!(
            (tori::PROGRESS_CHANNEL_CAP + tori::progress::PENDING_TOOL_CALLS)
                * ev::TOOL_CONTENT_BYTES
                <= 32 * 1024 * 1024,
            "worst-case structured payload in flight grew past 32 MiB"
        );
        // Pictures a caller sends with a prompt (ADR-0085).
        assert!(
            tori::PROMPT_IMAGES <= 16,
            "pictures per prompt grew past 16"
        );
        assert!(
            tori::PROMPT_IMAGES * tori::PROMPT_IMAGE_BYTES <= 64 * 1024 * 1024,
            "the pictures of one prompt grew past 64 MiB"
        );
        // Adapters kept between turns (ADR-0086).
        assert!(tori::KEPT_AGENTS <= 8, "kept adapters grew past 8");
        assert!(
            tori::KEEP_IDLE_MAX.as_secs() <= 60 * 60,
            "an adapter may wait more than an hour for its next turn"
        );
    }
    // A huge diff is cut to its caps with the cut flagged (bounded at run time too).
    let huge = "line\n".repeat(100_000);
    let (kept, cut) = ev::clip(&huge, ev::DIFF_SIDE_BYTES, ev::DIFF_SIDE_LINES);
    assert!(cut && kept.len() <= ev::DIFF_SIDE_BYTES);
    // An open escape sequence longer than the hold is released, not held.
    let long = format!("\u{1b}]0;{}", "x".repeat(tori::STREAM_HOLD_CAP));
    assert_eq!(
        tori::sanitize::stream_cut(&long, tori::STREAM_HOLD_CAP),
        long.len()
    );
}

/// Tori neither filters nor stores content: it strips terminal control sequences
/// and nothing else. Secret masking was built and removed before release (ADR-0066);
/// re-adding it, or a traffic log, needs a new ADR. This fails on the old masking
/// code's names and on token-prefix literals in product code.
#[test]
fn tori_does_not_mask_secrets() {
    const MASKING_NAMES: &[&str] = &[
        "Redactor",
        "redact",
        "REDACTED",
        "is_secret_name",
        "MIN_SECRET_LEN",
        "mask_token_shapes",
        "token_at",
    ];
    const TOKEN_PREFIXES: &[&str] = &[
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "glpat-",
        "[redacted]",
    ];
    let mut hits = Vec::new();
    for src in tori_sources() {
        if src.name() == "redact.rs" {
            hits.push("crates/tori/src/redact.rs exists".to_string());
        }
        for (line, n) in src.find(MASKING_NAMES) {
            hits.push(format!("crates/tori/src/{}:{line}: {n}", src.name()));
        }
        for (at, lit) in &src.strings {
            let lower = lit.trim().to_ascii_lowercase();
            if TOKEN_PREFIXES.iter().any(|p| lower.starts_with(p)) {
                hits.push(format!(
                    "crates/tori/src/{}:{}: \"{lit}\"",
                    src.name(),
                    src.line_of(*at)
                ));
            }
        }
    }
    report(
        "Tori masks secrets",
        "Tori strips terminal control sequences only (`tori::sanitize`); it does not filter \
         content. Re-adding secret masking needs a new ADR.",
        hits,
    );
}

// ---------------------------------------------------------------------------
// Agent installs (ADR-0073)

/// Package managers and downloaders. A product source that names one of these as
/// a whole string literal is about to spawn it.
const INSTALL_PROGRAMS: &[&str] = &[
    "npm", "npx", "pnpm", "yarn", "bun", "bunx", "uv", "uvx", "pip", "pip3", "pipx", "curl", "wget",
];

fn workspace_path(p: &Path) -> String {
    p.strip_prefix(workspace_root())
        .unwrap_or(p)
        .display()
        .to_string()
}

fn product_sources(dir: &str) -> Vec<ProductSource> {
    let mut files = Vec::new();
    rs_files(&workspace_root().join(dir), &mut files);
    files.sort();
    assert!(!files.is_empty(), "no sources found under {dir}");
    files.iter().map(|p| ProductSource::load(p)).collect()
}

/// ADR-0073: Tori receives a resolved launch and runs it. Finding, downloading,
/// verifying and installing an agent is koi's job; Tori has no archive, checksum,
/// registry or package-manager code, and names no URL.
#[test]
fn tori_has_no_install_or_registry_code() {
    let mut hits = Vec::new();
    for src in tori_sources() {
        for (line, n) in src.find(&[
            "zip::",
            "tar::",
            "flate2",
            "bzip2",
            "sha2",
            "Sha256",
            "koi_shared",
            "registry",
            "Registry",
            "InstallRecord",
        ]) {
            hits.push(format!("crates/tori/src/{}:{line}: {n}", src.name()));
        }
        for (at, s) in &src.strings {
            let t = s.trim();
            if INSTALL_PROGRAMS.contains(&t)
                || t.starts_with("https://")
                || t.starts_with("http://")
                || t.contains("npm install")
                || t.contains("npx ")
            {
                hits.push(format!(
                    "crates/tori/src/{}:{}: \"{s}\"",
                    src.name(),
                    src.line_of(*at)
                ));
            }
        }
    }
    report(
        "Tori carries install, download or registry code",
        "Tori runs the AgentLaunch its caller resolved (ResolveAgent) and nothing else. \
         The ACP registry client and the installer live in koi (crates/koi/src/agents/).",
        hits,
    );
}

/// The registry ships `npx -y <package>@<version>`; koi never runs an `npx -y`
/// (or `--yes`) whose package is not pinned to an exact version, so a run can
/// never fetch "whatever is newest". A constant (`npx --yes SKILLS_CLI`) is
/// resolved in the same file and must itself be pinned.
#[test]
fn no_unpinned_npx_yes_in_the_workspace() {
    fn pinned(spec: &str) -> bool {
        // `name@1.2.3` or `@scope/name@1.2.3`: an `@` after the first char, then a digit.
        spec.get(1..)
            .and_then(|rest| rest.find('@'))
            .is_some_and(|i| spec[i + 2..].starts_with(|c: char| c.is_ascii_digit()))
    }
    fn tokens(text: &str) -> Vec<&str> {
        text.split(|c: char| {
            !(c.is_ascii_alphanumeric() || matches!(c, '@' | '/' | '.' | '_' | '-' | ':'))
        })
        .filter(|t| !t.is_empty())
        .collect()
    }
    let constant = |text: &str, name: &str| -> Option<String> {
        let at = text.find(&format!("const {name}: &str = \""))?;
        let rest = &text[at..];
        let open = rest.find('"')? + 1;
        let close = rest[open..].find('"')?;
        Some(rest[open..open + close].to_string())
    };
    let root = workspace_root();
    let mut files: Vec<(PathBuf, String)> = workspace_files(|p| {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        matches!(ext, "rs" | "sh" | "toml" | "json" | "yml" | "yaml") || name.contains("Dockerfile")
    });
    for extra in ["install.sh", "scripts", ".github"] {
        let p = root.join(extra);
        let mut found = Vec::new();
        if p.is_dir() {
            fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
                for e in std::fs::read_dir(dir).unwrap().flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else {
                        out.push(p);
                    }
                }
            }
            walk(&p, &mut found);
        } else if p.is_file() {
            found.push(p);
        }
        for f in found {
            if let Ok(t) = std::fs::read_to_string(&f) {
                files.push((f, t));
            }
        }
    }
    assert!(files.len() > 10, "the workspace scan found too few files");
    let mut hits = Vec::new();
    for (path, text) in &files {
        // This file names the pattern it hunts.
        if path.ends_with("crates/tori/tests/architecture.rs") {
            continue;
        }
        // Rust: product code and its literals only (no comments, no test items).
        let scanned = if path.extension().is_some_and(|e| e == "rs") {
            let src = ProductSource::load(path);
            let mut b = src.code.clone().into_bytes();
            for (at, s) in &src.strings {
                let at = (*at).min(b.len());
                let end = (at + s.len()).min(b.len());
                b[at..end].copy_from_slice(&s.as_bytes()[..end - at]);
            }
            String::from_utf8_lossy(&b).into_owned()
        } else {
            text.clone()
        };
        let toks = tokens(&scanned);
        for (i, t) in toks.iter().enumerate() {
            if *t != "npx" {
                continue;
            }
            let window = &toks[i + 1..(i + 9).min(toks.len())];
            let Some(y) = window.iter().position(|w| *w == "-y" || *w == "--yes") else {
                continue;
            };
            let Some(spec) = window[y + 1..].iter().find(|w| !w.starts_with('-')) else {
                continue;
            };
            let resolved = if spec.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                constant(text, spec).unwrap_or_default()
            } else {
                spec.to_string()
            };
            if !pinned(&resolved) {
                hits.push(format!("{}: npx … {spec}", workspace_path(path)));
            }
        }
    }
    report(
        "An `npx -y` runs a package that is not pinned to an exact version",
        "Pin it (`name@1.2.3`), or install the agent with `koi agents install` instead.",
        hits,
    );
}

/// A run never installs, downloads or upgrades an agent. The run-time path
/// (koi-shared's registry types and resolver, yokai's `agent_launch`) only reads
/// install records and takes a shared lease; nothing in yokai spawns a package
/// manager or calls koi's installer, which only `koi agents` reaches.
#[test]
fn no_agent_install_happens_during_a_run() {
    let mut hits = Vec::new();
    let run_path = [
        "crates/koi-shared/src/acp_agents.rs",
        "crates/koi-shared/src/registry.rs",
        "crates/yokai/src/agent_launch.rs",
    ];
    for rel in run_path {
        let path = workspace_root().join(rel);
        assert!(path.is_file(), "{rel} moved; update this sensor");
        let src = ProductSource::load(&path);
        let lease_holder = rel.ends_with("acp_agents.rs");
        let mut needles: Vec<&str> = vec![
            "Command::new",
            "std::process",
            "tokio::process",
            "curl",
            "remove_dir_all",
            "remove_file",
        ];
        needles.extend(
            WRITE_APIS
                .iter()
                .filter(|n| !(lease_holder && **n == "OpenOptions")),
        );
        for (line, n) in src.find(&needles) {
            hits.push(format!("{rel}:{line}: {n}"));
        }
    }
    for src in product_sources("crates/yokai/src") {
        let rel = workspace_path(&src.path);
        for (line, n) in src.find(&["agents::install", "install::execute", "RealTools"]) {
            hits.push(format!("{rel}:{line}: {n}"));
        }
        for (at, s) in &src.strings {
            let t = s.trim();
            // `curl` stays allowed for the sandbox's own yokai ELF (ADR-0064), never agents.
            if INSTALL_PROGRAMS.contains(&t) && !(t == "curl" && rel.ends_with("linux_artifact.rs"))
            {
                hits.push(format!("{rel}:{}: \"{s}\"", src.line_of(*at)));
            }
        }
    }
    // koi's installer is reached from the `koi agents` command only.
    for src in product_sources("crates/koi/src") {
        let rel = workspace_path(&src.path);
        if rel.ends_with("agents/mod.rs") || rel.ends_with("agents/install.rs") {
            continue;
        }
        for (line, n) in src.find(&["install::execute", "install::plan", "RealTools"]) {
            hits.push(format!("{rel}:{line}: {n}"));
        }
    }
    report(
        "An agent can be installed or downloaded outside `koi agents`",
        "Installs are explicit: a run resolves PATH, then an install record, then fails \
         with `koi agents install <name>`. Keep download and install code in \
         crates/koi/src/agents/.",
        hits,
    );
}

// ---------------------------------------------------------------------------
// The scanner itself

/// ADR-0068: Tori reads `authMethods` for display only. It never answers a login
/// on the user's behalf (`authenticate`) nor runs a terminal login.
#[test]
fn tori_never_authenticates_for_the_agent() {
    let mut hits = Vec::new();
    for src in tori_sources() {
        for (line, n) in src.find(&["AuthenticateRequest", "LogoutRequest"]) {
            hits.push(format!("crates/tori/src/{}:{line}: {n}", src.name()));
        }
    }
    report(
        "Tori sends an ACP login request",
        "Tori exposes the agent's login methods (AuthMethodInfo) and stops; logging in \
         is the user's job, in the agent itself.",
        hits,
    );
}

#[test]
fn scanner_skips_comments_test_items_and_literals_but_sees_code() {
    let src = r##"
// fs::write in a comment
/* File::create in a block */
fn product() { let _ = "OpenOptions in a string"; let c = '{'; std::fs::write("p", b"x"); }
#[cfg(test)]
fn helper() -> Result<(), String> { std::fs::write("t", "}"); Ok(()) }
#[cfg(test)]
mod tests { fn t() { let _ = std::fs::File::create("x"); let s = r#"bash -c"#; } }
fn after<'a>(x: &'a str) -> &'a str { Command::new("sh"); x }
"##;
    let dir = std::env::temp_dir().join(format!("tori-arch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("probe.rs");
    std::fs::write(&path, src).unwrap();
    let s = ProductSource::load(&path);
    let hits = s.find(&["fs::write", "File::create", "OpenOptions"]);
    assert_eq!(hits, vec![(4, "fs::write".to_string())], "{}", s.code);
    let strings: Vec<&str> = s.strings.iter().map(|(_, x)| x.as_str()).collect();
    assert!(strings.contains(&"sh"), "{strings:?}");
    assert!(!strings.iter().any(|x| x.contains("bash")), "{strings:?}");
    assert!(
        s.code.contains("fn after"),
        "code after test items survives"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
