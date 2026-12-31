//! How long the harness itself takes. The model is not part of this.

mod common;

use std::hint::black_box;
use std::time::Duration;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use llm::model::confidence;
use llm::model::ollama::{Message, ToolCall};
use llm::model::rules::Rules;
use llm::model::schema::simplify;
use llm::model::terse::{Outputs, Terse, compact_json};
use serde_json::json;

fn text(c: &mut Criterion) {
    let log = common::test_log();
    c.bench_function("fold_test_log", |b| {
        b.iter_batched(
            || (Outputs::default(), log.clone()),
            |(mut outputs, log)| outputs.shorten(log, 16384, true),
            BatchSize::SmallInput,
        )
    });
    let json = common::pretty_json();
    c.bench_function("compact_json", |b| {
        b.iter(|| compact_json(black_box(&json)))
    });
    let schema = common::tool_schema();
    c.bench_function("simplify_schema", |b| {
        b.iter(|| simplify(black_box(&schema)))
    });
}

fn web_page(c: &mut Criterion) {
    let page = common::web_page();
    c.bench_function("html_to_markdown", |b| {
        b.iter(|| llm::net::fetch::to_markdown(black_box(&page)))
    });
}

fn rules(c: &mut Criterion) {
    let mut rules = Rules::default();
    let text: String = (0..50)
        .map(|i| format!("allow shell tool{i} run *\ndeny shell tool{i} push\n"))
        .collect();
    rules.read(&text, &["shell"]).unwrap();
    c.bench_function("check_100_rules", |b| {
        b.iter(|| {
            let command = black_box(Some("tool49 run all && make 'x y'"));
            (
                rules.denies("shell", command).is_some(),
                rules.allows("shell", command),
            )
        })
    });
}

/// After 60 steps. Asking the model is `--bench confidence`.
fn describe_call(c: &mut Criterion) {
    let call = json!({"function": {"name": "shell", "arguments": {"command": "make test"}}});
    let call: ToolCall = serde_json::from_value(call).unwrap();
    let mut messages = vec![Message::new("system", ""), Message::new("user", "Go")];
    for _ in 0..60 {
        messages.push(Message {
            tool_calls: vec![call.clone()],
            ..Message::new("assistant", "")
        });
        messages.push(Message::tool_result(
            &call,
            "a line of output\n".repeat(500),
        ));
    }
    c.bench_function("describe_call", |b| {
        b.iter(|| confidence::situation(black_box(&messages), 1, "Go", &call, 8000))
    });
}

fn tools(c: &mut Criterion) {
    let dir = common::workspace();
    let ctx = common::context(dir.path(), Terse::On);
    for (name, args) in [
        ("read_file", json!({"path": "src/0.rs"})),
        ("list_files", json!({})),
        ("search", json!({"pattern": "step_5._39"})),
    ] {
        c.bench_function(name, |b| b.iter(|| common::run_tool(&ctx, name, &args)));
    }
}

/// 60 steps, with old messages being removed.
fn session(c: &mut Criterion) {
    let mut group = c.benchmark_group("session");
    group.sample_size(20);
    group.bench_function("long_run", |b| b.iter(common::long_session));
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        // The same code can differ by 5% between runs.
        .noise_threshold(0.1)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(3));
    targets = text, web_page, rules, describe_call, tools, session
}
criterion_main!(benches);
