//! Which tool calls run without asking, and which never run.
//!
//! A rule is a tool name, optionally followed by a command, path or address. A
//! final `*` matches anything that starts that way: `shell cargo test *`,
//! `edit_file src/*`, `github__*`.

use std::fmt;

use anyhow::{Context, Result, bail};

use crate::net::fetch;

/// Separates server and tool in the names of MCP tools.
const MCP: &str = "__";

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    tool: String,
    pattern: Pattern,
}

#[derive(Debug, Clone, PartialEq)]
enum Pattern {
    Any,
    Exact(String),
    /// A plain shell command starting with these words.
    Words(Vec<String>),
    /// A path or address starting with this text.
    Under(String),
}

#[derive(Default)]
pub struct Rules {
    pub allow: Vec<Rule>,
    pub deny: Vec<Rule>,
}

/// Approving one of these approves the whole family. Everything else is approved
/// word for word: `rm target *` or `python3 *` would allow too much.
const FAMILIES: [(&str, &[&str]); 9] = [
    ("cargo", &["build", "check", "clippy", "doc", "fmt", "test"]),
    ("go", &["build", "fmt", "test", "vet"]),
    ("swift", &["build", "test"]),
    ("dotnet", &["build", "test"]),
    ("git", &["add", "commit"]),
    ("npm", &["test"]),
    ("pnpm", &["test"]),
    ("yarn", &["test"]),
    ("bun", &["test"]),
];

impl Rule {
    /// `tools` are the names that exist.
    pub fn parse(rule: &str, tools: &[&str]) -> Result<Self> {
        let rule = rule.trim();
        let (tool, pattern) = rule.split_once(char::is_whitespace).unwrap_or((rule, ""));
        // A server's tools are not known until it is connected.
        if tool.contains(MCP) {
            if tool.trim_end_matches('*').contains('*') {
                bail!("`*` can only come last");
            }
        } else if !tools.contains(&tool) {
            bail!("no tool `{tool}`; the tools are {}", tools.join(", "));
        }
        let pattern = match (tool, pattern.trim()) {
            (_, "" | "*") => Pattern::Any,
            ("shell", command) => match command.strip_suffix('*') {
                None => Pattern::Exact(command.into()),
                Some(start) if start.ends_with(' ') => Pattern::Words(
                    plain_words(start)
                        .context("only a plain command can come before the final `*`")?,
                ),
                Some(_) => bail!("put a space before the final `*`"),
            },
            ("write_file" | "edit_file", path) => {
                let path = path.trim_start_matches("./");
                match path.strip_suffix('*') {
                    Some(start) if !start.contains('*') => Pattern::Under(start.into()),
                    None if !path.contains('*') => Pattern::Exact(path.into()),
                    _ => bail!("`*` can only come last in a path"),
                }
            }
            ("web_fetch", url) => {
                let start = url.strip_suffix('*');
                let plain = start.unwrap_or(url);
                // Otherwise `https://example.co*` would cover other sites.
                let host = plain.split_once("://").map(|(_, rest)| rest);
                if plain.contains('*') || start.is_some() && !host.is_some_and(|h| h.contains('/'))
                {
                    bail!("write an address as in `https://example.com/*`");
                }
                let url = fetch::normalize(plain)?;
                match start {
                    Some(_) => Pattern::Under(url),
                    None => Pattern::Exact(url),
                }
            }
            _ => bail!("only shell, write_file, edit_file and web_fetch rules can have a pattern"),
        };
        Ok(Self {
            tool: tool.into(),
            pattern,
        })
    }

    /// The rule to offer when the user is asked about a call.
    pub fn suggest(tool: &str, subject: Option<&str>) -> Self {
        let pattern = match subject {
            Some(command) if tool == "shell" => {
                family(command).map_or_else(|| Pattern::Exact(command.into()), Pattern::Words)
            }
            Some(url) if tool == "web_fetch" => Pattern::Under(fetch::origin(url).into()),
            _ => Pattern::Any,
        };
        Self {
            tool: tool.into(),
            pattern,
        }
    }

    /// Completes "always allow ...".
    pub fn describe(&self) -> String {
        match &self.pattern {
            Pattern::Any => format!("every {} call", self.tool),
            Pattern::Exact(_) => "exactly this".into(),
            Pattern::Words(words) => format!("commands starting with `{}`", words.join(" ")),
            Pattern::Under(start) if self.tool == "web_fetch" => format!("pages under {start}"),
            Pattern::Under(start) => format!("paths starting with `{start}`"),
        }
    }

    fn covers(&self, tool: &str) -> bool {
        match self.tool.strip_suffix('*') {
            Some(start) => tool.starts_with(start),
            None => self.tool == tool,
        }
    }

    fn allows(&self, tool: &str, subject: Option<&str>) -> bool {
        self.covers(tool)
            && match (&self.pattern, subject) {
                (Pattern::Any, _) => true,
                (_, None) => false,
                (Pattern::Exact(exact), Some(subject)) => exact == subject,
                (Pattern::Under(start), Some(subject)) => subject.starts_with(start),
                (Pattern::Words(words), Some(subject)) => {
                    plain_words(subject).is_some_and(|w| w.starts_with(words))
                }
            }
    }

