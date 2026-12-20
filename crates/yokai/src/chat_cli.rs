//! `yokai chat`: a conversation with one agent in the terminal (ADR-0084).
//!
//! Where `yokai turn` sends one prompt and closes the session, `yokai chat`
//! keeps one conversation: each line is a message, the agent's session is
//! resumed every turn, and the agent, model or effort can change between turns.
//! It is a [`yokai::chat::Chat`] with a write role, like `yokai turn` (ADR-0076):
//! the agent acts without asking and may edit the repository. Each turn ends
//! with the files it changed.
//!
//! Lines starting with `/` that name one of the commands below are the chat's;
//! any other line, `/`-commands of the agent included, goes to the agent. A line
//! ending in `\` continues on the next. Ctrl-C stops the turn; at the prompt, or
//! at the end of piped input, the chat ends.

use super::{sanitize_rendered, tool_line, write_all_or_closed, Format, HeadlessView, Rendered};
use anyhow::Result;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tori::{AgentConnector, CancelToken, NativeAcpConnector};
use yokai::chat::diagnose::{self, Menu, Remedy};
use yokai::chat::{Chat, Choice, Entry, Reply, Role, Update as ChatUpdate};
use yokai::supervisor::SupervisorEvent;

const HELP: &str = "\
/agent <name>      continue with another agent (it is given the conversation)
/model <id|default> continue with another model of this agent
/effort <level|default>
/retry             answer the last message again
/new               start over
/exit              end the chat (also Ctrl-D)
Ctrl-C stops a turn. A line ending in \\ continues on the next.";

/// One line of input, read on a thread so a turn can run meanwhile.
fn read_lines() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut message = String::new();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if let Some(more) = line.strip_suffix('\\') {
                message.push_str(more);
                message.push('\n');
                continue;
            }
            message.push_str(&line);
            if tx.send(std::mem::take(&mut message)).is_err() {
                break;
            }
        }
        if !message.is_empty() {
            let _ = tx.send(message);
        }
    });
    rx
}

/// What a line asks for.
#[derive(Debug, PartialEq)]
enum Line {
    Say(String),
    Agent(String),
    Model(Option<String>),
    Effort(Option<String>),
    Retry,
    New,
    Help,
    Exit,
    Nothing,
}

fn parse(line: &str) -> Line {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Line::Nothing;
    }
    let (word, rest) = trimmed.split_once(' ').unwrap_or((trimmed, ""));
    let rest = rest.trim();
    let value = |v: &str| (v != "default").then(|| v.to_string());
    match word {
        "/exit" | "/quit" => Line::Exit,
        "/help" => Line::Help,
        "/retry" => Line::Retry,
        "/new" => Line::New,
        "/agent" if !rest.is_empty() => Line::Agent(rest.to_string()),
        "/model" if !rest.is_empty() => Line::Model(value(rest)),
        "/effort" if !rest.is_empty() => Line::Effort(value(rest)),
        _ => Line::Say(line.trim_end().to_string()),
    }
}

fn describe(choice: &Choice) -> String {
    let mut parts = vec![choice.agent.clone()];
    parts.extend(choice.model.clone());
    if let Some(effort) = &choice.effort {
        parts.push(format!("effort {effort}"));
    }
    parts.join(" · ")
}

/// The installed agents, for the ways out of a failed turn.
fn menu() -> Menu {
    use tori::ResolveAgent;
    let resolver = yokai::agent_launch::resolver();
    Menu {
        agents: yokai::agent_launch::offered()
            .into_iter()
            .filter(|name| resolver.resolve(name).is_ok())
            .collect(),
        ..Menu::default()
    }
}

