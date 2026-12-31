//! Tools from remote MCP servers (<https://modelcontextprotocol.io>), named
//! `server__tool`.
//!
//! Since version 2026-07-28 the protocol is stateless. Older servers expect a
//! handshake and may keep a session. [`Server::connect`] finds out which it is.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use std::{env, fs, io, thread};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::model::schema::{self, HeaderArg};
use crate::model::terse::{Terse, compact_json};
use crate::net::http;
use crate::tools::{Context, Subject, Tool, clip};

const CURRENT: &str = "2026-07-28";
/// Newest first.
const WITH_HANDSHAKE: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// How long a server may stay silent.
const CONNECT_PATIENCE: Duration = Duration::from_secs(15);
const CALL_PATIENCE: Duration = Duration::from_secs(120);
/// Ends requests that nobody is waiting for anymore.
const MAX_DURATION: Duration = Duration::from_secs(15 * 60);
const MAX_REPLY_BYTES: u64 = 10 * 1024 * 1024;
const MAX_PAGES: usize = 50;
const MAX_DESCRIPTION: usize = 2000;

/// An entry in `mcp.json`.
#[derive(Deserialize)]
struct Settings {
    url: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// All if missing.
    tools: Option<Vec<String>>,
}

/// The outcome of one entry in `mcp.json`.
pub struct Connection {
    pub name: String,
    pub tools: Result<Vec<Tool>>,
    /// Tools left out, and why.
    pub problems: Vec<String>,
}

/// Connects to all servers at once. One that fails does not affect the others.
pub fn connect(dir: &Path, cancel: &Arc<AtomicBool>) -> Result<Vec<Connection>> {
    #[derive(Deserialize)]
    struct File {
        #[serde(rename = "mcpServers")]
        servers: Map<String, Value>,
    }
    let path = dir.join("mcp.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => bail!("cannot read {}: {e}", path.display()),
    };
    let file: File = serde_json::from_str(&text).with_context(|| path.display().to_string())?;

    thread::scope(|scope| {
        let threads: Vec<_> = file
            .servers
            .into_iter()
            .map(|(name, settings)| {
                let thread = scope.spawn({
                    let name = name.clone();
                    move || -> Result<_> {
                        let settings: Settings = serde_json::from_value(settings)?;
                        let server = Server::new(&name, &settings, cancel.clone())?;
                        let listed = server.connect()?;
                        Ok((server, listed, settings.tools))
                    }
                });
                (name, thread)
            })
            .collect();
        let connections = threads.into_iter().map(|(name, thread)| {
            let mut problems = Vec::new();
            let tools = thread
                .join()
                .unwrap_or_else(|_| Err(anyhow!("internal error")))
                .map(|(server, listed, wanted)| {
                    offer(Rc::new(server), &listed, wanted.as_deref(), &mut problems)
                });
            Connection {
                name,
                tools,
                problems,
            }
        });
        Ok(connections.collect())
    })
}

fn offer(
    server: Rc<Server>,
    listed: &[Value],
    wanted: Option<&[String]>,
    problems: &mut Vec<String>,
) -> Vec<Tool> {
    let mut tools: Vec<Tool> = Vec::new();
    for tool in listed {
        let name = tool["name"].as_str().unwrap_or_default().to_owned();
        if wanted.is_some_and(|wanted| !wanted.contains(&name)) {
            continue;
        }
        // Other characters can confuse models, and rules could not name them.
        let plain = name.replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-',
            "_",
        );
        let full_name = format!("{}__{plain}", server.name);
        if name.is_empty() || tools.iter().any(|t| t.name == full_name) {
            problems.push(format!("`{name}`: its name is missing or not unique"));
            continue;
        }
        let input = &tool["inputSchema"];
        let headers = match schema::header_args(input) {
            // Older versions do not have these.
            _ if server.session.borrow().is_some() => Vec::new(),
            Ok(headers) => headers,
            Err(e) => {
                problems.push(format!("`{name}`: {e}"));
                continue;
            }
        };
        let description = tool["description"].as_str().or(tool["title"].as_str());
        let server = server.clone();
        tools.push(Tool {
            name: full_name,
            description: clip(description.unwrap_or_default().trim(), MAX_DESCRIPTION),
            parameters: schema::simplify(input),
            // The arguments leave the machine, and only the server claims to
            // know what the tool does.
            subject: Subject::None,
            needs_approval: true,
            check: None,
            run: Box::new(move |ctx, args| {
                let parts = server.call(&name, &headers, args)?;
                Ok(shorten(ctx, parts))
            }),
        });
    }
    for name in wanted.unwrap_or_default() {
        if !listed.iter().any(|t| t["name"] == name.as_str()) {
            problems.push(format!("`{name}`: the server has no such tool"));
        }
    }
    tools
}

