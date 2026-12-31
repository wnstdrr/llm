//! Reads web pages as text. A site's `llms.txt` (<https://llmstxt.org>), a guide
//! for language models, is looked at first.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use htmd::HtmlToMarkdown;
use ureq::http::Uri;

use crate::net::http;
use crate::tools::clip;

const MAX_BYTES: u64 = 5 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// Some sites offer Markdown, which is much shorter than HTML.
const ACCEPT: &str = "text/markdown, text/plain;q=0.9, text/html;q=0.8, */*;q=0.1";

const SKIPPED: [&str; 12] = [
    "script", "style", "noscript", "template", "svg", "iframe", "img", "nav", "footer", "aside",
    "form", "button",
];

/// By address. None if there is no guide.
pub type Guides = HashMap<String, Option<String>>;

#[derive(Debug)]
pub struct Page {
    pub url: String,
    pub text: String,
}

/// One spelling for each address, so that rules can rely on it.
pub fn normalize(url: &str) -> Result<String> {
    let url = url.trim();
    let url = url.split_once('#').map_or(url, |(url, _)| url);
    let (scheme, rest) = url
        .split_once("://")
        .context("give the full URL, starting with https://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        bail!("only https:// and http:// URLs can be read");
    }
    let (host, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    if host.contains('@') {
        bail!("the URL must not contain a user name");
    }
    let mut out = format!("{scheme}://{}", host.to_ascii_lowercase());
    if !path.starts_with('/') {
        out.push('/');
    }
    for c in path.chars() {
        if c.is_ascii_graphic() && !"\"<>\\^`{|}".contains(c) {
            out.push(c);
        } else {
            let mut bytes = [0; 4];
            for byte in c.encode_utf8(&mut bytes).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    // `https://host/a/../b` would get around a rule for `https://host/a/*`.
    let path = out.split('?').next().unwrap_or_default().to_lowercase();
    if path.replace("%2e", ".").split('/').any(|part| part == "..") {
        bail!("the URL must not contain `..`");
    }
    let uri: Uri = out.parse().map_err(|e| anyhow!("invalid URL: {e}"))?;
    if uri.host().is_none_or(str::is_empty) {
        bail!("the URL has no host");
    }
    Ok(out)
}

/// `https://host/` for a normalized address.
pub fn origin(url: &str) -> &str {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..].find('/').map_or(url.len(), |i| start + i + 1);
    &url[..end]
}

/// The first time on a site, also returns its guide.
pub fn fetch(url: &str, known: &mut Guides) -> Result<(Option<Page>, Page)> {
    let url = normalize(url)?;
    let http: ureq::Agent = http::config()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(40)))
        .max_redirects(0)
        .build()
        .into();

    let mut guide = None;
    for address in guide_addresses(&url) {
        let new = !known.contains_key(&address);
        let text = known
            .entry(address.clone())
            .or_insert_with_key(|address| read_guide(&http, address));
        if let Some(text) = text {
            guide = Some((address, text.clone(), new));
            break;
        }
    }
    if let Some((address, text, _)) = &guide
        && *address == url
    {
        // It asked for the guide itself.
        let text = text.clone();
        return Ok((None, Page { url, text }));
    }
    // A listed Markdown version is better than converting the page.
    let listed = guide
        .as_ref()
        .and_then(|(address, text, _)| markdown_version(&url, address, text));
    let page = match listed.map(|listed| get(&http, &listed)) {
        Some(Ok(page)) => page,
        _ => get(&http, &url)?,
    };
    let guide = guide
        .filter(|(_, _, new)| *new)
        .map(|(url, text, _)| Page { url, text });
    Ok((guide, page))
}

/// For a part of the site, or for all of it.
fn guide_addresses(url: &str) -> Vec<String> {
    let origin = origin(url);
    let path = url[origin.len()..].split('?').next().unwrap_or_default();
    let part = path.split_once('/').map(|(part, _)| part);
    part.filter(|part| !part.is_empty())
        .map(|part| format!("{origin}{part}/llms.txt"))
        .into_iter()
        .chain([format!("{origin}llms.txt")])
        .collect()
}

fn read_guide(http: &ureq::Agent, address: &str) -> Option<String> {
    let page = get(http, address).ok()?;
    // Some sites answer every address with some page.
    let text = page.text.trim();
    (page.url.ends_with("/llms.txt") && text.starts_with('#')).then(|| text.into())
}

fn links<'a>(guide: &'a str, address: &'a str) -> impl Iterator<Item = String> + 'a {
    guide.split("](").skip(1).filter_map(move |rest| {
        let target = rest.split([')', ' ', '\n']).next()?;
        normalize(&join(address, target)).ok()
    })
}

fn markdown_version(url: &str, address: &str, guide: &str) -> Option<String> {
    fn plain(url: &str) -> &str {
        let url = url.strip_suffix(".md").unwrap_or(url);
        let url = url.strip_suffix(".html").unwrap_or(url);
        let url = url.strip_suffix("/index").unwrap_or(url);
        url.trim_end_matches('/')
    }
    links(guide, address)
        .find(|link| link.ends_with(".md") && plain(link) == plain(url))
        .filter(|link| origin(link) == origin(url))
}

