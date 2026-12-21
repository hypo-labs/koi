//! "koi X available — run `koi update`": a cached, non-blocking release notice for koi and yokai.
//!
//! The check never runs in CI, headless runs, the yokai sandbox or without a terminal, and at
//! most once a day. A run only reads the cached release list; when the cache is older than a day
//! it records the attempt and starts a detached `curl` that refreshes the list for a later run.
//! The list comes from the koi site, which asks GitHub with its own token and caches the answer;
//! GitHub's API, 60 requests an hour per IP address without a token, is the fallback.
//! Nothing is ever installed: updating is `koi update`, run by the user.

use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

/// The release list the koi site serves: GitHub's list, cut down to the fields read here.
pub const RELEASES_URL: &str = "https://koi.hypolabs.co/releases.json";
/// GitHub's release list for getkoi/koi (newest first; prereleases included).
pub const RELEASES_API: &str = "https://api.github.com/repos/getkoi/koi/releases?per_page=20";
/// Names another release list (a mirror, a test server) to read instead of both.
pub const RELEASES_URL_ENV: &str = "KOI_RELEASES_URL";
/// Set to any value to disable the check.
pub const DISABLE_ENV: &str = "KOI_NO_UPDATE_CHECK";
const DAY: u64 = 24 * 60 * 60;

/// Environment variables that mean "nobody is watching": no notice, no network.
const QUIET_ENVS: [&str; 4] = ["CI", DISABLE_ENV, "YOKAI_SANDBOX_INNER", "KOI_HEADLESS"];

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    checked_at: u64,
    #[serde(default)]
    notified_at: u64,
    #[serde(default)]
    notified_version: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
}

/// The file the release build uploads with the binaries and installers. A release without it
/// is published but not built yet, so `koi update` has nothing to install from it.
const BUILT_ASSET: &str = "dist-manifest.json";

impl Release {
    fn installable(&self) -> bool {
        !self.draft && self.assets.iter().any(|a| a.name == BUILT_ASSET)
    }
}

/// The cache folder: `$XDG_CACHE_HOME/koi`, else `~/.cache/koi`.
pub fn cache_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty());
    match xdg {
        Some(dir) => Some(PathBuf::from(dir).join("koi")),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache/koi")),
    }
}

/// Whether this process may show a notice: an interactive terminal outside CI and the sandbox.
pub fn allowed(stderr_is_terminal: bool) -> bool {
    stderr_is_terminal && QUIET_ENVS.iter().all(|v| std::env::var_os(v).is_none())
}

/// The notice to print for the running `current` version, if a newer release is cached and
/// none was shown today. Refreshes the cache in the background at most once a day.
pub fn notice(current: &str) -> Option<String> {
    let dir = cache_dir()?;
    let urls = release_lists();
    check(&dir, current, now(), |dir| refresh(dir, &urls))
}

