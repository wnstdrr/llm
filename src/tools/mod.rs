//! To add a tool, write a `fn(&Context, &Value) -> Result<String>` and list it in
//! [`all`]. Errors go back to the model, so word them as advice.

use std::cell::RefCell;
use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::{Value, json};

use crate::io::files::Files;
use crate::model::terse::{Outputs, Terse};
use crate::net::fetch::{self, Guides};
use crate::{config, io::git, net::search};

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Per command, to read later as `output:N`.
const MAX_OUTPUT_KEPT: usize = 1024 * 1024;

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
            run: Box::new(read_file),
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
            run: Box::new(list_files),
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
            run: Box::new(search_files),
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
            check: Some(|ctx, args| check_write(ctx, args).map(drop)),
            run: Box::new(write_file),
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
            check: Some(|ctx, args| check_edit(ctx, args).map(drop)),
            run: Box::new(edit_file),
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
            run: Box::new(shell),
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
            run: Box::new(search_web),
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
            run: Box::new(fetch_page),
        },
    ]
}

/// What a rule's pattern is compared with. Paths are relative to the workspace,
/// after following symlinks.
pub fn subject(ctx: &Context, tool: &str, args: &Value) -> Option<String> {
    match tool {
        "shell" => Some(opt_str_arg(args, "command")?.trim().into()),
        "write_file" | "edit_file" => {
            let path = resolve(ctx, opt_str_arg(args, "path")?).ok()?;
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

fn read_file(ctx: &Context, args: &Value) -> Result<String> {
    let path = str_arg(args, "path")?;
    if let Some(output) = ctx.outputs.borrow().get(path) {
        return Ok(page(output?, args, ctx.max_output)?.0);
    }
    let path = resolve(ctx, path)?;
    let text = read_text(&path)?;
    let (page, complete) = page(&text, args, ctx.max_output)?;
    if complete {
        ctx.files.borrow_mut().saw(&path, text.as_bytes());
    }
    Ok(page)
}

/// The lines from `offset` and `limit` that fit in `max` bytes, and whether that
/// is the whole text.
fn page(text: &str, args: &Value, max: usize) -> Result<(String, bool)> {
    let total = text.lines().count();
    let first = int_arg(args, "offset").unwrap_or(1).max(1);
    let limit = int_arg(args, "limit").unwrap_or(usize::MAX).max(1);
    if total == 0 {
        return Ok(("[file is empty]".into(), true));
    }
    if first > total {
        bail!("offset {first} is past the end; the file has {total} lines");
    }

    let mut out = String::new();
    let mut last = first - 1;
    let mut complete = first == 1;
    for line in text.lines().skip(first - 1).take(limit) {
        if out.len() + line.len() > max {
            complete = false;
            if out.is_empty() {
                // A single huge line: show what fits.
                out.push_str(&clip(line, max));
                out.push('\n');
                last += 1;
            }
            break;
        }
        out.push_str(line);
        out.push('\n');
        last += 1;
    }
    if last < total {
        complete = false;
        out.push_str(&format!(
            "[lines {first}-{last} of {total}; continue with offset {}]",
            last + 1
        ));
    }
    Ok((out, complete))
}

fn list_files(ctx: &Context, args: &Value) -> Result<String> {
    let dir = resolve(ctx, opt_str_arg(args, "path").unwrap_or("."))?;
    if !dir.is_dir() {
        bail!("not a directory");
    }
    let depth = int_arg(args, "depth").unwrap_or(3).max(1);
    let mut out = String::new();
    for entry in walk(&dir).max_depth(Some(depth)).build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        out.push_str(&relative(ctx, entry.path()));
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            out.push('/');
        }
        out.push('\n');
        if out.len() > ctx.max_output {
            out.push_str("[more files not shown; list a subdirectory or use a smaller depth]");
            break;
        }
    }
    Ok(or_placeholder(out, "[no files]"))
}

fn search_files(ctx: &Context, args: &Value) -> Result<String> {
    let pattern = Regex::new(str_arg(args, "pattern")?)?;
    let start = resolve(ctx, opt_str_arg(args, "path").unwrap_or("."))?;
    let mut out = String::new();
    for entry in walk(&start).build().flatten() {
        if ctx.cancel.load(Ordering::SeqCst) {
            bail!("interrupted by the user");
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        // Binary, unreadable and very large files are not worth reporting.
        let Ok(text) = read_text(entry.path()) else {
            continue;
        };
        let path = relative(ctx, entry.path());
        for (i, line) in text.lines().enumerate() {
            if pattern.is_match(line) {
                out.push_str(&format!("{path}:{}: {}\n", i + 1, clip(line.trim(), 300)));
                if out.len() > ctx.max_output {
                    out.push_str("[more matches not shown; use a narrower pattern or path]");
                    return Ok(out);
                }
            }
        }
    }
    Ok(or_placeholder(out, "[no matches]"))
}

fn check_write(ctx: &Context, args: &Value) -> Result<PathBuf> {
    let path = resolve(ctx, str_arg(args, "path")?)?;
    str_arg(args, "content")?;
    if path.is_dir() {
        bail!("that is a directory");
    }
    if path.exists() {
        let current = fs::read(&path)?;
        match ctx.files.borrow().is_current(&path, &current) {
            _ if current.is_empty() => {}
            Some(true) => {}
            Some(false) => bail!("the file changed since you read it; read it again first"),
            None => bail!(
                "the file already exists and you have not read all of it; \
                 read it first, or use edit_file to change part of it"
            ),
        }
    }
    Ok(path)
}

fn write_file(ctx: &Context, args: &Value) -> Result<String> {
    let path = check_write(ctx, args)?;
    let content = str_arg(args, "content")?;
    ctx.files.borrow_mut().write(&path, content.as_bytes())?;
    Ok(format!(
        "wrote {} ({} lines)",
        relative(ctx, &path),
        content.lines().count()
    ))
}

/// Returns the resolved path and new contents.
fn check_edit(ctx: &Context, args: &Value) -> Result<(PathBuf, String)> {
    let path = resolve(ctx, str_arg(args, "path")?)?;
    let old = str_arg(args, "old_text")?;
    let new = str_arg(args, "new_text")?;
    if old.is_empty() {
        bail!("old_text is empty; use write_file to create a file");
    }
    let text = read_text(&path)?;
    match text.matches(old).count() {
        1 => Ok((path, text.replacen(old, new, 1))),
        0 => bail!("old_text not found; read the file and copy the text exactly"),
        n => bail!("old_text occurs {n} times; include surrounding lines to make it unique"),
    }
}

fn edit_file(ctx: &Context, args: &Value) -> Result<String> {
    let (path, text) = check_edit(ctx, args)?;
    ctx.files.borrow_mut().write(&path, text.as_bytes())?;
    Ok(format!("edited {}", relative(ctx, &path)))
}

fn shell(ctx: &Context, args: &Value) -> Result<String> {
    let timeout = int_arg(args, "timeout_secs").unwrap_or(120).clamp(1, 600);
    let mut command = Command::new("sh");
    command.arg("-c").arg(str_arg(args, "command")?);
    let timeout = Duration::from_secs(timeout as u64);
    let done = run_command(ctx, command, timeout, MAX_OUTPUT_KEPT)?;
    let fold = ctx.terse != Terse::Off;
    let mut text = ctx
        .outputs
        .borrow_mut()
        .shorten(done.text, ctx.max_output, fold);
    if let Some(status) = done.status {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&status);
    }
    Ok(or_placeholder(text, "[no output]"))
}

pub struct Finished {
    /// Standard output and error, interleaved.
    pub text: String,
    /// The middle of `text` was left out.
    pub omitted: bool,
    /// None if it did not exit by itself.
    pub code: Option<i32>,
    /// What went wrong, if anything.
    pub status: Option<String>,
}

/// Timeout and Ctrl-C also stop everything the command started. Keeps only about
/// `keep` bytes of the output.
pub fn run_command(
    ctx: &Context,
    mut command: Command,
    timeout: Duration,
    keep: usize,
) -> Result<Finished> {
    let (mut reader, writer) = std::io::pipe()?;
    let mut child = command
        .current_dir(&ctx.root)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        // Its own process group, so that everything it starts can be stopped.
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot run {}", command.get_program().display()))?;
    // It holds the write end of the pipe, which would never close.
    drop(command);

    let output = Arc::new(Mutex::new(Output::new(keep)));
    let sink = output.clone();
    let reader = thread::spawn(move || {
        let mut buf = [0; 8192];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            sink.lock().unwrap().push(&buf[..n]);
        }
    });

    let deadline = Instant::now() + timeout;
    let (code, status) = loop {
        if let Some(status) = child.try_wait()? {
            break match status.code() {
                Some(0) => (Some(0), None),
                Some(code) => (Some(code), Some(format!("[exit code {code}]"))),
                None => (None, Some(format!("[{status}]"))),
            };
        }
        if ctx.cancel.load(Ordering::SeqCst) {
            break (None, Some("[interrupted by the user]".into()));
        }
        if Instant::now() > deadline {
            let seconds = timeout.as_secs();
            break (None, Some(format!("[killed after {seconds}s timeout]")));
        }
        thread::sleep(Duration::from_millis(10));
    };
    // SAFETY: killpg only sends a signal; the group was created for this child.
    unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    let _ = child.wait();

    // A process that moved to another group could hold the pipe open forever.
    let give_up = Instant::now() + Duration::from_secs(1);
    while !reader.is_finished() && Instant::now() < give_up {
        thread::sleep(Duration::from_millis(5));
    }

    let mut output = output.lock().unwrap();
    Ok(Finished {
        text: output.render(),
        omitted: output.omitted > 0,
        code,
        status,
    })
}

