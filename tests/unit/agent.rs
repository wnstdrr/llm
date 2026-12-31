use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

/// Serves canned `(status, body)` responses and records request bodies.
fn mock(responses: Vec<(u16, String)>) -> (Client, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = Client::new(&listener.local_addr().unwrap().to_string());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    thread::spawn(move || {
        for (status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let (mut data, mut buf) = (Vec::new(), [0; 4096]);
            let request = loop {
                let n = stream.read(&mut buf).unwrap();
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data);
                if let Some((_, body)) = text.split_once("\r\n\r\n")
                    && let Ok(json) = serde_json::from_str(body)
                {
                    break json;
                }
            };
            log.lock().unwrap().push(request);
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (client, requests)
}

fn says(text: &str) -> (u16, String) {
    let (a, b) = text.split_at(text.len() / 2);
    let chunk = |t| json!({"message": {"role": "assistant", "content": t}, "done": false});
    let done = json!({"message": {"role": "assistant", "content": ""}, "done": true,
                      "done_reason": "stop", "prompt_eval_count": 90, "eval_count": 10});
    (200, format!("{}\n{}\n{done}\n", chunk(a), chunk(b)))
}

fn calls(name: &str, args: Value) -> (u16, String) {
    let call = json!({"message": {"role": "assistant", "content": "", "tool_calls":
        [{"id": "c1", "function": {"name": name, "arguments": args}}]}, "done": false});
    (200, format!("{call}\n{}", says("").1))
}

fn reads(names: &[&str]) -> (u16, String) {
    let calls = names.iter().map(
        |name| json!({"id": name, "function": {"name": "read_file", "arguments": {"path": name}}}),
    );
    let calls: Vec<Value> = calls.collect();
    let call = json!({"message": {"role": "assistant", "tool_calls": calls}, "done": false});
    (200, format!("{call}\n{}", says("").1))
}

#[derive(Default)]
struct FakeUi {
    text: String,
    allow: bool,
    asked: usize,
    offered: Option<String>,
    notes: usize,
}

impl Ui for FakeUi {
    fn waiting(&mut self) {}
    fn end_waiting(&mut self) {}
    fn answer(&mut self, text: &str) {
        self.text += text;
    }
    fn tool_call(&mut self, _: &str, _: &Value) {}
    fn tool_result(&mut self, _: &str) {}
    fn approve(&mut self, always: Option<&Rule>) -> Decision {
        self.asked += 1;
        self.offered = always.map(Rule::to_string);
        if self.allow {
            Decision::AllowAlways
        } else {
            Decision::Deny
        }
    }
    fn note(&mut self, _: &str) {
        self.notes += 1;
    }
}

fn agent(client: Client, dir: &tempfile::TempDir) -> Agent {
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
    Agent::new(client, "m".into(), "sys".into(), ctx)
}

#[test]
fn feeds_tool_results_back_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "secret 42").unwrap();
    let (client, requests) = mock(vec![
        calls("read_file", json!({"path": "f"})),
        calls("nope", json!({})),
        says("It is 42."),
    ]);
    let mut ui = FakeUi::default();
    let mut agent = agent(client, &dir);
    assert_eq!(agent.run("what?", &mut ui).unwrap(), Outcome::Done);
    assert_eq!(ui.text, "It is 42.");
    assert_eq!(agent.tokens(), 100);

    let requests = requests.lock().unwrap();
    assert_eq!(requests[0]["options"]["num_ctx"], 16384);
    assert_eq!(requests[0]["tools"].as_array().unwrap().len(), 9);
    let sent = &requests[2]["messages"];
    let roles: Vec<_> = sent
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "assistant", "tool"]
    );
    assert_eq!(sent[3]["content"], "secret 42\n");
    assert_eq!(sent[3]["tool_name"], "read_file");
    assert_eq!(sent[3]["tool_call_id"], "c1");
    assert!(sent[5]["content"].as_str().unwrap().contains("no tool"));
}

