//! What the owner is shown. The facts (who asks, the command, its length)
//! come from the queue itself; an agent's own words are untrusted, shown
//! apart and marked as theirs, cut to a bound, with no control or
//! direction-changing characters, so they cannot pass for the facts.

/// The longest dialog reason, in characters.
const REASON_MAX: usize = 90;

/// A request as put to the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    /// The command agents type (`agentq`, `myq`).
    pub command: String,
    /// The asking agent, checked by `agent_name`; none for the owner's own.
    pub agent: Option<String>,
    /// What approving does, said by the queue (`give ALI priority for 30m`).
    pub facts: String,
    /// The agent's reason, already through `sanitize`.
    pub words: Option<String>,
    /// Where the request came from, as the queue saw it.
    pub origin: String,
}

impl Prompt {
    /// For a terminal: several lines.
    pub fn text(&self) -> String {
        let mut s = format!("{}: approve: {}\n  asked by: {}", self.command, self.facts, self.who());
        if let Some(w) = &self.words {
            s.push_str(&format!("\n  words given with it, not checked: \"{w}\""));
        }
        s
    }

    /// One short line for a system dialog, which puts its own app name
    /// first: who asks and what approving does. The agent's words stay out
    /// of it (they are on the board and in `requests`), so nothing the agent
    /// wrote reads as the system's.
    pub fn reason(&self) -> String {
        let line = match &self.agent {
            Some(a) => format!("{a} asks: {}", self.facts),
            None => self.facts.clone(),
        };
        sanitize(&line, REASON_MAX)
    }

    /// One line, for a command line shown in a dialog's details.
    pub fn line(&self) -> String {
        format!("{}: {}", self.command, self.reason())
    }

    fn who(&self) -> String {
        match &self.agent {
            Some(a) => format!("agent {a} ({})", self.origin),
            None => format!("no agent named ({})", self.origin),
        }
    }
}

/// Characters that reorder or hide text: direction marks, overrides and
/// isolates, zero-width joiners, the byte-order mark.
fn invisible(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
}

/// Untrusted text made safe to show: control and invisible characters
/// become spaces, runs of space one, double quotes single, at most `max`
/// characters (cut with `...`).
pub fn sanitize(text: &str, max: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_control() || invisible(c) {
                ' '
            } else if c == '"' {
                '\''
            } else {
                c
            }
        })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let joined = words.join(" ");
    match joined.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &joined[..i]),
        None => joined,
    }
}

/// An agent's name: letters, digits, `_`, `-` and `.`, 1 to 32 of them;
/// anything else is refused. A name is also a file name (the notices
/// folder), so every command checks it, not only the asking ones: a name
/// that could point outside the state folder is refused here, once.
pub fn agent_name(name: &str) -> Result<String, String> {
    let ok =
        !name.is_empty() && name.len() <= 32 && name.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c));
    match ok {
        true => Ok(name.to_string()),
        false => Err(format!("agent name {:?}: a name is 1 to 32 of A-Z a-z 0-9 _ - .", sanitize(name, 40))),
    }
}