fn shorten(ctx: &Context, mut parts: Vec<String>) -> String {
    let mut outputs = ctx.outputs.borrow_mut();
    if ctx.terse != Terse::Off {
        let length = |parts: &[String]| parts.iter().map(String::len).sum::<usize>();
        let full = length(&parts).min(ctx.max_output);
        for part in &mut parts {
            if let Some(compact) = compact_json(part) {
                *part = compact;
            }
        }
        outputs.saved += full.saturating_sub(length(&parts));
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return "[no output]".into();
    }
    outputs.shorten(text, ctx.max_output, false)
}

/// Only for servers that want a handshake.
struct Session {
    version: String,
    id: Option<String>,
}

struct Server {
    name: String,
    url: String,
    headers: Vec<(String, String)>,
    http: ureq::Agent,
    cancel: Arc<AtomicBool>,
    last_id: Cell<u64>,
    /// None for the current, stateless version.
    session: RefCell<Option<Session>>,
}

#[derive(Debug)]
enum Failure {
    /// The server answered with an error.
    Refused {
        status: u16,
        code: Option<i64>,
        message: String,
        data: Value,
    },
    Other(anyhow::Error),
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

impl From<Failure> for anyhow::Error {
    fn from(failure: Failure) -> Self {
        let (status, message) = match failure {
            Failure::Refused {
                status, message, ..
            } => (status, clip(message.trim(), 1000)),
            Failure::Other(e) => return e,
        };
        let advice = match status {
            200..=299 => return anyhow!("the server says: {message}"),
            300..=399 => "; it moved, so the user must update the URL in mcp.json",
            401 | 403 => "; the user must set a valid token under `headers` in mcp.json",
            404 | 405 => "; the user should check the URL in mcp.json",
            429 => "; wait before trying again",
            _ => "",
        };
        let separator = if message.is_empty() { "" } else { ": " };
        anyhow!("the server returned HTTP {status}{separator}{message}{advice}")
    }
}

/// Parts of an HTTP response, in this order.
enum Part {
    Head {
        status: u16,
        session: Option<String>,
    },
    /// All of it, unless it is a stream of messages.
    Body(String),
    Message(Value),
    /// The server is still working.
    Alive,
}

impl Server {
    fn new(name: &str, settings: &Settings, cancel: Arc<AtomicBool>) -> Result<Self> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if name.is_empty() || name.contains("__") || !name.chars().all(allowed) {
            bail!("a server name can only have letters, digits, `-` and single `_`");
        }
        if settings.kind.as_deref() == Some("sse") {
            bail!("the old `sse` transport is not supported; look for the server's `http` URL");
        }
        let url = settings
            .url
            .as_deref()
            .context("no `url`; only remote servers are supported, not local commands")?;
        let url = expand(url, |name| env::var(name).ok())?;
        if !url.starts_with("https://") && !url.starts_with("http://") {
            bail!("the `url` must start with https:// or http://");
        }
        let mut headers = Vec::new();
        for (name, value) in &settings.headers {
            headers.push((name.clone(), expand(value, |name| env::var(name).ok())?));
        }
        Ok(Self {
            name: name.into(),
            url,
            headers,
            http: http::config()
                .timeout_connect(Some(Duration::from_secs(10)))
                .timeout_global(Some(MAX_DURATION))
                // The headers can hold a token; do not send it elsewhere.
                .max_redirects(0)
                .build()
                .into(),
            cancel,
            last_id: Cell::new(0),
            session: RefCell::new(None),
        })
    }