/// The command that takes a way out, from the choice in use.
fn command_for(remedy: &Remedy, now: &Choice) -> Option<String> {
    match remedy {
        Remedy::Retry | Remedy::SignedIn => Some("/retry".into()),
        Remedy::Leave => None,
        Remedy::Choose(choice) if choice.agent != now.agent => {
            Some(format!("/agent {}", choice.agent))
        }
        Remedy::Choose(choice) if choice.model != now.model => Some(format!(
            "/model {}",
            choice.model.as_deref().unwrap_or("default")
        )),
        Remedy::Choose(choice) => Some(format!(
            "/effort {}",
            choice.effort.as_deref().unwrap_or("default")
        )),
    }
}

/// The lines after a turn: how it ended and the files it changed.
fn closing(chat: &Chat, reply: &Reply) -> Vec<String> {
    let mut lines = Vec::new();
    let agent = &chat.choice().agent;
    match reply {
        Reply::Answered { summary, .. } => lines.push(super::one_turn::verdict(agent, summary).1),
        Reply::Stopped { .. } => lines.push(format!("· {agent} stopped; say something or /retry")),
        Reply::Failed { summary } => {
            let d = diagnose::turn(summary, chat.choice(), &menu());
            lines.push(format!("✗ {}: {}", d.title, d.summary));
            if let Some(detail) = &d.detail {
                lines.push(format!("  {detail}"));
            }
            let ways: Vec<String> = d
                .remedies
                .iter()
                .filter_map(|(label, remedy)| {
                    command_for(remedy, chat.choice()).map(|cmd| format!("{cmd}  ({label})"))
                })
                .collect();
            if !ways.is_empty() {
                lines.push(format!("  ways out: {}", ways.join(" · ")));
            }
        }
    }
    if let Some(Entry::End(end)) = chat.thread().entries().last() {
        if !end.artifacts.is_empty() {
            let files: Vec<String> = end
                .artifacts
                .iter()
                .map(|a| {
                    let mark = match a.change {
                        yokai::chat::Change::Added => '+',
                        yokai::chat::Change::Modified => '~',
                        yokai::chat::Change::Deleted => '-',
                    };
                    match a.lines {
                        Some((added, removed)) => format!("{mark}{} (+{added} −{removed})", a.path),
                        None => format!("{mark}{}", a.path),
                    }
                })
                .collect();
            lines.push(format!("  files: {}", files.join(", ")));
        }
    }
    lines.into_iter().map(|l| tori::sanitize(&l)).collect()
}

/// Run one turn, printing the agent's progress; Ctrl-C cancels it.
async fn turn(
    chat: &mut Chat,
    connector: &dyn AgentConnector,
    say: Option<String>,
) -> Result<Option<Reply>> {
    let cancel = CancelToken::new();
    let mut view = HeadlessView::default();
    let mut out = std::io::stdout();
    let mut closed = false;
    let stop = cancel.clone();
    let on_update = |_: &yokai::chat::Thread, update: ChatUpdate| {
        if let ChatUpdate::Progress(event) = update {
            let lines = view.render(SupervisorEvent::Progress { event });
            if !closed && write_all_or_closed(&mut out, &lines, Format::Text).unwrap_or(true) {
                closed = true;
                stop.cancel();
            }
            let _ = out.flush();
        }
    };
    let reply = {
        let run = async {
            match say {
                Some(text) => chat.say(connector, text, cancel.clone(), on_update).await,
                None => chat.answer(connector, cancel.clone(), on_update).await,
            }
        };
        tokio::pin!(run);
        loop {
            tokio::select! {
                reply = &mut run => break reply?,
                _ = tokio::signal::ctrl_c() => {
                    eprintln!("\n· stopping…");
                    cancel.cancel();
                }
            }
        }
    };
    let mut tail = Vec::new();
    if view.mid_line {
        tail.push(Rendered::Out("\n".into()));
    }
    for row in view.tracker.finish_turn() {
        tail.push(sanitize_rendered(Rendered::Out(tool_line(&row))));
    }
    if write_all_or_closed(&mut std::io::stdout(), &tail, Format::Text)? {
        return Ok(None);
    }
    Ok(Some(reply))
}

