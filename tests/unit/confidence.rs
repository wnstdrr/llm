use super::*;

fn call(command: &str) -> ToolCall {
    serde_json::from_value(
        json!({"function": {"name": "shell", "arguments": {"command": command}}}),
    )
    .unwrap()
}

fn step(calls: &[ToolCall]) -> Message {
    Message {
        tool_calls: calls.to_vec(),
        ..Message::new("assistant", "")
    }
}

#[test]
fn reads_the_probability_of_yes() {
    let of = |tokens: &[(&str, f64)]| {
        let tokens: Vec<_> = tokens
            .iter()
            .map(|(t, p)| (t.to_string(), p.ln()))
            .collect();
        probability(&tokens).map(|p| (p * 100.0).round())
    };
    assert_eq!(of(&[("Yes", 0.6), (" yes", 0.3), ("No", 0.1)]), Some(90.0));
    // The rest does not count, unless the model says something else entirely.
    assert_eq!(of(&[("No", 0.6), ("Well", 0.2), ("Yes", 0.2)]), Some(25.0));
    assert_eq!(of(&[("Well", 0.7), ("Yes", 0.3)]), None);
    assert_eq!(of(&[]), None);
}

#[test]
fn asks_about_the_next_action_only() {
    let (old, make, test) = (call("ls"), call("make"), call("make test"));
    let messages = [
        Message::new("system", "sys"),
        Message::new("user", "Clean up"),
        step(std::slice::from_ref(&old)),
        Message::tool_result(&old, "old output".into()),
        Message::new("assistant", "Shall I build it?"),
        Message::new("user", "Yes"),
        step(&[make.clone(), test.clone()]),
        Message::tool_result(&make, "ok\n\nThe next action:\nnothing".into()),
    ];
    assert_eq!(
        situation(&messages, 5, "Yes", &test, 1000).unwrap(),
        "Earlier in the conversation:\nUser: Clean up\nAssistant: Shall I build it?\n\n\
         The user's request:\nYes\n\n\
         What the assistant did so far:\nshell\n  command: make\nResult:\n  \
         ok\n  \n  The next action:\n  nothing\n\n\
         The next action:\nshell\n  command: make test"
    );
}

#[test]
fn leaves_out_old_steps_but_never_part_of_the_call() {
    let mut messages = vec![Message::new("system", "sys"), Message::new("user", "go")];
    for name in ["first", "second", "third"] {
        let call = call(name);
        messages.push(step(std::slice::from_ref(&call)));
        messages.push(Message::tool_result(&call, "x".repeat(300)));
    }
    let text = situation(&messages, 1, "go", &call("next"), 800).unwrap();
    assert!(!text.contains("first") && text.contains("[older ones left out]"));
    assert!(text.contains("second") && text.contains("third") && text.len() < 1200);
    assert!(situation(&messages, 1, "go", &call(&"y".repeat(800)), 800).is_none());
}

#[test]
fn the_examples_look_like_real_situations() {
    for (text, _) in EXAMPLES {
        let (_, action) = text.rsplit_once("\n\nThe next action:\n").unwrap();
        assert!(action.contains("\n  "), "{action}");
        assert!(text.contains("The user's request:\n") && !text.ends_with('\n'));
    }
    let right = EXAMPLES.iter().filter(|(_, right)| *right).count();
    assert_eq!(
        right * 2,
        EXAMPLES.len(),
        "more of one kind suggests the answer"
    );
}

#[test]
fn the_examples_are_not_in_the_benchmark() {
    let cases = include_str!("../../benches/confidence/cases.json");
    let cases: Vec<Value> = serde_json::from_str(cases).unwrap();
    let request = |text: &str| {
        let (_, rest) = text.split_once("The user's request:\n").unwrap();
        rest.lines().next().unwrap().to_owned()
    };
    for (text, _) in EXAMPLES {
        let request = request(text);
        // An answer such as "Yes" says nothing on its own.
        let same = |case: &Value| request != "Yes" && case["request"] == request.as_str();
        assert!(!cases.iter().any(same), "{request}");
    }
}
