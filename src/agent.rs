//! The loop: ask the model, run the tools it calls, feed the results back.

use std::borrow::Cow;
use std::mem::take;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde_json::{Value, json};

use crate::io::files::Undone;
use crate::io::hooks::{self, Hooks};
use crate::model::confidence;
use crate::model::ollama::{ChatRequest, Client, FunctionCall, Message, Reply, ToolCall};
use crate::model::rules::{Rule, Rules};
use crate::model::session::{self, Saved, State};
use crate::model::terse::Terse;
use crate::tools::{Context, Subject, Tool, clip, is_protected, relative, subject};

const ELIDED: &str = "[old output removed to save context; call the tool again if you need it]";

const REPEATED: &str = "[same result as an earlier call above; use it instead of calling again]";

const NO_ANSWER: &str = "[You stopped without an answer. Go on with the task, or give the answer]";

pub const SUMMARIZE: &str = "[The context is nearly full. Everything above will be removed, and \
    you will continue with only the task and your summary. Write that summary now, without \
    calling tools. Keep every fact that is still needed: what the user wants, what you found out \
    (exact names, paths, numbers and errors), what you changed, what failed, and what is left \
    to do. No introduction.]";

const SUMMARY: &str = "[Your summary of what was removed to save context]";

/// Small models deny having internet access. Only a hint next to the URL helps.
const URL_HINT: &str = "\n\n[The tool web_fetch can read this URL]";

/// Small models tend to answer from memory after a search.
const SEARCH_HINT: &str = "\n[These are only extracts. Before you answer, read the best page \
    with web_fetch]";

const RESUMED: &str = "[This continues an earlier session. Files may have changed since]\n";

/// File times are slightly less exact than the clock.
const CLOCK_ERROR: Duration = Duration::from_millis(50);

const NOT_FINISHED: &str = "[Not finished: ";

const NOT_CHANGED: &str = "[Your answer changed nothing, so the check still fails. Make the change \
    with your tools, or say why it is not possible]";

const NO_ROOM: &str = "[not run: the context is nearly full. Look at the results above first, \
    then make this call again]";

/// How often in a row to prompt a model that says nothing, or only garbled calls.
const NUDGES: usize = 2;

pub enum Decision {
    Allow,
    /// Also allow whatever the offered rule covers, from now on.
    AllowAlways,
    Deny,
}

pub trait Ui {
    /// Called many times a second while the model is working.
    fn waiting(&mut self);
    fn end_waiting(&mut self);
    /// Only the final answer, without thoughts or text along the way.
    fn answer(&mut self, text: &str);
    fn tool_call(&mut self, name: &str, args: &Value);
    fn tool_result(&mut self, output: &str);
    /// `always` is the rule that [`Decision::AllowAlways`] would add, if possible.
    fn approve(&mut self, always: Option<&Rule>) -> Decision;
    fn note(&mut self, text: &str);
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done,
    Interrupted,
    NoAnswer,
}

#[derive(Default)]
pub struct Usage {
    pub written: usize,
    /// Prompt tokens of all steps, and how many of them came from Ollama's cache.
    /// None if it does not tell.
    pub read: Option<(usize, usize)>,
    pub saved: usize, // Estimate, from folding and not repeating output.
}

impl Usage {
    fn add(&mut self, reply: &Reply) {
        self.written += reply.generated;
        if let Some(cached) = reply.cached {
            let (read, reused) = self.read.get_or_insert_default();
            *read += reply.tokens - reply.generated;
            *reused += cached;
        }
    }
}

struct Task {
    /// Index in the messages.
    index: usize,
    text: String,
    /// Calls that are no longer in the messages.
    calls: Vec<String>,
    /// The user already knows that old steps are being removed.
    quiet: bool,
    /// Summarizing failed, so do not try again.
    no_summary: bool,
}

impl Task {
    fn new(index: usize, text: String) -> Self {
        Self {
            index,
            text,
            calls: Vec::new(),
            quiet: false,
            no_summary: false,
        }
    }
}

