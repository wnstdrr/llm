//! Read-only access to Git. It is safe without asking because the model only fills
//! in named fields: many raw options write files or run programs.

use std::process::Command;
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::tools::{Context, Finished, Subject, Tool, int_arg, opt_str_arg, run_command, str_arg};

const ACTIONS: [&str; 14] = [
    "status",
    "diff",
    "log",
    "graph",
    "show",
    "reflog",
    "tree",
    "blame",
    "branches",
    "tags",
    "stashes",
    "worktrees",
    "range_diff",
    "merge_preview",
];

/// For everything that can print a patch. External diff and textconv would run
/// programs.
const PATCH: [&str; 5] = [
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--diff-algorithm=histogram",
    "--submodule=log",
];

pub fn tool() -> Tool {
    Tool {
        name: "git".into(),
        description: "Inspect the Git repository, read-only.\n\
            diff: uncommitted changes, or rev: a commit or a..b\n\
            log: commits; path follows renames\n\
            show: commit, tag or stash with diff; rev HEAD~2:src/a.txt prints that file\n\
            reflog: earlier positions of HEAD or a branch, finds lost commits\n\
            tree: files in rev\n\
            range_diff: rev old...new, two versions of a branch\n\
            merge_preview: conflicts if rev were merged into HEAD"
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ACTIONS },
                "rev": { "type": "string", "description": "Commit, branch, tag or range" },
                "path": { "type": "string" },
                "stat": { "type": "boolean", "description": "List changed files, no diff" },
                "staged": { "type": "boolean" },
                "lines": { "type": "string", "description": "log, blame: range 10,20 or function name; needs path" },
                "limit": { "type": "integer", "description": "Defaults to 20" },
                "text": { "type": "string", "description": "log: added or removed this text" },
                "message": { "type": "string", "description": "log: message matches" },
                "author": { "type": "string" },
                "since": { "type": "string", "description": "Date or '2 weeks ago'" }
            },
            "required": ["action"]
        }),
        subject: Subject::None,
        needs_approval: false,
        check: None,
        run: Box::new(run),
    }
}

