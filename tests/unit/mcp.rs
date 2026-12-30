use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::Mutex;

#[derive(Clone)]
struct Request {
    /// Everything before the body, in lower case.
    head: String,
    body: Value,
}

impl Request {
    fn method(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }

    fn result(&self, result: Value) -> (u16, String, String) {
        let body = json!({ "jsonrpc": "2.0", "id": self.body["id"], "result": result });
        reply(200, body)
    }

    fn error(&self, status: u16, error: Value) -> (u16, String, String) {
        reply(
            status,
            json!({ "jsonrpc": "2.0", "id": self.body["id"], "error": error }),
        )
    }
}

/// Status, further headers and body.
fn reply(status: u16, body: Value) -> (u16, String, String) {
    (
        status,
        "content-type: application/json\r\n".into(),
        body.to_string(),
    )
}

fn events(body: &str) -> (u16, String, String) {
    (
        200,
        "content-type: text/event-stream\r\n".into(),
        body.into(),
    )
}

fn serve(
    respond: impl Fn(&Request) -> (u16, String, String) + Send + 'static,
) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let requests = log.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut head).unwrap() > 0, "{head}");
            }
            let mut request = Request {
                head: head.to_lowercase(),
                body: Value::Null,
            };
            let length = request
                .header("content-length")
                .map_or(0, |n| n.parse().unwrap());
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            request.body = serde_json::from_slice(&body).unwrap_or_default();
            requests.lock().unwrap().push(request.clone());
            let (status, headers, body) = respond(&request);
            // The client may be gone already.
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\nconnection: close\r\n{headers}content-length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, log)
}

fn connect_to(settings: Value) -> Connection {
    let dir = tempfile::tempdir().unwrap();
    let file = json!({ "mcpServers": { "srv": settings } });
    fs::write(dir.path().join("mcp.json"), file.to_string()).unwrap();
    connect(dir.path(), &Default::default()).unwrap().remove(0)
}

fn run(tools: &[Tool], args: Value) -> Result<String> {
    (tools[0].run)(&context(), &args)
}

fn context() -> Context {
    Context {
        root: "/".into(),
        max_output: 1000,
        cancel: Default::default(),
        searxng: String::new(),
        files: Default::default(),
        outputs: Default::default(),
        web: Default::default(),
        terse: Terse::On,
    }
}

fn echo() -> Value {
    json!({ "name": "echo", "description": "Says it", "inputSchema": {
        "type": "object", "properties": { "text": { "type": "string" } } } })
}