pub struct Agent {
    pub client: Client,
    pub model: String,
    pub think: Option<Value>,
    pub num_ctx: usize,
    pub tools: Vec<Tool>,
    pub ctx: Context,
    pub approve_all: bool,       // Rules that deny still apply.
    pub confidence: Option<f64>, // Minimum to run a call without asking.
    pub rules: Rules,
    pub hooks: Hooks,
    pub session: Option<PathBuf>, // None: do not save.
    title: Option<String>,        // The first prompt, shortened.
    system: String,               // Without the reply style.
    pub usage: Usage,             // For the last request.
    messages: Vec<Message>,
    notice: Option<String>, // Sent with the next prompt.
    tokens: usize,          // Ollama's count, plus an estimate for later tool results.
}

impl Agent {
    pub fn new(client: Client, model: String, system: String, ctx: Context) -> Self {
        let style = ctx.terse.style();
        Self {
            client,
            model,
            think: None,
            num_ctx: 16384,
            tools: crate::tools::all(),
            ctx,
            approve_all: false,
            confidence: None,
            rules: Rules::default(),
            hooks: Hooks::default(),
            session: None,
            title: None,
            messages: vec![Message::new("system", format!("{system}{style}"))],
            system,
            usage: Usage::default(),
            notice: None,
            tokens: 0,
        }
    }

    /// Begins a new session. The saved one stays as it is.
    pub fn clear(&mut self) {
        self.session = self
            .session
            .take()
            .and_then(|path| Some(session::new_path(path.parent()?, &self.ctx.root)));
        self.title = None;
        *self.ctx.web.borrow_mut() = Default::default();
        self.messages.truncate(1);
        self.tokens = 0;
        self.notice = None;
        self.ctx.files.borrow_mut().forget();
    }

    pub fn set_terse(&mut self, terse: Terse) {
        self.ctx.terse = terse;
        self.messages[0].content = format!("{}{}", self.system, terse.style());
    }

    /// Reverts the edits of the last request that made any, but not what shell
    /// commands changed.
    pub fn undo(&mut self) -> Result<Option<Undone>> {
        let undone = self.ctx.files.borrow_mut().undo()?;
        if let Some(undone) = &undone {
            let paths: Vec<String> = [&undone.restored, &undone.removed]
                .into_iter()
                .flatten()
                .map(|path| relative(&self.ctx, path))
                .collect();
            if !paths.is_empty() {
                let earlier = self.notice.take().unwrap_or_default();
                self.notice = Some(format!(
                    "{earlier}[The user undid your changes to: {}]\n",
                    paths.join(", ")
                ));
            }
        }
        Ok(undone)
    }

    pub fn tokens(&self) -> usize {
        self.tokens
    }

    pub fn resume(&mut self, saved: Saved) {
        self.clear();
        self.session = Some(saved.path);
        self.title = Some(saved.state.title.into_owned());
        self.tokens = saved.state.tokens;
        self.messages.extend(saved.state.messages.into_owned());
        self.ctx.outputs.borrow_mut().restart(saved.state.outputs);
        self.notice = Some(RESUMED.into());
    }

    fn save(&mut self, ui: &mut dyn Ui) {
        let (Some(path), Some(title)) = (&self.session, &self.title) else {
            return;
        };
        let state = State {
            root: Cow::Borrowed(&self.ctx.root),
            model: Cow::Borrowed(&self.model),
            title: Cow::Borrowed(title),
            tokens: self.tokens,
            outputs: self.ctx.outputs.borrow().count(),
            messages: Cow::Borrowed(&self.messages[1..]),
        };
        if let Err(e) = session::save(path, &state) {
            ui.note(&format!("cannot save this session: {e}"));
            self.session = None;
        }
    }

    /// Returns false if there is nothing to gain, or if the model fails.
    pub fn compact(&mut self, ui: &mut dyn Ui) -> bool {
        // No current task has to stay.
        let mut task = Task::new(usize::MAX, String::new());
        let done = self.summarize(&mut task, 0, ui);
        if done {
            self.save(ui);
        }
        done
    }

    pub fn run(&mut self, prompt: &str, ui: &mut dyn Ui) -> Result<Outcome> {
        if self.title.is_none() {
            let line = prompt.trim().lines().next().unwrap_or_default();
            self.title = Some(clip(line, 80));
        }
        let result = self.work(prompt, ui);
        // Drop a prompt that got no reply.
        if self.messages.len() > 1 {
            self.save(ui);
        } else {
            self.title = None;
        }
        result
    }