fn search_web(ctx: &Context, args: &Value) -> Result<String> {
    let query = str_arg(args, "query")?.to_owned();
    let count = int_arg(args, "max_results").unwrap_or(5).clamp(1, 10);
    let server = ctx.searxng.clone();
    ctx.web.borrow_mut().query = query.clone();
    interruptible(ctx, move || search::search(&server, &query, count))?
}

fn fetch_page(ctx: &Context, args: &Value) -> Result<String> {
    let url = str_arg(args, "url")?.to_owned();
    let mut guides = std::mem::take(&mut ctx.web.borrow_mut().guides);
    let (guides, result) = interruptible(ctx, move || {
        let result = fetch::fetch(&url, &mut guides);
        (guides, result)
    })?;
    ctx.web.borrow_mut().guides = guides;
    let (guide, page) = result?;

    let mut out = String::new();
    if let Some(guide) = guide {
        let max = ctx.max_output / 4;
        out = format!("Guide to this site ({}):\n", guide.url);
        let mut outputs = ctx.outputs.borrow_mut();
        let path = &page.url[fetch::origin(&page.url).len()..];
        let topic = format!("{} {path}", ctx.web.borrow().query);
        match fetch::relevant(&guide.text, &topic, max) {
            Some(part) if guide.text.len() > max => {
                let name = outputs.keep(guide.text);
                out.push_str(&format!("{part}\n[shortened; read_file {name} has all]"));
            }
            _ => out.push_str(&outputs.start(guide.text, max)),
        }
        out.push_str("\n\n");
    }
    out.push_str(&format!("Page {}:\n", page.url));
    if page.text.trim().is_empty() {
        out.push_str("[no text; the page may only work in a browser]");
        return Ok(out);
    }
    let left = ctx.max_output.saturating_sub(out.len());
    out.push_str(&ctx.outputs.borrow_mut().start(page.text, left));
    Ok(out)
}