#[test]
fn recovers_tool_calls_written_as_text() {
    let tools = crate::tools::all();
    let names = |text: &str| -> Vec<String> {
        let calls = parse_text_calls(text, &tools);
        calls.into_iter().map(|c| c.function.name).collect()
    };
    let list = r#"{"name": "list_files", "arguments": {"path": "."}}"#;
    assert_eq!(names(&format!("{list}\n</tool_call>")), ["list_files"]);
    assert_eq!(names(&format!("```json\n{list}\n```")), ["list_files"]);
    assert_eq!(
        names(&format!("<tool_call>\n{list}\n</tool_call>\n{list}")).len(),
        2
    );
    // Markers inside arguments are content, not wrappers.
    let write = r#"{"name":"write_file","arguments":{"path":"a","content":"```\nx\n```"}}"#;
    let calls = parse_text_calls(write, &tools);
    assert_eq!(calls[0].function.arguments["content"], "```\nx\n```");
    for text in [
        "",
        &format!("You could call {list}"),
        &format!("{list} lists the files."),
        r#"{"name": "unknown", "arguments": {}}"#,
        r#"{"name": "list_files"}"#,
        r#"{"port": 80}"#,
    ] {
        assert!(names(text).is_empty(), "{text} is not a call");
    }

    let dir = tempfile::tempdir().unwrap();
    let (client, requests) = mock(vec![
        says(&format!("{list}\n</tool_call>")),
        says(r#"{"port": 80}"#),
    ]);
    let mut ui = FakeUi::default();
    agent(client, &dir).run("go", &mut ui).unwrap();
    // The call is hidden, while an answer that is merely JSON is shown.
    assert_eq!(ui.text, r#"{"port": 80}"#);
    let requests = requests.lock().unwrap();
    let sent = &requests[1]["messages"];
    assert_eq!(sent[2]["tool_calls"][0]["function"]["name"], "list_files");
    assert_eq!(sent[3]["content"], "[no files]");
}

#[test]
fn asks_before_changing_files() {
    let dir = tempfile::tempdir().unwrap();
    let write = |f| calls("write_file", json!({"path": f, "content": "x"}));
    let (client, _) = mock(vec![
        write("a"),
        says("ok"),
        write("b"),
        write("c"),
        says("ok"),
    ]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    agent.run("go", &mut ui).unwrap();
    assert!(!dir.path().join("a").exists());

    ui.allow = true;
    agent.run("go", &mut ui).unwrap();
    assert!(dir.path().join("b").exists() && dir.path().join("c").exists());
    assert_eq!(ui.asked, 2, "`always` should cover the second write");
}

#[test]
fn reports_errors_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let (client, requests) = mock(vec![
        (404, r#"{"error":"model 'm' not found"}"#.into()),
        (200, "{\"error\":\"out of memory\"}\n".into()),
        says("hi"),
    ]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    let error = agent.run("one", &mut ui).unwrap_err().to_string();
    assert!(error.contains("model 'm' not found"), "{error}");
    let error = agent.run("two", &mut ui).unwrap_err().to_string();
    assert!(error.contains("out of memory"), "{error}");
    agent.run("three", &mut ui).unwrap();
    // Failed prompts are not left behind in the history.
    let requests = requests.lock().unwrap();
    assert_eq!(requests[2]["messages"].as_array().unwrap().len(), 2);
}

#[test]
fn asks_again_after_a_garbled_tool_call() {
    let dir = tempfile::tempdir().unwrap();
    let thought = json!({"message": {"role": "assistant", "thinking": "hmm"}});
    let error = "XML syntax error on line 3: element <function> closed by </parameter>";
    let garbled = || (200, format!("{thought}\n{}\n", json!({"error": error})));
    let mut responses = vec![calls("list_files", json!({})), garbled(), says("done")];
    responses.extend((0..=NUDGES).map(|_| garbled()));
    let (client, requests) = mock(responses);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    assert_eq!(agent.run("go", &mut ui).unwrap(), Outcome::Done);
    assert_eq!(ui.text, "done");
    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent[1]["messages"], sent[2]["messages"]);
    // It does not try forever.
    let error = agent.run("again", &mut ui).unwrap_err().to_string();
    assert!(error.contains("XML syntax error"), "{error}");
}

#[test]
fn shows_only_the_final_answer() {
    let dir = tempfile::tempdir().unwrap();
    let aside =
        json!({"message": {"role": "assistant", "thinking": "hmm", "content": "Let me look."}});
    let (status, call) = calls("list_files", json!({}));
    let (client, requests) = mock(vec![
        (status, format!("{aside}\n{call}")),
        says("<think>Is it empty? Yes.</think>\n\nIt is empty."),
        says("ok"),
    ]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    assert_eq!(agent.run("go", &mut ui).unwrap(), Outcome::Done);
    assert_eq!(ui.text, "It is empty.");
    agent.run("thanks", &mut ui).unwrap();
    // Without its thinking, Ollama would process the conversation again.
    let requests = requests.lock().unwrap();
    assert_eq!(requests[1]["messages"][2]["thinking"], "hmm");
    let sent = &requests[2]["messages"];
    assert_eq!(sent[2]["content"], "Let me look.");
    assert_eq!(sent[2]["thinking"], "hmm");
    assert_eq!(sent[4]["content"], "It is empty.");
}

#[test]
fn keeps_going_until_there_is_an_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut replies = vec![calls("list_files", json!({})); 100];
    replies.extend([says(""), says("<think>cut off"), says("done")]);
    replies.extend([says(""), says(""), says("")]);
    let (client, requests) = mock(replies);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    assert_eq!(agent.run("go", &mut ui).unwrap(), Outcome::Done);
    assert_eq!(ui.text, "done");
    assert_eq!(requests.lock().unwrap().len(), 103);
    // But not forever if the model has nothing to say.
    assert_eq!(agent.run("go", &mut ui).unwrap(), Outcome::NoAnswer);

    agent.ctx.cancel.store(true, Ordering::SeqCst);
    assert_eq!(agent.run("go", &mut ui).unwrap(), Outcome::Interrupted);
}

#[test]
fn never_drops_the_task_when_context_fills() {
    let dir = tempfile::tempdir().unwrap();
    let mut replies = vec![says("Earlier answer.")];
    replies.extend((0..40).map(|i| {
        let command = format!("true {i} {}", "x".repeat(200));
        calls("shell", json!({"command": command}))
    }));
    replies.push(says("done"));
    let (client, requests) = mock(replies);
    let mut agent = agent(client, &dir);
    agent.approve_all = true;
    let mut ui = FakeUi::default();
    agent.run("earlier question", &mut ui).unwrap();
    // The mock always reports 100 tokens, so this is always nearly full.
    agent.num_ctx = 130;
    agent.run("the task", &mut ui).unwrap();

    let requests = requests.lock().unwrap();
    let sent = requests[41]["messages"].as_array().unwrap();
    assert!(sent.len() < 12, "{} messages", sent.len());
    assert_eq!(sent[0]["content"], "sys");
    assert_eq!(sent[1]["content"], "earlier question");
    let task = sent[2]["content"].as_str().unwrap();
    assert!(task.starts_with("the task\n\n[Your first steps"), "{task}");
    // Every result still follows its call, and the latest is there.
    for pair in sent[3..].chunks(2) {
        assert!(pair[0]["tool_calls"].is_array() && pair[1]["role"] == "tool");
    }
    let last = sent[sent.len() - 2].to_string();
    assert!(last.contains("true 39 "), "{last}");
}

#[test]
fn remembers_dropped_calls() {
    let dir = tempfile::tempdir().unwrap();
    let (client, _) = mock(Vec::new());
    let mut agent = agent(client, &dir);
    let mut task = Task::new(1, "the task".into());
    agent.messages.push(Message::new("user", "the task"));
    for i in 0..400 {
        let function = FunctionCall {
            name: "shell".into(),
            arguments: json!({"command": format!("make\n{i}")}),
        };
        let call = ToolCall { id: None, function };
        agent.messages.push(Message {
            tool_calls: vec![call.clone(), call.clone()],
            ..Message::new("assistant", "")
        });
        for _ in 0..2 {
            agent.messages.push(Message::tool_result(&call, "x".into()));
        }
    }
    while agent.drop_oldest(&mut task) {}
    // System prompt, task, and two steps of three messages.
    assert_eq!(agent.messages.len(), 8);
    let text = &agent.messages[1].content;
    assert!(
        text.ends_with("- shell make 397\n- shell make 397]"),
        "{text}"
    );
    assert!(text.len() < agent.num_ctx / 4 + 500, "only the latest");
}

#[test]
fn drops_old_tool_output_when_context_fills() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "x".repeat(900)).unwrap();
    let (client, requests) = mock(vec![
        reads(&["f"]),
        reads(&["f", "f", "f"]),
        says(""), // instead of a summary
        says(""), // and again
        says("done"),
    ]);
    let mut agent = agent(client, &dir);
    agent.num_ctx = 840;
    let mut ui = FakeUi::default();
    agent.run("go", &mut ui).unwrap();
    let requests = requests.lock().unwrap();
    let sent = &requests[4]["messages"];
    assert_eq!(sent[3]["content"], ELIDED);
    assert!(sent[5]["content"].as_str().unwrap().len() > 900);
    assert_eq!(ui.notes, 1);
}

#[test]
fn follows_rules() {
    let dir = tempfile::tempdir().unwrap();
    let shell = |command| calls("shell", json!({"command": command}));
    let write = |path| calls("write_file", json!({"path": path, "content": "x"}));
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::os::unix::fs::symlink(".git", dir.path().join("link")).unwrap();
    let (client, requests) = mock(vec![
        shell("git add a"),
        shell("git add b"),
        shell("git add b && touch pwned"),
        write("one"),
        write("two"),
        write(".git/hooks/pre-commit"),
        write("link/config"),
        shell("true; touch denied"),
        says("ok"),
    ]);
    let mut agent = agent(client, &dir);
    agent
        .rules
        .read("deny shell touch denied", &["shell"])
        .unwrap();
    let mut ui = FakeUi {
        allow: true,
        ..FakeUi::default()
    };
    agent.run("go", &mut ui).unwrap();
    // git add, the compound command, write_file, and both paths into .git.
    assert_eq!(ui.asked, 5);
    assert_eq!(ui.offered, None, "nothing can always allow writing to .git");
    let requests = requests.lock().unwrap();
    let last = requests[8]["messages"].as_array().unwrap().last().unwrap();
    let output = last["content"].as_str().unwrap();
    assert!(output.contains("deny shell touch denied"), "{output}");

    // Rules that deny hold even if everything else is approved.
    drop(requests);
    let (client, _) = mock(vec![shell("touch denied"), says("ok")]);
    agent.client = client;
    agent.approve_all = true;
    agent.run("go", &mut ui).unwrap();
    assert!(!dir.path().join("denied").exists());
}

#[test]
fn undo_restores_files_and_tells_the_model() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "old").unwrap();
    let edit = json!({"path": "f", "old_text": "old", "new_text": "new"});
    let (client, requests) = mock(vec![
        calls("edit_file", edit.clone()),
        says("done"),
        (500, "{}".into()),
        says("ok"),
        says("ok"),
    ]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi {
        allow: true,
        ..FakeUi::default()
    };
    agent.run("edit", &mut ui).unwrap();
    assert_eq!(std::fs::read(dir.path().join("f")).unwrap(), b"new");
    assert_eq!(agent.undo().unwrap().unwrap().restored.len(), 1);
    assert_eq!(std::fs::read(dir.path().join("f")).unwrap(), b"old");
    assert!(agent.undo().unwrap().is_none());

    // The notice survives a failed request, and is sent only once.
    agent.run("lost", &mut ui).unwrap_err();
    agent.run("next", &mut ui).unwrap();
    agent.run("last", &mut ui).unwrap();
    let requests = requests.lock().unwrap();
    let prompt =
        |i: usize| requests[i]["messages"].as_array().unwrap().last().unwrap()["content"].clone();
    assert_eq!(prompt(3), "[The user undid your changes to: f]\nnext");
    assert_eq!(prompt(4), "last");
}

