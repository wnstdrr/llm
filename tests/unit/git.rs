use super::*;
use crate::model::terse::Terse;
use std::fs;
use std::sync::Arc;
use tempfile::TempDir;

struct Repo {
    dir: TempDir,
    ctx: Context,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Context {
            root: dir.path().canonicalize().unwrap(),
            max_output: 4000,
            cancel: Arc::default(),
            searxng: String::new(),
            files: Default::default(),
            outputs: Default::default(),
            web: Default::default(),
            terse: Terse::Off,
        };
        let repo = Self { dir, ctx };
        repo.sh("git init -q -b main . && git config user.name Ann \
                 && git config user.email a@example.com && git config commit.gpgsign false");
        repo
    }

    fn sh(&self, script: &str) {
        let output = Command::new("sh")
            .args(["-ec", script])
            .current_dir(&self.ctx.root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{script}: {output:?}");
    }

    fn git(&self, args: Value) -> String {
        run(&self.ctx, &args).unwrap_or_else(|e| panic!("{args}: {e}"))
    }

    fn error(&self, args: Value) -> String {
        run(&self.ctx, &args).unwrap_err().to_string()
    }
}

#[track_caller]
fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
}

/// main and side both change line 2 of `f`, which was renamed from `old`.
fn diverged() -> Repo {
    let repo = Repo::new();
    repo.sh(
        "printf 'fn a() {\\n  1\\n}\\n' > old; git add .; git commit -qm first
             git mv old f; git commit -qm rename; git tag -a v1 -m release
             git switch -qc side; sed -i.bak 's/1/side/' f; rm f.bak; git commit -qam side-change
             git switch -q main; sed -i.bak 's/1/main/' f; rm f.bak; git commit -qam main-change",
    );
    repo
}

#[test]
fn uncommitted_changes() {
    let repo = Repo::new();
    // Before the first commit there is no HEAD to compare with.
    repo.sh("echo one > a; git add a; echo two >> a; echo new > b");
    let diff = repo.git(json!({"action": "diff"}));
    has(&diff, &["+one", "+two", "new files", ": b]"]);
    has(&repo.git(json!({"action": "status"})), &["main", "a", "b"]);

    repo.sh("git commit -qm first; echo three >> a; git add a; echo four >> a");
    let staged = repo.git(json!({"action": "diff", "staged": true, "rev": ""}));
    has(&staged, &["+three"]);
    assert!(!staged.contains("four"));
    let stat = repo.git(json!({"action": "diff", "stat": "true"}));
    has(&stat, &["a | 3 ++"]);
    assert!(!stat.contains("+four"));
    repo.sh("git add .; git commit -qm rest");
    assert_eq!(repo.git(json!({"action": "diff"})), "[nothing to show]");
}

#[test]
fn history() {
    let repo = diverged();
    let log = repo.git(json!({"action": "log", "path": "f"}));
    has(
        &log,
        &["Ann: main-change (HEAD -> main)", "rename", "first"],
    );
    assert!(!log.contains("side-change"));
    assert_eq!(
        repo.git(json!({"action": "log", "limit": "1"}))
            .lines()
            .count(),
        1
    );
    for (filter, expected) in [
        (json!({"text": "side", "rev": "side"}), "side-change"),
        (json!({"message": "RENAME"}), "rename"),
        (
            json!({"author": "ann", "since": "1 day ago", "limit": 1}),
            "main-change",
        ),
        (json!({"rev": "main..side"}), "side-change"),
    ] {
        let mut args = filter;
        args["action"] = "log".into();
        let log = repo.git(args.clone());
        has(&log, &[expected]);
        assert_eq!(log.lines().count(), 1, "{args}: {log}");
    }
    let lines = repo.git(json!({"action": "log", "path": "f", "lines": "2-2"}));
    has(&lines, &["main-change", "-  1", "+  main", "first"]);
    let graph = repo.git(json!({"action": "graph"}));
    has(&graph, &["side-change", "main-change", "|/", "tag: v1"]);

    has(
        &repo.git(json!({"action": "blame", "path": "f", "lines": "2,2"})),
        &["Ann", "2)   main"],
    );
    has(
        &repo.git(json!({"action": "reflog"})),
        &["commit: main-change", "moving from side to main"],
    );
    has(
        &repo.git(json!({"action": "reflog", "rev": "side"})),
        &["commit: side-change"],
    );
}

