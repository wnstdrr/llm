use super::*;

fn context(dir: &tempfile::TempDir) -> Context {
    Context {
        root: dir.path().canonicalize().unwrap(),
        max_output: 1000,
        cancel: Default::default(),
        searxng: String::new(),
        files: Default::default(),
        outputs: Default::default(),
        web: Default::default(),
        terse: Terse::Off,
    }
}

#[test]
fn picks_the_hooks_that_apply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let here = root.display();
    let text = format!(
        r#"[{{"on": "edit", "files": ["*.rs", "/docs/"], "run": "a"}},
            {{"on": "edit", "dir": "{here}", "run": "b"}},
            {{"on": "edit", "dir": "{here}/sub", "run": "elsewhere"}},
            {{"on": "finish", "dir": "/", "run": "c"}},
            {{"on": "finish", "dir": "~/no such directory", "run": "elsewhere"}}]"#
    );
    let hooks = parse(&text, &root).unwrap();
    assert_eq!(hooks.after_edit("src/x.rs"), ["a", "b"]);
    assert_eq!(hooks.after_edit("docs/x.md"), ["a", "b"]);
    assert_eq!(hooks.after_edit("x.md"), ["b"]);
    assert_eq!(hooks.finish, ["c"]);

    assert!(load(&root, &root).unwrap().finish.is_empty(), "no file");
    for wrong in [
        "{}",
        r#"[{"on": "start", "run": "x"}]"#,
        r#"[{"on": "edit"}]"#,
        r#"[{"on": "edit", "file": "x", "run": "x"}]"#,
        r#"[{"on": "finish", "files": ["x"], "run": "x"}]"#,
        r#"[{"on": "finish", "dir": "src", "run": "x"}]"#,
    ] {
        assert!(parse(wrong, &root).is_err(), "{wrong}");
    }
}

#[test]
fn reports_only_failures() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(&dir);
    assert_eq!(run(&ctx, "echo fine", None), None);
    // The name is data, not part of the command.
    let name = "$(touch pwned) x.rs";
    let failure = run(&ctx, "echo \"bad: $LLM_FILE\"; exit 3", Some(name)).unwrap();
    assert_eq!(failure, format!("bad: {name}\n[exit code 3]"));
    assert!(!dir.path().join("pwned").exists());
}

#[test]
fn notices_changes_but_not_ignored_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name| dir.path().join(name);
    fs::create_dir(path("target")).unwrap();
    fs::write(path(".gitignore"), "target/\n").unwrap();
    fs::write(path("a"), "").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let start = SystemTime::now() - Duration::from_millis(20);
    assert!(!changed_since(dir.path(), start));
    fs::write(path("target/out"), "").unwrap();
    assert!(!changed_since(dir.path(), start));
    fs::write(path("a"), "x").unwrap();
    assert!(changed_since(dir.path(), start));
}
