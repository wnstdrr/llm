//! Web search through SearXNG, which needs no account. `searxng/` holds a
//! configuration for running it.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::net::http;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Reply {
    results: Vec<Item>,
    answers: Vec<Value>,
    /// Engine name and reason.
    unresponsive_engines: Vec<(String, String)>,
}

/// Any field can be missing or null, depending on the engine.
#[derive(Deserialize)]
struct Item {
    title: Option<String>,
    url: Option<String>,
    content: Option<String>,
}

pub fn search(server: &str, query: &str, max: usize) -> Result<String> {
    let mut server = server.trim_end_matches('/').to_owned();
    if !server.contains("://") {
        server.insert_str(0, "http://");
    }
    let http: ureq::Agent = http::config()
        .timeout_global(Some(Duration::from_secs(30)))
        // SearXNG redirects `!!` queries to other sites.
        .max_redirects(0)
        .build()
        .into();
    let mut response = http
        .post(format!("{server}/search"))
        .send_form([("q", query), ("format", "json")])
        .map_err(|e| {
            anyhow!(
                "cannot reach SearXNG at {server}: {e}. The user must start it \
                 (see the README) or set SEARXNG_URL"
            )
        })?;
    match response.status().as_u16() {
        200 => {}
        403 => bail!(
            "SearXNG refused the request; the user must add `json` to \
             `search.formats` in its settings.yml"
        ),
        429 => bail!("SearXNG is limiting requests; wait before searching again"),
        _ => bail!("SearXNG returned {}", response.status()),
    }
    let body = response.body_mut().read_to_string()?;
    render(&body, max)
}

fn render(body: &str, max: usize) -> Result<String> {
    let reply: Reply = serde_json::from_str(body).context("unexpected reply from SearXNG")?;
    let mut parts = Vec::new();
    for answer in &reply.answers {
        // Plain strings in older versions, objects in newer ones.
        if let Some(text) = answer.as_str().or_else(|| answer["answer"].as_str()) {
            parts.push(format!("Answer: {}\n", squeeze(text)));
        }
    }
    let results = reply.results.into_iter().filter_map(|item| {
        let title = squeeze(&item.title.unwrap_or_default());
        let content = squeeze(&item.content.unwrap_or_default());
        Some(format!("{title}\n{}\n{content}\n", item.url?))
    });
    parts.extend(results.take(max));

    if parts.is_empty() {
        // Do not claim that nothing exists when the search failed.
        if !reply.unresponsive_engines.is_empty() {
            let engines: Vec<String> = reply
                .unresponsive_engines
                .iter()
                .map(|(name, reason)| format!("{name}: {reason}"))
                .collect();
            bail!(
                "no results, and some search engines failed ({})",
                engines.join("; ")
            );
        }
        return Ok("[no results; try other keywords]".into());
    }
    Ok(parts.join("\n"))
}

fn squeeze(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let text = words.join(" ");
    match text.char_indices().nth(500) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/search.rs"]
mod tests;
