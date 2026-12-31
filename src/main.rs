use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, ValueEnum};
use rustyline::error::ReadlineError;
use rustyline::{Behavior, Config, DefaultEditor};
use serde_json::Value;

use llm::agent::{Agent, Decision, Outcome, Ui, system_prompt};
use llm::model::ollama::Client;
use llm::model::rules::{Rule, Rules};
use llm::model::terse::Terse;
use llm::{config, io::hooks, mcp, model::session, tools};

const HELP: &str = "\
/model [name]  show installed models, or switch to one
/undo          undo the file edits of the last request (not shell commands)
/tools         list the tools the model can call
/rules         list what is allowed or denied without asking
/confidence [n] show or set how confident the model must be to act without asking
/terse [on|off] show or set whether to save tokens
/compact       replace all but the end of the conversation with a summary
/resume [hash] show earlier sessions in this directory, or continue one
/clear         start a new conversation
/exit          quit (or Ctrl-D)

Ctrl-C stops the current reply or command.";

const NO_ANSWER: &str = "the model stopped without an answer";

/// Give a local Ollama model tools to work on the files in a directory.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Run this prompt and exit; piped input is appended. Omit for a chat.
    prompt: Option<String>,

    /// Model to use [default: the newest installed model that supports tools]
    #[arg(short, long, env = "LLM_MODEL")]
    model: Option<String>,

    /// Continue the last session in this directory, or the one with this hash
    #[arg(short = 'c', long = "continue", value_name = "HASH", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,

    /// Do not save the session
    #[arg(long)]
    no_save: bool,

    /// Workspace directory [default: the current one, or that of the session]
    #[arg(short = 'C', long)]
    dir: Option<PathBuf>,

    /// Address of the Ollama server
    #[arg(long, env = "OLLAMA_HOST", default_value = "127.0.0.1:11434")]
    host: String,

    /// Address of the SearXNG server used for web searches
    #[arg(long, env = "SEARXNG_URL", default_value = "http://127.0.0.1:8888")]
    searxng: String,

    /// Context window in tokens; larger needs more memory
    #[arg(long, default_value_t = 16384, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1024..))]
    num_ctx: usize,

    /// How long the model stays loaded when idle: such as 30m, 0, or -1 for always
    #[arg(
        long,
        value_name = "TIME",
        env = "OLLAMA_KEEP_ALIVE",
        default_value = "30m",
        allow_hyphen_values = true
    )]
    keep_alive: String,

    /// Thinking for models that support it: true, false, low, medium, high, max
    #[arg(long)]
    think: Option<String>,

    /// Save tokens with brief replies and command output without the noise
    #[arg(long, env = "LLM_TERSE", default_value = "on")]
    terse: Terse,

    /// Replace the built-in system prompt
    #[arg(long)]
    system: Option<String>,

    /// Allow without asking, such as "shell cargo test *"; can be repeated
    #[arg(long, value_name = "RULE")]
    allow: Vec<String>,

    /// Never allow, even when a command is safe; can be repeated
    #[arg(long, value_name = "RULE")]
    deny: Vec<String>,

    /// Run a tool call without asking if the model is this confident that it is right: 0.5 to 1, or off
    #[arg(long, value_name = "N", env = "LLM_CONFIDENCE", default_value = "off", value_parser = parse_confidence)]
    confidence: Confidence,

    /// Run every safe tool call without asking. Dangerous shell commands
    /// (e.g. `rm -rf /`) still ask.
    #[arg(long)]
    bypass_permissions: bool,
}

/// None is off. A plain `Option` in the arguments would make it optional for clap.
#[derive(Clone, Copy)]
struct Confidence(Option<f64>);

fn parse_confidence(text: &str) -> Result<Confidence, String> {
    if text == "off" {
        return Ok(Confidence(None));
    }
    match text.parse() {
        Ok(n) if (0.5..=1.0).contains(&n) => Ok(Confidence(Some(n))),
        _ => Err("it can be a number from 0.5 to 1, such as 0.95, or off".into()),
    }
}

fn main() {
    match run(Args::parse()) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}