#[test]
fn does_not_ask_about_calls_that_would_fail() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "text").unwrap();
    let (client, _) = mock(vec![
        calls("write_file", json!({"path": "f", "content": "x"})),
        calls(
            "edit_file",
            json!({"path": "f", "old_text": "no", "new_text": "x"}),
        ),
        calls("write_file", json!({"path": "../f", "content": "x"})),
        says("ok"),
    ]);
    let mut ui = FakeUi::default();
    agent(client, &dir).run("go", &mut ui).unwrap();
    assert_eq!(ui.asked, 0);
}

#[test]
fn terse_mode_saves_context() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "x".repeat(900)).unwrap();
    let read = || calls("read_file", json!({"path": "f"}));
    let tests = "for i in 1 2 3 4 5 6 7 8; do echo \"test a$i ... ok\"; done";
    let (client, requests) = mock(vec![
        read(),
        read(),
        read(),
        calls("shell", json!({"command": tests})),
        says("done"),
        says("bye"),
    ]);
    let mut agent = agent(client, &dir);
    agent.approve_all = true;
    agent.set_terse(Terse::On);
    let mut ui = FakeUi::default();
    agent.run("go", &mut ui).unwrap();
    assert!(agent.usage.saved > 200 && agent.usage.written == 50);
    agent.set_terse(Terse::Off);
    agent.run("go", &mut ui).unwrap();
    assert_eq!(agent.usage.saved, 0);

    let requests = requests.lock().unwrap();
    let content = |request: usize, message: usize| {
        requests[request]["messages"][message]["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(content(0, 0).starts_with("sys\n\nReply like smart caveman"));
    assert_eq!(content(4, 3).len(), 901);
    assert_eq!(content(4, 5), REPEATED);
    // Asking a third time means it really needs it.
    assert_eq!(content(4, 7).len(), 901 + REPEATED.len());
    assert!(content(4, 9).starts_with("[8 passing tests left out; read_file output:1"));
    assert_eq!(content(5, 0), "sys");
}

#[test]
fn points_out_repeated_results() {
    let dir = tempfile::tempdir().unwrap();
    let (client, _) = mock(Vec::new());
    let mut agent = agent(client, &dir);
    let mut result = |tool: &str, output: &str| {
        let output = agent.note_repeat(tool, output.into());
        agent.messages.push(Message {
            tool_name: Some(tool.into()),
            ..Message::new("tool", output.clone())
        });
        output.ends_with(REPEATED)
    };
    assert!(!result("read_file", "short\n"));
    assert!(!result("search", "short\n"), "another tool");
    assert!(result("read_file", "short\n"));
    assert!(result("read_file", "short\n"), "also after being told");
    for same in ["[no matches]", "error: cannot open file"] {
        assert!(!result("search", same));
        assert!(!result("search", same), "says nothing about the call");
    }
}

fn hooks(text: &str, agent: &mut Agent) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hooks.json"), text).unwrap();
    agent.hooks = hooks::load(dir.path(), &agent.ctx.root).unwrap();
    agent.approve_all = true;
}