    fn connect(&self) -> Result<Vec<Value>> {
        let list = |params| self.request("tools/list", params, &[], CONNECT_PATIENCE);
        let mut page = match list(json!({})) {
            // Older servers may answer without a handshake, but not with this.
            Ok(page) if page.get("resultType").is_some() => page,
            Err(Failure::Refused {
                code: Some(-32022),
                data,
                ..
            }) if !supports_handshake(&data) => {
                bail!(
                    "the server only supports protocol versions {}",
                    data["supported"]
                )
            }
            // A handshake would not help: no access, or an error that only
            // servers without one know.
            Err(
                e @ (Failure::Other(_)
                | Failure::Refused {
                    status: 401 | 403, ..
                }
                | Failure::Refused {
                    code: Some(-32021 | -32020),
                    ..
                }),
            ) => return Err(e.into()),
            Ok(_) | Err(Failure::Refused { .. }) => {
                self.handshake()?;
                list(json!({}))?
            }
        };
        let mut tools = Vec::new();
        for _ in 0..MAX_PAGES {
            let Some(Value::Array(listed)) = page.get_mut("tools").map(Value::take) else {
                bail!("unexpected reply to tools/list");
            };
            tools.extend(listed);
            // An empty cursor is still a cursor.
            let Some(cursor) = page["nextCursor"].as_str() else {
                return Ok(tools);
            };
            page = list(json!({ "cursor": cursor }))?;
        }
        bail!("the list of tools does not end");
    }

    fn handshake(&self) -> Result<()> {
        *self.session.borrow_mut() = Some(Session {
            version: WITH_HANDSHAKE[0].into(),
            id: None,
        });
        let params = json!({
            "protocolVersion": WITH_HANDSHAKE[0],
            "capabilities": {},
            "clientInfo": client_info(),
        });
        let result = self.request("initialize", params, &[], CONNECT_PATIENCE)?;
        let version = result["protocolVersion"].as_str().unwrap_or_default();
        if !WITH_HANDSHAKE.contains(&version) {
            bail!("the server wants the unknown protocol version `{version}`");
        }
        if let Some(session) = &mut *self.session.borrow_mut() {
            session.version = version.into();
        }
        let done = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        self.send(done, &[])
            .recv_timeout(CONNECT_PATIENCE)
            .context("no reply from the server")??;
        Ok(())
    }

    fn call(&self, tool: &str, headers: &[HeaderArg], args: &Value) -> Result<Vec<String>> {
        let headers: Vec<(String, String)> = headers
            .iter()
            .filter_map(|h| Some((h.header.clone(), header_value(&h.value(args)?))))
            .collect();
        let args = if args.is_object() {
            args.clone()
        } else {
            json!({})
        };
        let mut params = json!({ "name": tool, "arguments": args });
        for _ in 0..5 {
            let result = match self.request("tools/call", params.clone(), &headers, CALL_PATIENCE) {
                // The session expired, so the call did not run.
                Err(Failure::Refused { status: 404, .. }) if self.has_session_id() => {
                    self.handshake()?;
                    continue;
                }
                result => result?,
            };
            match result["resultType"].as_str() {
                None | Some("complete") => return render(&result),
                // It may ask us to come back later, with its own state.
                Some("input_required") if result.get("inputRequests").is_none() => {
                    params["requestState"] = result["requestState"].clone();
                    thread::sleep(Duration::from_millis(200));
                }
                Some("input_required") => {
                    bail!("the server asks for further input, which is not supported")
                }
                Some(other) => bail!("the server returned an unknown kind of result: {other}"),
            }
        }
        bail!("the server keeps asking to repeat the call")
    }

    fn has_session_id(&self) -> bool {
        self.session
            .borrow()
            .as_ref()
            .is_some_and(|s| s.id.is_some())
    }

