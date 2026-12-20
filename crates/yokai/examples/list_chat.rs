//! A chat beside a to-do list: the smallest program that uses all of
//! `yokai::chat`. The agent talks with you in the terminal and changes the list
//! with commands; conversations are kept in a folder and come back next time.
//!
//!     cargo run -p yokai --example list_chat -- claude
//!     cargo run -p yokai --example list_chat -- claude --picture shot.png
//!     cargo run -p yokai --example list_chat -- --models claude
//!
//! The site's guide "Build a chat on koi" walks through this file.

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use yokai::agent_launch::RegistryResolver;
use yokai::chat::commands::{Commands, Hand};
use yokai::chat::confine::{self, Confined, Limits};
use yokai::chat::diagnose::{self, Menu};
use yokai::chat::store::{Running, Store};
use yokai::chat::{Chat, Choice, Entry, Picture, Reply, Role, Update};

/// What the program is for. It comes before the conversation, every time.
const PURPOSE: &str = "You help a person keep a to-do list. Answer briefly, in \
their language. You have no files to work on: do not use tools.";

/// The commands this program takes, as the agent is told them.
const TAKES: &str = r#"The lines this program takes:
{"add":"Buy rice"}          adds an item
{"done":2}                  marks item 2 as done
{"remove":2}                removes item 2"#;

/// The program's own work: what the agent is here to change.
#[derive(Default)]
struct List {
    items: Vec<(String, bool)>,
}

impl List {
    /// The list in words, for the agent: it sees nothing else of the program.
    fn told(&self) -> String {
        if self.items.is_empty() {
            return "The list is empty.".into();
        }
        let mut told = String::from("The list now:\n");
        for (ix, (text, done)) in self.items.iter().enumerate() {
            let mark = if *done { "x" } else { " " };
            told.push_str(&format!("{}. [{mark}] {text}\n", ix + 1));
        }
        told
    }