    /// Broader than `allows`: also looks inside compound commands, and covers
    /// longer commands and deeper paths even without a `*`.
    fn denies(&self, tool: &str, subject: Option<&str>) -> bool {
        if !self.covers(tool) {
            return false;
        }
        let Some(subject) = subject else {
            return self.pattern == Pattern::Any;
        };
        match &self.pattern {
            Pattern::Any => true,
            Pattern::Words(words) => runs(subject, words),
            Pattern::Exact(command) if tool == "shell" => {
                let words: Vec<String> = command.split_whitespace().map(Into::into).collect();
                runs(subject, &words)
            }
            Pattern::Exact(path) => {
                let path = path.trim_end_matches('/');
                subject
                    .strip_prefix(path)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }
            Pattern::Under(start) => subject.starts_with(start),
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.tool)?;
        match &self.pattern {
            Pattern::Any => Ok(()),
            Pattern::Exact(exact) => write!(f, " {exact}"),
            Pattern::Words(words) => write!(f, " {} *", words.join(" ")),
            Pattern::Under(start) => write!(f, " {start}*"),
        }
    }
}

impl Rules {
    /// One `allow RULE` or `deny RULE` per line. `#` starts a comment line.
    pub fn read(&mut self, text: &str, tools: &[&str]) -> Result<()> {
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (list, rule) = match line.split_once(char::is_whitespace) {
                Some(("allow", rule)) => (&mut self.allow, rule),
                Some(("deny", rule)) => (&mut self.deny, rule),
                _ => bail!("line {}: expected `allow` or `deny` and a rule", i + 1),
            };
            list.push(Rule::parse(rule, tools).with_context(|| format!("line {}", i + 1))?);
        }
        Ok(())
    }

    pub fn allows(&self, tool: &str, subject: Option<&str>) -> bool {
        self.allow.iter().any(|r| r.allows(tool, subject))
    }

    /// The rule that forbids this call. It wins over any `allow`.
    pub fn denies(&self, tool: &str, subject: Option<&str>) -> Option<&Rule> {
        self.deny.iter().find(|r| r.denies(tool, subject))
    }

    /// Whether the tool can never run.
    pub fn disables(&self, tool: &str) -> bool {
        self.deny
            .iter()
            .any(|r| r.covers(tool) && r.pattern == Pattern::Any)
    }

    /// Rules for MCP tools that match none of `tools`, probably typing mistakes.
    pub fn unused(&self, tools: &[String]) -> impl Iterator<Item = &Rule> {
        self.allow
            .iter()
            .chain(&self.deny)
            .filter(|r| r.tool.contains(MCP) && !tools.iter().any(|t| r.covers(t)))
    }
}

/// The words to approve, if the command is from a known family.
fn family(command: &str) -> Option<Vec<String>> {
    let mut words = plain_words(command)?;
    let program = words.first()?.as_str();
    let subcommand = words.get(1)?.as_str();
    let length = if FAMILIES
        .iter()
        .any(|(p, subcommands)| *p == program && subcommands.contains(&subcommand))
    {
        2
    } else if ["npm", "pnpm", "yarn", "bun"].contains(&program)
        && subcommand == "run"
        && words.get(2).is_some_and(|script| !script.starts_with('-'))
    {
        3
    } else {
        return None;
    };
    words.truncate(length);
    Some(words)
}

/// Splits as the shell would. None if the command does more than run one program
/// with fixed arguments.
fn plain_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => words.extend(word.take()),
            '\'' | '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        end if end == c => break,
                        // Special even inside double quotes.
                        '$' | '`' | '\\' if c == '"' => return None,
                        other => word.push(other),
                    }
                }
            }
            _ if c.is_control() || r";&|<>()$`\*?[]{}~#!".contains(c) => return None,
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    Some(words)
}

/// Whether any part of a command line seems to start with these words. This catches
/// mistakes, not every way to hide a command.
fn runs(command: &str, words: &[String]) -> bool {
    command.split(|c| ";&|<>(){}`\n".contains(c)).any(|part| {
        let mut found: Vec<&str> = part
            .split_whitespace()
            .map(|w| w.trim_matches(['"', '\'', '\\']))
            .skip_while(|w| {
                w.contains('=')
                    || ["sudo", "env", "exec", "command", "nohup", "time", "xargs"].contains(w)
                    || ["then", "do", "else", "if", "while", "!", "$"].contains(w)
            })
            .collect();
        // `/bin/rm` is `rm`.
        if let Some(program) = found.first_mut() {
            *program = program.rsplit('/').next().unwrap_or(program);
        }
        found.len() >= words.len() && words.iter().zip(found).all(|(a, b)| a == b)
    })
}

#[cfg(test)]
#[path = "../../tests/unit/rules.rs"]
mod tests;