    fn request(
        &self,
        method: &str,
        mut params: Value,
        headers: &[(String, String)],
        patience: Duration,
    ) -> Result<Value, Failure> {
        let id = self.last_id.get() + 1;
        self.last_id.set(id);
        let mut headers = headers.to_vec();
        if self.session.borrow().is_none() {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": CURRENT,
                "io.modelcontextprotocol/clientInfo": client_info(),
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            headers.push(("Mcp-Method".into(), method.into()));
            if let Some(name) = params["name"].as_str() {
                headers.push(("Mcp-Name".into(), header_value(name)));
            }
        }
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let parts = self.send(body, &headers);
        let result = self.receive(id, &parts, patience);
        if let Err(Failure::Other(_)) = result
            && self.session.borrow().is_some()
            && method == "tools/call"
        {
            // For current servers, a closed connection is enough.
            self.send(
                json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                        "params": { "requestId": id } }),
                &[],
            );
        }
        result
    }

    fn receive(
        &self,
        id: u64,
        parts: &Receiver<Result<Part>>,
        patience: Duration,
    ) -> Result<Value, Failure> {
        let mut status = 0;
        let mut last_heard = Instant::now();
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("interrupted; the server may still finish this").into());
            }
            let part = match parts.recv_timeout(Duration::from_millis(50)) {
                Ok(part) => part?,
                Err(RecvTimeoutError::Timeout) if last_heard.elapsed() < patience => continue,
                Err(RecvTimeoutError::Timeout) => {
                    let secs = patience.as_secs();
                    return Err(anyhow!(
                        "no reply for {secs} seconds; the server may still finish this"
                    )
                    .into());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!(
                        "the server closed the connection without a result; it may have \
                         finished this anyway"
                    )
                    .into());
                }
            };
            last_heard = Instant::now();
            let mut message = match part {
                Part::Head { status: s, session } => {
                    status = s;
                    if let (Some(current), Some(_)) = (&mut *self.session.borrow_mut(), &session) {
                        current.id = session;
                    }
                    continue;
                }
                Part::Message(message) => message,
                Part::Alive => continue,
                Part::Body(body) => match serde_json::from_str::<Value>(&body) {
                    Ok(message) if message["jsonrpc"] == "2.0" => message,
                    _ if (200..300).contains(&status) => {
                        return Err(anyhow!("the reply is not from an MCP server").into());
                    }
                    _ => {
                        return Err(Failure::Refused {
                            status,
                            code: None,
                            // Error pages are of no use to anyone here.
                            message: if body.trim_start().starts_with('<') {
                                String::new()
                            } else {
                                body
                            },
                            data: Value::Null,
                        });
                    }
                },
            };
            if message.get("method").is_some() {
                // Older servers can ask too. Anything else is only news.
                if let Some(id) = message.get("id") {
                    self.answer(id, &message["method"]);
                }
                continue;
            }
            // An error can lack the id if the server could not read it.
            if let Some(error) = message.get_mut("error") {
                return Err(Failure::Refused {
                    status,
                    code: error["code"].as_i64(),
                    message: error["message"].as_str().unwrap_or_default().into(),
                    data: error["data"].take(),
                });
            }
            if message["id"] == id
                && let Some(result) = message.get_mut("result")
            {
                return Ok(result.take());
            }
        }
    }

    /// The server could otherwise wait for it.
    fn answer(&self, id: &Value, method: &Value) {
        let mut answer = json!({ "jsonrpc": "2.0", "id": id });
        if method == "ping" {
            answer["result"] = json!({});
        } else {
            answer["error"] = json!({ "code": -32601, "message": "Method not found" });
        }
        self.send(answer, &[]);
    }

    /// On its own thread, so that waiting can be interrupted. It ends once nobody
    /// listens.
    fn send(&self, body: Value, headers: &[(String, String)]) -> Receiver<Result<Part>> {
        let mut request = self
            .http
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        match &*self.session.borrow() {
            None => request = request.header("mcp-protocol-version", CURRENT),
            Some(_) if body["method"] == "initialize" => {}
            Some(session) => {
                request = request.header("mcp-protocol-version", &session.version);
                if let Some(id) = &session.id {
                    request = request.header("mcp-session-id", id);
                }
            }
        }
        for (name, value) in self.headers.iter().chain(headers) {
            request = request.header(name, value);
        }
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = request
                .send(body.to_string())
                .map_err(|e| anyhow!("cannot reach the server: {e}"))
                .and_then(|response| read_response(response, &tx));
            if let Err(e) = result {
                let _ = tx.send(Err(e));
            }
        });
        rx
    }
}

