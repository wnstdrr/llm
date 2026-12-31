//! Remembers which files the model has read, and what its edits replaced.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct Files {
    known: HashMap<PathBuf, u64>, // Files the model knows in full, with a content hash.
    requests: Vec<Vec<Edit>>,     // By request, oldest first.
}

struct Edit {
    path: PathBuf,
    before: Option<Vec<u8>>, // None if the file did not exist.
    after: u64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Undone {
    pub restored: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>, // Changed after the model's edit.
}

impl Files {
    /// The model has seen all of this content.
    pub fn saw(&mut self, path: &Path, content: &[u8]) {
        self.known.insert(path.into(), hash(content));
    }

    /// None if the model has not seen the file, false if it changed since.
    pub fn is_current(&self, path: &Path, content: &[u8]) -> Option<bool> {
        self.known.get(path).map(|&known| known == hash(content))
    }

    /// For when what the model read is no longer in its context.
    pub fn forget(&mut self) {
        self.known.clear();
    }

    /// Edits from now on are undone together.
    pub fn begin_request(&mut self) {
        self.requests.retain(|edits| !edits.is_empty());
        self.requests.push(Vec::new());
    }

    pub fn write(&mut self, path: &Path, content: &[u8]) -> io::Result<()> {
        let before = match fs::read(path) {
            Ok(before) => Some(before),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        // It knows the result if it knew what was there before.
        let known = before
            .as_ref()
            .is_none_or(|b| b.is_empty() || self.is_current(path, b) == Some(true));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        if known {
            self.saw(path, content);
        }
        if self.requests.is_empty() {
            self.requests.push(Vec::new());
        }
        self.requests.last_mut().unwrap().push(Edit {
            path: path.into(),
            before,
            after: hash(content),
        });
        Ok(())
    }

    /// Call after a hook ran for an edit. What it changed becomes part of the edit,
    /// and the model no longer knows the file.
    pub fn after_hook(&mut self, path: &Path) -> bool {
        let edits = self.requests.last_mut();
        let edit = edits.and_then(|edits| edits.iter_mut().rfind(|e| e.path == path));
        let (Some(edit), Ok(now)) = (edit, fs::read(path)) else {
            return false;
        };
        let now = hash(&now);
        let changed = now != edit.after;
        if changed {
            edit.after = now;
            self.known.remove(path);
        }
        changed
    }

    /// Reverts the last request that made any edits.
    pub fn undo(&mut self) -> io::Result<Option<Undone>> {
        self.requests.retain(|edits| !edits.is_empty());
        let Some(edits) = self.requests.last_mut() else {
            return Ok(None);
        };
        // Several edits to one file are undone in steps, but reported once.
        let mut touched = Vec::new();
        let mut skipped = HashSet::new();
        while let Some(edit) = edits.last() {
            let unchanged = fs::read(&edit.path).is_ok_and(|now| hash(&now) == edit.after);
            if unchanged && !skipped.contains(&edit.path) {
                // On failure the edit stays, so that undo can be tried again.
                match &edit.before {
                    Some(before) => fs::write(&edit.path, before)?,
                    None => fs::remove_file(&edit.path)?,
                }
            } else {
                skipped.insert(edit.path.clone());
            }
            if !touched.contains(&edit.path) {
                touched.push(edit.path.clone());
            }
            edits.pop();
        }
        let mut undone = Undone::default();
        for path in touched {
            if skipped.contains(&path) {
                undone.skipped.push(path);
            } else if path.exists() {
                undone.restored.push(path);
            } else {
                undone.removed.push(path);
            }
        }
        Ok(Some(undone))
    }
}

fn hash(content: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
#[path = "../../tests/unit/files.rs"]
mod tests;
