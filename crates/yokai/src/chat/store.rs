//! Many conversations, kept in a folder (ADR-0085).
//!
//! A [`Chat`] writes no file: it is one conversation in memory. A program that
//! offers several, and has them still there the next day, keeps them in a
//! [`Store`]: one JSON file per conversation in a folder the program chooses,
//! each with a title, when it was made and last used, and whether it was put
//! away. [`Running`] holds the turns at work, one per conversation at most, so
//! several conversations can be answered at once and each can be stopped.
//!
//! A conversation holds what the person and the agent said, tool output and
//! diffs. The folder is the person's alone (`0700`, files `0600` on Unix); put it
//! where the program keeps its own data, never inside a repository.

use super::{Chat, Speaker};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tori::CancelToken;

/// The longest title made from a message, in characters.
pub const TITLE_CHARS: usize = 60;

/// A conversation as it is kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Kept {
    /// Names the conversation and its file. Never reused within a folder.
    pub id: u64,
    pub title: String,
    /// Seconds since 1970.
    pub made: u64,
    /// When it was last saved after a change, in seconds since 1970.
    pub used: u64,
    /// Put away: still kept, listed after the others.
    #[serde(default)]
    pub archived: bool,
    pub chat: Chat,
}

/// The folder.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A title for a conversation: the start of the first thing the person said, on
/// one line. Empty while the person has said nothing.
pub fn title(chat: &Chat) -> String {
    let first = chat
        .transcript()
        .iter()
        .find(|m| m.speaker == Speaker::Person)
        .map_or("", |m| m.text.as_str());
    let line = tori::sanitize(first)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= TITLE_CHARS {
        return line;
    }
    let cut: String = line.chars().take(TITLE_CHARS - 1).collect();
    let cut = match cut.rsplit_once(' ') {
        Some((whole, _)) if whole.chars().count() >= TITLE_CHARS / 2 => whole,
        _ => cut.as_str(),
    };
    format!("{cut}…")
}