/// Where the release list is read, in the order to try: `KOI_RELEASES_URL` alone when set, else
/// the koi site and then GitHub's API.
pub fn release_lists() -> Vec<String> {
    match std::env::var(RELEASES_URL_ENV) {
        Ok(url) if !url.is_empty() => vec![url],
        _ => vec![RELEASES_URL.to_string(), RELEASES_API.to_string()],
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The newer release in the cache, if any. Reads only; `notice` is what refreshes the cache.
pub fn cached_newer(current: &str) -> Option<String> {
    let bytes = std::fs::read(cache_dir()?.join("releases.json")).ok()?;
    newer_release(&bytes, current)
}

/// The testable core: `refresh` starts a background fetch into `dir/releases.json`.
fn check(dir: &Path, current: &str, now: u64, refresh: impl FnOnce(&Path)) -> Option<String> {
    let state_path = dir.join("update-check.json");
    let mut state: State = std::fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut dirty = false;
    if now.saturating_sub(state.checked_at) >= DAY {
        state.checked_at = now;
        dirty = true;
        if std::fs::create_dir_all(dir).is_ok() {
            refresh(dir);
        }
    }
    let latest = std::fs::read(dir.join("releases.json"))
        .ok()
        .and_then(|bytes| newer_release(&bytes, current));
    let mut message = None;
    if let Some(latest) = latest {
        let shown_today = now.saturating_sub(state.notified_at) < DAY
            && state.notified_version.as_deref() == Some(latest.as_str());
        if !shown_today {
            state.notified_at = now;
            state.notified_version = Some(latest.clone());
            dirty = true;
            message = Some(format!("koi {latest} available — run `koi update`"));
        }
    }
    if dirty {
        let _ = std::fs::create_dir_all(dir);
        if let Ok(bytes) = serde_json::to_vec(&state) {
            let _ = std::fs::write(&state_path, bytes);
        }
    }
    message
}

/// The newest installable version above `current` in a GitHub release list: published, and with
/// its build's files attached. Prereleases count only while `current` is itself a prerelease.
pub fn newer_release(releases_json: &[u8], current: &str) -> Option<String> {
    let prereleases = !semver::Version::parse(current).ok()?.pre.is_empty();
    newest_above(releases_json, current, prereleases)
        .ok()
        .flatten()
}

/// [`newer_release`] with the prerelease choice made by the caller. An `Err` means the list or
/// `current` could not be read, which is not the same as "nothing newer".
pub fn newest_above(
    releases_json: &[u8],
    current: &str,
    prereleases: bool,
) -> Result<Option<String>, String> {
    let current = semver::Version::parse(current).map_err(|e| format!("{current}: {e}"))?;
    let releases: Vec<Release> = serde_json::from_slice(releases_json)
        .map_err(|e| format!("the release list is not valid: {e}"))?;
    Ok(releases
        .iter()
        .filter(|r| r.installable())
        .filter_map(|r| semver::Version::parse(r.tag_name.trim_start_matches('v')).ok())
        .filter(|v| v.pre.is_empty() || prereleases)
        .filter(|v| *v > current)
        .max()
        .map(|v| v.to_string()))
}

/// Start a detached `curl` that writes the release list atomically, from the first of `urls`
/// that answers; never waits for it.
fn refresh(dir: &Path, urls: &[String]) {
    let script = r#"( dir="$1"; shift; tmp="$dir/releases.json.$$"; for url in "$@"; do curl -fsSL -m 10 -H 'Accept: application/vnd.github+json' -o "$tmp" "$url" && mv "$tmp" "$dir/releases.json" && break; done; rm -f "$tmp" ) >/dev/null 2>&1 &"#;
    let _ = Command::new("sh")
        .args(["-c", script, "sh"])
        .arg(dir)
        .args(urls)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"[
        {"tag_name": "v1.0.0-alpha.4", "prerelease": true, "assets": []},
        {"tag_name": "v1.0.0-alpha.3", "draft": true, "assets": [{"name": "dist-manifest.json"}]},
        {"tag_name": "v1.0.0-alpha.2", "prerelease": true,
         "assets": [{"name": "koi-installer.sh"}, {"name": "dist-manifest.json"}]},
        {"tag_name": "v0.9.0", "assets": [{"name": "dist-manifest.json"}]},
        {"tag_name": "nightly"}
    ]"#;

    #[test]
    fn a_release_without_its_files_is_not_announced() {
        // alpha.4 is published, but its build has not attached anything yet.
        assert_eq!(
            newer_release(LIST.as_bytes(), "1.0.0-alpha.3").as_deref(),
            None
        );
        let built = LIST.replace(
            r#""prerelease": true, "assets": []"#,
            r#""assets": [{"name": "dist-manifest.json"}]"#,
        );
        assert_eq!(
            newer_release(built.as_bytes(), "1.0.0-alpha.3").as_deref(),
            Some("1.0.0-alpha.4")
        );
    }

    #[test]
    fn prereleases_count_only_for_prerelease_installs() {
        assert_eq!(
            newer_release(LIST.as_bytes(), "1.0.0-alpha.1").as_deref(),
            Some("1.0.0-alpha.2")
        );
        assert_eq!(newer_release(LIST.as_bytes(), "1.0.0-alpha.2"), None);
        assert_eq!(
            newer_release(LIST.as_bytes(), "0.8.0").as_deref(),
            Some("0.9.0")
        );
        assert_eq!(newer_release(b"not json", "0.8.0"), None);
    }

    #[test]
    fn an_unreadable_list_is_an_error_not_an_up_to_date_install() {
        assert!(newest_above(b"not json", "0.8.0", false).is_err());
        assert!(newest_above(br#"{"error": "GitHub answered 403"}"#, "0.8.0", false).is_err());
        assert_eq!(newest_above(b"[]", "0.8.0", false), Ok(None));
        // `--prerelease` on a stable install follows prereleases too.
        assert_eq!(
            newest_above(LIST.as_bytes(), "0.8.0", true)
                .unwrap()
                .as_deref(),
            Some("1.0.0-alpha.2")
        );
        assert_eq!(
            newest_above(LIST.as_bytes(), "0.8.0", false)
                .unwrap()
                .as_deref(),
            Some("0.9.0")
        );
    }

    #[test]
    fn the_refresh_takes_the_first_list_that_answers() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("list.json");
        std::fs::write(&good, LIST).unwrap();
        let urls = [
            format!("file://{}/missing.json", dir.path().display()),
            format!("file://{}", good.display()),
        ];
        refresh(dir.path(), &urls);
        let cached = dir.path().join("releases.json");
        for _ in 0..100 {
            if cached.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(std::fs::read_to_string(cached).unwrap(), LIST);
    }

    #[test]
    fn checks_once_a_day_and_notifies_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let refreshed = std::cell::Cell::new(0);
        let run = |now| {
            check(dir.path(), "1.0.0-alpha.1", now, |d| {
                refreshed.set(refreshed.get() + 1);
                std::fs::write(d.join("releases.json"), LIST).unwrap();
            })
        };
        let first = run(1_000_000);
        assert_eq!(
            first.as_deref(),
            Some("koi 1.0.0-alpha.2 available — run `koi update`")
        );
        assert_eq!(run(1_000_100), None, "shown once per day");
        assert_eq!(run(1_000_000 + DAY).as_deref(), first.as_deref());
        assert_eq!(refreshed.get(), 2, "refreshed at most once per day");
    }

    #[test]
    fn up_to_date_installs_stay_quiet() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("releases.json"), LIST).unwrap();
        assert_eq!(check(dir.path(), "1.0.0-alpha.2", 5, |_| {}), None);
        assert!(!allowed(false));
    }
}