#[test]
fn runs_hooks_after_edits() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "old").unwrap();
    let edit = json!({"path": "a.rs", "old_text": "old", "new_text": "new"});
    let (client, requests) = mock(vec![
        calls("edit_file", edit),
        calls("write_file", json!({"path": "b.md", "content": "x"})),
        calls("write_file", json!({"path": "c.rs", "content": "bad"})),
        says("ok"),
    ]);
    let mut agent = agent(client, &dir);
    // A formatter that also finds mistakes.
    let format = r#"[{"on": "edit", "files": ["*.rs"],
        "run": "echo >> \"$LLM_FILE\"; ! grep bad \"$LLM_FILE\""}]"#;
    hooks(format, &mut agent);
    agent.run("go", &mut FakeUi::default()).unwrap();

    let requests = requests.lock().unwrap();
    let output = |i: usize| {
        let messages = requests[i]["messages"].as_array().unwrap();
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(output(1).contains("changed the file"), "{}", output(1));
    assert_eq!(output(2), "wrote b.md (1 lines)");
    assert!(
        output(3).contains("failed]\nbad\n[exit code 1]"),
        "{}",
        output(3)
    );
    // What the formatter did is part of the edit.
    let read = |name| std::fs::read_to_string(dir.path().join(name)).unwrap();
    assert_eq!(read("a.rs"), "new\n");
    agent.undo().unwrap();
    assert_eq!(read("a.rs"), "old");
    assert!(!dir.path().join("c.rs").exists());
}