fn run(mut args: Args) -> Result<i32> {
    // After `-c`, a prompt can take the place of the hash.
    if let Some(word) = &mut args.resume
        && !word.is_empty()
        && !session::is_hash(word)
    {
        if args.prompt.is_some() {
            bail!("`{word}` is not the hash of a session");
        }
        args.prompt = Some(std::mem::take(word));
    }
    let sessions = session::dir();
    let mut earlier = None;
    if let (Some(hash), Some(dir)) = (&args.resume, &sessions)
        && !hash.is_empty()
    {
        earlier = Some(session::find(session::list(dir, None), hash)?);
    }

    let dir = match (&args.dir, &earlier) {
        (Some(dir), _) => dir.clone(),
        (None, Some(saved)) => saved.state.root.to_path_buf(),
        (None, None) => ".".into(),
    };
    let root = dir
        .canonicalize()
        .with_context(|| format!("cannot open {}", dir.display()))?;
    if !root.is_dir() {
        bail!("{} is not a directory", root.display());
    }
    if let Some(saved) = &earlier
        && saved.state.root != root
    {
        bail!("that session belongs to {}", saved.state.root.display());
    }

    let rules = load_rules(&args.allow, &args.deny)?;

    let mut prompt = args.prompt;
    if !io::stdin().is_terminal() {
        let mut piped = String::new();
        io::stdin()
            .read_to_string(&mut piped)
            .context("cannot read standard input")?;
        if !piped.trim().is_empty() {
            prompt = Some(match prompt {
                Some(p) => format!("{p}\n\n{piped}"),
                None => piped,
            });
        }
        if prompt.is_none() {
            bail!("no prompt given");
        }
    }

    if args.resume.is_some() && earlier.is_none() {
        let mut found = sessions
            .iter()
            .flat_map(|dir| session::list(dir, Some(&root)));
        let none = || format!("no earlier session in {}", root.display());
        earlier = Some(found.next().with_context(none)?);
    }

    let mut client = Client::new(&args.host);
    // Ollama takes a number of seconds, or a text with a unit.
    client.keep_alive = Some(match args.keep_alive.parse::<i64>() {
        Ok(seconds) => seconds.into(),
        Err(_) => args.keep_alive.into(),
    });
    let last_model = earlier
        .as_ref()
        .map(|saved| saved.state.model.to_string())
        // It may be gone by now.
        .filter(|model| require_tools(&client, model).is_ok());
    let model = match args.model.or(last_model) {
        Some(model) => {
            require_tools(&client, &model)?;
            model
        }
        None => default_model(&client)?,
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    ctrlc::set_handler(move || {
        // A second Ctrl-C before the first took effect quits.
        if flag.swap(true, Ordering::SeqCst) {
            std::process::exit(130);
        }
    })?;

    let user_hooks = match config::dir() {
        Some(dir) => hooks::load(&dir, &root)?,
        None => Default::default(),
    };
    let mut system = args.system.unwrap_or_else(|| system_prompt(&root));
    let instructions = config::instructions(&root, config::dir().as_deref(), args.num_ctx / 2);
    system.push_str(&instructions.text);
    let ctx = tools::Context {
        root,
        // In bytes, so about a quarter of the context.
        max_output: args.num_ctx,
        cancel: cancel.clone(),
        searxng: args.searxng,
        files: Default::default(),
        outputs: Default::default(),
        web: Default::default(),
        terse: args.terse,
    };
    let mut agent = Agent::new(client, model, system, ctx);
    agent.num_ctx = args.num_ctx;
    agent.approve_all = args.bypass_permissions;
    agent.confidence = args.confidence.0;
    let mut ui = Terminal::new(cancel.clone())?;
    if let Some(dir) = config::dir() {
        add_mcp_tools(&mut agent, &rules, mcp::connect(&dir, &cancel)?, &mut ui);
    }
    // A tool that can never run would only take up context.
    agent.tools.retain(|tool| !rules.disables(&tool.name));
    agent.rules = rules;
    agent.hooks = user_hooks;
    agent.session = sessions
        .as_deref()
        .map(|dir| session::new_path(dir, &agent.ctx.root));
    if let Some(saved) = earlier {
        resume(&mut agent, saved, &mut ui);
    }
    if args.no_save {
        agent.session = None;
    }
    agent.think = args.think.map(|t| match t.as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::String(t),
    });

    for path in &instructions.files {
        ui.note(&format!("following {}", path.display()));
    }
    if instructions.shortened {
        ui.note("instructions are too long and were cut off (see --num-ctx)");
    }
    let result = match prompt {
        Some(prompt) => agent.run(&prompt, &mut ui).map(|outcome| match outcome {
            Outcome::Done => 0,
            Outcome::Interrupted => 130,
            Outcome::NoAnswer => {
                ui.note(NO_ANSWER);
                1
            }
        }),
        None => {
            agent.client.preload(&agent.model, agent.num_ctx);
            chat(&mut agent, &mut ui).map(|()| 0)
        }
    };
    // Also after an error, when it is needed most.
    if let Some(path) = agent.session.filter(|path| path.exists()) {
        ui.note(&format!("continue with: llm -c {}", session::hash(&path)));
    }
    result
}

