use super::*;
use tempfile::TempDir;

fn setup() -> (TempDir, Context) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context {
        root: dir.path().canonicalize().unwrap(),
        max_output: 1000,
        cancel: Arc::default(),
        searxng: String::new(),
        files: Default::default(),
        outputs: Default::default(),
        web: Default::default(),
        terse: Terse::Off,
    };
    (dir, ctx)
}

#[test]
fn paths_cannot_leave_the_workspace() {
    let (dir, ctx) = setup();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("new"), dir.path().join("dangling")).unwrap();
    for path in [
        "/etc/passwd",
        "..",
        "../x",
        "missing/../../x",
        "link",
        "link/x",
        "dangling",
    ] {
        assert!(resolve(&ctx, path).is_err(), "{path} should be refused");
    }
    for path in [".", "new.txt", "a/b/c.txt", "./x"] {
        assert!(resolve(&ctx, path).is_ok(), "{path} should be allowed");
    }
    assert!(resolve(&ctx, ctx.root.join("x").to_str().unwrap()).is_ok());
}

#[test]
fn only_local_reads_skip_approval() {
    let free: Vec<_> = all()
        .into_iter()
        .filter(|t| !t.needs_approval)
        .map(|t| t.name)
        .collect();
    assert_eq!(free, ["read_file", "list_files", "search", "git"]);
}

#[test]
fn write_read_and_edit() {
    let (_dir, ctx) = setup();
    write_file(
        &ctx,
        &json!({"path": "a/b.txt", "content": "one\ntwo\ntwo\n"}),
    )
    .unwrap();
    let edit = |old: &str| {
        edit_file(
            &ctx,
            &json!({"path": "a/b.txt", "old_text": old, "new_text": "1"}),
        )
    };
    assert!(edit("two").unwrap_err().to_string().contains("2 times"));
    assert!(edit("three").unwrap_err().to_string().contains("not found"));
    edit("one").unwrap();
    assert_eq!(
        read_file(&ctx, &json!({"path": "a/b.txt"})).unwrap(),
        "1\ntwo\ntwo\n"
    );
}

#[test]
fn long_files_can_be_read_in_parts() {
    let (dir, ctx) = setup();
    let text: String = (1..=500).map(|i| format!("line {i}\n")).collect();
    fs::write(dir.path().join("f"), &text).unwrap();
    let (mut joined, mut offset) = (String::new(), 1);
    loop {
        // Offsets as strings, as small models send them.
        let part = read_file(&ctx, &json!({"path": "f", "offset": offset.to_string()})).unwrap();
        let Some((body, note)) = part.split_once("[lines") else {
            joined += &part;
            break;
        };
        joined += body;
        offset = note
            .rsplit(' ')
            .next()
            .unwrap()
            .trim_end_matches(']')
            .parse()
            .unwrap();
    }
    assert_eq!(joined, text);
}

#[test]
fn listing_and_search_respect_gitignore() {
    let (dir, ctx) = setup();
    fs::write(dir.path().join(".gitignore"), "skip\n").unwrap();
    fs::write(dir.path().join("skip"), "needle").unwrap();
    fs::write(dir.path().join("keep"), "hay\na needle\n").unwrap();
    assert_eq!(list_files(&ctx, &json!({})).unwrap(), ".gitignore\nkeep\n");
    assert_eq!(
        search_files(&ctx, &json!({"pattern": "need.e"})).unwrap(),
        "keep:2: a needle\n"
    );
}

#[test]
fn shell_reports_output_and_status() {
    let (_dir, ctx) = setup();
    let run = |command: &str| shell(&ctx, &json!({"command": command})).unwrap();
    assert_eq!(run("echo out; echo err >&2"), "out\nerr\n");
    assert_eq!(run("printf x; exit 3"), "x\n[exit code 3]");
    assert_eq!(run("true"), "[no output]");
    let long = run("seq 100000");
    assert!(long.len() < 1100 && long.starts_with("1\n") && long.ends_with("100000\n"));
    let read = |args| read_file(&ctx, &args).unwrap();
    let part = read(json!({"path": "output:1", "offset": 50000, "limit": 1}));
    assert!(part.starts_with("50000\n"), "{part}");
}

#[test]
fn shell_does_not_hang() {
    let (_dir, ctx) = setup();
    let start = Instant::now();
    let out = shell(&ctx, &json!({"command": "sleep 60 & echo hi"})).unwrap();
    assert_eq!(out, "hi\n");
    let out = shell(
        &ctx,
        &json!({"command": "sleep 60 | sleep 60", "timeout_secs": 1}),
    );
    assert_eq!(out.unwrap(), "[killed after 1s timeout]");
    ctx.cancel.store(true, Ordering::SeqCst);
    let out = shell(&ctx, &json!({"command": "sleep 60"})).unwrap();
    assert_eq!(out, "[interrupted by the user]");
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn existing_files_must_be_read_before_overwriting() {
    let (dir, ctx) = setup();
    let write = |path: &str| write_file(&ctx, &json!({"path": path, "content": "new"}));
    let read = |args| read_file(&ctx, &args).unwrap();
    let error = |path| write(path).unwrap_err().to_string();
    fs::write(dir.path().join("f"), "one\ntwo\n").unwrap();
    assert!(error("f").contains("have not read all"));
    // Seeing part of it is not enough.
    read(json!({"path": "f", "limit": 1}));
    read(json!({"path": "f", "offset": 2}));
    assert!(error("f").contains("have not read all"));
    read(json!({"path": "f"}));
    fs::write(dir.path().join("f"), "changed\n").unwrap();
    assert!(error("f").contains("changed since"));
    read(json!({"path": "f"}));
    // An edit keeps a file known, and so does writing it.
    edit_file(
        &ctx,
        &json!({"path": "f", "old_text": "changed", "new_text": "x"}),
    )
    .unwrap();
    write("f").unwrap();
    write("f").unwrap();
    // New and empty files have nothing to lose.
    write("new").unwrap();
    fs::write(dir.path().join("empty"), "").unwrap();
    write("empty").unwrap();
    // Editing a file it never read does not count as knowing it.
    fs::write(dir.path().join("g"), "a\nb\n").unwrap();
    edit_file(
        &ctx,
        &json!({"path": "g", "old_text": "a", "new_text": "c"}),
    )
    .unwrap();
    assert!(error("g").contains("have not read all"));
    // A line too long to show in full is not a complete read either.
    fs::write(dir.path().join("long"), "x".repeat(5000)).unwrap();
    read(json!({"path": "long"}));
    assert!(error("long").contains("have not read all"));
}