impl Store {
    /// Open the folder, making it when it is not there.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("could not make {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Keep a new conversation. Its title is made from what the person said.
    pub fn add(&self, chat: Chat) -> Result<Kept> {
        let made = now();
        // An id nothing in the folder has: the time, moved on while taken.
        let mut id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_millis() as u64);
        let taken = loop {
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.file(id));
            match made {
                Ok(_) => break Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => id += 1,
                Err(e) => break Err(e),
            }
        };
        taken.with_context(|| format!("could not write in {}", self.dir.display()))?;
        let kept = Kept {
            id,
            title: title(&chat),
            made,
            used: made,
            archived: false,
            chat,
        };
        self.write(&kept)?;
        Ok(kept)
    }

    /// Write a conversation over its file, whole or not at all: a crash leaves the
    /// old file. An empty title is made from what the person said.
    pub fn save(&self, kept: &mut Kept) -> Result<()> {
        if kept.title.is_empty() {
            kept.title = title(&kept.chat);
        }
        kept.used = now();
        self.write(kept)
    }

    fn write(&self, kept: &Kept) -> Result<()> {
        let file = self.file(kept.id);
        let failed = || format!("could not save the conversation in {}", file.display());
        let json = serde_json::to_vec(kept).with_context(failed)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".saving-")
            .tempfile_in(&self.dir)
            .with_context(failed)?;
        temp.write_all(&json).with_context(failed)?;
        temp.as_file().sync_all().with_context(failed)?;
        // A temporary file is the owner's alone already (0600).
        temp.persist(&file)
            .map_err(|e| e.error)
            .with_context(failed)?;
        Ok(())
    }

    /// One conversation; `None` when the folder has none by that id.
    pub fn load(&self, id: u64) -> Result<Option<Kept>> {
        let file = self.file(id);
        let json = match std::fs::read(&file) {
            Ok(json) => json,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("could not read {}", file.display())),
        };
        let kept: Kept = serde_json::from_slice(&json)
            .with_context(|| format!("{} is not a conversation", file.display()))?;
        Ok(Some(kept))
    }

    /// Every conversation: those in use first, each group with the latest used on
    /// top. A file that cannot be read is left where it is and named in
    /// [`Listed::unread`]; it is never deleted.
    pub fn list(&self) -> Result<Listed> {
        let mut listed = Listed::default();
        let entries = std::fs::read_dir(&self.dir)
            .with_context(|| format!("could not read {}", self.dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let id = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".json"))
                .and_then(|stem| stem.parse::<u64>().ok());
            let Some(id) = id else { continue };
            match self.load(id) {
                Ok(Some(kept)) if kept.id == id => listed.chats.push(kept),
                Ok(None) => {}
                _ => listed.unread.push(path),
            }
        }
        listed.chats.sort_by_key(|k| {
            (
                k.archived,
                std::cmp::Reverse(k.used),
                std::cmp::Reverse(k.id),
            )
        });
        listed.unread.sort();
        Ok(listed)
    }

    /// Every conversation by its title, in the order of [`Self::list`], without
    /// the conversations themselves: what a list on screen needs. Each file is
    /// still read, but nothing of what was said is built from it.
    pub fn titles(&self) -> Result<Titles> {
        let mut titles = Titles::default();
        let entries = std::fs::read_dir(&self.dir)
            .with_context(|| format!("could not read {}", self.dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let id = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".json"))
                .and_then(|stem| stem.parse::<u64>().ok());
            let Some(id) = id else { continue };
            let titled = std::fs::File::open(&path)
                .ok()
                .map(std::io::BufReader::new)
                .and_then(|file| serde_json::from_reader::<_, Titled>(file).ok());
            match titled {
                Some(titled) if titled.id == id => titles.chats.push(titled),
                _ => titles.unread.push(path),
            }
        }
        titles.chats.sort_by_key(|k| {
            (
                k.archived,
                std::cmp::Reverse(k.used),
                std::cmp::Reverse(k.id),
            )
        });
        titles.unread.sort();
        Ok(titles)
    }

    /// Put a conversation away, or bring it back. `false` when it is not there.
    pub fn archive(&self, id: u64, away: bool) -> Result<bool> {
        self.change(id, |kept| kept.archived = away)
    }

    /// Give a conversation a title of the person's own.
    pub fn rename(&self, id: u64, title: &str) -> Result<bool> {
        let title: String = tori::sanitize(title)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        self.change(id, |kept| kept.title = title)
    }

    /// Change what is kept beside the conversation, without counting as use.
    fn change(&self, id: u64, change: impl FnOnce(&mut Kept)) -> Result<bool> {
        let Some(mut kept) = self.load(id)? else {
            return Ok(false);
        };
        change(&mut kept);
        self.write(&kept)?;
        Ok(true)
    }

    /// Delete a conversation for good. `false` when it was not there.
    pub fn delete(&self, id: u64) -> Result<bool> {
        let file = self.file(id);
        match std::fs::remove_file(&file) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("could not delete {}", file.display())),
        }
    }
}

/// A kept conversation without what was said in it: one line of a list.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Titled {
    pub id: u64,
    pub title: String,
    pub made: u64,
    pub used: u64,
    #[serde(default)]
    pub archived: bool,
}

/// What [`Store::titles`] found.
#[derive(Debug, Default)]
pub struct Titles {
    pub chats: Vec<Titled>,
    /// Files named like a conversation that could not be read as one.
    pub unread: Vec<PathBuf>,
}

/// What [`Store::list`] found.
#[derive(Debug, Default)]
pub struct Listed {
    pub chats: Vec<Kept>,
    /// Files named like a conversation that could not be read as one.
    pub unread: Vec<PathBuf>,
}

/// The turns at work, by conversation. A conversation answers one turn at a
/// time; different conversations run side by side.
#[derive(Debug, Default)]
pub struct Running {
    turns: Mutex<BTreeMap<u64, CancelToken>>,
}

impl Running {
    /// Mark a conversation as at work and get the token that stops its turn;
    /// `None` when it already has a turn running.
    pub fn begin(&self, id: u64) -> Option<CancelToken> {
        let mut turns = self.turns.lock().unwrap();
        if turns.contains_key(&id) {
            return None;
        }
        let token = CancelToken::new();
        turns.insert(id, token.clone());
        Some(token)
    }

    /// The turn is over, however it ended.
    pub fn end(&self, id: u64) {
        self.turns.lock().unwrap().remove(&id);
    }