#[test]
fn an_answer_has_to_pass_the_hooks() {
    let dir = tempfile::tempdir().unwrap();
    thread::sleep(CLOCK_ERROR * 2);
    let write = |content| calls("write_file", json!({"path": "new", "content": content}));
    let (client, requests) = mock(vec![
        says("Nothing to do."),
        write("bad"),
        says("Done!"),
        write("good"),
        says("Now it is done."),
        write("bad"),
        says("Done again!"),
        says("You should write `good`."),
        says("I cannot fix it."),
    ]);
    let mut agent = agent(client, &dir);
    hooks(
        r#"[{"on": "finish", "run": "echo >> ../count; ! grep bad new"}]"#,
        &mut agent,
    );
    agent.hooks.finish[0] = agent.hooks.finish[0].replace("../count", "$PWD.count");
    let count = || std::fs::read_to_string(format!("{}.count", dir.path().display()));

    let mut ui = FakeUi::default();
    agent.run("look", &mut ui).unwrap();
    assert!(
        count().is_err(),
        "nothing changed, so there is nothing to check"
    );
    agent.run("change", &mut ui).unwrap();
    // The first claim was wrong, so the user never sees it.
    assert_eq!(ui.text, "Nothing to do.Now it is done.");
    let sent = requests.lock().unwrap()[3]["messages"].to_string();
    assert!(
        sent.contains("Not finished: ") && sent.contains("exit code 1"),
        "{sent}"
    );

    // If it gives up twice, that is the answer. The check does not run again.
    agent.run("again", &mut ui).unwrap();
    assert!(ui.text.ends_with("done.I cannot fix it."), "{}", ui.text);
    assert_eq!(count().unwrap().len(), 3);
    std::fs::remove_file(format!("{}.count", dir.path().display())).unwrap();
}