    /// One command. A line is a request: every field is checked.
    fn carry_out(&mut self, line: &Map<String, Value>) -> Result<(), String> {
        let item = |key: &str| -> Result<usize, String> {
            let n = line[key]
                .as_u64()
                .ok_or(format!("\"{key}\" takes a number"))? as usize;
            match n >= 1 && n <= self.items.len() {
                true => Ok(n - 1),
                false => Err(format!("there is no item {n}")),
            }
        };
        if let Some(text) = line.get("add") {
            let text = text
                .as_str()
                .ok_or("\"add\" takes the item's words")?
                .trim();
            if text.is_empty() || text.len() > 200 {
                return Err("an item is 1 to 200 characters".into());
            }
            self.items.push((text.to_string(), false));
        } else if line.contains_key("done") {
            let ix = item("done")?;
            self.items[ix].1 = true;
        } else if line.contains_key("remove") {
            let ix = item("remove")?;
            self.items.remove(ix);
        } else {
            return Err("this program has no such command".into());
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let picture = match args.iter().position(|a| a == "--picture") {
        Some(ix) if ix + 1 < args.len() => {
            let path = PathBuf::from(args.remove(ix + 1));
            args.remove(ix);
            Some(Picture::at(&path).context("a picture is a png, jpg, gif or webp file")?)
        }
        _ => None,
    };

    // 1. How agents are started. `Confined` keeps a read role to reading: the
    //    agent writes its own state and the folder it works in, and reads
    //    little else. The agent is kept running between turns, so only the
    //    first turn waits for it to start.
    if !confine::available() {
        bail!("this example confines its agent, which needs macOS");
    }
    let data = std::env::temp_dir().join("list-chat-example");
    let room = data.join("room");
    std::fs::create_dir_all(&room)?;
    let limits = Limits::from_env()
        .context("no home folder")?
        .writable(&room);
    let resolver = Arc::new(Confined::new(RegistryResolver::from_env(), limits));
    let connector = tori::NativeAcpConnector::new(resolver.clone())
        .keeping_agents(std::time::Duration::from_secs(300));

    // `--rules <agent>` prints the sandbox rules that agent is started under.
    if args.first().is_some_and(|a| a == "--rules") {
        use tori::ResolveAgent;
        let agent = args.get(1).context("usage: --rules <agent>")?;
        let launch = resolver
            .resolve(agent)
            .map_err(|e| anyhow::anyhow!(e.message))?;
        println!("{}", launch.args.get(1).map_or("", String::as_str));
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "--models") {
        let agent = args.get(1).context("usage: --models <agent>")?;
        let menu = tori::list_models(resolver.as_ref(), agent, &room).await?;
        for model in menu.models {
            let current = menu.current.as_deref() == Some(model.id.as_str());
            println!(
                "{} {}  {}",
                if current { "*" } else { " " },
                model.id,
                model.name
            );
        }
        return Ok(());
    }
    let agent = args
        .first()
        .context("usage: list_chat <agent> [--picture <file>]")?;

    // 2. Where conversations are kept: the program's own data folder.
    let store = Store::open(data.join("chats"))?;
    let commands = Commands::new("list");
    let mut list = List::default();
    let mut kept = match store.list()?.chats.into_iter().find(|k| !k.archived) {
        Some(kept) => {
            println!("(back in \"{}\")", kept.title);
            kept
        }
        None => {
            let mut chat = Chat::new(&room, Role::Read, Choice::agent(agent));
            if let Some(mode) = confine::reading_mode(agent) {
                chat = chat.with_session_option("Mode", mode);
            }
            store.add(chat)?
        }
    };
    kept.chat.choose(Choice::agent(agent));
    let running = Running::default();
    let mut report: Option<String> = None;
    let mut pictures: Vec<Picture> = picture.into_iter().collect();

    let stdin = std::io::stdin();
    loop {
        print!("\n> ");
        std::io::stdout().flush()?;
        let mut words = String::new();
        if stdin.lock().read_line(&mut words)? == 0 || words.trim() == "/exit" {
            break;
        }
        if words.trim().is_empty() {
            continue;
        }

        // 3. What the agent is told before this turn: the purpose, how to write
        //    commands, the list as it is now, and what went wrong last time.
        let mut instructions = format!(
            "{PURPOSE}\n\n{}\n\n{TAKES}\n\n{}",
            commands.rules(),
            list.told()
        );
        if let Some(report) = report.take() {
            instructions.push_str(&format!("\n\n{report}"));
        }
        kept.chat.instruct(instructions);

        // 4. One turn. The answer is followed as it is written: words are
        //    printed, lines are carried out, each once.
        let cancel = running
            .begin(kept.id)
            .context("this conversation is at work")?;
        let mut hand = Hand::new();
        let mut reader = commands.reader();
        let mut printed = 0;
        let reply = kept
            .chat
            .say_with(
                &connector,
                words.trim(),
                std::mem::take(&mut pictures),
                cancel,
                |thread, update| {
                    let (Update::Added(ix) | Update::Changed(ix)) = update else {
                        return;
                    };
                    match &thread.entries()[ix] {
                        Entry::Agent { .. } => {
                            let parted = reader.read(&thread.last_answer(), false);
                            hand.take(&parted.lines, |line| list.carry_out(line));
                            if let Some(new) = parted.said.get(printed..) {
                                print!("{new}");
                                let _ = std::io::stdout().flush();
                                printed = parted.said.len();
                            }
                        }
                        // Tori says here when a picture could not be sent.
                        Entry::Notice(notice) if notice.contains("picture") => {
                            eprintln!("({notice})")
                        }
                        _ => {}
                    }
                },
            )
            .await;
        running.end(kept.id);

        // 5. How it ended.
        match reply? {
            Reply::Answered { text, .. } => {
                // The whole answer now: the last line may have waited for its end.
                let parted = commands.part(&text, true);
                hand.take(&parted.lines, |line| list.carry_out(line));
                println!("{}", parted.said.get(printed..).unwrap_or(""));
                report = hand.report();
                print!("\n{}", list.told());
            }
            Reply::Stopped { .. } => println!("\n(stopped; your message is kept)"),
            Reply::Failed { summary } => {
                let diagnosis = diagnose::turn(&summary, kept.chat.choice(), &Menu::default());
                println!("\n{}: {}", diagnosis.title, diagnosis.summary);
                for (label, _) in &diagnosis.remedies {
                    println!("  - {label}");
                }
            }
        }
        store.save(&mut kept)?;
    }
    Ok(())
}