fn add_mcp_tools(
    agent: &mut Agent,
    rules: &Rules,
    connections: Vec<mcp::Connection>,
    ui: &mut Terminal,
) {
    let (mut total, mut failed, mut names) = (0, false, Vec::new());
    for connection in connections {
        let name = connection.name;
        for problem in connection.problems {
            ui.note(&clean(&format!("{name}: left out {problem}")));
        }
        match connection.tools {
            Ok(mut tools) => {
                names.extend(tools.iter().map(|tool| tool.name.clone()));
                tools.retain(|tool| !rules.disables(&tool.name));
                let bytes: usize = tools.iter().map(|t| t.schema().to_string().len()).sum();
                total += bytes / 4;
                ui.note(&format!(
                    "{name}: {} tools, about {} tokens",
                    tools.len(),
                    bytes / 4
                ));
                agent.tools.extend(tools);
            }
            Err(e) => {
                failed = true;
                ui.error(&e.context(format!("{name} is not available")));
            }
        }
    }
    if total > agent.num_ctx / 4 {
        ui.note(
            "these tools take up much of the context; list the ones you need \
             under `tools` in mcp.json",
        );
    }
    // Rules for a missing server match nothing for a good reason.
    if !failed {
        for rule in rules.unused(&names) {
            ui.note(&clean(&format!("no tool matches the rule `{rule}`")));
        }
    }
}

fn load_rules(allow: &[String], deny: &[String]) -> Result<Rules> {
    let tools = tools::all();
    let tools: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    let mut rules = Rules::default();
    if let Some(path) = config::dir().map(|dir| dir.join("rules")) {
        match std::fs::read_to_string(&path) {
            Ok(text) => rules
                .read(&text, &tools)
                .with_context(|| path.display().to_string())?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // Starting without the user's deny rules would be worse.
            Err(e) => bail!("cannot read {}: {e}", path.display()),
        }
    }
    for rule in allow {
        rules
            .allow
            .push(Rule::parse(rule, &tools).context("--allow")?);
    }
    for rule in deny {
        rules
            .deny
            .push(Rule::parse(rule, &tools).context("--deny")?);
    }
    Ok(rules)
}