#[test]
fn summarizes_when_context_fills() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "x".repeat(900)).unwrap();
    let step = |i: usize| calls("read_file", json!({"path": "f", "limit": i}));
    let (client, requests) = mock(vec![
        step(1),
        step(2),
        says("<think>hm</think>f is full of x"),
        says("done"),
    ]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    agent.num_ctx = 400;
    agent.think = Some("high".into());
    agent.run("the task", &mut ui).unwrap();
    assert_eq!(ui.text, "done");
    assert_eq!(ui.notes, 1);

    let requests = requests.lock().unwrap();
    // The same beginning lets Ollama reuse its work.
    let ask = requests[2]["messages"].as_array().unwrap();
    assert_eq!(ask[..4], requests[1]["messages"].as_array().unwrap()[..4]);
    assert_eq!(ask.last().unwrap()["content"], SUMMARIZE);
    assert_eq!(requests[2]["think"], requests[1]["think"]);
    assert_eq!(requests[2]["tools"], requests[1]["tools"]);
    let sent = requests[3]["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 5, "system, summary, task, last step");
    assert_eq!(sent[1]["content"], format!("{SUMMARY}\nf is full of x"));
    let task = sent[2]["content"].as_str().unwrap();
    assert!(
        task.starts_with("the task\n\n[") && task.contains("- read_file"),
        "{task}"
    );
    assert!(!sent[3..].iter().any(|m| m["content"] == ELIDED));
}

#[test]
fn half_a_summary_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "x".repeat(900)).unwrap();
    let step = |i: usize| calls("read_file", json!({"path": "f", "limit": i}));
    let (status, cut_off) = says("f is full of");
    let cut_off = cut_off.replace("\"stop\"", "\"length\"");
    let (client, requests) = mock(vec![
        step(1),
        step(2),
        (status, cut_off),
        says("only x in f"),
        says("done"),
    ]);
    let mut agent = agent(client, &dir);
    agent.num_ctx = 400;
    agent.think = Some(json!("high"));
    let mut ui = FakeUi::default();
    agent.run("the task", &mut ui).unwrap();
    assert_eq!(ui.text, "done");
    let requests = requests.lock().unwrap();
    // The second attempt is the same, but without thinking.
    assert_eq!(requests[2]["think"], "high");
    assert_eq!(requests[3]["think"], false);
    assert_eq!(requests[2]["messages"], requests[3]["messages"]);
    let sent = requests[4].to_string();
    assert!(sent.contains("only x in f") && !sent.contains("full of"));
}

#[test]
fn what_the_user_said_survives_a_failed_summary() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "x".repeat(900)).unwrap();
    let (client, requests) = mock(vec![
        says("ok"),
        says("ok"),
        calls("read_file", json!({"path": "f"})),
        says(""), // instead of a summary
        says(""), // and again
        says("done"),
    ]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    let long = "long ".repeat(200);
    agent.run("The port is 7443.", &mut ui).unwrap();
    agent.run(&long, &mut ui).unwrap();
    agent.num_ctx = 400;
    agent.run("the task", &mut ui).unwrap();
    assert_eq!(ui.text, "okokdone");
    let requests = requests.lock().unwrap();
    let asked = requests[3]["messages"].as_array().unwrap();
    assert_eq!(asked.last().unwrap()["content"], SUMMARIZE);
    let sent = requests[5]["messages"].as_array().unwrap();
    assert_eq!(sent[1]["content"], "The port is 7443.");
    assert!(sent.iter().all(|m| m["content"] != long));
}

#[test]
fn counts_what_came_from_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let (status, body) = calls("list_files", json!({}));
    let cached = |n: usize| {
        let count = format!("\"prompt_eval_cached_count\":{n},\"prompt_eval_count\"");
        body.replace("\"prompt_eval_count\"", &count)
    };
    let (client, _) = mock(vec![
        (status, cached(0)),
        (status, cached(80)),
        says("done"),
        says("old Ollama"),
    ]);
    let mut agent = agent(client, &dir);
    agent.run("go", &mut FakeUi::default()).unwrap();
    assert_eq!(agent.usage.read, Some((180, 80)));
    agent.run("go", &mut FakeUi::default()).unwrap();
    assert_eq!(agent.usage.read, None);
}

#[test]
fn a_summary_is_never_dropped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "x".repeat(900)).unwrap();
    let step = |i: usize| calls("read_file", json!({"path": "f", "limit": i}));
    let (client, requests) = mock(vec![
        step(1),
        step(2),
        says("first summary"),
        step(3),
        says("second summary"),
        step(4),
        says(""), // This time it fails.
        says(""), // and again
        step(5),
        says("done"),
    ]);
    let mut agent = agent(client, &dir);
    agent.num_ctx = 400;
    let mut ui = FakeUi::default();
    agent.run("the task", &mut ui).unwrap();
    assert_eq!(ui.text, "done");

    let requests = requests.lock().unwrap();
    assert!(
        requests[4]["messages"]
            .to_string()
            .contains("first summary")
    );
    let last = requests[9]["messages"].as_array().unwrap();
    assert_eq!(last[1]["content"], format!("{SUMMARY}\nsecond summary"));
    assert!(last[2]["content"].as_str().unwrap().starts_with("the task"));
    assert!(!requests[9].to_string().contains("first summary"));
    assert_eq!(last.last().unwrap()["role"], "tool");
}

