use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde_json::Value;

use crate::model::terse::Terse;

use super::{Context, Subject, Tool, int_arg, json, or_placeholder, str_arg};

/// Per command, to read later as `output:N`.
const MAX_OUTPUT_KEPT: usize = 1024 * 1024;

pub(super) fn shell(ctx: &Context, args: &Value) -> Result<String> {
    let timeout = int_arg(args, "timeout_secs").unwrap_or(120).clamp(1, 600);
    let mut command = Command::new("sh");
    command.arg("-c").arg(str_arg(args, "command")?);
    let timeout = Duration::from_secs(timeout as u64);
    let done = run_command(ctx, command, timeout, MAX_OUTPUT_KEPT)?;
    let fold = ctx.terse != Terse::Off;
    let mut text = ctx
        .outputs
        .borrow_mut()
        .shorten(done.text, ctx.max_output, fold);
    if let Some(status) = done.status {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&status);
    }
    Ok(or_placeholder(text, "[no output]"))
}

pub struct Finished {
    /// Standard output and error, interleaved.
    pub text: String,
    /// The middle of `text` was left out.
    pub omitted: bool,
    /// None if it did not exit by itself.
    pub code: Option<i32>,
    /// What went wrong, if anything.
    pub status: Option<String>,
}

/// Timeout and Ctrl-C also stop everything the command started. Keeps only about
/// `keep` bytes of the output.
pub fn run_command(
    ctx: &Context,
    mut command: Command,
    timeout: Duration,
    keep: usize,
) -> Result<Finished> {
    let (mut reader, writer) = std::io::pipe()?;
    let mut child = command
        .current_dir(&ctx.root)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        // Its own process group, so that everything it starts can be stopped.
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot run {}", command.get_program().display()))?;
    // It holds the write end of the pipe, which would never close.
    drop(command);

    let output = Arc::new(Mutex::new(Output::new(keep)));
    let sink = output.clone();
    let reader = thread::spawn(move || {
        let mut buf = [0; 8192];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            sink.lock().unwrap().push(&buf[..n]);
        }
    });

    let deadline = Instant::now() + timeout;
    let (code, status) = loop {
        if let Some(status) = child.try_wait()? {
            break match status.code() {
                Some(0) => (Some(0), None),
                Some(code) => (Some(code), Some(format!("[exit code {code}]"))),
                None => (None, Some(format!("[{status}]"))),
            };
        }
        if ctx.cancel.load(Ordering::SeqCst) {
            break (None, Some("[interrupted by the user]".into()));
        }
        if Instant::now() > deadline {
            let seconds = timeout.as_secs();
            break (None, Some(format!("[killed after {seconds}s timeout]")));
        }
        thread::sleep(Duration::from_millis(10));
    };
    // SAFETY: killpg only sends a signal; the group was created for this child.
    unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    let _ = child.wait();

    // A process that moved to another group could hold the pipe open forever.
    let give_up = Instant::now() + Duration::from_secs(1);
    while !reader.is_finished() && Instant::now() < give_up {
        thread::sleep(Duration::from_millis(5));
    }

    let mut output = output.lock().unwrap();
    Ok(Finished {
        text: output.render(),
        omitted: output.omitted > 0,
        code,
        status,
    })
}

/// Keeps the beginning and end of a stream in bounded memory.
struct Output {
    bytes: Vec<u8>,
    half: usize,
    omitted: usize,
}

impl Output {
    fn new(max: usize) -> Self {
        Self {
            bytes: Vec::new(),
            half: max / 2,
            omitted: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
        if self.bytes.len() > self.half * 4 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.bytes.len() > self.half * 2 {
            let tail = self.bytes.len() - self.half;
            self.omitted += tail - self.half;
            self.bytes.drain(self.half..tail);
        }
    }

    fn render(&mut self) -> String {
        self.trim();
        if self.omitted == 0 {
            return String::from_utf8_lossy(&self.bytes).into_owned();
        }
        let (head, tail) = self.bytes.split_at(self.half);
        format!(
            "{}\n[{} bytes omitted]\n{}",
            String::from_utf8_lossy(head),
            self.omitted,
            String::from_utf8_lossy(tail)
        )
    }
}

/// The shell tool.
pub(super) fn tools() -> Vec<Tool> {
    vec![Tool {
        name: "shell".into(),
        description: "Run a shell command in the workspace and return its output. \
            Background processes are stopped when the command returns.\
        "
        .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Command for sh -c"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Defaults to 120, at most 600"
                }
            },
            "required": ["command"]
        }),
        subject: Subject::Command("command"),
        needs_approval: true,
        check: None,
        run: Box::new(shell),
    }]
}