impl Drop for Server {
    /// Ends the session on the server.
    fn drop(&mut self) {
        let Some(Session {
            version,
            id: Some(id),
        }) = self.session.take()
        else {
            return;
        };
        let mut request = self
            .http
            .delete(&self.url)
            .config()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .header("mcp-protocol-version", version)
            .header("mcp-session-id", id);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        // It may refuse, and would notice by itself later on.
        let _ = request.call();
    }
}

fn read_response(
    response: ureq::http::Response<ureq::Body>,
    tx: &Sender<Result<Part>>,
) -> Result<()> {
    let header = |name| Some(response.headers().get(name)?.to_str().ok()?.to_owned());
    let status = response.status();
    let stream = status.is_success()
        && header("content-type").is_some_and(|t| t.starts_with("text/event-stream"));
    let session = header("mcp-session-id");
    let _ = tx.send(Ok(Part::Head {
        status: status.as_u16(),
        session,
    }));
    let mut reader = BufReader::new(
        response
            .into_body()
            .into_with_config()
            .limit(MAX_REPLY_BYTES)
            .reader(),
    );
    if stream {
        return read_events(reader, |data| {
            let part = serde_json::from_str(data).map_or(Part::Alive, Part::Message);
            tx.send(Ok(part)).is_ok()
        });
    }
    let mut body = Vec::new();
    reader
        .read_to_end(&mut body)
        .context("cannot read the reply")?;
    let _ = tx.send(Ok(Part::Body(String::from_utf8_lossy(&body).into_owned())));
    Ok(())
}

/// Until `on_data` returns false. Comments, which keep the connection alive,
/// count as empty events.
fn read_events(reader: impl BufRead, mut on_data: impl FnMut(&str) -> bool) -> Result<()> {
    let mut data = String::new();
    for line in reader.lines() {
        let line = line.context("connection to the server lost")?;
        if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
            data.push('\n');
        } else if line.starts_with(':') {
            if !on_data("") {
                break;
            }
        } else if line.is_empty() && !data.is_empty() {
            if !on_data(&data) {
                break;
            }
            data.clear();
        }
    }
    Ok(())
}

fn client_info() -> Value {
    json!({ "name": env!("CARGO_PKG_NAME"), "version": env!("CARGO_PKG_VERSION") })
}

/// Whether an "unsupported version" error names a version that we can use.
fn supports_handshake(data: &Value) -> bool {
    data["supported"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|v| WITH_HANDSHAKE.iter().any(|w| v == w))
}

/// Encodes what a header cannot contain.
fn header_value(value: &str) -> String {
    let plain = value.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~'))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        value.into()
    } else {
        format!("=?base64?{}?=", BASE64_STANDARD.encode(value))
    }
}

/// Replaces `${NAME}`, so that tokens can stay out of the file.
fn expand(text: &str, variable: impl Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${") {
        let (name, after) = after.split_once('}').context("`${` without a `}`")?;
        out.push_str(before);
        out.push_str(&variable(name).with_context(|| format!("{name} is not set"))?);
        rest = after;
    }
    Ok(out + rest)
}

fn render(result: &Value) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for item in result["content"].as_array().into_iter().flatten() {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        parts.push(match item["type"].as_str().unwrap_or_default() {
            "text" => text(&item["text"]),
            "resource" if item["resource"]["text"].is_string() => text(&item["resource"]["text"]),
            "resource_link" => format!("{}: {}", text(&item["name"]), text(&item["uri"])),
            other => format!("[{other} content, which cannot be shown]"),
        });
    }
    if parts.is_empty()
        && let Some(value) = result.get("structuredContent")
    {
        parts.push(value.to_string());
    }
    if result["isError"] == true {
        bail!("{}", clip(&parts.join("\n"), 4000));
    }
    Ok(parts)
}

#[cfg(test)]
#[path = "../tests/unit/mcp.rs"]
mod tests;