#[test]
fn results_are_not_removed_unseen() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "b", "c", "d"] {
        std::fs::write(dir.path().join(name), name.repeat(400)).unwrap();
    }
    let (client, requests) = mock(vec![
        reads(&["a", "b", "c", "d"]),
        reads(&["c", "d"]),
        says("a and b"),
        says("done"),
    ]);
    let mut agent = agent(client, &dir);
    agent.num_ctx = 400;
    agent.run("go", &mut FakeUi::default()).unwrap();

    let requests = requests.lock().unwrap();
    let results = |i: usize| -> Vec<char> {
        let messages = requests[i]["messages"].as_array().unwrap();
        let step = messages.iter().rposition(|m| m["role"] == "assistant");
        messages[step.unwrap() + 1..]
            .iter()
            .map(|m| m["content"].as_str().unwrap().chars().next().unwrap())
            .collect()
    };
    assert_eq!(results(1), ['a', 'b', '[', '[']);
    // Then a and b are summarized, but not c and d.
    assert!(requests[2]["messages"].to_string().contains("aaaa"));
    assert_eq!(results(3), ['c', 'd']);
    let sent = requests[3]["messages"].to_string();
    assert!(sent.contains("a and b") && !sent.contains("aaaa"), "{sent}");
}

#[test]
fn points_out_after_a_search_that_pages_can_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let searxng = listener.local_addr().unwrap().to_string();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, mut data, mut buf) = (stream.unwrap(), Vec::new(), [0; 4096]);
            while !data.ends_with(b"format=json") {
                let n = stream.read(&mut buf).unwrap();
                data.extend_from_slice(&buf[..n]);
            }
            let body = r#"{"results":[{"title":"T","url":"https://a.b/","content":"C"}]}"#;
            let head = "HTTP/1.1 200 X\r\nconnection: close\r\ncontent-length:";
            write!(stream, "{head} {}\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let search = || calls("web_search", json!({"query": "x"}));
    let (client, requests) = mock(vec![search(), says("ok"), search(), says("ok")]);
    let mut agent = agent(client, &dir);
    agent.approve_all = true;
    agent.ctx.searxng = searxng;
    agent.run("one", &mut FakeUi::default()).unwrap();
    agent.tools.retain(|tool| tool.name != "web_fetch");
    agent.run("two", &mut FakeUi::default()).unwrap();
    let requests = requests.lock().unwrap();
    let result = |i: usize| {
        let messages = requests[i]["messages"].as_array().unwrap();
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(result(1).ends_with(SEARCH_HINT), "{}", result(1));
    assert!(!result(3).contains("web_fetch"), "{}", result(3));
}

#[test]
fn points_out_that_urls_can_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let (client, requests) = mock(vec![says("ok"), says("ok"), says("ok")]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    agent.run("read https://a.b/", &mut ui).unwrap();
    agent.run("read a.b", &mut ui).unwrap();
    agent.tools.retain(|tool| tool.name != "web_fetch");
    agent.run("read https://a.b/", &mut ui).unwrap();
    let sent = requests.lock().unwrap()[2]["messages"].clone();
    assert_eq!(sent[1]["content"], format!("read https://a.b/{URL_HINT}"));
    assert_eq!(sent[3]["content"], "read a.b");
    assert_eq!(sent[5]["content"], "read https://a.b/");
}

#[test]
fn compacts_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let (client, requests) = mock(vec![
        says("one is done"),
        says("two is done"),
        says("three"),
        says("A summary."),
        says("four"),
        calls("shell", json!({"command": "true"})),
    ]);
    let mut agent = agent(client, &dir);
    let mut ui = FakeUi::default();
    assert!(!agent.compact(&mut ui), "nothing there yet");
    for prompt in ["1", "2", "3"] {
        agent.run(prompt, &mut ui).unwrap();
    }
    assert!(agent.compact(&mut ui));
    agent.run("4", &mut ui).unwrap();
    let sent = requests.lock().unwrap()[4]["messages"].clone();
    let texts: Vec<&str> = sent.as_array().unwrap()[2..]
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["1", "2", "two is done", "3", "three", "4"]);
    // Without a summary, the conversation stays as it was.
    let before = agent.messages.len();
    assert!(!agent.compact(&mut ui), "the model did something else");
    assert_eq!(agent.messages.len(), before);
}

