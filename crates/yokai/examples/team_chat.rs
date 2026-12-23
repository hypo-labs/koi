//! Conversations that work together: a lead that starts the other members,
//! each in a conversation of its own, and a room they all read.
//!
//!     cargo run -p yokai --example team_chat -- claude
//!
//! The members are the files in `examples/team/`. Ask something that takes a
//! look at the web, such as "Which HTTP status says an upload is too large, and
//! is that the whole story?". The site's guide "Let conversations work
//! together" walks through this file.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use tokio::task::JoinSet;
use yokai::agent_launch::RegistryResolver;
use yokai::chat::commands::{Commands, Hand};
use yokai::chat::confine::{self, Confined, Limits};
use yokai::chat::team::{self, Kind, Request, Room, Said, Tasks, Team};
use yokai::chat::{Chat, Choice, Reply, Role};

/// The lead's conversation. A member's is its place in the team, plus one.
const LEAD: u64 = 0;

/// What one turn came to: the reply, and what its lines asked of the team.
struct Turned {
    chat: Chat,
    reply: Reply,
    asked: Vec<Request>,
    /// The lines that were not carried out, for the next turn.
    faults: Option<String>,
}

/// What every turn needs, whoever takes it.
#[derive(Clone)]
struct Desk {
    connector: tori::NativeAcpConnector,
    team: Arc<Team>,
    commands: Commands,
}

impl Desk {
    /// One turn of the member `id`, told who it is and what is in the room.
    async fn turn(
        self,
        mut chat: Chat,
        id: String,
        message: String,
        room: String,
        standing: team::Standing,
        faults: Option<String>,
    ) -> Result<Turned> {
        let Self {
            connector,
            team,
            commands,
        } = self;
        // Who else there is: a lead is told every member, another those beside it.
        let beside: Vec<&str> = team.members().iter().map(|m| m.id.as_str()).collect();
        let me = team.told(&id, &beside).context("no such member")?;
        let mut instructions = format!("{}\n\n{me}\n{room}", commands.rules());
        if let Some(faults) = faults {
            instructions.push_str(&format!("\n{faults}"));
        }
        chat.instruct(instructions);
        let reply = chat
            .say(&connector, message, tori::CancelToken::new(), |_, _| {})
            .await?;
        // The lines of the answer: those of the team are kept, any other refused.
        let (mut hand, mut asked) = (Hand::new(), Vec::new());
        if let Reply::Answered { text, .. } = &reply {
            hand.take(&commands.part(text, true).lines, |line| {
                let request = team.request(line, &id, standing);
                asked.push(request.ok_or("this program has no such command")??);
                Ok(())
            });
        }
        Ok(Turned {
            chat,
            reply,
            asked,
            faults: hand.report(),
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let agent = std::env::args()
        .nth(1)
        .context("usage: team_chat <agent>")?;
    if !confine::available() {
        bail!("this example confines its agents, which needs macOS");
    }
    let data = std::env::temp_dir().join("team-chat-example");
    let folder = data.join("room");
    std::fs::create_dir_all(&folder)?;
    let limits = Limits::from_env()
        .context("no home folder")?
        .writable(&folder);
    let resolver = Arc::new(Confined::new(RegistryResolver::from_env(), limits));
    let connector =
        tori::NativeAcpConnector::new(resolver).keeping_agents(std::time::Duration::from_secs(300));

    // 1. The members: one Markdown file each.
    let members = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/team");
    let team = Arc::new(Team::load(&members)?);
    let lead = team.members().iter().find(|member| member.leads);
    let lead = lead.context("one member has to lead")?.clone();
    let commands = Commands::new("desk");
    let desk = Desk {
        connector,
        team: team.clone(),
        commands: commands.clone(),
    };
    let usual = Choice::agent(&agent);
    let new_chat = |member: &team::Member| {
        let chat = Chat::new(&folder, Role::Read, member.choice(&usual));
        match confine::reading_mode(&chat.choice().agent) {
            Some(mode) => chat.with_session_option("Mode", mode),
            None => chat,
        }
    };

    // 2. A conversation for each member that worked, the tasks that are not
    //    reported yet, and the room they share.
    let mut chats: BTreeMap<String, Chat> = BTreeMap::new();
    let mut tasks = Tasks::default();
    let room_file = data.join("room.json");
    let mut room = Room::load(&room_file)?;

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
        // The person spoke: the lead may go its rounds again.
        tasks.heard(LEAD);
        let (mut message, mut faults) = (words.trim().to_string(), None);
        loop {
            // 3. The lead answers the person, or the reports of those it started.
            let chat = chats.remove(&lead.id).unwrap_or_else(|| new_chat(&lead));
            let standing = tasks.standing(LEAD, false);
            let turned = desk
                .clone()
                .turn(
                    chat,
                    lead.id.clone(),
                    message,
                    room.told(),
                    standing,
                    faults.take(),
                )
                .await?;
            println!(
                "\n{}: {}",
                lead.name,
                team::report(&turned.reply, Some(&commands))
            );
            chats.insert(lead.id.clone(), turned.chat);
            faults = turned.faults;

            // 4. What it asked: a line for the room, or a task for a member,
            //    which works in its own conversation while the others do.
            let mut working = JoinSet::new();
            for request in turned.asked {
                let (id, task) = match request {
                    Request::Post(line) => {
                        room.add(Said::now(&lead.name, None, &line, Kind::Post));
                        continue;
                    }
                    Request::Start { member, task } => (member, task),
                };
                let member = team.get(&id).context("the team checked the name")?.clone();
                let number = tasks.give(LEAD, &member);
                room.add(Said::now(&lead.name, Some(&member.name), &task, Kind::Task));
                println!("  {} starts: {task}", member.name);
                let chat = chats.remove(&id).unwrap_or_else(|| new_chat(&member));
                let turn = desk.clone().turn(
                    chat,
                    id.clone(),
                    team::task(&lead.name, &task),
                    room.told(),
                    // It was started by another: it starts none itself.
                    team::Standing::OnTask,
                    None,
                );
                working.spawn(async move { (id, number, turn.await) });
            }
            if working.is_empty() {
                break;
            }

            // 5. Each answer is the report of its task. The lead hears them
            //    together, once the last is in.
            while let Some(done) = working.join_next().await {
                let (id, number, turned) = done?;
                let turned = turned?;
                let report = team::report(&turned.reply, Some(&commands));
                let member = team.get(&id).context("a member of the team")?;
                for request in turned.asked {
                    if let Request::Post(line) = request {
                        room.add(Said::now(&member.name, None, &line, Kind::Post));
                    }
                }
                room.add(Said::now(
                    &member.name,
                    Some(&lead.name),
                    &report,
                    Kind::Report,
                ));
                println!("  {} reports: {report}", member.name);
                tasks.report(number, &report);
                chats.insert(id, turned.chat);
            }
            let round = tasks.ready(LEAD).context("every task was reported")?;
            message = team::reports(&round);
        }
        room.save(&room_file)?;
    }
    Ok(())
}