    /// Ask a conversation's turn to stop. It is at work until [`Self::end`].
    pub fn stop(&self, id: u64) -> bool {
        match self.turns.lock().unwrap().get(&id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn stop_all(&self) {
        for token in self.turns.lock().unwrap().values() {
            token.cancel();
        }
    }

    pub fn is_at_work(&self, id: u64) -> bool {
        self.turns.lock().unwrap().contains_key(&id)
    }

    /// The conversations with a turn running.
    pub fn at_work(&self) -> Vec<u64> {
        self.turns.lock().unwrap().keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Choice, Role};

    fn chat(first: &str) -> Chat {
        let mut chat = Chat::new(".", Role::Read, Choice::agent("claude"));
        if !first.is_empty() {
            chat.push(first);
        }
        chat
    }

    #[test]
    fn a_title_is_the_start_of_what_the_person_said() {
        assert_eq!(title(&chat("")), "");
        assert_eq!(title(&chat("  Draw\n a\tfish \u{1b}[2J ")), "Draw a fish");
        let long = title(&chat(&"word ".repeat(40)));
        assert!(long.ends_with("word…") && long.chars().count() <= TITLE_CHARS);
        let unbroken = title(&chat(&"é".repeat(200)));
        assert_eq!(unbroken.chars().count(), TITLE_CHARS);
    }

    #[test]
    fn conversations_are_kept_listed_changed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("chats")).unwrap();
        let mut fish = store.add(chat("Draw a fish")).unwrap();
        let boat = store.add(chat("Draw a boat")).unwrap();
        assert_ne!(fish.id, boat.id);
        assert_eq!(fish.title, "Draw a fish");

        // Saved after a change: it opens again as it was left.
        fish.chat.push("With scales");
        fish.used = 0;
        store.save(&mut fish).unwrap();
        let again = store.load(fish.id).unwrap().unwrap();
        assert_eq!(again.chat.transcript().len(), 2);
        assert!(again.used > 0);
        assert!(store.load(7).unwrap().is_none());

        assert!(store.rename(boat.id, " A  boat\n").unwrap());
        assert!(store.archive(fish.id, true).unwrap());
        assert!(!store.archive(7, true).unwrap());
        let listed = store.list().unwrap();
        let titles: Vec<(&str, bool)> = listed
            .chats
            .iter()
            .map(|k| (k.title.as_str(), k.archived))
            .collect();
        assert_eq!(titles, vec![("A boat", false), ("Draw a fish", true)]);
        // The same list, by title alone.
        let by_title = store.titles().unwrap();
        let ids: Vec<u64> = by_title.chats.iter().map(|t| t.id).collect();
        assert_eq!(ids, listed.chats.iter().map(|k| k.id).collect::<Vec<_>>());
        assert_eq!(by_title.chats[0].title, "A boat");
        assert!(by_title.chats[1].archived);
        assert!(by_title.unread.is_empty());

        assert!(store.delete(boat.id).unwrap());
        assert!(!store.delete(boat.id).unwrap());
        assert_eq!(store.list().unwrap().chats.len(), 1);
    }

    #[test]
    fn a_broken_file_is_named_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.add(chat("Hi")).unwrap();
        let broken = dir.path().join("12.json");
        std::fs::write(&broken, "{ half").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not ours").unwrap();
        let listed = store.list().unwrap();
        assert_eq!(listed.chats.len(), 1);
        assert_eq!(listed.unread, vec![broken.clone()]);
        assert!(broken.exists());
        assert!(store.load(12).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn what_is_kept_is_the_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("chats")).unwrap();
        let kept = store.add(chat("Hi")).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.dir()), 0o700);
        assert_eq!(mode(&store.file(kept.id)), 0o600);
    }

    #[test]
    fn a_conversation_runs_one_turn_at_a_time() {
        let running = Running::default();
        let first = running.begin(1).unwrap();
        assert!(running.begin(1).is_none());
        let second = running.begin(2).unwrap();
        assert_eq!(running.at_work(), vec![1, 2]);
        assert!(running.stop(1) && first.is_cancelled() && !second.is_cancelled());
        assert!(running.is_at_work(1), "stopping is asked, not done");
        running.end(1);
        assert!(!running.stop(1));
        running.stop_all();
        assert!(second.is_cancelled());
    }
}