    fn work(&mut self, prompt: &str, ui: &mut dyn Ui) -> Result<Outcome> {
        let schemas: Vec<Value> = self.tools.iter().map(Tool::schema).collect();
        self.ctx.files.borrow_mut().begin_request();
        self.ctx.outputs.borrow_mut().saved = 0;
        self.usage = Usage::default();
        let notice = self.notice.take();
        let can_fetch = self.tools.iter().any(|tool| tool.name == "web_fetch");
        let mut text = format!("{}{prompt}", notice.as_deref().unwrap_or_default());
        // In a long prompt, such as a piped file, URLs are hardly the point.
        if prompt.len() < 2000
            && (prompt.contains("https://") || prompt.contains("http://"))
            && can_fetch
        {
            text.push_str(URL_HINT);
        }
        self.messages.push(Message::new("user", text.clone()));
        let mut task = Task::new(self.messages.len() - 1, text);
        let mut unchecked_since = SystemTime::now() - CLOCK_ERROR;
        let mut failing = None;
        let mut insisted = false;
        let mut started = false;
        let mut nudges = 0;

        loop {
            self.make_room(&mut task, ui);
            let request = ChatRequest {
                model: &self.model,
                messages: &self.messages,
                tools: &schemas,
                stream: true,
                options: json!({ "num_ctx": self.num_ctx }),
                think: self.think.as_ref(),
                ..Default::default()
            };
            let reply = self
                .client
                .chat(&request, &self.ctx.cancel, || ui.waiting());
            ui.end_waiting();
            let mut reply = match reply {
                Ok(reply) => reply,
                // The model garbled a tool call, so Ollama gave up on the reply.
                Err(e) if nudges < NUDGES && e.to_string().contains("XML syntax error") => {
                    nudges += 1;
                    continue;
                }
                Err(e) => {
                    // Nothing happened yet, so the user can simply retry.
                    if !started {
                        self.messages.pop();
                        self.notice = notice;
                    }
                    return Err(e);
                }
            };

            started = true;
            if reply.interrupted {
                return Ok(Outcome::Interrupted);
            }
            self.tokens = reply.tokens;
            self.usage.add(&reply);
            if reply.truncated {
                ui.note("reply cut off: the context window is full (see --num-ctx, /clear)");
            }
            let message = &mut reply.message;
            split_thinking(message);
            if message.tool_calls.is_empty() {
                let calls = parse_text_calls(&message.content, &self.tools);
                if !calls.is_empty() {
                    // Recorded as calls, so that the model sees the right format.
                    message.content.clear();
                    message.tool_calls = calls;
                }
            }
            let calls = message.tool_calls.clone();
            if calls.is_empty() {
                if !message.content.trim().is_empty() {
                    // Not an answer until the user's checks pass. Without further
                    // changes they would only fail again.
                    if !self.hooks.finish.is_empty()
                        && hooks::changed_since(&self.ctx.root, unchecked_since)
                    {
                        failing = self.check_result(ui);
                        if self.interrupted() {
                            return Ok(Outcome::Interrupted);
                        }
                        // What a hook changes itself needs no check.
                        thread::sleep(CLOCK_ERROR * 2);
                        unchecked_since = SystemTime::now() - CLOCK_ERROR;
                        if let Some((hook, problem)) = &failing {
                            let problem = format!(
                                "{NOT_FINISHED}`{hook}` fails. Fix the cause, then answer again]\n\
                                 {problem}"
                            );
                            self.tokens += estimate(&problem);
                            self.messages.push(reply.message);
                            self.messages.push(Message::new("user", problem));
                            insisted = false;
                            continue;
                        }
                    } else if failing.is_some() && !insisted {
                        // Small models may only describe the change.
                        insisted = true;
                        self.messages.push(reply.message);
                        self.messages.push(Message::new("user", NOT_CHANGED));
                        continue;
                    }
                    ui.answer(&message.content);
                    self.messages.push(reply.message);
                    if let Some((hook, _)) = failing {
                        ui.note(&format!("`{hook}` still fails"));
                    }
                    return Ok(Outcome::Done);
                }
                if reply.truncated || nudges == NUDGES {
                    return Ok(Outcome::NoAnswer);
                }
                nudges += 1;
                self.messages.push(Message::new("user", NO_ANSWER));
                continue;
            }
            nudges = 0;
            self.messages.push(reply.message);
            for (i, call) in calls.iter().enumerate() {
                // What does not fit would be lost before the model sees it.
                if i > 0 && self.tokens >= self.num_ctx * 3 / 4 {
                    self.messages
                        .push(Message::tool_result(call, NO_ROOM.into()));
                    continue;
                }
                let mut output = self.call_tool(call, &task, ui);
                output = self.note_repeat(&call.function.name, output);
                if can_fetch && call.function.name == "web_search" && output.contains("://") {
                    output.push_str(SEARCH_HINT);
                }
                self.usage.saved += take(&mut self.ctx.outputs.borrow_mut().saved) / 4;
                self.tokens += estimate(&output);
                self.messages.push(Message::tool_result(call, output));
            }
            if self.interrupted() {
                return Ok(Outcome::Interrupted);
            }
            // A long request should survive a closed terminal.
            self.save(ui);
        }
    }

