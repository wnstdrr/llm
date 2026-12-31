//! Scripted sessions against a fake Ollama, and the sizes that come out of them.
//! Shared by the benchmarks and `tests/context_size.rs`.

#![allow(dead_code)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use llm::agent::{Agent, Decision, Outcome, SUMMARIZE, Ui, system_prompt};
use llm::model::ollama::Client;
use llm::model::rules::Rule;
use llm::model::schema;
use llm::model::terse::{Terse, compact_json};
use llm::net::fetch::to_markdown;
use llm::tools::{self, Context};
use serde_json::{Value, json};
use tempfile::TempDir;

const NUM_CTX: usize = 16384;
const TASK: &str = "Find out why the build is broken.";

/// Something whose size matters, because the model has to read it.
pub struct Size {
    pub name: &'static str,
    /// In bytes. Sizes do not vary between runs, so lower it after an improvement,
    /// and raise it only for a good reason.
    pub limit: usize,
    /// Panics if something the model needs is missing.
    pub measure: fn() -> usize,
}

pub const SIZES: &[Size] = &[
    // What every request costs before anything has happened.
    Size {
        name: "fixed/off",
        limit: 5067,
        measure: || fixed(Terse::Off),
    },
    Size {
        name: "fixed/on",
        limit: 5608,
        measure: || fixed(Terse::On),
    },
    // What one tool result adds.
    Size {
        name: "result/test_log",
        limit: 403,
        measure: || {
            let kept = [
                "warning: unused variable",
                "test parse::empty ... FAILED",
                "panicked at src/parse.rs:40",
                "200 passed; 1 failed",
            ];
            result("shell", json!({"command": "cat test.log"}), &kept)
        },
    },
    Size {
        name: "result/install_log",
        limit: 6350,
        measure: || {
            let kept = ["ERROR: No matching distribution found for nope==9"];
            result("shell", json!({"command": "cat install.log"}), &kept)
        },
    },
    // Nothing here may be left out.
    Size {
        name: "result/diff",
        limit: 1462,
        measure: || {
            let diff = diff();
            result(
                "shell",
                json!({"command": "cat change.diff"}),
                &[diff.trim()],
            )
        },
    },
    Size {
        name: "result/file",
        limit: 2580,
        measure: || {
            result(
                "read_file",
                json!({"path": "src/0.rs"}),
                &[source(0).trim()],
            )
        },
    },
    Size {
        name: "json",
        limit: 6096,
        measure: json_result,
    },
    Size {
        name: "schema",
        limit: 3195,
        measure: || schema::simplify(&tool_schema()).to_string().len(),
    },
    Size {
        name: "web_page",
        limit: 1548,
        measure: || {
            let text = to_markdown(&web_page()).unwrap();
            assert!(
                text.contains("# How to") && text.contains("step 39") && text.contains("run(39)")
            );
            text.len()
        },
    },
    // Whole sessions.
    Size {
        name: "repeated_reads",
        limit: 12_712,
        measure: repeated_reads,
    },
    Size {
        name: "long_run/largest_request",
        limit: 48_298,
        measure: || long_run().largest,
    },
    // Ollama processes everything after the first difference from the last request,
    // so removing old messages is not free.
    Size {
        name: "long_run/processed",
        limit: 228_609,
        measure: || long_run().processed,
    },
];

fn fixed(terse: Terse) -> usize {
    let session = Session::run(terse, Vec::new());
    session.requests[0]["messages"].to_string().len()
        + session.requests[0]["tools"].to_string().len()
}

fn result(tool: &str, args: Value, kept: &[&str]) -> usize {
    let session = Session::run(Terse::On, vec![(tool.into(), args)]);
    let messages = session.requests[1]["messages"].as_array().unwrap();
    let text = messages.last().unwrap()["content"].as_str().unwrap();
    for part in kept {
        assert!(
            text.contains(part),
            "the model no longer sees {part:?} in:\n{text}"
        );
    }
    text.len()
}

fn json_result() -> usize {
    let pretty = pretty_json();
    let compact = compact_json(&pretty).unwrap();
    let values = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    assert_eq!(values(&compact), values(&pretty));
    compact.len()
}

fn repeated_reads() -> usize {
    let read = || ("read_file".into(), json!({"path": "src/0.rs"}));
    Session::run(Terse::On, vec![read(), read(), read()]).largest
}