fn chat(agent: &mut Agent, ui: &mut Terminal) -> Result<()> {
    ui.note(&format!(
        "{} in {} (/help for commands)",
        agent.model,
        agent.ctx.root.display()
    ));
    loop {
        let line = match ui.editor.readline("> ") {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let _ = ui.editor.add_history_entry(line);

        if line.starts_with('/') {
            let (command, arg) = line.split_once(' ').unwrap_or((line, ""));
            match command {
                "/exit" | "/quit" => return Ok(()),
                "/help" => eprintln!("{HELP}"),
                "/clear" => {
                    agent.clear();
                    ui.note("new conversation");
                }
                "/compact" => {
                    ui.cancel.store(false, Ordering::SeqCst);
                    if agent.compact(ui) {
                        let used = agent.tokens() * 100 / agent.num_ctx;
                        ui.note(&format!("summarized; about {used}% of context used"));
                    } else {
                        ui.note("nothing was summarized");
                    }
                }
                "/resume" => resume_command(agent, arg.trim(), ui),
                "/undo" => match agent.undo() {
                    Ok(Some(undone)) => {
                        for (what, paths) in [
                            ("restored", undone.restored),
                            ("removed", undone.removed),
                            ("left alone, changed since", undone.skipped),
                        ] {
                            for path in paths {
                                ui.note(&format!("{what}: {}", path.display()));
                            }
                        }
                    }
                    Ok(None) => ui.note("no file edits to undo"),
                    Err(e) => ui.error(&e),
                },
                "/tools" => {
                    for tool in &agent.tools {
                        let ask = if tool.needs_approval { " (asks)" } else { "" };
                        // Written by the server: can be long, with anything in it.
                        let description = clean(&tool.description);
                        let first = description.lines().next().unwrap_or_default();
                        eprintln!("{}{ask}: {}", tool.name, tools::clip(first, 300));
                    }
                }
                "/rules" => {
                    if agent.approve_all {
                        eprintln!(
                            "auto-runs safe commands, still asks on dangerous ones (--bypass-permissions)"
                        );
                    }
                    for rule in &agent.rules.allow {
                        eprintln!("allow {}", clean(&rule.to_string()));
                    }
                    for rule in &agent.rules.deny {
                        eprintln!("deny {rule}");
                    }
                }
                "/confidence" => {
                    if !arg.trim().is_empty() {
                        match parse_confidence(arg.trim()) {
                            Ok(Confidence(min)) => agent.confidence = min,
                            Err(e) => ui.note(&e),
                        }
                    }
                    let min = agent.confidence.map(|min| min.to_string());
                    ui.note(&format!("confidence: {}", min.as_deref().unwrap_or("off")));
                }
                "/terse" => {
                    match Terse::from_str(arg.trim(), true) {
                        Ok(level) => agent.set_terse(level),
                        Err(_) if arg.trim().is_empty() => {}
                        Err(_) => ui.note("it can be on or off"),
                    }
                    let level = agent.ctx.terse.to_possible_value().unwrap();
                    ui.note(&format!("terse: {}", level.get_name()));
                }
                "/model" => {
                    if let Err(e) = switch_model(agent, arg.trim(), ui) {
                        ui.error(&e);
                    }
                }
                _ => ui.note("unknown command (/help lists them)"),
            }
            continue;
        }

        ui.cancel.store(false, Ordering::SeqCst);
        match agent.run(line, ui) {
            Ok(Outcome::Done) => {
                let used = agent.tokens() * 100 / agent.num_ctx;
                let mut note = format!(
                    "{used}% of context used, {} tokens written",
                    agent.usage.written
                );
                if let Some((read, reused)) = agent.usage.read {
                    note.push_str(&format!(", {reused} of {read} read from the cache"));
                }
                if agent.usage.saved > 0 {
                    note.push_str(&format!(", about {} saved", agent.usage.saved));
                }
                ui.note(&note);
            }
            Ok(Outcome::Interrupted) => ui.note("interrupted"),
            Ok(Outcome::NoAnswer) => ui.note(NO_ANSWER),
            Err(e) => ui.error(&e),
        }
    }
}

fn resume_command(agent: &mut Agent, arg: &str, ui: &mut Terminal) {
    let mut found = session::dir()
        .map(|dir| session::list(&dir, Some(&agent.ctx.root)))
        .unwrap_or_default();
    found.retain(|saved| agent.session.as_ref() != Some(&saved.path));
    if arg.is_empty() {
        for saved in found.iter().take(20) {
            let title = clean(&saved.state.title);
            eprintln!("{:.16}  {:>8}  {title}", saved.hash(), age(saved.used));
        }
        ui.note(if found.is_empty() {
            "no other sessions in this directory"
        } else {
            "continue one with /resume and its hash, or the beginning of it"
        });
        return;
    }
    match session::find(found, arg) {
        Ok(saved) => {
            let saving = agent.session.is_some();
            resume(agent, saved, ui);
            if !saving {
                agent.session = None;
            }
        }
        Err(e) => ui.note(&format!("{e} in this directory (/resume lists them)")),
    }
}

fn resume(agent: &mut Agent, saved: session::Saved, ui: &mut Terminal) {
    let title = clean(&saved.state.title);
    // With a hash, it need not be the current directory.
    let root = &agent.ctx.root;
    let elsewhere = std::env::current_dir().is_ok_and(|dir| dir != *root);
    let place = if elsewhere {
        format!(" in {}", root.display())
    } else {
        String::new()
    };
    ui.note(&format!(
        "continuing{place}, from {}: {title}",
        age(saved.used)
    ));
    agent.resume(saved);
}

fn age(time: SystemTime) -> String {
    let minutes = time.elapsed().unwrap_or_default().as_secs() / 60;
    match minutes {
        0 => "just now".into(),
        1..60 => format!("{minutes}m ago"),
        60..1440 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}

fn switch_model(agent: &mut Agent, name: &str, ui: &mut Terminal) -> Result<()> {
    if name.is_empty() {
        for model in agent.client.models()? {
            let mark = if model == agent.model { "*" } else { " " };
            eprintln!("{mark} {model}");
        }
        return Ok(());
    }
    require_tools(&agent.client, name)?;
    agent.model = name.into();
    ui.note(&format!("now using {name}"));
    Ok(())
}

fn require_tools(client: &Client, model: &str) -> Result<()> {
    if !client.capabilities(model)?.iter().any(|c| c == "tools") {
        bail!("{model} does not support tool calling");
    }
    Ok(())
}

fn default_model(client: &Client) -> Result<String> {
    client
        .models()?
        .into_iter()
        .find(|m| require_tools(client, m).is_ok())
        .context("no installed model supports tool calling; try `ollama pull qwen3`")
}

/// Only the answer goes to stdout, so that `llm "..." > file` captures just that.
struct Terminal {
    editor: DefaultEditor,
    cancel: Arc<AtomicBool>,
    color: bool,
    /// Since when, and the seconds last shown.
    waiting: Option<(Instant, u64)>,
}

impl Terminal {
    fn new(cancel: Arc<AtomicBool>) -> Result<Self> {
        // PreferTerm: ask on the terminal even when piped.
        let config = Config::builder().behavior(Behavior::PreferTerm).build();
        Ok(Self {
            editor: DefaultEditor::with_config(config)?,
            cancel,
            color: io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
            waiting: None,
        })
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.into()
        }
    }

    fn error(&self, e: &anyhow::Error) {
        eprintln!(
            "{}",
            self.paint("31", &format!("error: {}", clean(&format!("{e:#}"))))
        );
    }
}

impl Ui for Terminal {
    fn waiting(&mut self) {
        let (since, shown) = self.waiting.get_or_insert((Instant::now(), 0));
        let seconds = since.elapsed().as_secs();
        if seconds > *shown && io::stderr().is_terminal() {
            *shown = seconds;
            eprint!("\r{}", self.paint("2", &format!("working… {seconds}s")));
        }
    }

    fn end_waiting(&mut self) {
        if self.waiting.take().is_some_and(|(_, shown)| shown > 0) {
            eprint!("\r\x1b[K");
        }
    }

    fn answer(&mut self, text: &str) {
        // A closed pipe is not worth crashing over.
        let _ = writeln!(io::stdout(), "{}", clean(text).trim_end());
    }

    /// In full, because this is what the user approves.
    fn tool_call(&mut self, name: &str, args: &Value) {
        eprintln!("{}", self.paint("36", &format!("● {}", clean(name))));
        for (key, value) in args.as_object().into_iter().flatten() {
            let value = match value {
                Value::String(s) => clean(s),
                other => clean(&other.to_string()),
            };
            let key = clean(key);
            if value.contains('\n') {
                eprintln!("  {key}:");
                for line in value.lines() {
                    eprintln!("  │ {line}");
                }
            } else {
                eprintln!("  {key}: {value}");
            }
        }
    }

    fn tool_result(&mut self, output: &str) {
        const SHOWN: usize = 5;
        let output = clean(output);
        let mut lines = output.lines();
        for line in lines.by_ref().take(SHOWN) {
            let short: String = line.chars().take(160).collect();
            eprintln!("{}", self.paint("2", &format!("  {short}")));
        }
        let rest = lines.count();
        if rest > 0 {
            eprintln!("{}", self.paint("2", &format!("  … {rest} more lines")));
        }
    }

    fn approve(&mut self, always: Option<&Rule>) -> Decision {
        let question = match always {
            Some(rule) => format!(
                "  run? [y]es / [n]o / [a]lways this session, for {}: ",
                clean(&rule.describe())
            ),
            None => "  run? [y]es / [n]o: ".into(),
        };
        loop {
            match self.editor.readline(&question) {
                Ok(answer) => match answer.trim().to_lowercase().as_str() {
                    "y" | "yes" => return Decision::Allow,
                    "a" | "always" if always.is_some() => return Decision::AllowAlways,
                    "n" | "no" => return Decision::Deny,
                    _ => {}
                },
                Err(ReadlineError::Interrupted) => {
                    self.cancel.store(true, Ordering::SeqCst);
                    return Decision::Deny;
                }
                Err(_) => {
                    self.note(
                        "declined: no terminal to ask on (see --allow and --bypass-permissions)",
                    );
                    return Decision::Deny;
                }
            }
        }
    }

    fn note(&mut self, text: &str) {
        eprintln!("{}", self.paint("2", &format!("[{text}]")));
    }
}

/// Terminal escapes could disguise what is being approved.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}