    /// Returns the first hook that fails, and its output.
    fn check_result(&mut self, ui: &mut dyn Ui) -> Option<(String, String)> {
        for hook in &self.hooks.finish {
            ui.note(&format!("running `{hook}`"));
            if let Some(problem) = hooks::run(&self.ctx, hook, None) {
                ui.tool_result(&problem);
                return Some((hook.clone(), problem));
            }
        }
        None
    }

    /// Returns what the model should know.
    fn after_edit(&self, file: &str, ui: &mut dyn Ui) -> String {
        let mut news = String::new();
        for hook in self.hooks.after_edit(file) {
            let problem = hooks::run(&self.ctx, &hook, Some(file));
            let path = self.ctx.root.join(file);
            if self.ctx.files.borrow_mut().after_hook(&path) {
                news.push_str(&format!(
                    "\n[then `{hook}` changed the file; read it before you edit it again]"
                ));
            }
            if let Some(problem) = problem {
                ui.note(&format!("`{hook}` failed"));
                news.push_str(&format!("\n[`{hook}` failed]\n{problem}"));
            }
        }
        news
    }

    /// Small models tend to repeat a call instead of using its result, so point
    /// that out. In terse mode, also leave out a long result, unless the model
    /// was already told and still asks.
    fn note_repeat(&mut self, tool: &str, output: String) -> String {
        // Different calls can have the same status or error.
        if output.starts_with('[') || output.starts_with("error: ") {
            return output;
        }
        let mut earlier = self
            .messages
            .iter()
            .rev()
            .filter(|m| m.tool_name.as_deref() == Some(tool))
            .map(|m| m.content.as_str());
        let last = earlier.clone().next();
        if !earlier.any(|e| e.strip_suffix(REPEATED).unwrap_or(e) == output) {
            return output;
        }
        let long = output.len() > 4 * REPEATED.len();
        if long && self.ctx.terse != Terse::Off && last != Some(REPEATED) {
            self.usage.saved += (output.len() - REPEATED.len()) / 4;
            return REPEATED.into();
        }
        output + REPEATED
    }

    /// Failures become text for the model to react to.
    fn call_tool(&mut self, call: &ToolCall, task: &Task, ui: &mut dyn Ui) -> String {
        let (name, args) = (&call.function.name, &call.function.arguments);
        if self.interrupted() {
            return "[not run: interrupted by the user]".into();
        }
        ui.tool_call(name, args);
        let Some(tool) = self.tools.iter().find(|t| t.name == *name) else {
            let names: Vec<_> = self.tools.iter().map(|t| t.name.as_str()).collect();
            let output = format!("error: no tool `{name}`; available: {}", names.join(", "));
            ui.tool_result(&output);
            return output;
        };
        let subject = subject(&self.ctx, tool, args);
        // With `--bypass-permissions`, a dangerous-looking shell command is
        // still run past the user. Safe commands run on their own.
        let bypassed = self.approve_all
            && matches!(tool.subject, Subject::Command(_))
            && subject.as_deref().is_some_and(crate::danger::dangerous);
        let subject = subject.as_deref();
        if let Some(rule) = self.rules.denies(&tool.name, subject) {
            let output = format!(
                "[not run: forbidden by the user's rule `deny {rule}`. \
                 Do not look for a way around it; tell the user]"
            );
            ui.tool_result(&output);
            return output;
        }
        if let Some(check) = tool.check
            && let Err(e) = check(&self.ctx, args)
        {
            let output = format!("error: {e:#}");
            ui.tool_result(&output);
            return output;
        }
        let protected = is_protected(&self.ctx, tool, subject);
        let allowed = !protected && self.rules.allows(&tool.name, subject);
        let ask = tool.needs_approval && (!self.approve_all || bypassed) && !allowed;
        // Only its server knows what an MCP tool does.
        let confident = ask
            && !protected
            && !bypassed
            && !name.contains("__")
            && self.is_confident(call, task, ui);
        if self.interrupted() {
            return "[not run: interrupted by the user]".into();
        }
        if ask && !confident {
            let always = (!protected).then(|| Rule::suggest(&tool.name, subject));
            match ui.approve(always.as_ref()) {
                Decision::Allow => {}
                Decision::AllowAlways => self.rules.allow.extend(always),
                Decision::Deny => {
                    return "[not run: the user declined. Do not retry; ask what they want]".into();
                }
            }
        }
        let output = match (tool.run)(&self.ctx, args) {
            Ok(output) => match subject {
                Some(file) if matches!(tool.subject, Subject::Path(_)) => {
                    output + &self.after_edit(file, ui)
                }
                _ => output,
            },
            Err(e) => format!("error: {e:#}"),
        };
        ui.tool_result(&output);
        output
    }

