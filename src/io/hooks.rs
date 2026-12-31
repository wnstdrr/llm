//! Commands of the user that run after an edit, or before the model may finish.
//! Like rules, they are only ever read from the user's directory.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use std::{env, fs, io};

use anyhow::{Context as _, Result, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::Deserialize;

use crate::model::terse::Terse;
use crate::tools::{Context, run_command, walk};

const TIMEOUT: Duration = Duration::from_secs(600);
const MAX_OUTPUT_KEPT: usize = 1024 * 1024;

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Event {
    Edit,
    Finish,
}

/// An entry in `hooks.json`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    on: Event,
    /// As in `.gitignore`. All files if missing.
    files: Option<Vec<String>>,
    /// Only in this directory and below.
    dir: Option<String>,
    run: String,
}

#[derive(Default)]
pub struct Hooks {
    edit: Vec<(Option<Gitignore>, String)>,
    pub finish: Vec<String>,
}

pub fn load(config_dir: &Path, root: &Path) -> Result<Hooks> {
    let path = config_dir.join("hooks.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Hooks::default()),
        Err(e) => bail!("cannot read {}: {e}", path.display()),
    };
    parse(&text, root).with_context(|| path.display().to_string())
}

fn parse(text: &str, root: &Path) -> Result<Hooks> {
    let mut hooks = Hooks::default();
    for entry in serde_json::from_str::<Vec<Entry>>(text)? {
        if let Some(dir) = &entry.dir {
            let dir = match (dir.strip_prefix('~'), env::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest.trim_start_matches('/')),
                _ => PathBuf::from(dir),
            };
            if !dir.is_absolute() {
                bail!("`dir` must start with / or ~: {}", dir.display());
            }
            if !root.starts_with(dir.canonicalize().unwrap_or(dir)) {
                continue;
            }
        }
        match (entry.on, entry.files) {
            (Event::Finish, None) => hooks.finish.push(entry.run),
            (Event::Finish, Some(_)) => bail!("`files` is only for hooks on `edit`"),
            (Event::Edit, None) => hooks.edit.push((None, entry.run)),
            (Event::Edit, Some(files)) => {
                let mut patterns = GitignoreBuilder::new(root);
                for file in files {
                    patterns.add_line(None, &file)?;
                }
                hooks.edit.push((Some(patterns.build()?), entry.run));
            }
        }
    }
    Ok(hooks)
}

impl Hooks {
    /// `file` is relative to the workspace.
    pub fn after_edit(&self, file: &str) -> Vec<String> {
        self.edit
            .iter()
            .filter(|(patterns, _)| {
                patterns
                    .as_ref()
                    .is_none_or(|p| p.matched_path_or_any_parents(file, false).is_ignore())
            })
            .map(|(_, command)| command.clone())
            .collect()
    }
}

/// Returns what went wrong. The file is passed as `$LLM_FILE`, since its name
/// could contain anything.
pub fn run(ctx: &Context, hook: &str, file: Option<&str>) -> Option<String> {
    let mut command = Command::new("sh");
    command.arg("-c").arg(hook);
    if let Some(file) = file {
        command.env("LLM_FILE", file);
    }
    let done = match run_command(ctx, command, TIMEOUT, MAX_OUTPUT_KEPT) {
        Ok(done) => done,
        Err(e) => return Some(format!("{e:#}")),
    };
    let status = done.status?;
    let fold = ctx.terse != Terse::Off;
    let mut outputs = ctx.outputs.borrow_mut();
    let text = outputs.shorten(done.text, ctx.max_output, fold);
    Some(format!("{}\n{status}", text.trim_end()))
}

/// Also notices what shell commands did, but not files that Git ignores.
pub fn changed_since(root: &Path, time: SystemTime) -> bool {
    walk(root).build().flatten().any(|entry| {
        entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|modified| modified >= time)
    })
}

#[cfg(test)]
#[path = "../../tests/unit/hooks.rs"]
mod tests;
