use super::*;

const TOOLS: [&str; 5] = ["shell", "write_file", "edit_file", "web_search", "git"];

fn rule(text: &str) -> Rule {
    Rule::parse(text, &TOOLS).unwrap()
}

#[test]
fn prefix_rules_only_allow_plain_commands() {
    let rule = rule("shell cargo test *");
    for command in [
        "cargo test",
        "cargo  test --release",
        "cargo test 'a b; c' \"d e\"",
        "'cargo' test",
    ] {
        assert!(rule.allows("shell", Some(command)), "{command}");
    }
    for command in [
        "cargo test && rm -rf x",
        "cargo test; rm x",
        "cargo test | sh",
        "cargo test & rm x",
        "cargo test\nrm x",
        "cargo test\r rm x",
        "cargo test > /etc/x",
        "cargo test < x",
        "cargo test $(rm x)",
        "cargo test `rm x`",
        "cargo test \"$(rm x)\"",
        "cargo test \"`rm x`\"",
        "cargo test $HOME",
        "cargo test *",
        "cargo test 'unclosed",
        "cargo test \\; rm",
        "cargo testing",
        "cargo",
        "cargo +nightly test",
        "X=1 cargo test",
        "./cargo test",
        "sudo cargo test",
        "",
    ] {
        assert!(!rule.allows("shell", Some(command)), "{command}");
    }
    assert!(!rule.allows("write_file", Some("cargo test")));
    assert!(!rule.allows("shell", None));
}

#[test]
fn suggestions_are_narrow() {
    let suggest = |command| Rule::suggest("shell", Some(command)).to_string();
    for (command, expected) in [
        ("cargo test --release foo", "shell cargo test *"),
        ("git commit -m 'a b'", "shell git commit *"),
        ("npm run lint -- --fix", "shell npm run lint *"),
        // Too broad as a family, so only the exact command.
        ("rm target", "shell rm target"),
        ("python3 -c 'x'", "shell python3 -c 'x'"),
        ("cargo run", "shell cargo run"),
        ("git push", "shell git push"),
        ("npm run --silent x", "shell npm run --silent x"),
        ("cargo test && rm x", "shell cargo test && rm x"),
        ("ls", "shell ls"),
    ] {
        assert_eq!(suggest(command), expected);
        // Whatever is suggested must cover the command that was approved.
        assert!(Rule::suggest("shell", Some(command)).allows("shell", Some(command)));
    }
    let exact = Rule::suggest("shell", Some("rm target"));
    assert!(!exact.allows("shell", Some("rm target /")));
    assert_eq!(Rule::suggest("web_search", None).to_string(), "web_search");
    assert_eq!(
        Rule::suggest("edit_file", Some("a")).describe(),
        "every edit_file call"
    );
}

#[test]
fn deny_rules_look_inside_commands() {
    for text in ["shell git push *", "shell git push"] {
        let rule = rule(text);
        for command in [
            "git push",
            "git push --force",
            "cd x && git push",
            "true;git push origin",
            "echo $(git push)",
            "sudo git push",
            "GIT_X=1 git push",
            "/usr/bin/git push",
            "\"git\" push",
            "if true; then git push; fi",
        ] {
            assert!(rule.denies("shell", Some(command)), "{text}: {command}");
        }
        for command in ["git pull", "echo git push", "git", "git pushy"] {
            assert!(!rule.denies("shell", Some(command)), "{text}: {command}");
        }
    }
}

#[test]
fn path_rules() {
    let src = rule("edit_file ./src/*");
    assert!(src.allows("edit_file", Some("src/a/b.rs")));
    assert!(!src.allows("edit_file", Some("srcs/a")));
    assert!(!src.allows("write_file", Some("src/a")));
    assert!(!rule("edit_file src").allows("edit_file", Some("src/a")));
    // Denying a directory covers what is in it.
    let secrets = rule("edit_file secrets");
    assert!(secrets.denies("edit_file", Some("secrets/key")));
    assert!(!secrets.denies("edit_file", Some("secrets.md")));
}

#[test]
fn reads_rule_files() {
    let mut rules = Rules::default();
    let text =
        "# comment\n\nallow shell cargo test *\n  deny web_search\ndeny shell rm *\nallow shell";
    rules.read(text, &TOOLS).unwrap();
    assert!(rules.allows("shell", Some("anything > x")));
    assert!(rules.denies("shell", Some("rm x")).is_some());
    assert!(rules.disables("web_search") && !rules.disables("shell"));

    for (text, expected) in [
        ("allow shell ls\npermit x", "line 2"),
        ("allow", "line 1"),
        ("allow shel ls", "no tool `shel`"),
        ("deny shell rm*", "space before"),
        ("allow shell a && b *", "plain command"),
        ("allow edit_file src/*.rs", "come last"),
        ("deny git log", "can have a pattern"),
    ] {
        let error = Rules::default().read(text, &TOOLS).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains(expected), "{text}: {error}");
    }
}

#[test]
fn covers_tools_of_mcp_servers() {
    let mut rules = Rules::default();
    let text = "allow hub__get_*\ndeny hub__drop\ndeny old__*\nallow hub__typo";
    rules.read(text, &["shell"]).unwrap();
    assert!(rules.allows("hub__get_issue", None));
    assert!(!rules.allows("hub__close_issue", None));
    assert!(!rules.allows("hubs__get_issue", None));
    assert!(rules.disables("hub__drop") && rules.denies("hub__drop", None).is_some());
    assert!(!rules.disables("hub__drop_all"));
    assert!(rules.disables("old__anything"));

    let tools = ["shell", "hub__get_issue", "hub__drop", "old__x"].map(String::from);
    let unused: Vec<_> = rules.unused(&tools).map(Rule::to_string).collect();
    assert_eq!(unused, ["hub__typo"]);

    for wrong in ["hub__*_x", "hub__x some pattern", "s*", "*"] {
        assert!(Rule::parse(wrong, &["shell"]).is_err(), "{wrong}");
    }
    assert_eq!(
        Rule::suggest("hub__x", None).describe(),
        "every hub__x call"
    );
}

#[test]
fn rules_for_web_pages() {
    let parse = |rule: &str| Rule::parse(rule, &["web_fetch"]);
    let site = parse("web_fetch https://Docs.rs/*").unwrap();
    assert!(site.allows("web_fetch", Some("https://docs.rs/regex")));
    assert!(!site.allows("web_fetch", Some("https://docs.rs.evil.com/")));
    assert!(!site.allows("web_fetch", Some("http://docs.rs/regex")));
    assert!(!site.allows("web_fetch", None));
    assert_eq!(
        Rule::suggest("web_fetch", Some("https://docs.rs/a/b?c")),
        site
    );
    for wrong in ["docs.rs/*", "https://docs.rs*", "https://*/x", "*.rs"] {
        assert!(parse(&format!("web_fetch {wrong}")).is_err(), "{wrong}");
    }
}