fn text(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

#[test]
fn talks_to_current_servers() {
    let (url, log) = serve(|request| match request.method() {
        "tools/list" if request.body["params"]["cursor"].is_null() => request.result(json!({
            "resultType": "complete", "tools": [{ "name": "séarch it", "inputSchema": {
                "type": "object", "properties": {
                    "region": { "type": "string", "x-mcp-header": "Region" } } } }],
            // Empty, but not the end.
            "nextCursor": "",
        })),
        "tools/list" => request.result(json!({ "resultType": "complete", "tools": [
            { "name": "bad", "inputSchema": { "properties": {
                "a": { "type": "number", "x-mcp-header": "A" } } } },
            echo(),
        ] })),
        _ if request.body["params"]["requestState"] == "later" => {
            let mut result = text("{\n  \"a b\": [1.10, 2]\n}");
            result["resultType"] = "complete".into();
            request.result(result)
        }
        _ => request.result(json!({ "resultType": "input_required", "requestState": "later" })),
    });
    let connection = connect_to(json!({ "url": url, "headers": { "X-Key": "k1" } }));
    let tools = connection.tools.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["srv__s_arch_it", "srv__echo"]);
    assert!(tools.iter().all(|t| t.needs_approval));
    assert_eq!(connection.problems.len(), 1);
    assert!(
        connection.problems[0].contains("`bad`"),
        "{:?}",
        connection.problems
    );

    // JSON is made compact, without touching the values.
    let output = run(&tools, json!({ "region": "Zürich" })).unwrap();
    assert_eq!(output, r#"{"a b":[1.10,2]}"#);

    let log = log.lock().unwrap();
    let ids: Vec<_> = log.iter().map(|r| r.body["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [1, 2, 3, 4], "a new id each time");
    for request in &*log {
        assert_eq!(request.header("mcp-protocol-version"), Some(CURRENT));
        assert_eq!(request.header("mcp-method"), Some(request.method()));
        assert_eq!(request.header("x-key"), Some("k1"));
        assert_eq!(
            request.header("accept"),
            Some("application/json, text/event-stream")
        );
        let meta = &request.body["params"]["_meta"];
        assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], CURRENT);
        assert!(meta["io.modelcontextprotocol/clientCapabilities"].is_object());
    }
    let call = &log[2];
    assert_eq!(call.body["params"]["name"], "séarch it");
    assert!(call.header("mcp-name").unwrap().starts_with("=?base64?"));
    assert!(
        call.header("mcp-param-region")
            .unwrap()
            .starts_with("=?base64?")
    );
}

#[test]
fn talks_to_servers_with_sessions() {
    let expired = AtomicBool::new(false);
    let (url, log) = serve(move |request| {
        if request.head.starts_with("delete") {
            return reply(405, Value::Null);
        }
        // Only the handshake comes without a session.
        let method = request.method();
        if request.header("mcp-session-id").is_none() != (method == "initialize") {
            return request.error(400, json!({ "code": -32000, "message": "No session" }));
        }
        match method {
            "initialize" => {
                let (status, headers, body) = request.result(json!({
                    "protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {} }));
                (status, format!("{headers}Mcp-Session-Id: s1\r\n"), body)
            }
            "tools/list" => request.result(json!({ "tools": [echo()] })),
            "tools/call" if !expired.swap(true, Ordering::SeqCst) => request.error(
                404,
                json!({ "code": -32001, "message": "Session not found" }),
            ),
            "tools/call" => {
                let answer = json!({ "jsonrpc": "2.0", "id": request.body["id"],
                                     "result": text("two\nlines") });
                let answer = answer.to_string();
                // JSON can go on in the next line.
                let (a, b) = answer.split_at(answer.find(',').unwrap());
                events(&format!(
                    ": hello\r\n\r\nid: 1\r\ndata:\r\n\r\n\
                     data: {{\"jsonrpc\":\"2.0\",\"id\":\"q\",\"method\":\"ping\"}}\r\n\r\n\
                     data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}}\r\n\r\n\
                     event: message\r\ndata: {a}\r\ndata: {b}\r\n\r\n"
                ))
            }
            _ => (202, String::new(), String::new()),
        }
    });
    let tools = connect_to(json!({ "url": url })).tools.unwrap();
    assert_eq!(run(&tools, json!({ "text": "x" })).unwrap(), "two\nlines");
    drop(tools);

    // The answer to the ping is sent without waiting for it.
    let answered = |log: &[Request]| log.iter().any(|r| r.body["id"] == "q");
    let start = Instant::now();
    while !answered(&log.lock().unwrap()) && start.elapsed().as_secs() < 5 {
        thread::sleep(Duration::from_millis(5));
    }
    let log = log.lock().unwrap();
    assert!(answered(&log));
    let methods: Vec<_> = log
        .iter()
        .filter(|r| r.body["id"] != "q")
        .map(|r| {
            if r.body.is_null() {
                "DELETE"
            } else {
                r.method()
            }
        })
        .collect();
    let handshake = ["initialize", "notifications/initialized"];
    assert_eq!(methods[0], "tools/list");
    assert_eq!(methods[1..3], handshake);
    assert_eq!(methods[3..5], ["tools/list", "tools/call"]);
    // The session had expired.
    assert_eq!(methods[5..7], handshake);
    assert_eq!(methods[7..], ["tools/call", "DELETE"]);
    let call = log.iter().rfind(|r| r.method() == "tools/call").unwrap();
    assert_eq!(call.header("mcp-protocol-version"), Some("2025-06-18"));
    assert_eq!(call.header("mcp-session-id"), Some("s1"));
    assert!(call.body["params"].get("_meta").is_none());
}

#[test]
fn explains_failures() {
    let unsupported =
        json!({ "code": -32022, "message": "x", "data": { "supported": ["2030-01-01"] } });
    for (response, expected) in [
        (reply(401, json!("who?")), "headers"),
        (
            (
                302,
                "location: http://127.0.0.1:1/\r\n".into(),
                String::new(),
            ),
            "moved",
        ),
        (
            (404, String::new(), "<html>no</html>".into()),
            "HTTP 404; the user should check",
        ),
        (
            (200, String::new(), "<html>hi</html>".into()),
            "not from an MCP server",
        ),
        (
            reply(
                400,
                json!({ "jsonrpc": "2.0", "id": 1, "error": unsupported }),
            ),
            "2030-01-01",
        ),
        (events(""), "without a result"),
    ] {
        let (url, log) = serve(move |_| response.clone());
        let Err(e) = connect_to(json!({ "url": url })).tools else {
            panic!("{expected}");
        };
        assert!(format!("{e:#}").contains(expected), "{e:#}, not {expected}");
        if expected == "headers" {
            assert_eq!(
                log.lock().unwrap().len(),
                1,
                "no second try without a token"
            );
        }
    }
    for (settings, expected) in [
        (json!({ "command": "npx" }), "only remote"),
        (json!({ "url": "x", "type": "sse" }), "sse"),
        (json!({ "url": "ftp://x" }), "http://"),
        (
            json!({ "url": "http://x/${LLM_TEST_UNSET}" }),
            "LLM_TEST_UNSET is not set",
        ),
        (json!({ "url": "http://127.0.0.1:1" }), "cannot reach"),
    ] {
        let Err(e) = connect_to(settings).tools else {
            panic!("{expected}");
        };
        assert!(format!("{e:#}").contains(expected), "{e:#}, not {expected}");
    }
}

#[test]
fn offers_only_the_wanted_tools() {
    let (url, _) = serve(|request| {
        let other = json!({ "name": "other", "inputSchema": {} });
        request.result(json!({ "resultType": "complete", "tools": [echo(), other, echo()] }))
    });
    let connection = connect_to(json!({ "url": url, "tools": ["echo", "gone"] }));
    let names: Vec<_> = connection
        .tools
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["srv__echo"]);
    let problems = connection.problems.join("; ");
    assert!(problems.contains("not unique"), "{problems}");
    assert!(problems.contains("`gone`"), "{problems}");
}

#[test]
fn needs_no_configuration() {
    let dir = tempfile::tempdir().unwrap();
    assert!(connect(dir.path(), &Default::default()).unwrap().is_empty());
    fs::write(dir.path().join("mcp.json"), "{ nope").unwrap();
    assert!(connect(dir.path(), &Default::default()).is_err());
}

#[test]
fn stops_waiting_when_interrupted() {
    // Accepts connections but never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let settings = Settings {
        url: Some(format!("http://{}", listener.local_addr().unwrap())),
        kind: None,
        headers: BTreeMap::new(),
        tools: None,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let server = Server::new("srv", &settings, cancel.clone()).unwrap();
    let quiet = server.request("tools/list", json!({}), &[], Duration::from_millis(1));
    assert!(matches!(quiet, Err(Failure::Other(e)) if e.to_string().contains("no reply")));

    let start = Instant::now();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::SeqCst);
    });
    let error = server.call("x", &[], &json!({})).unwrap_err().to_string();
    assert!(error.contains("interrupted"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn renders_results() {
    let result = json!({ "content": [
        { "type": "text", "text": "a" },
        { "type": "image", "data": "xxxx", "mimeType": "image/png" },
        { "type": "resource_link", "name": "doc", "uri": "https://a.dev" },
        { "type": "resource", "resource": { "uri": "x", "text": "inside" } },
    ], "structuredContent": { "not": "repeated" } });
    assert_eq!(
        render(&result).unwrap(),
        [
            "a",
            "[image content, which cannot be shown]",
            "doc: https://a.dev",
            "inside"
        ]
    );
    let structured = json!({ "content": [], "structuredContent": { "n": 1 } });
    assert_eq!(render(&structured).unwrap(), [r#"{"n":1}"#]);
    assert_eq!(
        shorten(&context(), render(&json!({})).unwrap()),
        "[no output]"
    );
    let items = vec!["{\n  \"n\": 1\n}".to_owned(), "a  b".to_owned()];
    assert_eq!(shorten(&context(), items), "{\"n\":1}\na  b");
    let failed = json!({ "content": [{ "type": "text", "text": "bad date" }], "isError": true });
    assert_eq!(render(&failed).unwrap_err().to_string(), "bad date");
}

#[test]
fn fills_in_variables() {
    let variable = |name: &str| (name == "TOKEN").then(|| "t0".to_owned());
    assert_eq!(expand("Bearer ${TOKEN}!", variable).unwrap(), "Bearer t0!");
    assert_eq!(expand("a $TOKEN {b}", variable).unwrap(), "a $TOKEN {b}");
    assert!(expand("${OTHER}", variable).is_err());
    assert!(expand("${TOKEN", variable).is_err());
}

/// The examples from the specification.
#[test]
fn encodes_header_values() {
    for (value, expected) in [
        ("us-west1", "us-west1"),
        ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
        (" padded ", "=?base64?IHBhZGRlZCA=?="),
        ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
        ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
    ] {
        assert_eq!(header_value(value), expected);
    }
}
