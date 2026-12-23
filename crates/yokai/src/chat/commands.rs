//! Commands an agent writes for the program it talks through (ADR-0085).
//!
//! A program that puts a chat beside its own work (a canvas, a board, a form)
//! wants the agent to change that work. Tori gives an agent no tools of the
//! program's, so the agent writes its commands in its answer: one fenced block
//! with the program's name, one JSON object to a line.
//!
//! ````text
//! I added the two boxes.
//!
//! ```canvas
//! {"add":"rect","id":"api","text":"API"}
//! {"add":"arrow","from":"web","to":"api"}
//! ```
//! ````
//!
//! [`Commands`] says this to the agent ([`Commands::rules`]) and takes an answer
//! apart ([`Commands::part`]): what is said to the person, and the lines. It
//! reads an answer that is still being written, so a program can carry lines out
//! as they arrive. A block may open at the end of a line of words: agents that
//! speak before they work send it so. [`Hand`] remembers which lines were carried out, runs each one
//! once, and keeps what could not be done so the agent is told in the next turn.
//!
//! What a command means, and whether it is allowed, is the program's: a line is
//! the agent's request, never an order. The program checks every field as it
//! would check a form filled in by a stranger.

use serde_json::{Map, Value};

/// A line longer than this is not carried out.
pub const LINE_BYTES: usize = 64 * 1024;
/// At most this many lines of one answer are carried out.
pub const LINES: usize = 2000;
/// At most this many faults are kept to tell the agent.
pub const FAULTS: usize = 20;

/// The block an agent writes its commands in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commands {
    name: String,
}

/// An answer taken apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parted {
    /// What the agent says to the person: the answer without its blocks.
    pub said: String,
    /// The command lines, in the order written.
    pub lines: Vec<String>,
}

