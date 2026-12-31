//! To add a tool, write a `fn(&Context, &Value) -> Result<String>` and list it in
//! [`all`]. Errors go back to the model, so word them as advice.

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

pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON Schema.
    pub parameters: Value,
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
    vec![
        Tool {
            name: "read_file".into(),
            description: "Read a text file. Long files are returned in parts; use offset to continue.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, relative to the workspace" },
                    "offset": { "type": "integer", "description": "First line to read, starting at 1" },
                    "limit": { "type": "integer", "description": "Maximum number of lines" }
                },
                "required": ["path"]
            }),
            needs_approval: false,
            check: None,
            run: Box::new(fs::read_file),
        },
        Tool {
            name: "list_files".into(),
            description: "List files under a directory, recursively. Skips files ignored by git.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory, defaults to the workspace" },
                    "depth": { "type": "integer", "description": "Levels to descend, defaults to 3" }
                }
            }),
            needs_approval: false,
            check: None,
            run: Box::new(fs::list_files),
        },
        Tool {
            name: "search".into(),
            description: "Search file contents with a regular expression. Returns path:line: text for each match.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression" },
                    "path": { "type": "string", "description": "File or directory, defaults to the workspace" }
                },
                "required": ["pattern"]
            }),
            needs_approval: false,
            check: None,
            run: Box::new(fs::search_files),
        },
        git::tool(),
        Tool {
            name: "write_file".into(),
            description: "Create a file, or replace all of a file you have read. To change part of a file, use edit_file.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, relative to the workspace" },
                    "content": { "type": "string", "description": "The complete new contents" }
                },
                "required": ["path", "content"]
            }),
            needs_approval: true,
            check: Some(|ctx, args| fs::check_write(ctx, args).map(drop)),
            run: Box::new(fs::write_file),
        },
        Tool {
            name: "edit_file".into(),
            description: "Replace one piece of text in a file. Read the file first.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, relative to the workspace" },
                    "old_text": { "type": "string", "description": "Exact text to replace; must occur exactly once" },
                    "new_text": { "type": "string", "description": "Replacement text" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
            needs_approval: true,
            check: Some(|ctx, args| fs::check_edit(ctx, args).map(drop)),
            run: Box::new(fs::edit_file),
        },
        Tool {
            name: "shell".into(),
            description: "Run a shell command in the workspace and return its output. \
                          Background processes are stopped when the command returns.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Command for sh -c" },
                    "timeout_secs": { "type": "integer", "description": "Defaults to 120, at most 600" }
                },
                "required": ["command"]
            }),
            needs_approval: true,
            check: None,
            run: Box::new(shell::shell),
        },
        Tool {
            name: "web_search".into(),
            description: "Search the web for current or unfamiliar information. \
                          Returns the title, URL and a short extract of each result; \
                          web_fetch reads a whole page.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "What to search for" },
                    "max_results": { "type": "integer", "description": "1 to 10, defaults to 5" }
                },
                "required": ["query"]
            }),
            // The query leaves this machine and could contain file contents.
            needs_approval: true,
            check: None,
            run: Box::new(web::search_web),
        },
        Tool {
            name: "web_fetch".into(),
            description: "Read a web page as text. The site's guide for language models (llms.txt), \
                          if any, comes first; prefer the pages it links to.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Full URL" }
                },
                "required": ["url"]
            }),
            // An address can carry data out as well.
            needs_approval: true,
            check: Some(|_, args| fetch::normalize(str_arg(args, "url")?).map(drop)),
            run: Box::new(web::fetch_page),
        },
    ]
}

/// What a rule's pattern is compared with. Paths are relative to the workspace,
/// after following symlinks.
pub fn subject(ctx: &Context, tool: &str, args: &Value) -> Option<String> {
    match tool {
        "shell" => Some(opt_str_arg(args, "command")?.trim().into()),
        "write_file" | "edit_file" => {
            let path = fs::resolve(ctx, opt_str_arg(args, "path")?).ok()?;
            Some(relative(ctx, &path))
        }
        "web_fetch" => fetch::normalize(opt_str_arg(args, "url")?).ok(),
        _ => None,
    }
}

/// Files that can lead to commands being run or approved: Git's hooks and
/// configuration, and those of this program. No rule can allow these.
pub fn is_protected(ctx: &Context, tool: &str, subject: Option<&str>) -> bool {
    let is_edit = matches!(tool, "write_file" | "edit_file");
    let Some(path) = subject.filter(|_| is_edit).map(Path::new) else {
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