    /// Ollama silently drops the oldest messages once the context is full, even
    /// the task. Summarize them instead. If that is not enough, drop old tool
    /// output and thinking, then the oldest messages.
    fn make_room(&mut self, task: &mut Task, ui: &mut dyn Ui) {
        if self.tokens < self.num_ctx * 3 / 4 {
            return;
        }
        if !task.no_summary {
            // Until the next reply, `tokens` is only an estimate, which must
            // not lead to dropping more.
            if self.summarize(task, 100, ui) {
                if !task.quiet {
                    task.quiet = true;
                    ui.note("context nearly full: summarizing earlier steps as needed");
                }
                return;
            }
            if self.interrupted() {
                return;
            }
        }
        let old = |messages: &[Message], role: &str| -> Vec<usize> {
            let all = (0..messages.len()).rev();
            all.filter(|&i| messages[i].role == role).skip(2).collect()
        };
        for i in old(&self.messages, "assistant") {
            let thinking = take(&mut self.messages[i].thinking);
            self.tokens = self.tokens.saturating_sub(estimate(&thinking));
        }
        let mut outputs = 0;
        // The model has not seen the last results yet.
        let last = self.messages.iter().rposition(|m| m.role == "assistant");
        for i in old(&self.messages, "tool") {
            if last.is_some_and(|last| i > last) {
                continue;
            }
            let content = &mut self.messages[i].content;
            if content.len() > 2 * ELIDED.len() {
                self.tokens = self.tokens.saturating_sub(estimate(content));
                *content = ELIDED.into();
                outputs += 1;
            }
        }
        let mut steps = 0;
        if self.tokens >= self.num_ctx * 3 / 4 {
            // To half, so that this is not needed again right away.
            while self.tokens >= self.num_ctx / 2 && self.drop_oldest(task) {
                steps += 1;
            }
        }
        if outputs + steps > 0 {
            // Files it can no longer see must be read again before overwriting.
            self.ctx.files.borrow_mut().forget();
        }
        if outputs > 0 && !task.quiet {
            // From here on it can happen at every step.
            task.quiet = true;
            ui.note("context nearly full: removing old tool output as needed");
        }
        if steps > 0 {
            ui.note(&format!(
                "context nearly full: removed the {steps} oldest message(s)"
            ));
        }
    }