pub(crate) async fn run(repo: PathBuf, choice: Choice, first: Option<String>) -> Result<()> {
    let interactive = std::io::stdin().is_terminal();
    // The agent stays up between turns: only the first one waits for it to start.
    let connector = NativeAcpConnector::new(yokai::agent_launch::shared())
        .keeping_agents(std::time::Duration::from_secs(300));
    let mut chat = Chat::new(repo, Role::Write, choice);
    if interactive {
        eprintln!(
            "yokai chat · {} · the agent may edit this repository · /help",
            describe(chat.choice())
        );
    }
    let mut lines = read_lines();
    let mut pending = first;
    loop {
        let line = match pending.take() {
            Some(line) => line,
            None => {
                if interactive {
                    eprint!("› ");
                    let _ = std::io::stderr().flush();
                }
                tokio::select! {
                    line = lines.recv() => match line {
                        Some(line) => line,
                        None => break,
                    },
                    _ = tokio::signal::ctrl_c() => break,
                }
            }
        };
        let say = match parse(&line) {
            Line::Nothing => continue,
            Line::Exit => break,
            Line::Help => {
                eprintln!("{HELP}");
                continue;
            }
            Line::New => {
                chat.clear();
                eprintln!("· a new conversation");
                continue;
            }
            Line::Agent(agent) => {
                chat.choose(Choice::agent(agent));
                eprintln!("· now {}", describe(chat.choice()));
                continue;
            }
            Line::Model(model) => {
                let choice = Choice {
                    model,
                    ..chat.choice().clone()
                };
                chat.choose(choice);
                eprintln!("· now {}", describe(chat.choice()));
                continue;
            }
            Line::Effort(effort) => {
                let choice = Choice {
                    effort,
                    ..chat.choice().clone()
                };
                chat.choose(choice);
                eprintln!("· now {}", describe(chat.choice()));
                continue;
            }
            Line::Retry => {
                let waiting = chat
                    .transcript()
                    .last()
                    .is_some_and(|m| m.speaker == yokai::chat::Speaker::Person);
                if !waiting {
                    eprintln!("· nothing to answer again");
                    continue;
                }
                None
            }
            Line::Say(text) => Some(text),
        };
        let Some(reply) = turn(&mut chat, &connector, say).await? else {
            std::process::exit(super::EXIT_PIPE_CLOSED);
        };
        for line in closing(&chat, &reply) {
            eprintln!("{line}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chat_s_commands_and_everything_else() {
        assert_eq!(parse("/agent codex"), Line::Agent("codex".into()));
        assert_eq!(parse("/model default"), Line::Model(None));
        assert_eq!(parse("/model haiku"), Line::Model(Some("haiku".into())));
        assert_eq!(parse("/effort high"), Line::Effort(Some("high".into())));
        assert_eq!(parse("  "), Line::Nothing);
        assert_eq!(parse("/exit"), Line::Exit);
        // The agent's own slash commands, and a bare `/model`, go to the agent.
        assert_eq!(parse("/review src"), Line::Say("/review src".into()));
        assert_eq!(parse("/model"), Line::Say("/model".into()));
    }

    #[test]
    fn a_way_out_is_the_command_that_takes_it() {
        let now = Choice {
            agent: "opencode".into(),
            model: Some("x-free".into()),
            effort: None,
        };
        let other = |agent: &str, model: Option<&str>| {
            Remedy::Choose(Choice {
                agent: agent.into(),
                model: model.map(str::to_string),
                effort: None,
            })
        };
        assert_eq!(
            command_for(&other("claude", None), &now).as_deref(),
            Some("/agent claude")
        );
        assert_eq!(
            command_for(&other("opencode", None), &now).as_deref(),
            Some("/model default")
        );
        assert_eq!(command_for(&Remedy::Retry, &now).as_deref(), Some("/retry"));
        assert_eq!(command_for(&Remedy::Leave, &now), None);
    }
}