impl Commands {
    /// Commands in a block named `name`: a short plain word (`canvas`, `board`).
    pub fn new(name: &str) -> Self {
        let name: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        Self {
            name: match name.is_empty() {
                true => "commands".into(),
                false => name,
            },
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn open(&self) -> String {
        format!("```{}", self.name)
    }

    /// The paragraph that tells an agent how to write commands. Put it in the
    /// chat's instructions, before the list of the commands the program takes.
    pub fn rules(&self) -> String {
        format!(
            "To act, put in your answer one block that opens with {open} and closes \
             with ```. Inside it write one JSON object to a line: no comments, no \
             commas between lines, nothing spread over several lines. Talk to the \
             person outside the block and do not describe the JSON. Each line is \
             carried out as you write it; a line that cannot be done is said back \
             to you and the others stand. If nothing needs to be done, answer \
             without a block.",
            open = self.open()
        )
    }

    /// Take an answer apart. `over` is false while the answer is still being
    /// written: then a last line that may be half of one is left out, and it
    /// comes with the next call. Lines are whole JSON objects by their look
    /// only; [`Hand::take`] reads them.
    ///
    /// This reads all of `text` each time. For an answer that grows, a
    /// [`Reader`] reads only what is new.
    pub fn part(&self, text: &str, over: bool) -> Parted {
        self.reader().read(text, over)
    }

    /// A reader for one answer as it is written.
    pub fn reader(&self) -> Reader {
        Reader {
            commands: self.clone(),
            open: self.open(),
            read: 0,
            inside: false,
            parted: Parted::default(),
        }
    }

    /// One line of an answer. `whole` is false for a last line that may grow.
    fn line(&self, open: &str, line: &str, whole: bool, inside: &mut bool, parted: &mut Parted) {
        let bare = line.trim();
        if !*inside && !whole && !bare.is_empty() && open.starts_with(bare) {
            // It may become the mark of a block: it waits.
        } else if !*inside && self.opens(bare) {
            *inside = true;
        } else if *inside && bare.starts_with("```") {
            *inside = false;
        } else if *inside {
            if whole && bare.starts_with('{') {
                parted.lines.push(bare.trim_end_matches(',').to_string());
            }
        } else if let Some(at) = self.joined(open, line, whole) {
            // Words, then the mark: the words are said, and the block opens.
            // While the line may still grow, what may become the mark waits.
            parted.said.push_str(line[..at].trim_end());
            parted.said.push('\n');
            *inside = whole;
        } else {
            parted.said.push_str(line);
        }
    }

    /// Where a block opens at the end of a line of words (`Done.```canvas`). An
    /// agent that says something, works, and then writes its block sends two
    /// pieces, and they arrive as one line. Only the mark alone ends a line
    /// this way: a mark in the middle of a sentence is words, and so is one
    /// inside a longer run of backticks. For a line that is not `whole`, where
    /// its end may become the mark.
    fn joined(&self, open: &str, line: &str, whole: bool) -> Option<usize> {
        let end = line.trim_end();
        let most = match whole {
            true => open.len(),
            false => open.len().min(end.len()),
        };
        let least = if whole { open.len() } else { 1 };
        (least..=most).rev().find_map(|long| {
            let at = end.len().checked_sub(long).filter(|at| *at > 0)?;
            let mark = end.is_char_boundary(at) && open.starts_with(&end[at..]);
            (mark && !end[..at].ends_with('`')).then_some(at)
        })
    }

    /// Whether a line opens this block: its mark, alone or before a space (some
    /// agents add a word after it), never a longer name.
    fn opens(&self, bare: &str) -> bool {
        bare.strip_prefix(&self.open())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    }
}

/// Takes one answer apart as it is written (see [`Commands::part`]). Each
/// call is given the whole answer so far, and reads only the lines that are
/// new since the call before: a long answer is read once, not once per piece.
#[derive(Debug, Clone)]
pub struct Reader {
    commands: Commands,
    open: String,
    /// Bytes of the answer already read: whole lines only.
    read: usize,
    inside: bool,
    parted: Parted,
}

impl Reader {
    /// The answer so far, taken apart. `over` is false while it is still
    /// being written. An answer that is not the one read before, grown, is
    /// read from its start.
    pub fn read(&mut self, text: &str, over: bool) -> Parted {
        if text.len() < self.read || !text.is_char_boundary(self.read) {
            *self = self.commands.reader();
        }
        let new = &text[self.read..];
        let whole = new.rfind('\n').map_or(0, |at| at + 1);
        for line in new[..whole].split_inclusive('\n') {
            self.commands
                .line(&self.open, line, true, &mut self.inside, &mut self.parted);
        }
        self.read += whole;
        // The last line may be half of one: it is looked at, and read again.
        let mut parted = self.parted.clone();
        let mut inside = self.inside;
        let rest = &new[whole..];
        if !rest.is_empty() {
            self.commands
                .line(&self.open, rest, over, &mut inside, &mut parted);
        }
        parted.said = parted.said.trim().to_string();
        parted
    }
}

/// A line that was not carried out, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub line: String,
    pub why: String,
}

/// Carries the lines of one answer out, each once.
#[derive(Debug, Default)]
pub struct Hand {
    done: usize,
    faults: Vec<Fault>,
    more_faults: usize,
}

impl Hand {
    pub fn new() -> Self {
        Self::default()
    }

    /// Carry out the lines not yet carried out. Call it with [`Parted::lines`]
    /// every time more of the answer has arrived: lines seen before are skipped.
    /// `run` is given the line as a JSON object and says why when it cannot be
    /// done. Returns how many lines were carried out now.
    pub fn take(
        &mut self,
        lines: &[String],
        mut run: impl FnMut(&Map<String, Value>) -> Result<(), String>,
    ) -> usize {
        let mut carried = 0;
        for line in lines.iter().skip(self.done) {
            self.done += 1;
            let result = if self.done > LINES {
                Err(format!("an answer carries {LINES} lines at most"))
            } else if line.len() > LINE_BYTES {
                Err("the line is too long".into())
            } else {
                match serde_json::from_str::<Value>(line) {
                    Ok(Value::Object(object)) => run(&object),
                    _ => Err("this is not one JSON object".into()),
                }
            };
            match result {
                Ok(()) => carried += 1,
                Err(why) => self.fault(line, why),
            }
        }
        carried
    }

