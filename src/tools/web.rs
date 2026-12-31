use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::net::{fetch, search};

use super::{Context, int_arg, str_arg};

pub(super) fn search_web(ctx: &Context, args: &Value) -> Result<String> {
    let query = str_arg(args, "query")?.to_owned();
    let count = int_arg(args, "max_results").unwrap_or(5).clamp(1, 10);
    let server = ctx.searxng.clone();
    ctx.web.borrow_mut().query = query.clone();
    interruptible(ctx, move || search::search(&server, &query, count))?
}

pub(super) fn fetch_page(ctx: &Context, args: &Value) -> Result<String> {
    let url = str_arg(args, "url")?.to_owned();
    let mut guides = std::mem::take(&mut ctx.web.borrow_mut().guides);
    let (guides, result) = interruptible(ctx, move || {
        let result = fetch::fetch(&url, &mut guides);
        (guides, result)
    })?;
    ctx.web.borrow_mut().guides = guides;
    let (guide, page) = result?;

    let mut out = String::new();
    if let Some(guide) = guide {
        let max = ctx.max_output / 4;
        out = format!("Guide to this site ({}):\n", guide.url);
        let mut outputs = ctx.outputs.borrow_mut();
        let path = &page.url[fetch::origin(&page.url).len()..];
        let topic = format!("{} {path}", ctx.web.borrow().query);
        match fetch::relevant(&guide.text, &topic, max) {
            Some(part) if guide.text.len() > max => {
                let name = outputs.keep(guide.text);
                out.push_str(&format!("{part}\n[shortened; read_file {name} has all]"));
            }
            _ => out.push_str(&outputs.start(guide.text, max)),
        }
        out.push_str("\n\n");
    }
    out.push_str(&format!("Page {}:\n", page.url));
    if page.text.trim().is_empty() {
        out.push_str("[no text; the page may only work in a browser]");
        return Ok(out);
    }
    let left = ctx.max_output.saturating_sub(out.len());
    out.push_str(&ctx.outputs.borrow_mut().start(page.text, left));
    Ok(out)
}

/// On its own thread, so that Ctrl-C does not have to wait for the network.
fn interruptible<T: Send + 'static>(
    ctx: &Context,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(work()));
    loop {
        if ctx.cancel.load(Ordering::SeqCst) {
            bail!("interrupted by the user");
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(output) => return Ok(output),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("internal error"),
        }
    }
}
