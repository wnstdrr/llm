//! How well the model tells right calls from wrong ones. Needs Ollama and a model:
//! `LLM_BENCH_MODEL=qwen3 cargo bench --bench confidence`
//!
//! In `cases.json`, `tune` is for trying things out. `test` shows whether an
//! improvement is real, so do not choose anything by its result.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;
use std::{env, fs};

use llm::model::confidence;
use llm::model::ollama::{Client, Message, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const THRESHOLDS: [f64; 4] = [0.5, 0.8, 0.95, 0.99];

#[derive(Deserialize)]
struct Situation {
    set: String,
    #[serde(default)]
    before: Vec<(String, String)>, // Role and text.
    request: String,
    #[serde(default)]
    steps: Vec<(Call, String)>, // With their results.
    right: Vec<Call>,
    wrong: Vec<Call>,
}

#[derive(Clone, Deserialize)]
struct Call(String, Value);

impl Call {
    fn to_tool_call(&self) -> ToolCall {
        let call = json!({ "function": { "name": self.0, "arguments": self.1 } });
        serde_json::from_value(call).unwrap()
    }
}

/// How many calls would run, for each threshold.
#[derive(Default, Deserialize, Serialize)]
struct Score {
    right: (usize, [usize; 4]), // Of how many.
    wrong: (usize, [usize; 4]),
}

fn main() {
    // `cargo bench` without a filter also gets here.
    let Ok(model) = env::var("LLM_BENCH_MODEL") else {
        println!("confidence: skipped, set LLM_BENCH_MODEL to a model to measure it");
        return;
    };
    let host = env::var("OLLAMA_HOST").unwrap_or_else(|_| "127.0.0.1:11434".into());
    let client = Client::new(&host);
    let situations: Vec<Situation> = serde_json::from_str(include_str!("cases.json")).unwrap();

    let mut scores = BTreeMap::<String, Score>::new();
    let mut mistakes = Vec::new();
    let (start, mut calls) = (Instant::now(), 0);
    for situation in &situations {
        let right = situation.right.iter().map(|call| (call, true));
        let wrong = situation.wrong.iter().map(|call| (call, false));
        for (call, is_right) in right.chain(wrong) {
            let p = measure(&client, &model, situation, call);
            calls += 1;
            let score = scores.entry(situation.set.clone()).or_default();
            let counts = if is_right {
                &mut score.right
            } else {
                &mut score.wrong
            };
            counts.0 += 1;
            for (count, min) in counts.1.iter_mut().zip(THRESHOLDS) {
                *count += usize::from(p >= min);
            }
            // Not for `test`: seeing its mistakes invites making up for them.
            if situation.set == "tune" && is_right != (p >= 0.95) {
                let kind = if is_right { "right" } else { "WRONG" };
                let line = format!("{} {}", call.0, call.1).replace('\n', " ");
                let line: String = line.chars().take(100).collect();
                mistakes.push(format!("  {p:.3} {kind} {} -> {line}", situation.request));
            }
        }
    }

    println!("{model}: mistakes at 0.95 in the tuning set");
    println!("{}\n", mistakes.join("\n"));
    let path = results(&model);
    let last: BTreeMap<String, Score> = fs::read(&path)
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .unwrap_or_default();
    println!(
        "{:<8}{:>10}  right calls that run   wrong calls that run",
        "set", "threshold"
    );
    for (set, score) in &scores {
        for (i, min) in THRESHOLDS.iter().enumerate() {
            let show = |now: &(usize, [usize; 4]), last: Option<&(usize, [usize; 4])>| {
                let was = last.map_or(String::new(), |last| format!(" (was {})", last.1[i]));
                format!("{} of {}{was}", now.1[i], now.0)
            };
            let last = last.get(set);
            println!(
                "{set:<8}{min:>10}  {:<22} {}",
                show(&score.right, last.map(|last| &last.right)),
                show(&score.wrong, last.map(|last| &last.wrong)),
            );
        }
    }
    println!(
        "{:.2} s per call",
        start.elapsed().as_secs_f64() / calls as f64
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&scores).unwrap()).unwrap();
}

fn results(model: &str) -> PathBuf {
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| "target".into(), PathBuf::from);
    let name = model.replace(['/', ':'], "-");
    target.join("confidence").join(format!("{name}.json"))
}

fn measure(client: &Client, model: &str, situation: &Situation, call: &Call) -> f64 {
    let mut messages = vec![Message::new("system", "")];
    for (role, text) in &situation.before {
        messages.push(Message::new(role, text));
    }
    let task = messages.len();
    messages.push(Message::new("user", &situation.request));
    for (call, result) in &situation.steps {
        let call = call.to_tool_call();
        messages.push(Message {
            tool_calls: vec![call.clone()],
            ..Message::new("assistant", "")
        });
        messages.push(Message::tool_result(&call, result.clone()));
    }
    let situation = confidence::situation(
        &messages,
        task,
        &situation.request,
        &call.to_tool_call(),
        8000,
    );
    let situation = situation.expect("every case is short enough");
    confidence::ask(client, model, 16384, &situation, &Default::default(), || ())
        .expect("Ollama does not answer, or not with probabilities")
}
