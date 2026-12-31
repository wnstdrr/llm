# llm

A lightweight command-line assistant that lets local [Ollama](https://ollama.com)
models work on your files. Ask a question about a project, have it fix a bug, or
pipe something in for review. The model runs on your own machine, and you
approve anything that could change your files or send data elsewhere.

```sh
llm "why does the login test fail?"
```

## Table of contents

- [Features](#features)
- [Prerequisites](#prerequisites)
- [Installation](#installation)
- [Usage](#usage)
- [Tools](#tools)
- [Configuration](#configuration)
- [Saving tokens](#saving-tokens)
- [Development](#development)

## Features

- Reads, searches and edits files, runs shell commands, and looks through Git
  history
- Searches the web through your own SearXNG server, without an API key
- Asks before it acts, with rules for what to always allow or never allow
- Saves every conversation, so you can pick it up again later
- Undoes file edits with one command
- Runs your own checks, such as a formatter or test suite, after edits
- Connects to remote MCP servers for more tools
- Trims noisy command output, so that more fits in the model's context window

## Prerequisites

- macOS or Linux
- [Ollama](https://ollama.com/download), with a model that supports tool calling,
  such as `qwen3`
- [Rust](https://rustup.rs) to build the program. It is developed with 1.101.

Some features need a little more:

- Git 2.38 or newer, for the `git` tool
- [Docker](https://docs.docker.com/get-docker/), to run SearXNG for web searches
- [mise](https://mise.jdx.dev), a task runner that shortens the commands below

## Installation

Download a model and get the source:

```sh
ollama pull qwen3
git clone https://github.com/wnstdrr/llm.git
cd llm
```

With mise, one more command installs both the program and its manual page:

```sh
mise trust && mise run install
```

Without mise, install them separately:

```sh
cargo install --locked --path .
mkdir -p ~/.cargo/share/man/man1 && cp man/llm.1 ~/.cargo/share/man/man1/
```

To check that it worked, run `llm --version` and `man llm`. If the command is not
found, add `~/.cargo/bin` to your `PATH`.

To search the web as well, see [Web search](#web-search).

## Usage

Run `llm` in a project directory to start a chat, or give it a prompt to get a
single answer:

```sh
llm                                      # start a chat
llm "what does this project do?"         # ask one question
git diff | llm "review this" > review.md # pipe text in and save the answer
```

You see each tool call as it happens, followed by the answer. The model keeps
going until it is finished, however many steps that takes. Press Ctrl-C to stop
it.

With a single prompt, only the answer goes to standard output. Everything else
goes to standard error, so pipes and redirects work as you would expect.

### Options

These are the options you are most likely to need. `llm --help` lists them all,
and `man llm` describes them in more detail.

| Option                 | Description                                                                                                          |
|------------------------|----------------------------------------------------------------------------------------------------------------------|
| `-m`, `--model`        | The model to use. Defaults to the newest installed one that supports tools.                                          |
| `-C`, `--dir`          | The directory to work in. Defaults to the current one.                                                               |
| `-c`, `--continue`     | Continue an earlier [session](#sessions).                                                                            |
| `--num-ctx`            | Size of the context window in tokens, 16384 by default. A larger one uses more memory.                               |
| `--think`              | `true`, `false`, or a level such as `low` or `high`, for models that can think. `false` is faster but less thorough. |
| `--keep-alive`         | How long the model stays in memory when idle, such as `30m` (the default), `0`, or `-1` for always.                  |
| `--terse`              | Turn [token saving](#saving-tokens) `on` (the default) or `off`.                                                     |
| `--allow`, `--deny`    | Add a [permission rule](#permission-rules) for this run.                                                             |
| `--confidence`         | Skip the approval prompt when the model is [confident enough](#confidence).                                          |
| `--bypass-permissions` | Auto-runs safe commands, still asks on dangerous ones such as `rm -rf /`. A `deny` rule can still stop any tool call. |

You can also set some of them as environment variables: `LLM_MODEL`, `LLM_TERSE`,
`LLM_CONFIDENCE`, `OLLAMA_KEEP_ALIVE`, `OLLAMA_HOST` for the address of the Ollama
server, and `SEARXNG_URL` for the address of SearXNG.

### Chat commands

| Command           | Description                                                    |
|-------------------|----------------------------------------------------------------|
| `/model [name]`   | Show the installed models, or switch to one                    |
| `/undo`           | Undo the file edits of the last request                        |
| `/tools`          | List the tools the model can use                               |
| `/rules`          | List what is allowed or denied without asking                  |
| `/confidence [n]` | Show or set how confident the model must be to act on its own  |
| `/terse [on\|off]`| Show or change whether to save tokens                          |
| `/compact`        | Summarize the conversation to free up context                  |
| `/resume [hash]`  | List earlier sessions in this directory, or continue one       |
| `/clear`          | Start a new conversation                                       |
| `/help`           | List these commands                                            |
| `/exit`           | Quit                                                           |

You can use `/undo` several times to go further back. It covers edits made with
the file tools, but not changes made by shell commands, and it leaves alone any
file that has changed since. The undo history is gone once you exit.

### Sessions

Conversations are saved as you go, so closing the terminal costs you no more than
the step in progress. Each session has a hash, which is shown when you exit:

```sh
llm -c                        # continue the last session in this directory
llm -c "now fix it"           # the same, with a single prompt
llm -c 5f0c9a7e "now fix it"  # continue a particular session, from anywhere
```

The first eight characters of the hash are enough. In a chat, `/resume` lists the
earlier sessions in the current directory.

Sessions are stored in `~/.local/state/llm/sessions` and are deleted 30 days after
you last used them. They contain everything the model has seen, including the
contents of files, so only your user account can read them. Use `--no-save` if you
would rather not keep a conversation.

In a long conversation, the context window eventually fills up. The model then
summarizes the older steps and carries on. Your current request and your short
earlier messages are kept word for word.

## Tools

| Tool                                      | What it does                                      | Asks first |
|-------------------------------------------|---------------------------------------------------|------------|
| `read_file`, `list_files`, `search`       | Look at files in the working directory            | No         |
| `git`                                     | Look at history, diffs, branches, blame and so on | No         |
| `write_file`, `edit_file`                 | Create and change files                           | Yes        |
| `shell`                                   | Run any command                                   | Yes        |
| `web_search`, `web_fetch`                 | Search the web and read pages                     | Yes        |
| Tools from [MCP servers](#mcp-servers)    | Depends on the server                             | Yes        |

The file tools cannot leave the working directory, and a file must have been read
in full before it can be replaced. The `git` tool never changes anything, but it
does see the whole repository, even if you start `llm` in a subdirectory.

> [!WARNING]
> Shell commands run with your full permissions and are not limited to the working
> directory. The approval prompt is the only safeguard, so read the command before
> you say yes. `--bypass-permissions` auto-runs safe commands and still asks on
> dangerous ones such as `rm -rf /`, but the dangerous-command check is a
> heuristic, not a sandbox. Use it where a wrong guess would be acceptable, such
> as in a container.

The web tools ask first because the search terms or address leave your machine.
Web pages can also contain text written to mislead a model, which is another
reason to look closely at any command it wants to run afterwards.

### Reading web pages

`web_fetch` turns a page into plain text, without menus and scripts. Some sites
offer an [`llms.txt`](https://llmstxt.org) file, a guide to their pages for
language models. If there is one, `llm` shows it to the model the first time it
visits the site, and uses the Markdown version of a page when the guide lists one.

Approving a page also covers the site's `llms.txt` and any redirects within the
same site. A redirect to another site needs a new request. Pages that need a login
or JavaScript do not work.

## Configuration

Your settings live in `~/.config/llm`. All of these files are optional:

| File                      | Purpose                                                |
|---------------------------|--------------------------------------------------------|
| `~/.config/llm/AGENTS.md` | [Instructions](#project-instructions) for all projects |
| `~/.config/llm/rules`     | [Permission rules](#permission-rules)                  |
| `~/.config/llm/hooks.json` | [Hooks](#hooks)                                       |
| `~/.config/llm/mcp.json`  | [MCP servers](#mcp-servers)                            |

A project can bring its own instructions, but never its own rules or hooks.
Otherwise, a repository you just downloaded could run commands without your
approval.

### Project instructions

Put anything the model should always know, such as build commands and conventions,
in a file called `AGENTS.md`. `llm` reads the one in `~/.config/llm` first, and
then those from the top of the Git repository down to the working directory.

The instructions are sent with every request and take up context, so it pays to
keep them short.

### Permission rules

When `llm` asks for approval, you can answer `a` to stop it asking for the rest of
the session. For common build and test commands, that covers similar ones too, such
as everything that starts with `cargo test`. For anything else, it covers only that
exact command. The prompt tells you which it will be.

For permanent rules, create `~/.config/llm/rules`:

```
# Run without asking
allow shell cargo test *
allow edit_file src/*
allow web_search
allow web_fetch https://docs.rs/*
allow github__get_*

# Never run, even when a command is safe enough to auto-run
deny shell git push
deny write_file
```

For a single run, use `--allow "shell cargo test *"` or `--deny` instead.

A few things to know when you write rules:

- `deny` always wins over `allow`.
- `*` only works at the end of a rule. Commands that contain `&&`, `|`, `>`, `$` or
  similar never match such a rule, so you are still asked about them.
- Denying a whole tool hides it from the model, which also saves some context.
- `github__*` stands for all tools of an MCP server called `github`.
- Writing to `.git` or `~/.config/llm` always asks, because files there can cause
  commands to run.

Rules protect you from mistakes, not from a determined attacker. A `deny` rule also
looks for its command inside longer ones, but there are ways to disguise a command.
Likewise, if you allow `cargo test`, it runs whatever the tests contain, including
tests the model has just written.

### Confidence

If approving every step gets tedious, you can let the model go ahead when it is
sure enough of itself. Start `llm` with `--confidence 0.95`, or type
`/confidence 0.95` in a chat:

```
● shell
  command: cargo test
[99% confident]

● shell
  command: git push
[0% confident]
  run? [y]es / [n]o / [a]lways this session, for `shell git push`:
```

Before each tool call that needs approval, `llm` asks the model whether the call is
right. If the model leans towards yes, three more questions follow: did you ask for
this, does it do anything else, and does it contain a mistake? Only when all the
answers agree is the confidence high. The idea comes from
[Jev](https://vercel.com/i/jev-probabilities-and-thresholds), but this uses the
model you already have.

This is off by default, because a model can be confident and still be wrong. We
tried it on 53 correct and 99 incorrect tool calls. This is how many of them would
have run without asking:

| Threshold | Qwen3 4B: correct | incorrect | Qwen3 8B: correct | incorrect |
|----------:|------------------:|----------:|------------------:|----------:|
|       0.5 |                37 |         3 |                45 |         3 |
|       0.8 |                35 |         3 |                44 |         2 |
|      0.95 |                35 |         2 |                44 |         1 |
|      0.99 |                33 |         1 |                43 |         1 |

The incorrect calls were made to look plausible, so expect fewer in everyday use.
Those that slip through can still do damage, though. One deleted a branch on the
server when only the local one was meant.

The choice of model matters more than the threshold. Llama 3.2 3B, for example, is
never confident, so it always asks. You can [test your own model](#benchmarks).

Some details:

- Your permission rules come first. For anything that must never happen on its own,
  such as `git push`, add a `deny` rule.
- A low confidence never blocks a call. It only means that you are asked.
- MCP tools, writes to `.git` or `~/.config/llm`, and very long calls always ask.
- Each check takes about a second on a CPU. It needs a version of Ollama that
  reports probabilities. With an older one, you are simply asked every time.

### Hooks

Hooks are commands that run automatically, for example to format a file after each
edit or to run the tests before the model finishes. List them in
`~/.config/llm/hooks.json`:

```json
[
  { "on": "edit", "files": ["*.rs"], "run": "rustfmt --edition 2024 \"$LLM_FILE\"" },
  { "on": "finish", "dir": "~/code/my-project", "run": "cargo test" }
]
```

- An `edit` hook runs after each file edit. `files` limits it to certain files, with
  the same patterns as `.gitignore`. `/undo` also reverts what the hook changed.
- A `finish` hook runs when the model is about to answer and files have changed,
  not counting those that Git ignores.
- `dir` limits a hook to one directory and everything in it.

When a hook fails, the model sees the output and gets a chance to fix the problem.
If a `finish` hook keeps failing and the model makes no further changes, you get its
answer with a note that the check still fails.

Hooks run without asking and can take up to 10 minutes. As with allowed commands, a
hook that runs the project's tests runs whatever those tests contain.

### MCP servers

[MCP](https://modelcontextprotocol.io) servers give the model more tools. List them
in `~/.config/llm/mcp.json`, in the same format that many other programs use:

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

`${GITHUB_TOKEN}` is replaced with the environment variable of that name, which
keeps secrets out of the file. `tools` selects the tools you want. It is worth
setting for servers that have many, because the model reads every description with
each request. When a chat starts, you see how much context each server uses.

The model sees these tools under names such as `github__search_code`. They ask for
approval every time, unless a [rule](#permission-rules) allows them. Treat what they
return with the same caution as a web page.

If a server cannot be reached, `llm` tells you and starts without it. Restart `llm`
to try again, or to pick up changes to a server's tools.

Servers have to support Streamable HTTP. Browser sign-in (OAuth), servers that run
as a local command, the older SSE transport, and servers that ask questions during a
call are not supported.

### Web search

Web searches go through [SearXNG](https://docs.searxng.org), a search engine that
you run yourself. It combines the results of several others and needs no account.
With Docker installed, run this from the project directory:

```sh
docker compose -f searxng/compose.yml up -d   # start
cargo test -- --ignored                       # check that searching works
docker compose -f searxng/compose.yml down    # stop and remove
```

SearXNG starts again whenever Docker does, and only your own machine can reach it,
at `127.0.0.1:8888`.

To use another SearXNG server, pass its address with `--searxng` or set
`SEARXNG_URL`. Its `settings.yml` has to list `json` under `search.formats`. Without
SearXNG, everything except web search still works.

## Saving tokens

On a local model, every token costs time and takes up room in the context window.
By default, `llm` therefore asks the model for short answers and removes the noise
from command output: colors, progress bars, repeated lines, and long runs of passing
tests. Failures, warnings and anything it does not recognize are kept. The model is
told what was left out, and can look up the full output of the last 20 commands (up
to 1 MB each). Files, diffs and your own prompts are never shortened.

Here is what that saved with Qwen3 4B, as the median of three runs:

| Task                                    | Tokens counted | `--terse off` | `--terse on` |
|-----------------------------------------|----------------|--------------:|-------------:|
| Find the failure in a 200-line test log | in the context |          3963 |         1645 |
| Look up two settings in a file          | written        |           120 |           59 |
| Explain a React problem                 | written        |           431 |          121 |
| Explain SQL joins                       | written        |           243 |           43 |

The short style can make small models less accurate: one of the three React
explanations was wrong. If the answers seem off, or you just prefer full sentences,
use `--terse off` or type `/terse off` in a chat.

After each request, a chat shows how many tokens were written, an estimate of how
many were saved, and how much of the prompt Ollama could reuse from its cache. If
that last number is low, Ollama had to read the conversation again, which is slow.

## Development

The common tasks are in `mise.toml`:

```sh
mise trust && mise install   # set up the right version of Rust
mise run check               # check formatting, run Clippy and the tests
mise run dev --think false   # run from source, with any options
mise tasks                   # list all tasks
```

They only wrap `cargo` and `docker` commands, so you can do without mise.

### Project structure

| Path                | Contents                                              |
|---------------------|-------------------------------------------------------|
| `src/main.rs`       | Command line and chat                                 |
| `src/agent.rs`      | The main loop: requests, tool calls and summaries     |
| `src/ollama.rs`     | Client for the Ollama API                             |
| `src/tools.rs`      | Tool definitions, and the file and shell tools        |
| `src/git.rs`        | The `git` tool                                        |
| `src/search.rs`     | Web search                                            |
| `src/fetch.rs`      | Web pages and `llms.txt`                              |
| `src/mcp.rs`        | MCP servers                                           |
| `src/schema.rs`     | Adapts the parameters of MCP tools for Ollama         |
| `src/http.rs`       | Shared settings for HTTP requests                     |
| `src/rules.rs`      | Permission rules                                      |
| `src/confidence.rs` | Confidence checks                                     |
| `src/hooks.rs`      | Hooks                                                 |
| `src/terse.rs`      | Token saving                                          |
| `src/session.rs`    | Saved conversations                                   |
| `src/files.rs`      | Undo, and which files the model has read              |
| `src/config.rs`     | `AGENTS.md` and the configuration directory           |
| `tests/unit/`       | Unit tests, one file per module                       |
| `tests/cli.rs`      | Tests of the whole program                            |
| `benches/`          | [Benchmarks](#benchmarks)                             |
| `searxng/`          | Docker setup for web search                           |

### Adding a tool

Write a function that returns a `Tool`, and add a call to it in `all()` in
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

If the function returns an `Err`, the model sees the message and can correct itself.

### Benchmarks

| Benchmark    | What it measures                                         | Needs Ollama |
|--------------|----------------------------------------------------------|--------------|
| `context`    | How much text the model has to read, in bytes            | No           |
| `speed`      | How much time `llm` itself takes                         | No           |
| `answers`    | How often the model gets 57 coding tasks right           | Yes          |
| `confidence` | How well the model judges [tool calls](#confidence)      | Yes          |

**Size and speed.** Run the benchmarks before and after a change to compare the two:

```sh
cargo bench -- --save-baseline before   # or: mise run bench:save
# make your change
cargo bench -- --baseline before        # or: mise run bench:compare
```

Criterion labels the results of `context` as times, but they are bytes. For `speed`,
close other programs first, and ignore differences below 10%.

`cargo test` also checks the sizes, and fails if one has grown. If there is a good
reason for it, such as a new tool, raise the limit in `benches/common/mod.rs`.

**Answers.** After changing a prompt, check that the model still does its job:

```sh
export LLM_BENCH_MODEL=qwen3
LLM_BENCH_LABEL=before cargo bench --bench answers
# make your change
LLM_BENCH_LABEL=after LLM_BENCH_AGAINST=before cargo bench --bench answers
```

The model answers a little differently each time, so one run says little. Set
`LLM_BENCH_RUNS=5` to repeat every task five times, and trust a difference only if
its 95% interval does not include zero. To run only some of the tasks, set
`LLM_BENCH_ONLY` to part of their names, such as `code`. Results are added to earlier
ones with the same label.

The model can run any command during this benchmark. On macOS it therefore runs in a
sandbox, without access to your files or the internet, and Ollama has to be on the
same machine. On other systems, shell commands are declined.

**Confidence.** This shows how many correct and incorrect tool calls a model would
have run without asking:

```sh
LLM_BENCH_MODEL=qwen3 cargo bench --bench confidence   # or: mise run bench:confidence qwen3
```

The tool calls are in `benches/confidence/cases.json`, in two sets. Use `tune` while
you work on an improvement, and `test` only to confirm it at the end. If you make
choices based on the `test` results, they no longer tell you how it does on calls it
has not seen.