    /// Summarizes all but the last two steps, if that is at least `min` tokens.
    fn summarize(&mut self, task: &mut Task, min: usize, ui: &mut dyn Ui) -> bool {
        let recent = self.recent();
        let tokens: usize = self.removable(task).map(|i| size(&self.messages[i])).sum();
        if tokens == 0 || tokens < min {
            return false;
        }
        // The same beginning and `think` as other requests, so that Ollama can reuse
        // its work.
        let mut messages = self.messages[..recent].to_vec();
        messages.push(Message::new("user", SUMMARIZE));
        let schemas: Vec<Value> = self.tools.iter().map(Tool::schema).collect();
        let no_thinking = Value::Bool(false);
        let mut summary = None;
        // Thinking can use up the limit. Try again right away: later, the results
        // would be gone, and the model would call the same tools over and over.
        for think in [self.think.as_ref(), Some(&no_thinking)] {
            let request = ChatRequest {
                model: &self.model,
                messages: &messages,
                tools: &schemas,
                stream: true,
                // Includes the thinking.
                options: json!({ "num_ctx": self.num_ctx, "num_predict": self.num_ctx / 4 }),
                think,
                ..Default::default()
            };
            let reply = self
                .client
                .chat(&request, &self.ctx.cancel, || ui.waiting());
            ui.end_waiting();
            let Ok(mut reply) = reply else { break };
            if reply.interrupted {
                break;
            }
            self.usage.add(&reply);
            split_thinking(&mut reply.message);
            let text = reply.message.content.trim();
            let calls = parse_text_calls(text, &self.tools);
            // Half a summary would silently lose the rest.
            if !reply.truncated && !text.is_empty() && calls.is_empty() {
                summary = Some(format!("{SUMMARY}\n{text}"));
                break;
            }
        }
        let Some(summary) = summary else {
            task.no_summary = true;
            return false;
        };

        // The new summary includes the one before.
        if is_summary(&self.messages[1]) {
            let tokens = size(&self.messages.remove(1));
            self.tokens = self.tokens.saturating_sub(tokens);
            task.index -= 1;
        }
        while self.drop_oldest(task) {}
        self.tokens += estimate(&summary);
        self.messages.insert(1, Message::new("user", summary));
        task.index = task.index.saturating_add(1);
        // Files it can no longer see must be read again before overwriting.
        self.ctx.files.borrow_mut().forget();
        true
    }

    /// Where the last two steps begin, or only the last if both are too long.
    /// 0 if there are not two.
    fn recent(&self) -> usize {
        let mut steps = (0..self.messages.len())
            .rev()
            .filter(|&i| self.messages[i].role == "assistant");
        let (Some(last), Some(before)) = (steps.next(), steps.next()) else {
            return 0;
        };
        let both: usize = self.messages[before..].iter().map(size).sum();
        if both < self.num_ctx / 3 {
            before
        } else {
            last
        }
    }

    /// The messages before the last steps, except the task, a summary, and what the
    /// user said: models leave that out of a summary if it does not matter for the
    /// current task. Long prompts and, if there are many, the oldest can go.
    fn removable(&self, task: &Task) -> impl Iterator<Item = usize> {
        let mut room = self.num_ctx / 8;
        let mut found: Vec<usize> = (1..self.recent())
            .rev()
            .filter(|&i| {
                let message = &self.messages[i];
                if i == task.index || is_summary(message) {
                    return false;
                }
                let size = size(message);
                let stays = is_prompt(message) && size <= self.num_ctx / 32 && size <= room;
                if stays {
                    room -= size;
                }
                !stays
            })
            .collect();
        found.reverse();
        found.into_iter()
    }

    /// Includes the results of its tool calls. Returns false if there is none to drop.
    fn drop_oldest(&mut self, task: &mut Task) -> bool {
        let Some(first) = self.removable(task).next() else {
            return false;
        };
        let results = self.messages[first + 1..]
            .iter()
            .take_while(|m| m.role == "tool")
            .count();
        let dropped: Vec<Message> = self.messages.drain(first..=first + results).collect();
        let tokens: usize = dropped.iter().map(size).sum();
        self.tokens = self.tokens.saturating_sub(tokens);
        if first < task.index {
            task.index -= dropped.len();
            return true;
        }

        // Without a record, the model would start over.
        for call in dropped.iter().flat_map(|m| &m.tool_calls) {
            let FunctionCall { name, arguments } = &call.function;
            let what = self
                .tools
                .iter()
                .find(|t| &t.name == name)
                .and_then(|tool| subject(&self.ctx, tool, arguments))
                .unwrap_or_else(|| arguments.to_string());
            task.calls
                .push(format!("- {name} {}", clip(&what.replace('\n', " "), 100)));
        }
        let mut length = 0;
        let fits = task.calls.iter().rev().take_while(|call| {
            length += call.len();
            length <= self.num_ctx / 4
        });
        let start = task.calls.len() - fits.count();
        task.calls.drain(..start);
        self.messages[task.index].content = format!(
            "{}\n\n[Your first steps on this were removed to save context. You already called:\n{}]",
            task.text,
            task.calls.join("\n")
        );
        true
    }

