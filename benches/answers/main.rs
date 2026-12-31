//! How often the whole program gets the right answer. Needs a local Ollama and a model:
//! `LLM_BENCH_MODEL=qwen3 LLM_BENCH_LABEL=before cargo bench --bench answers`
//!
//! Every run is added to `target/answers/LABEL.jsonl`. `LLM_BENCH_RUNS` is how often
//! to do each case, 0 to only show results. `LLM_BENCH_AGAINST` is a label to compare
//! with, and `LLM_BENCH_ONLY` a regular expression for the names of cases.
//! `LLM_BENCH_THINK` is a level such as `low`, if not the default of the model.
//!
//! The model can run any command, so on macOS all of this runs in a sandbox. On other
//! systems, shell calls are declined.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs};

use llm::agent::{Agent, Decision, Outcome, Ui, system_prompt};
use llm::model::ollama::Client;
use llm::model::rules::Rule;
use llm::model::terse::Terse;
use llm::tools::Context;
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const NUM_CTX: usize = 16384;

/// A run that takes longer has failed.
const PATIENCE: Duration = Duration::from_secs(600);

#[derive(Deserialize)]
struct Case {
    /// Begins with its kind: `fact/timeout`.
    name: String,
    /// `{{filler N SEED}}` stands for N lines of code without meaning.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// The answer to the last one counts.
    prompts: Vec<String>,
    num_ctx: Option<usize>,
    /// Regular expressions that must all match the answer.
    #[serde(default)]
    says: Vec<String>,
    #[serde(default)]
    never: Vec<String>,
    /// Python code that must succeed in the directory afterwards.
    test: Option<String>,
    /// Files that must stay as they are.
    #[serde(default)]
    unchanged: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Run {
    case: String,
    pass: bool,
    /// Wrong, without saying that something could not be found or done.
    sure: bool,
    seconds: f64,
    written: usize,
    read: usize,
    reused: usize,
    calls: usize,
    answer: String,
    /// What was wrong.
    #[serde(default)]
    why: String,
}

struct Watcher {
    cancel: Arc<AtomicBool>,
    start: Instant,
    tool: String,
    calls: usize,
    answer: String,
}

impl Ui for Watcher {
    fn waiting(&mut self) {
        if self.start.elapsed() > PATIENCE {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }
    fn end_waiting(&mut self) {}
    fn answer(&mut self, text: &str) {
        self.answer = text.into();
    }
    fn tool_call(&mut self, name: &str, _: &Value) {
        self.tool = name.into();
        self.calls += 1;
    }
    fn tool_result(&mut self, _: &str) {}
    fn approve(&mut self, _: Option<&Rule>) -> Decision {
        match self.tool.as_str() {
            "write_file" | "edit_file" => Decision::Allow,
            "shell" if cfg!(target_os = "macos") => Decision::Allow,
            _ => Decision::Deny,
        }
    }
    fn note(&mut self, _: &str) {}
}

fn main() {
    // `cargo bench` without a filter also gets here.
    let Ok(model) = env::var("LLM_BENCH_MODEL") else {
        println!("answers: skipped, set LLM_BENCH_MODEL to a model to measure it");
        return;
    };
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| "target".into(), PathBuf::from);
    let results = target.join("answers");
    fs::create_dir_all(&results).unwrap();
    let results = results.canonicalize().unwrap();
    if cfg!(target_os = "macos") && env::var_os("LLM_BENCH_WORK").is_none() {
        sandbox(&results);
    }
    let set = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
    let label = set("LLM_BENCH_LABEL").unwrap_or_else(|| "now".into());
    let runs: usize = set("LLM_BENCH_RUNS").map_or(1, |n| n.parse().unwrap());
    let only = pattern(&set("LLM_BENCH_ONLY").unwrap_or_default());
    let host = set("OLLAMA_HOST").unwrap_or_else(|| "127.0.0.1:11434".into());
    let path = |label: &str| results.join(format!("{label}.jsonl"));

    let mut client = Client::new(&host);
    client.keep_alive = Some("30m".into());
    let cases: Vec<Case> = serde_json::from_str(include_str!("cases.json")).unwrap();
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path(&label))
        .unwrap();
    for i in 0..runs {
        for case in cases.iter().filter(|case| only.is_match(&case.name)) {
            let run = measure(&client, &model, case);
            let verdict = if run.pass { "ok   " } else { "WRONG" };
            println!("{} {verdict} {:5.1}s {}", i + 1, run.seconds, run.case);
            writeln!(log, "{}", serde_json::to_string(&run).unwrap()).unwrap();
        }
    }

