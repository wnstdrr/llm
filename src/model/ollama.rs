//! Minimal blocking client for the parts of the Ollama API the harness needs.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::net::http;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// The tool that produced `content`, for `role: "tool"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn new(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            ..Self::default()
        }
    }

    pub fn tool_result(call: &ToolCall, content: String) -> Self {
        Self {
            tool_name: Some(call.function.name.clone()),
            tool_call_id: call.id.clone(),
            ..Self::new("tool", content)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Not sent by every Ollama version; echoed back when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

#[derive(Default, Serialize)]
pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [Value],
    pub stream: bool,
    pub options: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub think: Option<&'a Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub logprobs: bool, // Not possible with tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_logprobs: Option<usize>, // Alternatives per token.
}

/// One line of the stream.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Chunk {
    message: Option<Message>,
    done: bool,
    done_reason: Option<String>,
    prompt_eval_count: usize,
    /// Not sent by every Ollama version.
    prompt_eval_cached_count: Option<usize>,
    eval_count: usize,
    error: Option<String>,
    logprobs: Option<Vec<Token>>,
}

#[derive(Deserialize)]
struct Token {
    #[serde(default)]
    top_logprobs: Vec<Candidate>,
}

#[derive(Deserialize)]
struct Candidate {
    token: String,
    logprob: f64,
}

pub struct Reply {
    pub message: Message,
    /// Prompt plus reply: the context now in use.
    pub tokens: usize,
    pub generated: usize,
    /// Prompt tokens that did not have to be processed again, if Ollama tells.
    pub cached: Option<usize>,
    /// It ran out of room before it finished.
    pub truncated: bool,
    pub interrupted: bool,
    pub first_token: Vec<(String, f64)>, // Candidates, if asked for.
}

#[derive(Clone)]
pub struct Client {
    http: ureq::Agent,
    base: String,
    /// How long the model stays loaded after a request. None: Ollama decides.
    pub keep_alive: Option<Value>,
}

impl Client {
    pub fn new(host: &str) -> Self {
        // No overall timeout: loading and generating can take minutes.
        let http = http::config()
            .timeout_connect(Some(Duration::from_secs(5)))
            .build()
            .into();
        Self {
            http,
            base: normalize_host(host),
            keep_alive: None,
        }
    }

    /// Most recently modified first.
    pub fn models(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Tags {
            models: Vec<Model>,
        }
        #[derive(Deserialize)]
        struct Model {
            name: String,
        }
        let url = format!("{}/api/tags", self.base);
        let response = self.http.get(&url).call();
        let tags: Tags = read_json(self.check(response)?)?;
        Ok(tags.models.into_iter().map(|m| m.name).collect())
    }