/// On its own thread, so that Ctrl-C does not have to wait for the network.
fn interruptible<T: Send + 'static>(
    ctx: &Context,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(work()));
    loop {
        if ctx.cancel.load(Ordering::SeqCst) {
            bail!("interrupted by the user");
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(output) => return Ok(output),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("internal error"),
        }
    }
}

/// Keeps the beginning and end of a stream in bounded memory.
struct Output {
    bytes: Vec<u8>,
    half: usize,
    omitted: usize,
}

impl Output {
    fn new(max: usize) -> Self {
        Self {
            bytes: Vec::new(),
            half: max / 2,
            omitted: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
        if self.bytes.len() > self.half * 4 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.bytes.len() > self.half * 2 {
            let tail = self.bytes.len() - self.half;
            self.omitted += tail - self.half;
            self.bytes.drain(self.half..tail);
        }
    }

    fn render(&mut self) -> String {
        self.trim();
        if self.omitted == 0 {
            return String::from_utf8_lossy(&self.bytes).into_owned();
        }
        let (head, tail) = self.bytes.split_at(self.half);
        format!(
            "{}\n[{} bytes omitted]\n{}",
            String::from_utf8_lossy(head),
            self.omitted,
            String::from_utf8_lossy(tail)
        )
    }
}

/// Refuses anything outside the workspace, including by way of `..` or symlinks.
/// The file itself need not exist.
fn resolve(ctx: &Context, path: &str) -> Result<PathBuf> {
    let outside = || anyhow!("{path} is outside the workspace");
    let full = ctx.root.join(path);
    let mut existing = full.as_path();
    let real = loop {
        match existing.canonicalize() {
            Ok(real) => break real,
            // A dangling symlink: writing would create its target.
            Err(_) if existing.is_symlink() => return Err(outside()),
            Err(_) => existing = existing.parent().ok_or_else(outside)?,
        }
    };
    let missing = full.strip_prefix(existing)?;
    if !real.starts_with(&ctx.root)
        || missing
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(outside());
    }
    // Joining an empty path would add a trailing slash.
    Ok(if missing.as_os_str().is_empty() {
        real
    } else {
        real.join(missing)
    })
}

fn read_text(path: &Path) -> Result<String> {
    let meta = fs::metadata(path).context("cannot open file")?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    if meta.len() > MAX_FILE_BYTES {
        bail!("file is too large ({} bytes)", meta.len());
    }
    String::from_utf8(fs::read(path)?).map_err(|_| anyhow!("not a UTF-8 text file"))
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
