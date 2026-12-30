//! Rules are only ever read from the user's directory: a project must not be able
//! to approve its own commands.

use std::path::{Path, PathBuf};
use std::{env, fs};

use crate::tools::clip;

const INSTRUCTIONS: &str = "AGENTS.md";

/// `$XDG_CONFIG_HOME/llm`, or `~/.config/llm`.
pub fn dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".config")))?;
    Some(base.join("llm"))
}

#[derive(Debug, Default)]
pub struct Instructions {
    pub text: String,
    pub files: Vec<PathBuf>,
    pub shortened: bool,
}

/// Reads `AGENTS.md` from the user's directory, then from the top of the repository
/// down to the workspace, so that the most specific come last. `max` is in bytes,
/// per file.
pub fn instructions(root: &Path, user_dir: Option<&Path>, max: usize) -> Instructions {
    let mut dirs: Vec<&Path> = root.ancestors().collect();
    let top = dirs.iter().position(|dir| dir.join(".git").exists());
    dirs.truncate(top.unwrap_or(0) + 1);
    dirs.extend(user_dir);

    let mut found = Instructions::default();
    for dir in dirs.into_iter().rev() {
        let path = dir.join(INSTRUCTIONS);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() || found.files.contains(&path) {
            continue;
        }
        found.shortened |= text.len() > max;
        found.text.push_str(&format!(
            "\n\nInstructions from {}:\n{}",
            path.display(),
            clip(text, max)
        ));
        found.files.push(path);
    }
    found
}

#[cfg(test)]
#[path = "../tests/unit/config.rs"]
mod tests;