fn long_run() -> Session {
    let session = long_session();
    let last = session.requests.last().unwrap()["messages"].to_string();
    assert!(last.contains(TASK), "the task got lost");
    assert!(last.contains("src/59.rs"), "the last step got lost");
    session
}

/// Reads several times the context window.
pub fn long_session() -> Session {
    let read = |i| ("read_file".into(), json!({"path": format!("src/{i}.rs")}));
    Session::run(Terse::On, (0..60).map(read).collect())
}

pub struct Session {
    pub requests: Vec<Value>,
    pub largest: usize,
    /// Sum of the parts that differ from the request before.
    pub processed: usize,
}

impl Session {
    /// Runs the real agent with a model that makes these calls, then answers.
    pub fn run(terse: Terse, calls: Vec<(String, Value)>) -> Self {
        let dir = workspace();
        let ctx = context(dir.path(), terse);
        let (client, server) = fake_ollama(calls);
        // The real path differs from run to run.
        let system = system_prompt(Path::new("/home/user/project"));
        let mut agent = Agent::new(client, "model".into(), system, ctx);
        agent.num_ctx = NUM_CTX;
        agent.approve_all = true;
        assert_eq!(agent.run(TASK, &mut Quiet).unwrap(), Outcome::Done);
        let requests = server.join().unwrap();

        let (mut largest, mut processed) = (0, 0);
        let mut before: &[Value] = &[];
        for request in &requests {
            let messages = request["messages"].as_array().unwrap();
            let same = messages
                .iter()
                .zip(before)
                .take_while(|(a, b)| a == b)
                .count();
            let new: usize = messages[same..].iter().map(|m| m.to_string().len()).sum();
            // The tools come before the messages, and never change.
            let tools = request["tools"].to_string().len();
            processed += new + if before.is_empty() { tools } else { 0 };
            largest = largest.max(request["messages"].to_string().len() + tools);
            before = messages;
        }
        Self {
            requests,
            largest,
            processed,
        }
    }
}

struct Quiet;

impl Ui for Quiet {
    fn waiting(&mut self) {}
    fn end_waiting(&mut self) {}
    fn answer(&mut self, _: &str) {}
    fn tool_call(&mut self, _: &str, _: &Value) {}
    fn tool_result(&mut self, _: &str) {}
    fn approve(&mut self, _: Option<&Rule>) -> Decision {
        Decision::Allow
    }
    fn note(&mut self, _: &str) {}
}

/// Returns the requests it got.
fn fake_ollama(calls: Vec<(String, Value)>) -> (Client, thread::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = Client::new(&listener.local_addr().unwrap().to_string());
    let server = thread::spawn(move || {
        let answer = json!({"role": "assistant", "content": "It is fixed."});
        let messages = calls.into_iter().map(|(name, arguments)| {
            json!({
                "role": "assistant",
                "thinking": "The next thing to look at is this one. ".repeat(8),
                "tool_calls": [{"function": {"name": name, "arguments": arguments}}],
            })
        });
        let mut requests = Vec::new();
        let mut messages = messages.chain([answer]).peekable();
        while messages.peek().is_some() {
            let (stream, _) = listener.accept().unwrap();
            let mut stream = BufReader::new(stream);
            let mut length = 0;
            let mut line = String::new();
            while stream.read_line(&mut line).unwrap() > 2 {
                let (name, value) = line.split_once(':').unwrap_or_default();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            let last = request["messages"].as_array().unwrap().last().unwrap();
            let message = if last["content"] == SUMMARIZE {
                json!({"role": "assistant", "content": "The file has a function per step. ".repeat(45)})
            } else {
                messages.next().unwrap()
            };
            let done = json!({"message": message, "done": true, "done_reason": "stop",
                              "prompt_eval_count": length / 4, "eval_count": 100});
            let done = format!("{done}\n");
            write!(
                stream.get_mut(),
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{done}",
                done.len()
            )
            .unwrap();
            requests.push(request);
        }
        requests
    });
    (client, server)
}

pub fn context(root: &Path, terse: Terse) -> Context {
    Context {
        root: root.canonicalize().unwrap(),
        max_output: NUM_CTX,
        cancel: Arc::default(),
        searxng: String::new(),
        files: Default::default(),
        outputs: Default::default(),
        web: Default::default(),
        terse,
    }
}

pub fn run_tool(ctx: &Context, name: &str, args: &Value) -> String {
    let tools = tools::all();
    let tool = tools.iter().find(|t| t.name == name).unwrap();
    (tool.run)(ctx, args).unwrap()
}

pub fn workspace() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: String| fs::write(dir.path().join(name), text).unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    for i in 0..60 {
        write(&format!("src/{i}.rs"), source(i));
    }
    write("test.log", test_log());
    write("install.log", install_log());
    write("change.diff", diff());
    dir
}