fn run(ctx: &Context, args: &Value) -> Result<String> {
    // Small models often fill unused fields with empty strings.
    let field = |name| opt_str_arg(args, name).filter(|s| !s.trim().is_empty());
    let flag = |name: &str| args[name].as_bool().unwrap_or(args[name] == "true");
    let action = str_arg(args, "action")?;
    let rev = field("rev");
    let path = field("path");
    let limit = int_arg(args, "limit").unwrap_or(20).clamp(1, 1000);
    if rev.is_some_and(|r| r.starts_with('-')) {
        bail!("rev must name a commit or range, not an option");
    }
    let head = rev.unwrap_or("HEAD");
    let patch = if flag("stat") {
        vec!["--stat"]
    } else {
        vec!["--stat", "--patch"]
    };

    // Outside a repository, `git diff` would compare arbitrary files instead.
    let repo = git(ctx, &["rev-parse", "--git-dir"])?;
    if repo.code != Some(0) {
        bail!("{}", repo.text.trim());
    }

    // Joined to their option, values cannot become options.
    let mut cmd = Args::new();
    let mut note = None;
    match action {
        "status" => {
            cmd.add(["status", "--show-stash"]);
        }
        "diff" => {
            cmd.add(["diff"]).add(PATCH).add(patch);
            if flag("staged") {
                cmd.add(["--cached"]).add(rev);
            } else if let Some(rev) = rev {
                cmd.add([rev]);
            } else {
                cmd.add([base(ctx)?]);
                note = untracked(ctx, path)?;
            }
        }
        "log" => {
            cmd.add(["log", "--no-color", "--date=short"]);
            cmd.add(["--format=%h %ad %an: %s%d"]);
            cmd.add([format!("--max-count={limit}")]);
            for (name, option) in [
                ("text", "-S"),
                ("message", "--grep="),
                ("author", "--author="),
                ("since", "--since="),
            ] {
                cmd.add(field(name).map(|value| format!("{option}{value}")));
            }
            if field("message").is_some() || field("author").is_some() {
                cmd.add(["--regexp-ignore-case"]);
            }
            if let Some(lines) = field("lines") {
                let Some(path) = path else {
                    bail!("lines needs path");
                };
                cmd.add([format!("-L{}:{path}", line_range(lines)?)]);
                cmd.add(PATCH).add([head]);
                // -L names the file itself and allows no path as well.
                return finish(ctx, action, &cmd.0, None);
            }
            if flag("stat") {
                cmd.add(PATCH).add(["--stat"]);
            }
            if path.is_some_and(|p| !ctx.root.join(p).is_dir()) {
                cmd.add(["--follow"]);
            }
            cmd.add([head]);
        }
        "graph" => {
            cmd.add(["log", "--graph", "--no-color", "--date=short"]);
            cmd.add(["--format=%h %ad %an: %s%d"]);
            cmd.add([format!("--max-count={limit}")]);
            match rev {
                Some(rev) => cmd.add([rev]),
                None => cmd.add(["--branches", "--remotes", "--tags", "HEAD"]),
            };
        }
        "show" if head.starts_with("stash") => {
            // A stash is a merge commit, which hides what it contains.
            cmd.add(["stash", "show", "--include-untracked"]);
            cmd.add(PATCH).add(patch).add([head]);
            return finish(ctx, action, &cmd.0, None);
        }
        "show" => {
            cmd.add(["show", "--format=fuller", "--date=iso"]);
            // Show how conflicts were resolved.
            cmd.add(["--diff-merges=remerge"]);
            cmd.add(PATCH).add(patch).add([head]);
        }
        "reflog" => {
            cmd.add(["log", "--walk-reflogs", "--no-color", "--date=iso"]);
            cmd.add(["--format=%h %gd %gs"]);
            cmd.add([format!("--max-count={limit}")]).add([head]);
        }
        "tree" => {
            // Relative to the workspace. ls-tree takes no `--`.
            cmd.add(["ls-tree", "-r", "--name-only", head]);
            if path.is_some_and(|p| p.starts_with('-')) {
                bail!("write the path as ./{}", path.unwrap_or_default());
            }
            cmd.add(path.filter(|p| *p != "."));
            return finish(ctx, action, &cmd.0, None);
        }
        "blame" => {
            if path.is_none() {
                bail!("blame needs path");
            }
            cmd.add(["blame", "--no-textconv", "--date=short"]);
            if ctx.root.join(".git-blame-ignore-revs").is_file() {
                cmd.add(["--ignore-revs-file=.git-blame-ignore-revs"]);
            }
            if let Some(lines) = field("lines") {
                cmd.add([format!("-L{}", line_range(lines)?)]);
            }
            // Without a rev, include uncommitted changes.
            cmd.add(rev);
        }
        "branches" => {
            cmd.add(["for-each-ref", "--sort=-committerdate"]);
            cmd.add([format!("--count={limit}")]);
            cmd.add(["--format=%(HEAD) %(refname:short) %(objectname:short) \
                %(committerdate:short) %(contents:subject)\
                %(if)%(upstream)%(then) [%(upstream:short)%(if)%(upstream:track)%(then) \
                %(upstream:track,nobracket)%(end)]%(end)"]);
            cmd.add(["refs/heads", "refs/remotes"]);
            return finish(ctx, action, &cmd.0, None);
        }
        "tags" => {
            cmd.add(["for-each-ref", "--sort=-creatordate"]);
            cmd.add([format!("--count={limit}")]);
            cmd.add(["--format=%(refname:short) %(objectname:short) \
                %(creatordate:short) %(contents:subject)"]);
            cmd.add(["refs/tags"]);
            return finish(ctx, action, &cmd.0, None);
        }
        "stashes" => {
            cmd.add(["stash", "list", "--no-color"]);
            cmd.add([format!("--max-count={limit}")]);
            return finish(ctx, action, &cmd.0, None);
        }
        "worktrees" => {
            cmd.add(["worktree", "list", "--verbose"]);
            return finish(ctx, action, &cmd.0, None);
        }
        "range_diff" => {
            if !rev.is_some_and(|r| r.contains("...")) {
                bail!("range_diff needs rev as old...new");
            }
            cmd.add(["range-diff", "--no-color", "--no-ext-diff", "--no-textconv"]);
            cmd.add([head]);
            return finish(ctx, action, &cmd.0, None);
        }
        "merge_preview" => {
            let Some(rev) = rev else {
                bail!("merge_preview needs rev, the branch to merge into HEAD");
            };
            // merge-tree reports a bad name with the same status as a conflict.
            let commit = format!("{rev}^{{commit}}");
            if git(ctx, &["rev-parse", "--verify", "--quiet", &commit])?.code != Some(0) {
                bail!("{rev} is not a commit or branch");
            }
            // Leaves the working tree, index and refs alone. Git cleans up the
            // unreferenced objects by itself.
            cmd.add(["merge-tree", "--write-tree", "--name-only", "HEAD", rev]);
            return finish(ctx, action, &cmd.0, None);
        }
        _ => bail!(
            "unknown action `{action}`; use one of {}",
            ACTIONS.join(", ")
        ),
    };
    cmd.add(["--"]).add(path);
    finish(ctx, action, &cmd.0, note)
}