    /// Such as "completion", "tools", "thinking" or "vision".
    pub fn capabilities(&self, model: &str) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Show {
            #[serde(default)]
            capabilities: Vec<String>,
        }
        let response = self.post("/api/show", json!({ "model": model }).to_string())?;
        Ok(read_json::<Show>(response)?.capabilities)
    }

    /// Loads a model in the background, so that the first prompt does not have to
    /// wait. It has to generate a token: after a request without messages, the
    /// first prompt is still slow. A failure shows up again at that prompt.
    pub fn preload(&self, model: &str, num_ctx: usize) {
        let (client, model) = (self.clone(), model.to_owned());
        thread::spawn(move || {
            let request = ChatRequest {
                model: &model,
                messages: &[Message::new("user", "hi")],
                stream: true,
                options: json!({ "num_ctx": num_ctx, "num_predict": 1 }),
                ..Default::default()
            };
            let _ = client.chat(&request, &AtomicBool::new(false), || ());
        });
    }

    /// Calls `waiting` many times a second.
    ///
    /// Runs on its own thread, so that `cancel` takes effect even while the model is
    /// loading. The thread notices the closed channel at the next chunk and
    /// disconnects, which makes Ollama stop.
    pub fn chat(
        &self,
        request: &ChatRequest,
        cancel: &AtomicBool,
        mut waiting: impl FnMut(),
    ) -> Result<Reply> {
        #[derive(Serialize)]
        struct Body<'a> {
            #[serde(flatten)]
            request: &'a ChatRequest<'a>,
            // Every request restarts the time, so all of them have to send it.
            #[serde(skip_serializing_if = "Option::is_none")]
            keep_alive: Option<&'a Value>,
        }
        let body = serde_json::to_string(&Body {
            request,
            keep_alive: self.keep_alive.as_ref(),
        })?;
        let client = self.clone();
        let (tx, rx) = mpsc::channel::<Result<Chunk>>();
        thread::spawn(move || {
            let stream = || -> Result<()> {
                let response = client.post("/api/chat", body)?;
                for line in BufReader::new(response.into_body().into_reader()).lines() {
                    let line = line.context("connection to Ollama lost")?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    let chunk = serde_json::from_str(&line)
                        .with_context(|| format!("unexpected response from Ollama: {line}"))?;
                    if tx.send(Ok(chunk)).is_err() {
                        break;
                    }
                }
                Ok(())
            };
            if let Err(e) = stream() {
                let _ = tx.send(Err(e));
            }
        });

        let mut reply = Reply {
            message: Message::new("assistant", ""),
            tokens: 0,
            generated: 0,
            cached: None,
            truncated: false,
            interrupted: false,
            first_token: Vec::new(),
        };
        loop {
            if cancel.load(Ordering::SeqCst) {
                reply.interrupted = true;
                return Ok(reply);
            }
            waiting();
            let chunk = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(chunk) => chunk?,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("Ollama closed the stream before the reply was complete")
                }
            };
            if let Some(error) = chunk.error {
                bail!("Ollama: {error}");
            }
            if reply.first_token.is_empty()
                && let Some(token) = chunk.logprobs.into_iter().flatten().next()
            {
                let candidates = token.top_logprobs.into_iter();
                reply.first_token = candidates.map(|c| (c.token, c.logprob)).collect();
            }
            if let Some(part) = chunk.message {
                reply.message.thinking += &part.thinking;
                reply.message.content += &part.content;
                reply.message.tool_calls.extend(part.tool_calls);
            }
            if chunk.done {
                reply.generated = chunk.eval_count;
                reply.cached = chunk.prompt_eval_cached_count;
                reply.tokens = chunk.prompt_eval_count + chunk.eval_count;
                reply.truncated = chunk.done_reason.as_deref() == Some("length");
                return Ok(reply);
            }
        }
    }

    fn post(&self, path: &str, body: String) -> Result<ureq::http::Response<ureq::Body>> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .header("content-type", "application/json")
            .send(body);
        self.check(response)
    }

    fn check(
        &self,
        response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let mut response = response.map_err(|e| {
            anyhow!(
                "cannot reach Ollama at {}: {e} (is `ollama serve` running?)",
                self.base
            )
        })?;
        if !response.status().is_success() {
            let body = response.body_mut().read_to_string().unwrap_or_default();
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["error"].as_str().map(String::from))
                .unwrap_or(body);
            bail!("Ollama ({}): {}", response.status(), message.trim());
        }
        Ok(response)
    }
}

fn read_json<T: DeserializeOwned>(mut response: ureq::http::Response<ureq::Body>) -> Result<T> {
    let body = response.body_mut().read_to_string()?;
    serde_json::from_str(&body).context("unexpected response from Ollama")
}

/// Accepts what `OLLAMA_HOST` can be: a host, `host:port`, or a URL. `0.0.0.0` is a
/// listen address, so connect to loopback.
fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    let (scheme, rest) = host.split_once("://").unwrap_or(("http", host));
    let rest = rest.replacen("0.0.0.0", "127.0.0.1", 1);
    // With an explicit scheme, its default port applies.
    let has_port = rest.rsplit(']').next().is_some_and(|s| s.contains(':'));
    if has_port || host.contains("://") {
        format!("{scheme}://{rest}")
    } else {
        format!("{scheme}://{rest}:11434")
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ollama.rs"]
mod tests;