    fn fault(&mut self, line: &str, why: String) {
        if self.faults.len() == FAULTS {
            self.more_faults += 1;
            return;
        }
        // The start of the line is enough for the agent to know it again.
        let mut shown: String = line.chars().take(200).collect();
        if shown.len() < line.len() {
            shown.push('…');
        }
        self.faults.push(Fault { line: shown, why });
    }

    /// How many lines of this answer were looked at.
    pub fn seen(&self) -> usize {
        self.done
    }

    pub fn faults(&self) -> &[Fault] {
        &self.faults
    }

    /// What to tell the agent before its next turn; `None` when every line was
    /// carried out. Put it in the instructions or before the person's message.
    pub fn report(&self) -> Option<String> {
        if self.faults.is_empty() {
            return None;
        }
        let mut report = String::from("Some lines of your last answer were not carried out:\n");
        for fault in &self.faults {
            report.push_str(&format!("{}\n  → {}\n", fault.line, fault.why));
        }
        if self.more_faults > 0 {
            report.push_str(&format!("…and {} more.\n", self.more_faults));
        }
        report.push_str("The other lines stand. Write only what is still missing.");
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas() -> Commands {
        Commands::new("canvas")
    }

    const ANSWER: &str = "Two boxes.\n\n```canvas\n{\"add\":\"rect\",\"id\":\"a\"},\n\
        // a comment\n  {\"add\":\"rect\",\"id\":\"b\"}\n```\nDone.\n\n```rust\nlet a = 1;\n```\n";

    #[test]
    fn an_answer_is_parted_into_words_and_lines() {
        let parted = canvas().part(ANSWER, true);
        assert_eq!(
            parted.lines,
            vec![r#"{"add":"rect","id":"a"}"#, r#"{"add":"rect","id":"b"}"#]
        );
        // Other blocks are the person's to read.
        assert_eq!(
            parted.said,
            "Two boxes.\n\nDone.\n\n```rust\nlet a = 1;\n```"
        );
        assert_eq!(canvas().part("Nothing to do.", true).lines.len(), 0);
        // A block of a longer name is not this one; a word after the mark is fine.
        assert!(canvas().part("```canvases\n{}\n```", true).lines.is_empty());
        assert_eq!(
            canvas().part("```canvas json\n{}\n```", true).lines.len(),
            1
        );
        assert!(canvas().rules().contains("```canvas"));
        assert_eq!(Commands::new("`` x\n").name(), "x");
        assert_eq!(Commands::new("").name(), "commands");
    }

    /// Every prefix of an answer gives a prefix of its lines, never half of one,
    /// and the mark of a block never shows as words while it is being written.
    #[test]
    fn a_half_written_answer_gives_only_whole_lines() {
        let whole = canvas().part(ANSWER, true);
        for end in 0..=ANSWER.len() {
            if !ANSWER.is_char_boundary(end) {
                continue;
            }
            let parted = canvas().part(&ANSWER[..end], false);
            assert!(
                whole.lines.starts_with(&parted.lines),
                "at {end}: {:?}",
                parted.lines
            );
            assert!(!parted.said.contains("```c"), "at {end}: {:?}", parted.said);
            assert!(!parted.said.contains("add"), "at {end}: {:?}", parted.said);
        }
    }

    /// An agent that speaks before it works sends its block joined to those
    /// words. The block is carried out all the same.
    #[test]
    fn a_block_that_opens_at_the_end_of_a_line_of_words_is_read() {
        const JOINED: &str = "I looked.```canvas\n{\"add\":\"rect\"}\n```\nDone.";
        let parted = canvas().part(JOINED, true);
        assert_eq!(parted.lines, vec![r#"{"add":"rect"}"#]);
        assert_eq!(parted.said, "I looked.\nDone.");
        // As it is written: no half line, and the mark never shows as words.
        for end in 0..=JOINED.len() {
            let parted = canvas().part(&JOINED[..end], false);
            assert!(parted.lines.len() <= 1, "at {end}");
            assert!(!parted.said.contains('`'), "at {end}: {:?}", parted.said);
            assert!(!parted.said.contains("add"), "at {end}: {:?}", parted.said);
        }
        let mut reader = canvas().reader();
        for end in 1..=JOINED.len() {
            let over = end == JOINED.len();
            assert_eq!(
                reader.read(&JOINED[..end], over),
                canvas().part(&JOINED[..end], over),
                "at {end}"
            );
        }
        // A mark in a sentence, of a longer name or in a longer run is words.
        for words in [
            "Write it in a ```canvas block.\n{\"add\":\"rect\"}",
            "See.```canvases\n{\"add\":\"rect\"}",
            "See.````canvas\n{\"add\":\"rect\"}\n````",
        ] {
            let parted = canvas().part(words, true);
            assert!(parted.lines.is_empty(), "{words}");
            assert_eq!(parted.said, words);
        }
        // Words that end in the start of some code are said whole once it is not the mark.
        assert_eq!(canvas().part("Use `", false).said, "Use");
        assert_eq!(canvas().part("Use `x` here", false).said, "Use `x` here");
    }

    #[test]
    fn a_reader_gives_what_parting_the_whole_answer_gives() {
        for step in [1, 3, 7, 64] {
            let mut reader = canvas().reader();
            let mut end = 0;
            while end < ANSWER.len() {
                end = (end + step).min(ANSWER.len());
                while !ANSWER.is_char_boundary(end) {
                    end += 1;
                }
                let over = end == ANSWER.len();
                assert_eq!(
                    reader.read(&ANSWER[..end], over),
                    canvas().part(&ANSWER[..end], over),
                    "step {step}, at {end}"
                );
            }
            // Another answer is read from its start.
            assert_eq!(reader.read("Hi.", true).said, "Hi.");
        }
    }

    #[test]
    fn each_line_is_carried_out_once_and_faults_are_said_back() {
        let text = "```canvas\n{\"add\":\"rect\"}\n{\"add\":\"star\"}\n{not json}\n[1]\n{\"add\":\"note\"}\n";
        let mut hand = Hand::new();
        let mut added = Vec::new();
        let mut run = |o: &Map<String, Value>| match o.get("add").and_then(Value::as_str) {
            Some("star") => Err("there is no star".to_string()),
            Some(kind) => {
                added.push(kind.to_string());
                Ok(())
            }
            None => Err("nothing to add".to_string()),
        };
        // As the answer arrives, then again with all of it.
        let half = &text[..text.find("{not").unwrap()];
        assert_eq!(hand.take(&canvas().part(half, false).lines, &mut run), 1);
        assert_eq!(hand.take(&canvas().part(text, true).lines, &mut run), 1);
        assert_eq!(hand.take(&canvas().part(text, true).lines, &mut run), 0);
        assert_eq!(added, vec!["rect", "note"]);
        assert_eq!(
            hand.seen(),
            4,
            "a line that does not open with a brace is no line"
        );
        let report = hand.report().unwrap();
        assert!(report.contains("{\"add\":\"star\"}\n  → there is no star"));
        assert!(report.contains("{not json}\n  → this is not one JSON object"));
        assert!(Hand::new().report().is_none());
    }

    #[test]
    fn what_a_hand_takes_and_keeps_is_bounded() {
        let mut hand = Hand::new();
        let long = format!("{{\"a\":\"{}\"}}", "x".repeat(LINE_BYTES));
        let mut lines = vec![long];
        lines.extend((0..LINES + 5).map(|_| "{}".to_string()));
        let carried = hand.take(&lines, |_| Ok(()));
        assert_eq!(carried, LINES - 1);
        assert_eq!(hand.faults().len(), 7);
        assert!(hand.faults()[0].line.chars().count() <= 201);
        let mut noisy = Hand::new();
        let bad: Vec<String> = (0..FAULTS + 3).map(|_| "{}".to_string()).collect();
        noisy.take(&bad, |_| Err("no".into()));
        assert_eq!(noisy.faults().len(), FAULTS);
        assert!(noisy.report().unwrap().contains("…and 3 more."));
    }
}
