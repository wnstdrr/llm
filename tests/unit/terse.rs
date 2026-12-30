use super::*;

const CARGO: &str = "\u{1b}[1m\u{1b}[32m   Compiling\u{1b}[0m a v1.0.0
   Compiling b v0.2.1
   Compiling c v3.0.0 (/x)
   Compiling d v1.0.0
warning: unused variable: `x`
 --> src/a.rs:1:2

running 6 tests
test one ... ok
test two ... ok
test bad ... FAILED
test three ... ok
test four ... ok
test five ... ok
test six ... ok



test result: FAILED. 6 passed; 1 failed
";

#[test]
fn folds_noise_but_keeps_problems() {
    let mut outputs = Outputs::default();
    let short = outputs.shorten(CARGO.into(), 10_000, true);
    assert_eq!(
        short,
        "[4 progress lines left out; read_file output:1 has everything]
warning: unused variable: `x`
 --> src/a.rs:1:2

running 6 tests
test one ... ok
test two ... ok
test bad ... FAILED
[4 passing tests left out]

test result: FAILED. 6 passed; 1 failed
"
    );
    assert_eq!(outputs.get("output:1").unwrap().unwrap(), CARGO);
    assert_eq!(outputs.shorten(CARGO.into(), 10_000, false), CARGO);
}

#[test]
fn does_not_fold_information() {
    let mut outputs = Outputs::default();
    for text in [
        "-rw-r--r-- 1 a a 1 x\n-rw-r--r-- 1 a a 1 y\n-rw-r--r-- 1 a a 1 z\n-rw-r--r-- 1 a a 1 w\n",
        "src/a.rs:1: Compiling\nsrc/a.rs:2: Compiling\nsrc/a.rs:3: Compiling\nsrc/a.rs:4: x\n",
        "Checking the logs\nChecking the disk\nChecking the time\nChecking the rest\n",
        "test a ... FAILED\ntest b ... FAILED\ntest c ... FAILED\ntest d ... FAILED\n",
        "ok\nok then\nok 5 items\nok done\n",
        "no newline at the end",
        "",
    ] {
        assert_eq!(outputs.shorten(text.into(), 10_000, true), text);
    }
    assert!(outputs.recent.is_empty(), "nothing was left out");
}

#[test]
fn shows_what_a_terminal_would() {
    let mut outputs = Outputs::default();
    let text = "10%\r50%\r100% done\r\nwindows line\r\n\x1b]0;title\x07x\nsame thing again\nsame thing again\nsame thing again\nsame thing again\nsame thing again\nsame thing again\n";
    assert_eq!(
        outputs.shorten(text.into(), 10_000, true),
        "100% done\nwindows line\nx\nsame thing again\n[the line above 5 more times]\n"
    );
}

#[test]
fn long_output_can_be_recovered() {
    let mut outputs = Outputs::default();
    let text = "é".repeat(5000);
    let short = outputs.shorten(text.clone(), 1001, false);
    assert!(short.len() < 1100 && short.contains("read_file output:1"));
    assert_eq!(outputs.get("output:1").unwrap().unwrap(), text);
    for _ in 0..Outputs::KEPT {
        outputs.shorten(text.clone(), 1001, false);
    }
    assert!(outputs.get("output:1").unwrap().is_err());
    assert!(outputs.get("output:21").unwrap().is_ok());
    for bad in ["output:0", "output:22"] {
        assert!(outputs.get(bad).unwrap().is_err());
    }
    assert!(outputs.get("src/output:1").is_none() && outputs.get("output:x").is_none());
}

#[test]
fn compacts_only_json() {
    let text = "\n{ \"a \\\" b\": [ 1.10,\n 12345678901234567890123 ],\t\"c\": \"x  y\" }\n";
    let compact = r#"{"a \" b":[1.10,12345678901234567890123],"c":"x  y"}"#;
    assert_eq!(compact_json(text).as_deref(), Some(compact));
    for other in [
        "",
        "a  b",
        "{ a }",
        "[1] and [2]",
        "\"a  b\"",
        "{ \"a\": 1 } { }",
    ] {
        assert_eq!(compact_json(other), None, "{other}");
    }
}

#[test]
fn long_texts_can_be_read_on() {
    let mut outputs = Outputs::default();
    assert_eq!(outputs.start("short".into(), 100), "short");
    let full: String = (1..=50).map(|i| format!("line {i}\n")).collect();
    let start = outputs.start(full.clone(), 60);
    assert!(
        start.contains("line 8\n[") && !start.contains("line 9"),
        "{start}"
    );
    assert!(start.ends_with("read_file output:1, offset 9]"), "{start}");
    assert_eq!(outputs.get("output:1").unwrap().unwrap(), full);

    // Names from an earlier session must not mean something else now.
    outputs.restart(5);
    assert!(outputs.get("output:1").unwrap().is_err());
    assert_eq!(outputs.keep("x".into()), "output:6");
}
