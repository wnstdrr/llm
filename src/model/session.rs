//! Conversations on disk, so that they can be continued later.

use std::borrow::Cow;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, process};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::model::ollama::Message;

/// Sessions not used for this long are deleted.
const KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Without the system prompt, which is made anew each time.
#[derive(Serialize, Deserialize)]
pub struct State<'a> {
    pub root: Cow<'a, Path>,
    pub model: Cow<'a, str>,
    /// The first prompt.
    pub title: Cow<'a, str>,
    pub tokens: usize,
    /// How many `output:N` the messages can refer to.
    pub outputs: usize,
    pub messages: Cow<'a, [Message]>,
}

pub struct Saved {
    pub path: PathBuf,
    pub used: SystemTime,
    pub state: State<'static>,
}

impl Saved {
    pub fn hash(&self) -> String {
        hash(&self.path)
    }
}

/// `$XDG_STATE_HOME/llm/sessions`, or `~/.local/state/llm/sessions`.
pub fn dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".local/state")))?;
    Some(base.join("llm/sessions"))
}

/// Named after its hash, and not created before the first save. 64 bits are plenty:
/// among a million sessions, the chance of two being the same is 1 in 40 million.
pub fn new_path(dir: &Path, root: &Path) -> PathBuf {
    // The clock can stand still between two calls: macOS counts microseconds.
    static COUNT: AtomicU64 = AtomicU64::new(0);
    loop {
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let time = SystemTime::now().duration_since(UNIX_EPOCH);
        let nanos = time.unwrap_or_default().as_nanos();
        let origin = format!("{nanos} {count} {} {}", process::id(), root.display());
        let path = dir.join(format!("{:016x}.json", xxh3_64(origin.as_bytes())));
        if !path.exists() {
            return path;
        }
    }
}

pub fn hash(path: &Path) -> String {
    let name = path.file_stem().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Whether this is a hash, or the beginning of one, rather than a prompt.
pub fn is_hash(word: &str) -> bool {
    (8..=16).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_hexdigit())
}

/// By the beginning of its hash.
pub fn find(sessions: Vec<Saved>, start: &str) -> Result<Saved> {
    let start = start.to_lowercase();
    let mut found = sessions
        .into_iter()
        .filter(|saved| saved.hash().starts_with(&start));
    let first = found
        .next()
        .with_context(|| format!("no session {start}"))?;
    if found.next().is_some() {
        bail!("several sessions begin with {start}; give more of the hash");
    }
    Ok(first)
}

/// In one step, so that a crash cannot leave half a file. Only the user can read
/// it, since it can contain anything.
pub fn save(path: &Path, state: &State) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let partial = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    fs::rename(&partial, path)
}

/// Last used first. Also deletes old sessions, of all workspaces.
pub fn list(dir: &Path, root: Option<&Path>) -> Vec<Saved> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
        if !path.extension().is_some_and(|e| e == "json" || e == "tmp") {
            continue;
        }
        let Ok(used) = fs::metadata(&path).and_then(|m| m.modified()) else {
            continue;
        };
        if used.elapsed().is_ok_and(|age| age > KEPT) {
            let _ = fs::remove_file(&path);
            continue;
        }
        let state = fs::read(&path)
            .ok()
            .filter(|_| path.extension().is_some_and(|e| e == "json"))
            .and_then(|text| serde_json::from_slice::<State>(&text).ok());
        if let Some(state) = state.filter(|state| root.is_none_or(|root| state.root == root)) {
            found.push(Saved { path, used, state });
        }
    }
    found.sort_by_key(|saved| std::cmp::Reverse(saved.used));
    found
}

#[cfg(test)]
#[path = "../../tests/unit/session.rs"]
mod tests;