struct Args(Vec<String>);

impl Args {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn add<T: Into<String>>(&mut self, args: impl IntoIterator<Item = T>) -> &mut Self {
        self.0.extend(args.into_iter().map(Into::into));
        self
    }
}

fn finish(ctx: &Context, action: &str, args: &[String], note: Option<String>) -> Result<String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = git(ctx, &args)?;
    let mut text = done.text;
    match (action, done.code) {
        // The first line is the ID of the merged tree.
        ("merge_preview", Some(0)) => return Ok("[merges cleanly]".into()),
        ("merge_preview", Some(1)) => {
            let details = text.split_once('\n').map_or("", |(_, rest)| rest);
            return Ok(format!("[conflicts in these files]\n{details}"));
        }
        (_, Some(0)) => {}
        _ => {
            let mut status = done.status.unwrap_or_default();
            if status.contains("timeout") {
                status.push_str(" try a path, since, or a smaller range of commits");
            }
            bail!("{}", format!("{}\n{status}", text.trim()).trim());
        }
    }
    if done.omitted {
        text.push_str("\n[output was shortened; narrow it with path, stat, lines or limit]");
    }
    if let Some(note) = note {
        text.push_str(&note);
    }
    Ok(if text.is_empty() {
        "[nothing to show]".into()
    } else {
        text
    })
}

fn git(ctx: &Context, args: &[&str]) -> Result<Finished> {
    let mut command = Command::new("git");
    command
        .args(["--no-pager", "-c", "color.ui=false"])
        // Non-ASCII file names as they are.
        .args(["-c", "core.quotePath=false"])
        // These would run other programs.
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "log.showSignature=false",
        ])
        .args(["-c", "advice.statusHints=false"])
        .args(args)
        // Do not write the index, or wait for a password when a partial clone has
        // to fetch objects.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    run_command(ctx, command, Duration::from_secs(60), ctx.max_output)
}

/// HEAD, or before the first commit the empty tree.
fn base(ctx: &Context) -> Result<String> {
    if git(ctx, &["rev-parse", "--verify", "--quiet", "HEAD"])?.code == Some(0) {
        return Ok("HEAD".into());
    }
    // The ID depends on the repository's hash algorithm.
    let tree = git(ctx, &["hash-object", "-t", "tree", "/dev/null"])?;
    Ok(tree.text.trim().into())
}

/// `git diff` silently leaves these out.
fn untracked(ctx: &Context, path: Option<&str>) -> Result<Option<String>> {
    let mut args = vec!["ls-files", "--others", "--exclude-standard", "--"];
    args.extend(path);
    let files = git(ctx, &args)?;
    if files.code != Some(0) || files.text.is_empty() {
        return Ok(None);
    }
    let mut lines = files.text.lines();
    let mut names: Vec<&str> = lines.by_ref().take(20).collect();
    if lines.next().is_some() {
        names.push("...");
    }
    Ok(Some(format!(
        "\n[new files not in this diff, use read_file: {}]",
        names.join(", ")
    )))
}

/// `10,20`, `10-20` or `10` as a range for -L; anything else is a function name.
fn line_range(lines: &str) -> Result<String> {
    let lines = lines.trim();
    if lines.starts_with(|c: char| c.is_ascii_digit()) {
        let (from, to) = lines.split_once([',', '-', ':']).unwrap_or((lines, lines));
        let (from, to): (u32, u32) = match (from.trim().parse(), to.trim().parse()) {
            (Ok(from), Ok(to)) => (from, to),
            _ => bail!("lines must be a range such as 10,20, or a function name"),
        };
        return Ok(format!("{from},{to}"));
    }
    if lines.contains(':') {
        bail!("lines must be a range such as 10,20, or a function name");
    }
    Ok(format!(":{lines}"))
}

#[cfg(test)]
#[path = "../../tests/unit/git.rs"]
mod tests;
