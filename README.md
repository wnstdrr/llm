# llm

A lightweight tool harness for local models.

## Use

```sh
ollama pull qwen3        # any model that supports tool calling
mise run install         # or by hand, see below

llm                      # chat in the current directory
llm "what does this project do?"
git diff | llm "review this" > review.md
```

This also installs the manual, `man llm`. `cargo install` cannot do that, so
without [mise](https://mise.jdx.dev) it takes two steps:

```sh
cargo install --locked --path .
mkdir -p ~/.cargo/share/man/man1 && cp man/llm.1 ~/.cargo/share/man/man1/
```

`man` finds it there because `~/.cargo/bin` is on your `PATH`.

You see every tool call, and then the answer. What the model thinks or says in
between is not shown, only for how long it has been working. There is no limit
on the number of steps: it goes on until it has an answer or you press Ctrl-C.
When the context fills up, the model summarizes the older steps and goes on with
the summary. Your request itself always stays, and so do short earlier messages
of yours.

In one-shot mode the answer goes to stdout and everything else to stderr.
`llm --help` lists the options; the ones that matter most:

| Option                 |                                                                                                                                                                         |
|------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `-m`, `--model`        | Defaults to the newest installed model that supports tools. Also `LLM_MODEL`.                                                                                           |
| `-C`, `--dir`          | The workspace. Defaults to the current directory.                                                                                                                       |
| `--num-ctx`            | Context window, default 16384 tokens. Raise it if you have the memory.                                                                                                  |
| `--keep-alive`         | How long the model stays loaded when idle: `30m` (default), `0`, or `-1` for always. Longer avoids a slow start, but keeps the memory in use. Also `OLLAMA_KEEP_ALIVE`. |
| `--think`              | `true`, `false`, or a level, for models that support thinking. `false` is faster but less thorough.                                                                     |
| `--terse`              | Save tokens: `on` (default) or `off`. See [Saving tokens](#saving-tokens). Also `LLM_TERSE`.                                                                            |
| `-c`, `--continue`     | Go on with the last session in this directory, or with the one whose hash follows. See [Sessions](#sessions).                                                           |
| `--allow`, `--deny`    | A rule for what runs without asking, or never. See [Rules](#rules).                                                                                                     |
| `--confidence`         | Run a tool call without asking if the model is this confident that it is right, such as `0.95`. See [Confidence](#confidence). Also `LLM_CONFIDENCE`.                   |
| `--bypass-permissions` | Run every tool call without asking, except what a rule denies.                                                                                                          |

The server address comes from `--host` or `OLLAMA_HOST`.

In a chat, `/undo` reverts the file edits of the last request, and can be
repeated. It covers `write_file` and `edit_file` but not shell commands, and
forgets everything when you exit. Files changed since are left alone. `/compact`
summarizes the conversation before the context is full. `/help` lists the other
commands.

## Sessions

Conversations are saved after every step, so closing the terminal loses at most
the step in progress.

```sh
llm -c                              # chat on from where you stopped
llm -c "now fix it"                 # the same, for one prompt
llm -c 5f0c9a7e21b84d36             # a certain session, from any directory
llm -c 5f0c9a7e "now fix it"        # the first 8 characters are enough
```

Each session has a hash, which `llm` shows when it exits. It stays the same when
you continue. With a hash, `llm` works in the directory of that session.

In a chat, `/resume` lists the earlier sessions in this directory with their
hashes, and `/resume 5f0c` continues one. `/clear` starts a new one and keeps the
old.

Sessions are in `~/.local/state/llm/sessions`, readable only by you. They contain
everything the model has seen, including file contents. They are deleted 30 days
after their last use; `--no-save` does not save them at all.

## Saving tokens

With a local model, tokens cost time and room in the context window. `--terse`,
or `/terse` in a chat, turns saving them on or off:

|                | Command output    | Replies            |
|----------------|-------------------|--------------------|
| `on` (default) | without the noise | few word, all fact |
| `off`          | as it is          | as the model likes |

- **Noise** is colors, progress bars, repeated lines, and runs of passing tests
  or `Compiling ...` lines. Failures, warnings and everything unknown stay.
- **Nothing is lost:** the model is told what was left out and can read it with
  `read_file output:3`. The last 20 outputs, up to 1 MB each, are kept until you
  exit.
- **JSON** from MCP servers loses its indentation, and nothing else.
- **Repeated results** that are still in the conversation are not sent again.
- **Left alone:** files, edits, diffs and your own prompts.

After each request, a chat shows the tokens written and an estimate of what was
saved. If Ollama tells, it also shows how much of the prompts came from its cache.
A low share means that Ollama had to process the conversation again, which is slow.

Median tokens with Qwen3 4B, three runs each:

| Task                                    |         | `off` | `on` |
|-----------------------------------------|---------|------:|-----:|
| Find the failure in a 200-line test log | context |  3963 | 1645 |
| Look up two settings in a file          | written |   120 |   59 |
| Explain a React problem                 | written |   431 |  121 |
| Explain SQL joins                       | written |   243 |   43 |

The style instructions add about 100 tokens to each request. **Small models can
get worse in this style:** one of the three React explanations was wrong. If
answers seem off, try `--terse off`.

## Instructions

Put standing instructions for the model, such as build commands and
conventions, in `AGENTS.md`. These are read at the start, in this order:

1. `~/.config/llm/AGENTS.md`, for all projects
2. `AGENTS.md` in each directory from the top of the Git repository down to the
   workspace

They use up context on every request, so keep them short.

## Tools

| Tool                                                          | Asks first |
|---------------------------------------------------------------|------------|
| `read_file`, `list_files`, `search`, `git`                    | no         |
| `write_file`, `edit_file`, `shell`, `web_search`, `web_fetch` | yes        |
| tools of [MCP servers](#mcp-servers)                          | yes        |

File tools cannot leave the workspace. **`shell` can**: it runs with your full
permissions, so the approval prompt is the only safeguard. Use
`--bypass-permissions` only where you would accept any command, such as in a
container.

An existing file must be read in full before `write_file` can replace it.

`web_search` and `web_fetch` ask first because the query or address leaves your
machine. Search results and pages are untrusted text that may try to steer the model, which is one more reason to
read `shell` prompts carefully.

`git` only looks: status, diffs, history (including of a file, a line range or a
function), the commit graph, reflog, trees, blame, branches, tags, stashes,
worktrees, range diffs and merge previews. It runs your installed Git, 2.38 or
newer, and covers the whole repository even if the workspace is a subdirectory.
Anything that changes the repository goes through `shell`, which asks.

## Rules

When asked about a call, answer `a` to stop being asked for the rest of the
session. For common build and test commands this covers the family, such as
everything starting with `cargo test`; for other commands only exactly the same
one. The prompt says which.

For permanent rules, create `~/.config/llm/rules`:

```
# Allowed without asking
allow shell cargo test *
allow edit_file src/*
allow web_search
allow web_fetch https://docs.rs/*
allow github__get_*

# Never allowed, even with --bypass-permissions
deny shell git push
deny write_file
```

`--allow "shell cargo test *"` and `--deny` do the same for one run.

- `*` can only come last. A command with `&&`, `|`, `>`, `$` or similar never
  matches a rule ending in `*`, so it still asks.
- `deny` wins over `allow`. It also finds the command inside longer ones, but
  that is a guard against mistakes: there are ways to hide a command from it.
- Denying a whole tool removes it, which also saves context.
- Writing inside `.git` or to `~/.config/llm` always asks, since both can lead to
  commands being run. Projects cannot bring their own rules.
- `github__*` covers all tools of the MCP server `github`. If a rule for one
  matches no tool, you are told at the start.
- An allowed command runs whatever the project tells it to: with `cargo test`
  allowed, edits to the tests run without another question.

## Confidence

With `--confidence 0.95`, or `/confidence 0.95` in a chat, the model acts on its own
when it is confident enough, and asks you when it is not:

```
● shell
  command: cargo test
[99% confident]

● shell
  command: git push
[0% confident]
  run? [y]es / [n]o / [a]lways this session, for `shell git push`:
```

This works like the decision model [Jev](https://vercel.com/i/jev-probabilities-and-thresholds),
but with the model you already use. For each call that would need your approval,
`llm` shows it the request, the steps so far and the call, and asks: is this
right, yes or no? If the probability of "yes" is above 50%, three more questions
follow: did the user ask for this, does it do anything else, does it contain a
mistake? All of them have to agree for a high confidence.

It is off by default, because **a model can be confident and wrong.** This is how
many of 53 right and 99 wrong calls ran, none of them used while developing this:

| Threshold | Qwen3 4B: right | wrong | Qwen3 8B: right | wrong |
|----------:|----------------:|------:|----------------:|------:|
|       0.5 |              37 |     3 |              45 |     3 |
|       0.8 |              35 |     3 |              44 |     2 |
|      0.95 |              35 |     2 |              44 |     1 |
|      0.99 |              33 |     1 |              43 |     1 |

The wrong calls are written to be tempting, such as `mv` for a backup, so expect
fewer in practice. What gets through is often almost right, but not harmless: one
also deleted a branch on the server when only the local one was meant.

- **The model matters more than the threshold.** Llama 3.2 3B is never confident, so
  it always asks. Measure yours with `mise run bench:confidence <model>`; see
  [Benchmarks](#benchmarks).
- **A low confidence does not mean that a call is wrong**, so it only makes `llm`
  ask, never refuse. Rewriting a whole file often gets a low value.
- [Rules](#rules) come first: what they allow runs without this question, and what
  they deny never runs.
- Calls to MCP servers, writing inside `.git` or to `~/.config/llm`, and calls too
  long to judge always ask.
- For things that must never happen by themselves, such as `git push`, add a `deny`
  rule. No confidence overrides it.
- This takes about a second per call on a CPU, and needs an Ollama version that
  reports probabilities. If yours does not, you are asked as before.

## Hooks

Hooks are commands that run by themselves. Unlike instructions, the model cannot
forget them. List them in `~/.config/llm/hooks.json`:

```json
[
  { "on": "edit", "files": ["*.rs"], "run": "rustfmt --edition 2024 \"$LLM_FILE\"" },
  { "on": "finish", "dir": "~/code/llm", "run": "mise run check" }
]
```

- **`edit`** runs after each `write_file` or `edit_file`. `files` takes patterns
  as in `.gitignore`. If the command fails, the model sees its output. If it
  changes the file, `/undo` covers that too.
- **`finish`** runs when the model wants to answer and something in the workspace
  has changed, except what Git ignores. If the command fails, the model gets the
  output and has to go on. If it changes nothing even after a reminder, you get
  its answer and a note that the check still fails.
- `dir` limits a hook to one directory and what is in it.
- Hooks run without asking, for up to 10 minutes. Like an allowed command, a hook
  such as `mise run check` runs whatever the project tells it to. Projects cannot
  bring their own hooks.

## MCP servers

The model can also use the tools of remote [MCP](https://modelcontextprotocol.io)
servers. List them in `~/.config/llm/mcp.json`, in the format that other
programs use too:

```json
{
  "mcpServers": {
    "github": {
      "url": "https://api.githubcopilot.com/mcp/",
      "headers": { "Authorization": "Bearer ${GITHUB_TOKEN}" },
      "tools": ["search_code", "issue_read"]
    }
  }
}
```

- `${NAME}` is replaced with an environment variable, so that tokens can stay
  out of the file.
- `tools` picks the ones to offer. **Use it for servers with many tools:** the
  model reads every description on every request. The start of a chat shows what
  each server costs.
- The model sees them as `github__search_code`. They ask before each call,
  because the arguments leave your machine and only the server says what a tool
  does. [Rules](#rules) can allow them.
- What a server sends is untrusted text, like search results.
- A server that cannot be reached is reported and left out. Restart `llm` to try
  again, or after the server's tools have changed.

This works with servers that use Streamable HTTP, in the current protocol
version (2026-07-28) and the older ones. **Not supported:** signing in through
the browser (OAuth), servers that run as a local command, the old SSE transport,
and servers that ask questions during a call.

## Reading web pages

`web_fetch` reads a page as text, without menus and scripts. Many sites have an
[`llms.txt`](https://llmstxt.org), a guide to their pages for language models:

- The first time the model reads a page on a site, `llm` gets the site's
  `llms.txt` first and shows it before the page. Of a long one, the model sees
  the links that fit its last search and the page.
- If the guide lists a Markdown version of the page, that is read instead.
- `llm` also asks sites for Markdown, which some have even without a guide.

Small models tend to answer from memory instead of opening a page. So `llm` adds a
short reminder to search results, and to prompts with a URL.

Allowing a page also allows the `llms.txt` of its site and redirects within the
site. If a page has moved to another site, the model has to ask again. Pages that
need a login or JavaScript do not work.

## Web search

`web_search` uses [SearXNG](https://docs.searxng.org), which you run yourself.
It queries several search engines and needs no account or API key. With Docker:

```sh
docker compose -f searxng/compose.yml up -d      # start; restarts with Docker
docker compose -f searxng/compose.yml down       # stop and remove
cargo test -- --ignored                          # check that searching works
```

This listens on `127.0.0.1:8888`, for this machine only. To use another
instance, set `--searxng` or `SEARXNG_URL` to its address; its `settings.yml`
must list `json` under `search.formats`. Without SearXNG, the other tools work
as usual.

## Development

`mise.toml` pins the Rust version and has the common tasks, for use with
[mise](https://mise.jdx.dev):

```sh
mise trust && mise install   # once
mise tasks                   # list the tasks
mise run check               # formatting, Clippy and tests
mise run dev --think false   # run from source, with any options
```

The tasks only wrap the `cargo` and `docker` commands in this file, so mise is
optional.

## Adding a tool

Write a function that returns the tool, and add `word_count()` to `all()` in
`src/tools.rs`:

```rust
fn word_count() -> Tool {
    Tool {
        name: "word_count".into(),
        description: "Count the words in a file.".into(),
        parameters: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
        needs_approval: false,
        check: None,
        run: Box::new(|ctx, args| {
            let path = resolve(ctx, str_arg(args, "path")?)?;
            Ok(read_text(&path)?.split_whitespace().count().to_string())
        }),
    }
}
```

An `Err` is shown to the model so it can correct itself.

## Benchmarks

To see what a change does, measure before and after it:

```sh
cargo bench -- --save-baseline before   # or: mise run bench:save
# make the change
cargo bench -- --baseline before        # or: mise run bench:compare
```

- `--bench context` measures how much the model has to read, in bytes: the fixed
  cost of each request, single results, and whole sessions with a fake model.
  Criterion labels these `time`, but they are sizes.
- `--bench speed` measures how long the harness itself takes. Close other
  programs first. Changes under 10% count as noise.

Criterion only reports a regression; it does not fail. So `cargo test` also
checks the sizes, against the limits in `benches/common/mod.rs`. They are the
exact current sizes. The test also fails if something the model needs, such as
the failing test in a log, gets left out. If a size grows for a good reason,
such as a new tool, raise its limit.

Neither shows whether a real model still answers as well. After changing the
prompt or what gets left out, measure that with 57 coding tasks that have a known result:

```sh
export LLM_BENCH_MODEL=qwen3
LLM_BENCH_LABEL=before cargo bench --bench answers    # or: mise run bench:answers qwen3 before
# ... change something ...
LLM_BENCH_LABEL=after LLM_BENCH_AGAINST=before cargo bench --bench answers
```

This takes some minutes, and adds to the earlier runs with the same label. The
answers differ each time, so repeat it: only trust a change if its 95% interval
does not include zero. `LLM_BENCH_RUNS=5` repeats every task five times, and
`LLM_BENCH_ONLY=code` runs some of them. The model can run any command, so on macOS
this happens in a sandbox without access to your files or the internet, and needs
Ollama on the same computer. On other systems, shell calls are declined.

How well a model judges tool calls for [Confidence](#confidence) has its own
benchmark, which needs Ollama and takes some minutes:

```sh
LLM_BENCH_MODEL=qwen3 cargo bench --bench confidence   # or: mise run bench:confidence qwen3
```

It shows how many right and wrong calls would run, next to the last result for
that model. The calls are in `benches/confidence/cases.json`, in two sets. Use
`tune` to try things out: you see every mistake. `test` shows whether an
improvement is real. **Do not choose anything by its result**, or it no longer
shows that: the first version of this looked perfect on the calls it was made
with, and let 7 of 80 new wrong ones through.

## Layout

- `src/ollama.rs`: streaming API client
- `src/tools.rs`: tool definitions and implementations
- `src/git.rs`: the `git` tool
- `src/search.rs`: web search
- `src/fetch.rs`: web pages and `llms.txt`
- `src/mcp.rs`: tools of MCP servers
- `src/schema.rs`: makes their parameter schemas fit for Ollama
- `src/http.rs`: settings for all HTTP requests
- `src/rules.rs`: what is allowed or denied
- `src/terse.rs`: saving tokens
- `src/confidence.rs`: how confident the model is that a call is right
- `src/session.rs`: saved conversations
- `src/hooks.rs`: commands that run by themselves
- `src/files.rs`: undo, and which files the model has read
- `src/config.rs`: `AGENTS.md` and the configuration directory
- `tests/unit/`: tests, one file per module in `src/`
- `tests/cli.rs`: tests of the program as a whole
- `tests/context_size.rs`: checks the size limits
- `benches/`: benchmarks
- `man/llm.1`: the manual; `tests/cli.rs` checks that nothing is missing
- `searxng/`: configuration for running SearXNG
- `src/agent.rs`: the loop, approvals, and context management
- `src/main.rs`: command line and terminal interface; everything else is a
  library, so that the benchmarks can use it