/// About 3 KB of code.
fn source(file: usize) -> String {
    (0..40)
        .map(|i| {
            format!(
                "pub fn step_{file}_{i}(input: &str) -> usize {{\n    input.len() * {i}\n}}\n\n"
            )
        })
        .collect()
}

pub fn test_log() -> String {
    let mut log = String::new();
    for i in 0..40 {
        log += &format!("\x1b[32m   Compiling\x1b[0m crate-{i} v1.0.{i}\n");
    }
    log += "warning: unused variable: `x`\n --> src/lib.rs:3:9\n\nrunning 201 tests\n";
    for i in 0..200 {
        log += &format!("test module_{}::case_{i} ... ok\n", i % 7);
        if i == 120 {
            log += "test parse::empty ... FAILED\n";
        }
    }
    log + "\nfailures:\n\n---- parse::empty stdout ----\n\
           thread 'parse::empty' panicked at src/parse.rs:40:9:\nassertion failed: !text.is_empty()\n\n\
           test result: FAILED. 200 passed; 1 failed; 0 ignored\n"
}

fn install_log() -> String {
    let mut log = String::new();
    for i in 0..30 {
        log += &format!(
            "Collecting package-{i}\n  Downloading package_{i}-2.{i}.0-py3-none-any.whl (1.2 MB)\n"
        );
        for percent in (0..=100).step_by(5) {
            log += &format!("\r     {:40} {percent}%", "━".repeat(percent * 2 / 5));
        }
        log += "\n";
    }
    log + "ERROR: No matching distribution found for nope==9\n"
}

fn diff() -> String {
    let mut diff = String::from("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,60 +1,60 @@\n");
    for i in 0..30 {
        diff += &format!(" fn context_{i}() {{}}\n-    old({i});\n+    new({i});\n");
    }
    diff
}

/// As MCP servers return it.
pub fn pretty_json() -> String {
    let item = |i: usize| {
        json!({"id": i, "title": format!("Issue \"{i}\"  with  spaces"), "labels": ["bug", "help"],
               "author": {"login": format!("user{i}"), "url": null}, "open": i % 2 == 0})
    };
    serde_json::to_string_pretty(&(0..50).map(item).collect::<Vec<_>>()).unwrap()
}

pub fn web_page() -> String {
    let menu: String = (0..100)
        .map(|i| format!("<li class=\"item\"><a href=\"/page/{i}\">Page {i}</a></li>"))
        .collect();
    let content: String = (0..40)
        .map(|i| format!("<div class=\"s\"><p>This is <b>step {i}</b>:</p><pre><code>run({i})</code></pre></div>"))
        .collect();
    format!(
        "<!doctype html><html><head><title>How to</title><script>{}</script></head><body>\
         <nav><ul>{menu}</ul></nav><main><h1>How to</h1>{content}</main>\
         <footer>{menu}</footer></body></html>",
        "track();".repeat(500)
    )
}

/// As generators for MCP servers write it.
pub fn tool_schema() -> Value {
    let optional = |i: usize| {
        json!({"anyOf": [{"$ref": "#/$defs/Filter"}, {"type": "null"}], "default": null,
               "title": format!("Field {i}"), "description": format!("Narrows the result by field {i}.")})
    };
    let fields: serde_json::Map<String, Value> = (0..20)
        .map(|i| (format!("field_{i}"), optional(i)))
        .collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": {"Filter": {"type": "object", "title": "Filter", "additionalProperties": false, "properties": {
            "equals": {"type": "string", "title": "Equals"},
            "limit": {"type": "integer", "title": "Limit", "minimum": 0}
        }}},
        "type": "object", "properties": fields, "required": ["field_0"]
    })
}