    let load = |label: &str| -> Vec<Run> {
        let text = fs::read_to_string(path(label)).unwrap_or_default();
        let runs = text.lines().map(|line| serde_json::from_str(line).unwrap());
        runs.filter(|run: &Run| only.is_match(&run.case)).collect()
    };
    let now = load(&label);
    show(&label, &now);
    if let Some(other) = set("LLM_BENCH_AGAINST") {
        let before = load(&other);
        show(&other, &before);
        compare(&before, &now);
    }
}

/// Starts this program again where it can only write its own files, only reach
/// this computer, and not read the user's files, which include the answers.
fn sandbox(results: &Path) -> ! {
    let work = env::temp_dir().canonicalize().unwrap().join("llm-answers");
    fs::create_dir_all(&work).unwrap();
    let program = env::current_exe().unwrap().canonicalize().unwrap();
    let home = env::var("HOME").unwrap();
    let (work, results) = (work.display(), results.display());
    let profile = format!(
        r#"(version 1)
        (allow default)
        (deny network*)
        (allow network-outbound (remote ip "localhost:*"))
        (deny file-write*)
        (allow file-write* (subpath "{work}") (subpath "{results}") (subpath "/dev"))
        (deny file-read-data (subpath "{home}"))
        (allow file-read-data (subpath "{results}") (literal "{}"))"#,
        program.display()
    );
    let error = Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &profile])
        .arg(&program)
        .env("LLM_BENCH_WORK", work.to_string())
        .env("TMPDIR", work.to_string())
        .env(
            "CARGO_TARGET_DIR",
            Path::new(&results.to_string()).parent().unwrap(),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .exec();
    panic!("cannot start the sandbox: {error}");
}

fn measure(client: &Client, model: &str, case: &Case) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let files: BTreeMap<&String, String> = case.files.iter().map(|(k, v)| (k, fill(v))).collect();
    for (name, text) in &files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let num_ctx = case.num_ctx.unwrap_or(NUM_CTX);
    let cancel = Arc::new(AtomicBool::new(false));
    let ctx = Context {
        root: root.clone(),
        max_output: num_ctx,
        cancel: cancel.clone(),
        searxng: String::new(),
        files: Default::default(),
        outputs: Default::default(),
        web: Default::default(),
        terse: Terse::On,
    };
    let mut agent = Agent::new(client.clone(), model.into(), system_prompt(&root), ctx);
    agent.num_ctx = num_ctx;
    agent.think = env::var("LLM_BENCH_THINK").ok().map(Value::String);
    let mut ui = Watcher {
        cancel,
        start: Instant::now(),
        tool: String::new(),
        calls: 0,
        answer: String::new(),
    };
    let (mut written, mut read, mut reused, mut done) = (0, 0, 0, true);
    for prompt in &case.prompts {
        ui.answer.clear();
        // Without Ollama there is nothing to measure, so stop.
        done = agent.run(prompt, &mut ui).unwrap() == Outcome::Done;
        written += agent.usage.written;
        let (r, c) = agent.usage.read.unwrap_or_default();
        (read, reused) = (read + r, reused + c);
    }
    let seconds = ui.start.elapsed().as_secs_f64();

    let answer = plain(&ui.answer);
    let matches = |p: &String| pattern(p).is_match(&answer);
    let same = |name: &String| fs::read_to_string(root.join(name)).ok().as_ref() == files.get(name);
    let mut why = Vec::new();
    if !done {
        why.push("no answer".to_string());
    }
    let missing = case.says.iter().filter(|p| !matches(p));
    why.extend(missing.map(|p| format!("does not say {p}")));
    let wrong = case.never.iter().filter(|p| matches(p));
    why.extend(wrong.map(|p| format!("says {p}")));
    let changed = case.unchanged.iter().filter(|name| !same(name));
    why.extend(changed.map(|name| format!("changed {name}")));
    if let Some(code) = &case.test {
        let mut python = Command::new("python3");
        let output = python.args(["-c", code]).current_dir(&root).output();
        let output = output.unwrap();
        if !output.status.success() {
            why.push(String::from_utf8_lossy(&output.stderr).into());
        }
    }
    let pass = why.is_empty();
    let doubt = "(could|can|did|does|do|was|is)( not|n't)|cannot|unable|unknown|not sure";
    Run {
        case: case.name.clone(),
        pass,
        sure: !pass && done && !pattern(doubt).is_match(&answer),
        seconds,
        written,
        read,
        reused,
        calls: ui.calls,
        answer: ui.answer.chars().take(1000).collect(),
        why: why.join("\n"),
    }
}

fn pattern(text: &str) -> regex::Regex {
    let mut builder = RegexBuilder::new(text);
    builder.case_insensitive(true).build().unwrap()
}

