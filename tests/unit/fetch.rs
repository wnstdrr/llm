use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

/// Path, status, header and body of each page a site has.
type Pages = Vec<(&'static str, u16, &'static str, String)>;

/// Records the paths asked for.
fn site(pages: Pages) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let asked = log.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let mut request = String::new();
            stream.read_line(&mut request).unwrap();
            let mut line = String::new();
            while stream.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let path = request.split(' ').nth(1).unwrap().to_owned();
            let missing = ("", 404, "x: y", String::new());
            let page = pages.iter().find(|p| p.0 == path).unwrap_or(&missing);
            asked.lock().unwrap().push(path);
            let (_, status, header, body) = page;
            let _ = write!(
                stream.get_mut(),
                "HTTP/1.1 {status} X\r\nconnection: close\r\n{header}\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, log)
}

const HTML: &str = "content-type: text/html; charset=utf-8";
const MARKDOWN: &str = "content-type: text/markdown";

fn page(url: &str) -> Result<Page> {
    fetch(url, &mut Guides::new()).map(|(_, page)| page)
}

#[test]
fn reads_the_guide_first_and_only_once() {
    let guide = "# Site\n\n- [Start](/docs/start.md): begin here\n";
    let (base, asked) = site(vec![
        ("/llms.txt", 200, "content-type: text/plain", guide.into()),
        ("/docs/start.md", 200, MARKDOWN, "# Start".into()),
        ("/docs/start", 200, HTML, "<p>Start</p>".into()),
        ("/other", 200, HTML, "<p>Other</p>".into()),
    ]);
    let mut guides = Guides::new();
    let (found, page) = fetch(&format!("{base}/docs/start/"), &mut guides).unwrap();
    assert_eq!(found.unwrap().text, guide.trim());
    // The guide lists a Markdown version, so there is no need for the HTML.
    assert_eq!(page.text, "# Start");
    assert_eq!(page.url, format!("{base}/docs/start.md"));

    let (found, page) = fetch(&format!("{base}/other#part"), &mut guides).unwrap();
    assert!(found.is_none(), "it was shown already");
    assert_eq!(page.text, "Other");
    assert_eq!(
        *asked.lock().unwrap(),
        ["/docs/llms.txt", "/llms.txt", "/docs/start.md", "/other"]
    );

    // Asking for the guide itself is not two requests or two copies.
    let (found, page) = fetch(&format!("{base}/llms.txt"), &mut guides).unwrap();
    assert!(found.is_none());
    assert_eq!(page.text, guide.trim());
    assert_eq!(asked.lock().unwrap().len(), 4);
}

#[test]
fn does_without_a_guide() {
    let everything = "<!doctype html><title>Welcome</title><p>Not a guide";
    let (base, _) = site(vec![
        ("/llms.txt", 200, HTML, everything.into()),
        ("/a", 200, MARKDOWN, "text".into()),
    ]);
    let (found, page) = fetch(&format!("{base}/a"), &mut Guides::new()).unwrap();
    assert!(found.is_none());
    assert_eq!(page.text, "text");
}

#[test]
fn stays_on_the_site() {
    let (other, asked) = site(vec![("/", 200, HTML, "secret".into())]);
    let away = format!("location: {}/", other.replace("127.0.0.1", "localhost"));
    let away: &'static str = away.leak();
    let (base, _) = site(vec![
        ("/near", 302, "location: a/b?c=1", String::new()),
        ("/a/b?c=1", 200, MARKDOWN, "here".into()),
        ("/away", 301, away, String::new()),
        ("/loop", 301, "location: /loop", String::new()),
        ("/image", 200, "content-type: image/png", "x".into()),
        ("/binary", 200, "x: y", "a\0b".into()),
    ]);
    assert_eq!(page(&format!("{base}/near")).unwrap().text, "here");
    for (path, expected) in [
        ("away", "the page moved to http://localhost"),
        ("loop", "too many redirects"),
        ("image", "image/png"),
        ("binary", "not text"),
        ("missing", "HTTP 404"),
    ] {
        let error = page(&format!("{base}/{path}")).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    assert!(
        asked.lock().unwrap().is_empty(),
        "nobody agreed to that site"
    );
    assert!(same_site("https://a.b/x", "https://www.a.b/y"));
    assert!(!same_site("https://a.b/", "http://a.b/"));
    assert!(!same_site("https://a.b/", "https://a.b.c/"));
}

#[test]
fn normalizes_addresses() {
    for (url, expected) in [
        ("https://Example.com", "https://example.com/"),
        (" HTTPS://a.b/C?d=E#f ", "https://a.b/C?d=E"),
        ("https://a.b?q", "https://a.b/?q"),
        ("https://a.b/Köln x", "https://a.b/K%C3%B6ln%20x"),
        ("https://a.b/x..y/", "https://a.b/x..y/"),
    ] {
        assert_eq!(normalize(url).unwrap(), expected);
    }
    for url in [
        "example.com",
        "file:///etc/passwd",
        "https://",
        "https://good.com@evil.com/",
        "https://a.b/x/../y",
        "https://a.b/x/%2E%2e/y",
    ] {
        assert!(normalize(url).is_err(), "{url}");
    }
    assert_eq!(origin("https://a.b/c/d"), "https://a.b/");
}

#[test]
fn keeps_the_content_of_a_page() {
    let text = "Real content. ".repeat(20);
    let html = format!(
        "<html><head><style>x{{}}</style><script>bad()</script></head><body>\
         <nav><a href='/'>Menu</a></nav><main class=x><header><h1>Title</h1></header>\
         <p>{text}</p><pre><code>let a = 1;\n\nlet b = 2;</code></pre>\
         <p><a href=\"/x\"><svg></svg></a></p><a href=\"/next\">Next</a></main><footer>Legal</footer></body></html>"
    );
    let out = to_markdown(&html).unwrap();
    for part in [
        "# Title",
        "Real content.",
        "let a = 1;\n\nlet b = 2;",
        "[Next](/next)",
    ] {
        assert!(out.contains(part), "{part} is missing in {out}");
    }
    for part in ["Menu", "/x", "bad()", "Legal", "x{}"] {
        assert!(!out.contains(part), "{part} is in {out}");
    }
    // A nearly empty main element, filled in later by a script.
    let out = to_markdown("<header>Menu</header><main></main><p>Text</p>").unwrap();
    assert_eq!(out, "Text");
}

#[test]
fn finds_the_relevant_links() {
    let mut guide = String::from("# Site\n\n> What it is\n\n## Pages\n");
    for i in 0..200 {
        guide += &format!("- [Page {i}](https://a.b/docs/{i}): about the docs\n");
    }
    guide += "- [Webhooks](https://a.b/docs/hooks): receive events by webhook\n";
    let part = relevant(&guide, "webhook retry https://a.b/docs/x", 500).unwrap();
    assert!(part.starts_with("# Site\n\n> What it is"), "{part}");
    assert!(part.contains("docs/hooks") && part.len() <= 500, "{part}");
    assert!(relevant(&guide, "unrelated", 500).is_none());
    assert!(
        relevant(&guide, "docs", 500).is_none(),
        "that is every page"
    );
}