/// The introduction, and the links that have the most to do with `topic`, within
/// `max` bytes. None if that is not possible.
pub fn relevant(guide: &str, topic: &str, max: usize) -> Option<String> {
    let words = |text: &str| -> HashSet<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| word.len() > 2)
            .map(Into::into)
            .collect()
    };
    let topic = words(topic);
    let lines: Vec<(&str, HashSet<String>)> = guide
        .lines()
        .filter(|line| line.contains("]("))
        .map(|line| (line, &words(line) & &topic))
        .collect();
    // A word says more the fewer links have it.
    let mut frequency: HashMap<&str, f64> = HashMap::new();
    for word in lines.iter().flat_map(|(_, words)| words) {
        *frequency.entry(word).or_default() += 1.0;
    }
    let mut best: Vec<(usize, f64)> = lines
        .iter()
        .map(|(_, words)| {
            let counts = words.iter().map(|w| frequency[w.as_str()]);
            // What is everywhere, such as the product's name, says nothing.
            let telling = counts.filter(|&n| n < 4.0 || n < lines.len() as f64 / 2.0);
            telling.map(|n| 1.0 / n).sum()
        })
        .enumerate()
        .filter(|(_, score)| *score > 0.0)
        .collect();
    if best.is_empty() {
        return None;
    }
    best.sort_by(|a, b| b.1.total_cmp(&a.1));

    let introduction = guide
        .lines()
        .take_while(|line| !line.contains("]("))
        .take(5);
    let mut out = clip(&introduction.collect::<Vec<_>>().join("\n"), max / 4);
    let mut left = max.saturating_sub(out.len());
    let mut chosen: Vec<usize> = Vec::new();
    for (i, _) in best.into_iter().take(12) {
        let length = lines[i].0.len().min(300) + 4;
        if length > left {
            break;
        }
        left -= length;
        chosen.push(i);
    }
    chosen.sort();
    for i in chosen {
        out.push('\n');
        out.push_str(&clip(lines[i].0.trim(), 300));
    }
    Some(out)
}

/// Follows redirects only within the site: the user agreed to this one.
fn get(http: &ureq::Agent, url: &str) -> Result<Page> {
    let mut url = normalize(url)?;
    for _ in 0..=MAX_REDIRECTS {
        let mut response = http
            .get(&url)
            .header("accept", ACCEPT)
            .call()
            .map_err(|e| anyhow!("cannot read {url}: {e}"))?;
        let header = |name| response.headers().get(name)?.to_str().ok();
        let status = response.status();
        if status.is_redirection() {
            let target = header("location").context("the page moved, but not where to")?;
            let target = normalize(&join(&url, target))?;
            if !same_site(&url, &target) {
                bail!("the page moved to {target}; call web_fetch with that URL to read it");
            }
            url = target;
            continue;
        }
        if !status.is_success() {
            bail!("the site returned HTTP {status}");
        }
        let kind = header("content-type").unwrap_or_default().to_lowercase();
        let kind = kind.split(';').next().unwrap_or_default().trim().to_owned();
        let readable = ["json", "xml", "yaml", "javascript", "toml"];
        if !(kind.is_empty() || kind.starts_with("text/"))
            && !readable.iter().any(|k| kind.contains(k))
        {
            bail!("this is a file of type {kind}; only text can be read");
        }
        let body = response.body_mut().with_config().limit(MAX_BYTES);
        let bytes = body.read_to_vec().context("cannot read the page")?;
        if bytes.contains(&0) {
            bail!("this is not text");
        }
        let text = String::from_utf8_lossy(&bytes);
        let text = if kind.contains("html") {
            to_markdown(&text)?
        } else {
            text.into_owned()
        };
        return Ok(Page { url, text });
    }
    bail!("too many redirects")
}

/// Ignores `www.`, but allows no step back to plain HTTP.
fn same_site(from: &str, to: &str) -> bool {
    let host = |url: &str| {
        let host = origin(url)
            .split_once("://")
            .unwrap_or_default()
            .1
            .to_owned();
        host.strip_prefix("www.").map(Into::into).unwrap_or(host)
    };
    host(from) == host(to) && (to.starts_with("https://") || from.starts_with("http://"))
}

/// `base` must be normalized.
fn join(base: &str, link: &str) -> String {
    if link.contains("://") {
        link.into()
    } else if let Some(rest) = link.strip_prefix("//") {
        format!("{}://{rest}", base.split("://").next().unwrap_or("https"))
    } else if let Some(path) = link.strip_prefix('/') {
        format!("{}{path}", origin(base))
    } else {
        let page = base.split('?').next().unwrap_or(base);
        let directory = page.rfind('/').map_or(page, |i| &page[..=i]);
        format!("{directory}{}", link.trim_start_matches("./"))
    }
}

pub fn to_markdown(html: &str) -> Result<String> {
    // Without the menus, if the page says where its content is.
    let content = ["main", "article"].iter().find_map(|tag| {
        let start = html.find(&format!("<{tag}"))?;
        let end = html.rfind(&format!("</{tag}>"))?;
        html.get(start..end)
    });
    let convert = |html: &str, skipped: &[&str]| -> Result<String> {
        let markdown = HtmlToMarkdown::builder()
            .skip_tags(skipped.to_vec())
            .build()
            .convert(html)
            .context("cannot convert the page to text")?;
        let mut out = String::new();
        let mut blank = true;
        for line in markdown.lines().map(str::trim_end) {
            // Links around an icon.
            if line.starts_with("[](") && line.ends_with(')') {
                continue;
            }
            if !(line.is_empty() && blank) {
                out.push_str(line);
                out.push('\n');
            }
            blank = line.is_empty();
        }
        Ok(out.trim().into())
    };
    if let Some(content) = content {
        let text = convert(content, &SKIPPED)?;
        if text.len() > 200 {
            return Ok(text);
        }
    }
    // Here, a header is a menu, not the title of an article.
    convert(html, &[&SKIPPED[..], &["header"]].concat())
}

#[cfg(test)]
#[path = "../../tests/unit/fetch.rs"]
mod tests;
