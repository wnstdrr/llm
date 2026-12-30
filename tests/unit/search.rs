use super::*;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

/// Returns the search outcome and the request sent.
fn exchange(status: u16, body: &str) -> (Result<String>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // Without a scheme, which must work as it does for OLLAMA_HOST.
    let server = format!("{}/", listener.local_addr().unwrap());
    let body = body.to_owned();
    let thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (mut request, mut buf) = (String::new(), [0; 4096]);
        while !request.contains("format=json") {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "incomplete request: {request}");
            request += &String::from_utf8_lossy(&buf[..n]);
        }
        write!(
            stream,
            "HTTP/1.1 {status} X\r\nconnection: close\r\nlocation: http://127.0.0.1:1/\r\n\
             content-length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        request
    });
    (search(&server, "a&b c", 2), thread.join().unwrap())
}

#[test]
fn renders_results() {
    let body = json!({
        "query": "x",
        "answers": [{"answer": "42", "url": null}, "plain"],
        "results": [
            {"title": "A", "url": "https://a.dev", "content": "one\n  two", "score": 1.0},
            {"title": "No link", "url": null, "content": null},
            {"title": "B", "url": "https://b.dev", "content": null},
            {"title": "C", "url": "https://c.dev", "content": "over the limit"},
        ],
        "unresponsive_engines": [["brave", "timeout"]],
    });
    let (output, request) = exchange(200, &body.to_string());
    assert_eq!(
        output.unwrap(),
        "Answer: 42\n\nAnswer: plain\n\nA\nhttps://a.dev\none two\n\nB\nhttps://b.dev\n\n"
    );
    assert!(request.starts_with("POST /search "), "{request}");
    assert!(request.contains("q=a%26b"), "{request}");
}

#[test]
fn explains_failures() {
    for (status, body, expected) in [
        (403, "", "search.formats"),
        (429, "", "limiting"),
        (500, "", "500"),
        (302, "", "302"),
        (200, "<html>", "unexpected reply"),
        (
            200,
            r#"{"results":[],"unresponsive_engines":[["brave","timeout"]]}"#,
            "brave: timeout",
        ),
    ] {
        let error = exchange(status, body).0.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    let empty = exchange(200, r#"{"results":[]}"#).0.unwrap();
    assert!(empty.contains("no results"));
    let error = search("http://127.0.0.1:1", "x", 1)
        .unwrap_err()
        .to_string();
    assert!(error.contains("SEARXNG_URL"), "{error}");
}

/// Needs a running instance: `cargo test -- --ignored`
#[test]
#[ignore = "needs SearXNG"]
fn live() {
    let server = std::env::var("SEARXNG_URL").unwrap_or("http://127.0.0.1:8888".into());
    let output = search(&server, "rust programming language", 5).unwrap();
    println!("{output}");
    assert!(output.contains("https://"));
}