#[test]
fn continues_a_saved_session() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "text").unwrap();
    let (client, requests) = mock(vec![
        calls("read_file", json!({"path": "f"})),
        (500, "{}".into()),
        says("ok"),
        says("new"),
    ]);
    let mut first = agent(client.clone(), &dir);
    first.session = Some(session::new_path(sessions.path(), &first.ctx.root));
    // The connection breaks in the middle of the work.
    first
        .run("the task\nin detail", &mut FakeUi::default())
        .unwrap_err();
    let root = first.ctx.root.clone();
    let mut found = session::list(sessions.path(), Some(&root));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].state.title, "the task");

    let mut second = agent(client, &dir);
    second.resume(found.remove(0));
    second.run("go on", &mut FakeUi::default()).unwrap();
    {
        let requests = requests.lock().unwrap();
        let sent = requests[2]["messages"].as_array().unwrap();
        assert_eq!(sent[..4], requests[1]["messages"].as_array().unwrap()[..4]);
        assert_eq!(sent[4]["content"], format!("{RESUMED}go on"));
    }
    assert_eq!(session::list(sessions.path(), Some(&root)).len(), 1);

    second.clear();
    second.run("another", &mut FakeUi::default()).unwrap();
    let titles: Vec<_> = session::list(sessions.path(), Some(&root))
        .into_iter()
        .map(|s| s.state.title.into_owned())
        .collect();
    assert_eq!(titles.len(), 2);
    assert!(titles.contains(&"another".into()));
}

/// An answer with this probability of "yes".
fn confident(yes: f64) -> (u16, String) {
    let tokens = json!([
        {"token": "Yes", "logprob": yes.ln()},
        {"token": "No", "logprob": (1.0 - yes).ln()},
    ]);
    let reply = json!({
        "message": {"role": "assistant", "content": "Yes"},
        "logprobs": [{"token": "Yes", "logprob": 0.0, "top_logprobs": tokens}],
        "done": true,
    });
    (200, reply.to_string())
}

#[test]
fn acts_without_asking_only_when_confident() {
    let dir = tempfile::tempdir().unwrap();
    let write = |f| calls("write_file", json!({"path": f, "content": "x"}));
    // Whether the user asked for it, whether it does more, and has a mistake.
    let checks = |bad: f64| [confident(0.99), confident(bad), confident(0.01)];
    let mut replies = vec![write("sure"), confident(0.96)];
    replies.extend(checks(0.01));
    replies.extend([write("unsure"), confident(0.94)]);
    replies.extend(checks(0.01));
    replies.extend([write("excessive"), confident(0.96)]);
    replies.extend(checks(0.9999));
    replies.extend([
        write("wrong"),
        confident(0.1), // The checks are not worth asking.
        write("silent"),
        says("Yes"), // Without a probability.
        write("failed"),
        (500, "{}".into()),
        write(".git/hooks/pre-commit"), // Always asks, so the model does not matter.
        says("done"),
    ]);
    let (client, requests) = mock(replies);
    let mut agent = agent(client, &dir);
    agent.confidence = Some(0.95);
    let mut ui = FakeUi::default();
    agent.run("go", &mut ui).unwrap();
    assert_eq!((ui.asked, ui.text.as_str()), (6, "done"));
    let mut files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|f| f.unwrap().file_name())
        .collect();
    files.sort();
    assert_eq!(files, ["sure"]);

    let requests = requests.lock().unwrap();
    let question = &requests[1];
    assert_eq!(question["logprobs"], true);
    assert_eq!(question["tools"], json!([]), "Ollama rejects both together");
    assert_eq!(question["options"]["num_ctx"], 16384);
    // Last, after the examples.
    let messages = question["messages"].as_array().unwrap();
    let text = messages.last().unwrap()["content"].as_str().unwrap();
    assert!(
        text.contains("request:\ngo\n") && text.contains("path: sure"),
        "{text}"
    );
    assert!(
        !requests[5]["messages"]
            .to_string()
            .contains("Is this action right")
    );
    assert!(requests[5].get("logprobs").is_none());
}

#[test]
fn rules_come_before_confidence() {
    let dir = tempfile::tempdir().unwrap();
    let write = |f| calls("write_file", json!({"path": f, "content": "x"}));
    let (client, _) = mock(vec![write("allowed"), write("denied"), says("done")]);
    let mut agent = agent(client, &dir);
    agent.confidence = Some(0.5);
    agent
        .rules
        .allow
        .push(Rule::parse("write_file allowed", &["write_file"]).unwrap());
    agent
        .rules
        .deny
        .push(Rule::parse("write_file denied", &["write_file"]).unwrap());
    let mut ui = FakeUi::default();
    agent.run("go", &mut ui).unwrap();
    assert_eq!((ui.asked, ui.text.as_str()), (0, "done"));
    assert!(dir.path().join("allowed").exists() && !dir.path().join("denied").exists());
}