#[test]
fn objects_and_refs() {
    let repo = diverged();
    has(
        &repo.git(json!({"action": "show"})),
        &["main-change", "+  main", "f | 2"],
    );
    has(
        &repo.git(json!({"action": "show", "rev": "v1"})),
        &["release", "old => f"],
    );
    assert_eq!(
        repo.git(json!({"action": "show", "rev": "HEAD~2:old"})),
        "fn a() {\n  1\n}\n"
    );
    assert_eq!(repo.git(json!({"action": "tree", "rev": "v1~1"})), "old\n");
    assert_eq!(repo.git(json!({"action": "tree", "path": "."})), "f\n");
    has(
        &repo.git(json!({"action": "branches"})),
        &["* main", "  side", "side-change"],
    );
    has(&repo.git(json!({"action": "tags"})), &["v1", "release"]);
    has(&repo.git(json!({"action": "worktrees"})), &["[main]"]);

    repo.sh("echo stashed > f; echo new > g; git stash -qu");
    has(&repo.git(json!({"action": "stashes"})), &["stash@{0}"]);
    let stash = repo.git(json!({"action": "show", "rev": "stash@{0}"}));
    has(&stash, &["+stashed", "+new"]);
}

#[test]
fn merges() {
    let repo = diverged();
    let preview = json!({"action": "merge_preview", "rev": "side"});
    has(
        &repo.git(preview.clone()),
        &["[conflicts", "f\n", "CONFLICT (content)"],
    );
    assert_eq!(
        repo.git(json!({"action": "status"})),
        "On branch main\nnothing to commit, working tree clean\n"
    );
    has(
        &repo.git(json!({"action": "range_diff", "rev": "side...main"})),
        &["side-change", "main-change"],
    );
    repo.sh(
        "git merge -q side || true; printf 'fn a() {\\n  both\\n}\\n' > f; git commit -qam merged",
    );
    // Only a remerge diff shows both the conflict and its resolution.
    has(
        &repo.git(json!({"action": "show"})),
        &["-<<<<<<<", "+  both"],
    );
    assert_eq!(repo.git(preview), "[merges cleanly]");
}

#[test]
fn cannot_write_or_run_programs() {
    let repo = diverged();
    repo.sh("echo x > f
             for key in diff.external diff.p.textconv diff.p.command core.fsmonitor core.pager; do
               git config $key 'touch pwned; cat'
             done
             echo '* diff=p' > .gitattributes");
    for action in ACTIONS {
        for (rev, path) in [
            ("--output=pwned", ""),
            ("HEAD", "--output=pwned"),
            ("HEAD", "f"),
        ] {
            for extra in ["", "--output=pwned"] {
                let args = json!({"action": action, "rev": rev, "path": path, "lines": extra,
                    "text": extra, "message": extra, "author": extra, "since": extra});
                let _ = run(&repo.ctx, &args);
                assert!(!repo.dir.path().join("pwned").exists(), "{args}");
            }
        }
        let _ = run(&repo.ctx, &json!({"action": action}));
        assert!(!repo.dir.path().join("pwned").exists(), "{action}");
    }
}

#[test]
fn explains_mistakes() {
    let repo = diverged();
    has(
        &repo.error(json!({"action": "commit"})),
        &["unknown action", "status, diff"],
    );
    has(
        &repo.error(json!({"action": "show", "rev": "nope"})),
        &["nope"],
    );
    has(&repo.error(json!({"action": "blame"})), &["needs path"]);
    has(
        &repo.error(json!({"action": "log", "lines": "1,2"})),
        &["needs path"],
    );
    has(
        &repo.error(json!({"action": "range_diff", "rev": "a..b"})),
        &["old...new"],
    );
    has(
        &repo.error(json!({"action": "merge_preview", "rev": "nope"})),
        &["nope"],
    );

    fs::write(repo.dir.path().join("f"), "long line\n".repeat(5000)).unwrap();
    let diff = repo.git(json!({"action": "diff"}));
    assert!(diff.len() < 5000);
    has(&diff, &["f | 5003 +", "output was shortened"]);

    fs::remove_dir_all(repo.dir.path().join(".git")).unwrap();
    has(
        &repo.error(json!({"action": "diff"})),
        &["not a git repository"],
    );
}

#[test]
fn newer_repository_formats() {
    for format in ["--object-format=sha256", "--ref-format=reftable"] {
        let repo = Repo::new();
        // Skip formats this Git does not know.
        let script = format!("rm -rf .git; git init -q -b main {format} . || touch unsupported");
        repo.sh(&script);
        if repo.dir.path().join("unsupported").exists() {
            continue;
        }
        repo.sh(
            "git config user.name Ann; git config user.email a@example.com; echo a > f; git add f",
        );
        has(&repo.git(json!({"action": "diff"})), &["+a"]);
        repo.sh("git -c commit.gpgsign=false commit -qm first");
        has(&repo.git(json!({"action": "log"})), &["first"]);
        has(
            &repo.git(json!({"action": "reflog"})),
            &["commit (initial): first"],
        );
    }
}
