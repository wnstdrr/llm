//! Runs the program itself, as far as that is possible without Ollama.

use std::process::{Command, Stdio};

/// In an empty directory without configuration. Returns standard error.
fn llm(args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_llm"))
        .args(["--host", "127.0.0.1:1"])
        .args(args)
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn accepts_the_options_in_the_readme() {
    for args in [
        &["-m", "x", "-C", ".", "--num-ctx", "8192", "hi"][..],
        &["--think", "false", "--terse", "off", "--no-save", "hi"],
        &["--allow", "shell cargo test *", "--deny", "web_fetch", "hi"],
        &["--bypass-permissions", "hi"],
    ] {
        let error = llm(args);
        assert!(error.contains("cannot reach Ollama"), "{args:?}: {error}");
    }
    for option in ["-c", "--continue"] {
        let error = llm(&[option, "hi"]);
        assert!(error.contains("no earlier session"), "{option}: {error}");
        let error = llm(&[option]);
        assert!(error.contains("no prompt given"), "{option}: {error}");
        // Never sent to the model as a prompt.
        let error = llm(&[option, "0123456789ABCDEF", "hi"]);
        assert!(error.contains("no session 0123456789abcdef"), "{error}");
        let error = llm(&[option, "0123456789abcdef"]);
        assert!(error.contains("no session 0123456789abcdef"), "{error}");
        let error = llm(&[option, "fix it", "now"]);
        assert!(error.contains("`fix it` is not the hash"), "{error}");
    }
}

#[test]
fn the_manual_is_complete() {
    let manual = include_str!("../man/llm.1").replace("\\-", "-");
    let version = concat!("\"llm ", env!("CARGO_PKG_VERSION"), "\"");
    assert!(manual.contains(version), "not for {version}");

    let output = Command::new(env!("CARGO_BIN_EXE_llm"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    let split = |c: char| !(c.is_ascii_alphanumeric() || "-_".contains(c));
    let words = |text: &str| -> Vec<String> { text.split(split).map(str::to_owned).collect() };
    // Not where the text mentions them.
    let documented: Vec<String> = manual
        .split(".TP\n")
        .skip(1)
        .flat_map(|entry| words(entry.lines().next().unwrap()))
        .collect();
    let options = help.lines().filter(|line| line.trim().starts_with('-'));
    let mut wanted: Vec<String> = options
        .flat_map(words)
        .filter(|word| word.starts_with('-') && word.len() > 1)
        .collect();
    assert!(wanted.len() > 15, "{help}");
    let variables = help.split("[env: ").skip(1);
    wanted.extend(variables.map(|rest| words(rest)[0].clone()));
    // From `/help`.
    let commands = include_str!("../src/main.rs")
        .split_once("const HELP: &str = \"\\\n")
        .and_then(|(_, rest)| rest.split_once("\n\n"))
        .unwrap()
        .0;
    let commands = commands.lines().map(|line| words(line)[1].clone());
    let commands: Vec<String> = commands.collect();
    assert!(commands.len() > 5);
    wanted.extend(commands);
    for word in wanted {
        assert!(documented.contains(&word), "{word} is not in man/llm.1");
    }
}
