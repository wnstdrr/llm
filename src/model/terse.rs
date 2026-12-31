//! Shorter command output and replies. Files, edits and diffs are never touched,
//! because every character can matter there.

use std::collections::VecDeque;

use anyhow::{Context, Result};
use clap::ValueEnum;
use regex::{Regex, RegexSet};
use serde::de::IgnoredAny;

#[derive(Debug, Clone, Copy, PartialEq, ValueEnum)]
pub enum Terse {
    /// Leave replies and command output as they are
    Off,
    /// Replies in as few words as possible, and command output without the noise
    On,
}

impl Terse {
    /// Part of every request, so it has to be short to pay off.
    pub fn style(self) -> &'static str {
        match self {
            Self::Off => "",
            Self::On => {
                "\n\nReply like smart caveman: few words, all facts. No articles, filler or \
                 politeness. Fragments good. Answer first, then reason. If the user asks for \
                 only the answer, or for a certain form, reply with exactly that and nothing \
                 else. Keep the meaning: \
                 negations, conditions, numbers and units stay. Keep code, commands, paths and \
                 error messages exact. Write files and commit messages in normal language. \
                 Use full sentences to warn about lost data or security.\n\
                 Example: \"Test fails: `parse` gets empty string. Add check in `src/lex.rs:40`.\""
            }
        }
    }
}

/// Shorter runs of noise lines are not folded.
const MIN_RUN: usize = 4;

/// Recent command output in full, to look up what was left out.
#[derive(Default)]
pub struct Outputs {
    recent: VecDeque<String>,
    /// How many were dropped from the front of `recent`.
    dropped: usize,
    /// Bytes saved by folding.
    pub saved: usize,
}

impl Outputs {
    const KEPT: usize = 20;

    /// To about `max` bytes. If anything is left out, the result says how to read it.
    pub fn shorten(&mut self, full: String, max: usize, fold: bool) -> String {
        let name = format!("output:{}", self.dropped + self.recent.len() + 1);
        let mut short = if fold {
            fold_noise(&full, &name)
        } else {
            full.clone()
        };
        if short.len() > max {
            let head = short.floor_char_boundary(max / 2);
            let tail = short.ceil_char_boundary(short.len() - max / 2);
            short = format!(
                "{}\n[{} bytes left out; read_file {name} has everything]\n{}",
                &short[..head],
                tail - head,
                &short[tail..]
            );
        }
        // Folding a little can cost more than it saves.
        if short.len() >= full.len() {
            return full;
        }
        // Do not count what `max` would have left out anyway.
        if fold {
            self.saved += full.len().min(max).saturating_sub(short.len());
        }
        if short.contains(&name) {
            self.keep(full);
        }
        short
    }

    /// Returns the name to read it by.
    pub fn keep(&mut self, full: String) -> String {
        self.recent.push_back(full);
        if self.recent.len() > Self::KEPT {
            self.recent.pop_front();
            self.dropped += 1;
        }
        format!("output:{}", self.count())
    }

    /// The beginning of a text, and how to read on.
    pub fn start(&mut self, full: String, max: usize) -> String {
        if full.len() <= max {
            return full;
        }
        let end = full.floor_char_boundary(max);
        let end = full[..end].rfind('\n').map_or(end, |i| i + 1);
        let mut short = full[..end].to_owned();
        let next = short.lines().count() + 1;
        let rest = full.len() - end;
        let name = self.keep(full);
        short.push_str(&format!(
            "[{rest} more bytes; continue with read_file {name}, offset {next}]"
        ));
        short
    }

    /// Includes dropped ones.
    pub fn count(&self) -> usize {
        self.dropped + self.recent.len()
    }

    /// Continues the numbering of an earlier session, so that its outputs are not
    /// mistaken for new ones.
    pub fn restart(&mut self, count: usize) {
        self.recent.clear();
        self.dropped = count;
    }

    /// None if `path` is not of the form `output:N`.
    pub fn get(&self, path: &str) -> Option<Result<&str>> {
        let number: usize = path.strip_prefix("output:")?.parse().ok()?;
        let index = number.checked_sub(self.dropped + 1);
        Some(
            index
                .and_then(|i| self.recent.get(i))
                .map(String::as_str)
                .context("that output is no longer available; run the command again"),
        )
    }
}

/// Removes terminal escapes, and folds lines that only say that things are going
/// well.
fn fold_noise(text: &str, name: &str) -> String {
    // Colors, cursor movement and window titles.
    let escapes =
        Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])").unwrap();
    let noise = [
        (
            "passing tests",
            RegexSet::new([
                r"^test .+ \.\.\. ok$",                 // Rust
                r"^\s*(✓|✔|√) ",                        // JavaScript
                r"^\s*(--- PASS: |=== (RUN|PAUSE|CONT) )", // Go
                r"^ok\s+\S+\s+(\(cached\)|[\d.]+s)",    // Go packages
                r"^\S+::\S+ PASSED\b",                  // pytest
            ])
            .unwrap(),
        ),
        (
            "progress lines",
            RegexSet::new([
                r"^\s*(Compiling|Checking|Fresh|Downloading|Downloaded|Locking|Adding|Updating) \S+ v?\d",
                r"^\s*(Collecting|Downloading|Using cached|Requirement already satisfied:?) \S+",
                r"^(Get|Hit|Ign):\d+ ",
                r"^(Selecting previously unselected|Preparing to unpack|Unpacking|Setting up) ",
            ])
            .unwrap(),
        ),
    ];

    let clean = escapes.replace_all(text, "");
    let lines: Vec<&str> = clean
        .lines()
        // A carriage return starts the line over, as in progress bars.
        .map(|line| line.trim_end().rsplit('\r').next().unwrap_or_default())
        .collect();
    let kind = |line: &str| noise.iter().position(|(_, set)| set.is_match(line));

    let mut out = String::with_capacity(clean.len());
    let mut hint = format!("; read_file {name} has everything");
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let same = lines[i..].iter().take_while(|l| **l == line).count();
        if line.is_empty() {
            out.push('\n');
            i += same;
            continue;
        }
        if let Some(k) = kind(line) {
            let run = lines[i..].iter().take_while(|l| kind(l) == Some(k)).count();
            if run >= MIN_RUN {
                out.push_str(&format!("[{run} {} left out{hint}]\n", noise[k].0));
                hint.clear();
                i += run;
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
        if same >= MIN_RUN {
            // Nothing is lost here, so no hint is needed.
            out.push_str(&format!("[the line above {} more times]\n", same - 1));
            i += same;
        } else {
            i += 1;
        }
    }
    out
}

/// Removes only whitespace; values stay as written. None if it is not JSON.
pub fn compact_json(text: &str) -> Option<String> {
    let text = text.trim();
    if !text.starts_with(['{', '[']) || serde_json::from_str::<IgnoredAny>(text).is_err() {
        return None;
    }
    let (mut quoted, mut escaped) = (false, false);
    Some(
        text.chars()
            .filter(|&c| {
                if escaped {
                    escaped = false;
                } else if quoted && c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    quoted = !quoted;
                }
                quoted || !c.is_ascii_whitespace()
            })
            .collect(),
    )
}

#[cfg(test)]
#[path = "../../tests/unit/terse.rs"]
mod tests;