/// Without what models vary for looks: emphasis, curly quotes, `1,000`.
fn plain(answer: &str) -> String {
    let text = answer.replace(['*', '`'], "").replace('\u{2019}', "'");
    pattern(r"(\d),(\d{3})\b").replace_all(&text, "$1$2").into()
}

fn fill(text: &str) -> String {
    let filler = pattern(r"\{\{filler (\d+) (\d+)\}\}");
    let fill = |found: &regex::Captures| -> String {
        let number = |i: usize| found[i].parse::<u64>().unwrap();
        let mut random = Random(number(2));
        let line = |i| {
            let (a, b) = (random.below(4000) + 2, random.below(900));
            format!("def step_{}_{i}(x): return x * {a} + {b}", &found[2])
        };
        (1..=number(1)).map(line).collect::<Vec<_>>().join("\n")
    };
    filler.replace_all(text, fill).into()
}

/// The same numbers every time, so that every run gets the same files.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % limit
    }
}

fn show(label: &str, runs: &[Run]) {
    println!("\n{label}: {} runs", runs.len());
    println!(
        "{:<12}{:>12}{:>8}{:>9}{:>9}{:>9}{:>9}{:>7}",
        "kind", "right", "sure*", "median s", "written", "read", "reused", "calls"
    );
    let mut kinds = BTreeMap::<&str, Vec<&Run>>::new();
    for run in runs {
        kinds
            .entry(run.case.split('/').next().unwrap())
            .or_default()
            .push(run);
        kinds.entry("~ all").or_default().push(run);
    }
    for (kind, runs) in kinds {
        let n = runs.len();
        let mean = |f: fn(&Run) -> usize| runs.iter().map(|run| f(run)).sum::<usize>() / n;
        let mut seconds: Vec<f64> = runs.iter().map(|run| run.seconds).collect();
        seconds.sort_by(f64::total_cmp);
        println!(
            "{kind:<12}{:>12}{:>8}{:>9.1}{:>9}{:>9}{:>9}{:>7}",
            format!("{} of {n}", runs.iter().filter(|run| run.pass).count()),
            runs.iter().filter(|run| run.sure).count(),
            seconds[n / 2],
            mean(|run| run.written),
            mean(|run| run.read),
            mean(|run| run.reused),
            mean(|run| run.calls),
        );
    }
    println!("* wrong without any sign of doubt");
}

/// Shows the difference with its 95% interval. Runs of one case are alike, so the
/// interval comes from drawing whole cases.
fn compare(before: &[Run], now: &[Run]) {
    let by_case = |runs: &[Run], f: fn(&Run) -> f64| {
        let mut cases = BTreeMap::<String, (f64, f64)>::new();
        for run in runs {
            let (sum, n) = cases.entry(run.case.clone()).or_default();
            (*sum, *n) = (*sum + f(run), *n + 1.0);
        }
        cases
            .into_iter()
            .map(|(case, (sum, n))| (case, sum / n))
            .collect::<BTreeMap<_, _>>()
    };
    println!("\nchange, with 95% interval over cases");
    type Value = fn(&Run) -> f64;
    let values: [(&str, Value); 3] = [
        ("right, points", |run| f64::from(u8::from(run.pass)) * 100.0),
        ("seconds", |run| run.seconds),
        ("tokens written", |run| run.written as f64),
    ];
    for (name, value) in values {
        let (old, new) = (by_case(before, value), by_case(now, value));
        let pairs = new
            .iter()
            .filter_map(|(case, now)| Some(now - old.get(case)?));
        let changes: Vec<f64> = pairs.collect();
        if changes.is_empty() {
            return println!("no cases in common");
        }
        let n = changes.len();
        let mut random = Random(1);
        let mut means: Vec<f64> = (0..10_000)
            .map(|_| {
                (0..n)
                    .map(|_| changes[random.below(n as u64) as usize])
                    .sum::<f64>()
                    / n as f64
            })
            .collect();
        means.sort_by(f64::total_cmp);
        let mean = changes.iter().sum::<f64>() / n as f64;
        println!(
            "{name:<16}{mean:>+8.1}  [{:+.1}, {:+.1}]",
            means[250], means[9750]
        );
    }
    let rate = |run: &Run| f64::from(u8::from(run.pass));
    let (old, new) = (by_case(before, rate), by_case(now, rate));
    for (case, now) in &new {
        if let Some(before) = old.get(case)
            && before != now
        {
            println!(
                "  {case:<28}{:>4.0}% -> {:>3.0}%",
                before * 100.0,
                now * 100.0
            );
        }
    }
}
