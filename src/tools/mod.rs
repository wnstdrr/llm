//! To add a tool, write a `fn(&Context, &Value) -> Result<String>` and describe it
//! in the `tools()` function of the module it belongs to: [`fs`] for files,
//! [`shell`] for commands, [`web`] for the internet. Errors go back to the model,
//! so word them as advice.

mod fs;
mod shell;
mod web;

pub use shell::{Finished, run_command};

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context as _, Result};
use ignore::WalkBuilder;
use serde_json::{Value, json};

use crate::io::files::Files;
use crate::model::terse::{Outputs, Terse};
use crate::net::fetch::{self, Guides};
use crate::{config, io::git};

pub struct Context {
    /// Canonical. File tools cannot leave it.
    pub root: PathBuf,
    /// Rough limit for one tool result, in bytes.
    pub max_output: usize,
    pub cancel: Arc<AtomicBool>,
    pub searxng: String,
    pub files: RefCell<Files>,
    pub outputs: RefCell<Outputs>,
    pub web: RefCell<Web>,
    pub terse: Terse,
}

#[cfg(test)]
impl Context {
    /// A context in a temporary workspace, with small limits and nothing turned on.
    pub fn for_test(root: &Path) -> Self {
        Self {
            root: root.canonicalize().unwrap(),
            max_output: 1000,
            cancel: Arc::default(),
            searxng: String::new(),
            files: Default::default(),
            outputs: Default::default(),
            web: Default::default(),
            terse: Terse::Off,
        }
    }
}

#[derive(Default)]
pub struct Web {
    guides: Guides,
    /// The last search, which tells what the model wants from a page.
    query: String,
}

type Run = Box<dyn Fn(&Context, &Value) -> Result<String>>;

/// What a rule's pattern is compared with. Paths are relative to the workspace,
/// after following symlinks.
#[derive(Clone, Copy)]
pub enum Subject {
    /// A command line: the tool runs it.
    Command(&'static str),
    /// A file path the tool changes.
    Path(&'static str),
    /// An address.
    Url(&'static str),
    /// Nothing a rule can name.
    None,
}

pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON Schema.
    pub parameters: Value,
    /// What the user is asked about before this runs.
    pub subject: Subject,
    pub needs_approval: bool,
    /// Finds mistakes before the user is asked.
    pub check: Option<fn(&Context, &Value) -> Result<()>>,
    pub run: Run,
}

impl Tool {
    pub fn schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            }
        })
    }
}

pub fn all() -> Vec<Tool> {
    fs::tools()
        .into_iter()
        .chain(std::iter::once(git::tool()))
        .chain(shell::tools())
        .chain(web::tools())
        .collect()
}

/// What a rule's pattern is compared with.
pub fn subject(ctx: &Context, tool: &Tool, args: &Value) -> Option<String> {
    match tool.subject {
        Subject::Command(arg) => Some(opt_str_arg(args, arg)?.trim().into()),
        Subject::Path(arg) => Some(relative(
            ctx,
            &fs::resolve(ctx, opt_str_arg(args, arg)?).ok()?,
        )),
        Subject::Url(arg) => fetch::normalize(opt_str_arg(args, arg)?).ok(),
        Subject::None => None,
    }
}

/// Files that can lead to commands being run or approved: Git's hooks and
/// configuration, and those of this program. No rule can allow these.
pub fn is_protected(ctx: &Context, tool: &Tool, subject: Option<&str>) -> bool {
    // Only tools that write a path can reach these.
    let Some(path) = subject
        .filter(|_| matches!(tool.subject, Subject::Path(_)))
        .map(Path::new)
    else {
        return false;
    };
    let config = config::dir().map(|dir| dir.canonicalize().unwrap_or(dir));
    // Ignoring case, as macOS does by default.
    path.components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
        || config.is_some_and(|dir| ctx.root.join(path).starts_with(dir))
}

pub fn walk(path: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(path);
    builder
        .hidden(false)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|e| e.file_name() != ".git");
    builder
}

pub fn relative(ctx: &Context, path: &Path) -> String {
    path.strip_prefix(&ctx.root)
        .unwrap_or(path)
        .display()
        .to_string()
}

pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    format!("{}…", &s[..s.floor_char_boundary(max)])
}

fn or_placeholder(s: String, placeholder: &str) -> String {
    if s.is_empty() { placeholder.into() } else { s }
}

pub fn opt_str_arg<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args[name].as_str()
}

pub fn str_arg<'a>(args: &'a Value, name: &str) -> Result<&'a str> {
    opt_str_arg(args, name).with_context(|| format!("missing string argument `{name}`"))
}

/// Small models often send numbers as strings.
pub fn int_arg(args: &Value, name: &str) -> Option<usize> {
    let value = &args[name];
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .map(|n| n as usize)
}

#[cfg(test)]
#[path = "../../tests/unit/tools.rs"]
mod tests;
