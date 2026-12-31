use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{Context as _, Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;

use super::{
    Context, Subject, Tool, clip, int_arg, json, opt_str_arg, or_placeholder, relative, str_arg,
    walk,
};

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub(super) fn read_file(ctx: &Context, args: &Value) -> Result<String> {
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

pub(super) fn list_files(ctx: &Context, args: &Value) -> Result<String> {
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

pub(super) fn search_files(ctx: &Context, args: &Value) -> Result<String> {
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

pub(super) fn check_write(ctx: &Context, args: &Value) -> Result<PathBuf> {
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

pub(super) fn write_file(ctx: &Context, args: &Value) -> Result<String> {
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
pub(super) fn check_edit(ctx: &Context, args: &Value) -> Result<(PathBuf, String)> {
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

pub(super) fn edit_file(ctx: &Context, args: &Value) -> Result<String> {
    let (path, text) = check_edit(ctx, args)?;
    ctx.files.borrow_mut().write(&path, text.as_bytes())?;
    Ok(format!("edited {}", relative(ctx, &path)))
}

/// Refuses anything outside the workspace, including by way of `..` or symlinks.
/// The file itself need not exist.
pub(super) fn resolve(ctx: &Context, path: &str) -> Result<PathBuf> {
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

pub(super) fn read_text(path: &Path) -> Result<String> {
    let meta = fs::metadata(path).context("cannot open file")?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    if meta.len() > MAX_FILE_BYTES {
        bail!("file is too large ({} bytes)", meta.len());
    }
    String::from_utf8(fs::read(path)?).map_err(|_| anyhow!("not a UTF-8 text file"))
}

/// The file tools, in the order they are offered to the model.
pub(super) fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "read_file".into(),
            description:
                "Read a text file. Long files are returned in parts; use offset to continue.\
                "
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path, relative to the workspace"
                    },
                    "offset": {
                        "type": "integer",
                        "description": "First line to read, starting at 1"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of lines"
                    }
                },
                "required": ["path"]
            }),
            subject: Subject::None,
            needs_approval: false,
            check: None,
            run: Box::new(read_file),
        },
        Tool {
            name: "list_files".into(),
            description: "List files under a directory, recursively. Skips files ignored by git.\
            "
            .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory, defaults to the workspace"
                    },
                    "depth": {
                        "type": "integer",
                        "description": "Levels to descend, defaults to 3"
                    }
                }
            }),
            subject: Subject::None,
            needs_approval: false,
            check: None,
            run: Box::new(list_files),
        },
        Tool {
            name: "search".into(),
            description: "Search file contents with a regular expression. \
                Returns path:line: text for each match.\
            "
            .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regular expression"
                    },
                    "path": {
                        "type": "string",
                        "description": "File or directory, defaults to the workspace"
                    }
                },
                "required": ["pattern"]
            }),
            subject: Subject::None,
            needs_approval: false,
            check: None,
            run: Box::new(search_files),
        },
        Tool {
            name: "write_file".into(),
            description: "Create a file, or replace all of a file you have read. \
                To change part of a file, use edit_file.\
            "
            .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path, relative to the workspace"
                    },
                    "content": {
                        "type": "string",
                        "description": "The complete new contents"
                    }
                },
                "required": ["path", "content"]
            }),
            subject: Subject::Path("path"),
            needs_approval: true,
            check: Some(|ctx, args| check_write(ctx, args).map(drop)),
            run: Box::new(write_file),
        },
        Tool {
            name: "edit_file".into(),
            description: "Replace one piece of text in a file. Read the file first.\
            "
            .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path, relative to the workspace"
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Exact text to replace; must occur exactly once"
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text"
                    }
                },
                "required": ["path", "old_text", "new_text"]
            }),
            subject: Subject::Path("path"),
            needs_approval: true,
            check: Some(|ctx, args| check_edit(ctx, args).map(drop)),
            run: Box::new(edit_file),
        },
    ]
}