    fn is_confident(&self, call: &ToolCall, task: &Task, ui: &mut dyn Ui) -> bool {
        let Some(min) = self.confidence else {
            return false;
        };
        // About a quarter of the context each for the call and the steps so far.
        // More than 8 KB would mainly take time.
        let max = self.num_ctx.min(8000);
        let situation = confidence::situation(&self.messages, task.index, &task.text, call, max);
        let Some(situation) = situation else {
            ui.note("too long to judge");
            return false;
        };
        let confidence = confidence::ask(
            &self.client,
            &self.model,
            self.num_ctx,
            &situation,
            &self.ctx.cancel,
            || ui.waiting(),
        );
        ui.end_waiting();
        if self.interrupted() {
            return false;
        }
        match confidence {
            // Rounded down, so that it never looks like enough when it is not.
            Some(p) => ui.note(&format!("{}% confident", (p * 100.0).floor())),
            None => {
                ui.note("confidence unknown: the model or this version of Ollama does not tell")
            }
        }
        confidence.is_some_and(|p| p >= min)
    }

    fn interrupted(&self) -> bool {
        self.ctx.cancel.load(Ordering::SeqCst)
    }
}

/// Without the reply style.
pub fn system_prompt(root: &Path) -> String {
    format!(
        "You are a capable assistant working in the directory {} on {}. \
         Use the tools to look things up and make changes; never guess at file contents \
         or command output. Use paths relative to that directory. \
         Change only what the user asked for. \
         If a tool returns an error, fix the cause instead of repeating the same call. \
         Answer general questions directly, without tools. \
         Keep working until you are certain of the answer or the task is finished, without \
         comments on what you are doing or about to do. Then stop calling tools and reply. \
         If you cannot find out or finish it, say so instead of guessing.",
        root.display(),
        std::env::consts::OS
    )
}

/// Wrappers around tool calls written as text.
const CALL_MARKERS: [&str; 4] = ["<tool_call>", "</tool_call>", "```json", "```"];

fn is_summary(message: &Message) -> bool {
    message.role == "user" && message.content.starts_with(SUMMARY)
}

/// Whether the user wrote it, rather than this program.
fn is_prompt(message: &Message) -> bool {
    let ours = [SUMMARY, NO_ANSWER, NOT_CHANGED, NOT_FINISHED];
    message.role == "user" && !ours.iter().any(|text| message.content.starts_with(text))
}

/// In tokens, roughly. Many models read numbers digit by digit.
fn estimate(text: &str) -> usize {
    let digits = text.bytes().filter(u8::is_ascii_digit).count();
    digits + (text.len() - digits) / 4
}

fn size(message: &Message) -> usize {
    let calls = message.tool_calls.iter();
    let calls: usize = calls
        .map(|c| estimate(&c.function.name) + estimate(&c.function.arguments.to_string()))
        .sum();
    estimate(&message.content) + estimate(&message.thinking) + calls
}

/// When Ollama does not know that a model thinks, its thoughts are in the reply.
fn split_thinking(message: &mut Message) {
    if let Some(rest) = message.content.trim_start().strip_prefix("<think>") {
        // Without an end, it was cut off while thinking.
        let (thinking, answer) = rest.split_once("</think>").unwrap_or((rest, ""));
        message.thinking += thinking.trim();
        message.content = answer.trim_start().into();
    }
}

/// Ollama passes slightly malformed calls through as text. Recover them only if
/// the message is nothing but calls to known tools: JSON quoted in an answer must
/// not run.
fn parse_text_calls(text: &str, tools: &[Tool]) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        if let Some(after) = CALL_MARKERS.iter().find_map(|m| rest.strip_prefix(m)) {
            rest = after.trim_start();
            continue;
        }
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<FunctionCall>();
        match values.next() {
            Some(Ok(function))
                if function.arguments.is_object()
                    && tools.iter().any(|t| t.name == function.name) =>
            {
                calls.push(ToolCall { id: None, function });
            }
            _ => return Vec::new(),
        }
        rest = rest[values.byte_offset()..].trim_start();
    }
    calls
}

#[cfg(test)]
#[path = "../tests/unit/agent.rs"]
mod tests;
