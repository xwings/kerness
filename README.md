<p align="center">
  <img src="https://raw.githubusercontent.com/xwings/kerness/main/assets/logo.svg" alt="Kerness, the kernel for harnesses" width="560">
</p>

<p align="center">
  <strong>Agent harnesses as Markdown files.</strong><br>
  One file says who works on a task, in what order, with what tools, and what has to come out.<br>
  One command runs it, on any model. So does one line of Python or Rust.
</p>

<p align="center">
  <a href="https://github.com/xwings/kerness/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/xwings/kerness/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://pypi.org/project/kerness/"><img alt="PyPI" src="https://img.shields.io/pypi/v/kerness?color=3776AB"></a>
  <img alt="Rust 1.88+" src="https://img.shields.io/badge/rust-1.88%2B-B7410E">
  <img alt="Python 3.10+" src="https://img.shields.io/badge/python-3.10%2B-3776AB">
  <a href="https://github.com/xwings/kerness/blob/main/LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-F59E0B"></a>
</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/xwings/kerness/main/assets/demo.svg" alt="git diff | kerness run review: three reviewers read a change at the same time, and a lead keeps what holds up" width="828">
</p>

<p align="center"><sub>
  What the program prints when it reviews a change. The model in this recording is scripted.
</sub></p>

## Try it

```sh
pip install kerness
export ANTHROPIC_API_KEY=…

git diff | kerness run review -m anthropic/claude-opus-5-6
kerness run debate "Should this service cache its reads?" -m anthropic/claude-opus-5-6
```

OpenAI, Gemini, OpenRouter, Groq, Mistral, DeepSeek, xAI and Together work the same
way, and so does a model on your own machine: `-m ollama/qwen3`. To try it without
installing anything, write `uvx kerness` for `kerness`. These come with it:

| Built in | What it does |
| --- | --- |
| `review` | Three reviewers read a change, and a lead keeps what holds up. |
| `build` | Plans a change to the files here, makes it, and checks it. |
| `research` | Three researchers look into a question and test each other's findings. |
| `debate` | Two sides argue a question, and a moderator says what holds. |
| `discussion` | Three people explore a topic together, and a moderator keeps track. |
| `solo` | One agent does the task, with the tools it is given. |

## Write your own

This is all of a harness that repairs a failing test. One agent makes the change, and
another one, on another model, tries to show that it does not work:

```yaml
---
name: fix
description: Finds out why a test fails, puts it right, and proves it.
model: anthropic/claude-opus-5-6
team:
  fixer: Find the cause, and make the smallest change that removes it.
  checker:
    role: Run the tests, and look for what the change breaks.
    model: openai/gpt-5.2
    tools: [read_file, search_files, cmd]
access:
  write: [src]
  commands: ["cargo test*"]
loop:
  phases:
    - name: repair
      agents: [fixer, checker]
      rounds: 5
      advance_on: FIXED
    - name: report
      agents: [fixer]
result:
  cause: {type: str, description: What was wrong.}
  fixed: {type: bool, description: Whether all the tests pass now.}
---

The task names a test that fails. The test is right until proven otherwise, and
is not changed to make it pass. When all tests pass, the checker writes FIXED on
a line of its own.
```

```sh
kerness check fix.md                         # what it would do, and whether it can
kerness run fix.md "test_empty_line fails"   # do it
```

The header is not a hint in a prompt. The run is held to it:

- **The file decides who works when.** Agents take turns, or all start at once so that
  nobody copies from anybody, and a phase ends when the one who checks says so. No
  request is spent on asking a model whose turn it is. Where that cannot be known
  beforehand, seat an orchestrator that decides it.
- **You decide what they may do.** A file can only ask for more than reading, and
  `kerness run` shows you the list before anything starts.
- **What comes out has a type.** A field that is missing or wrong is asked for again,
  and a program can rely on what it gets.
- **Mistakes show before the first request.** A misspelled key, a tool that is not
  there, a phase that calls on nobody: `kerness check` finds them for free.

`kerness new fix.md` writes a commented file to start from, and
`kerness new mine.md --from review` a copy of a built-in one. To share a harness,
share the link: `kerness run` takes an address as well.
[The harness file](https://github.com/xwings/kerness/blob/main/docs/harness-file.md)
has every key, and
[`examples/`](https://github.com/xwings/kerness/tree/main/examples) has more of them:
for an incident, a release, a decision, a question to the web, and for documentation
that no longer says what the code does.

## In a program

Python functions are tools. Their names, docstrings and type hints are what the model
sees:

```python
import kerness


def stock(article: str) -> int:
    """Say how many pieces of an article are left."""
    return {"A-1043": 12}.get(article, 0)


result = kerness.run("solo", "Can we send 20 pieces of A-1043 today?", tools=[stock])
print(result.summary)
```

The same from Rust, with no async runtime to bring along:

```rust,no_run
fn main() -> kerness::Result<()> {
    let result = kerness::run("review", "The last commit")?;
    println!("{}", result.fields["verdict"]);
    Ok(())
}
```

A run can be watched word by word, limited in tokens, time and money, stopped at any
moment, and kept in a file, so that it goes on after a crash or when somebody has
said yes to a command the next morning. See
[runs](https://github.com/xwings/kerness/blob/main/docs/runs.md).

## With other agents

Any harness is a tool for the agent you already use. This gives Claude Code a team of
reviewers to call on:

```sh
claude mcp add review -- uvx kerness mcp review
```

And any [MCP](https://github.com/xwings/kerness/blob/main/docs/mcp.md) server is a tool
for a harness, with two lines in the file or one option:

```sh
kerness run solo "What is new in the last release of SQLite?" --mcp 'web=uvx mcp-server-fetch'
```

In a pipeline, `--json` prints everything there is to know about a run. The page on the
command line has
[a reviewer for GitHub Actions](https://github.com/xwings/kerness/blob/main/docs/command-line.md#in-ci)
that can stop a merge.

## What agents may do

They read the files in the directory they are started in, and that is all, until you
say otherwise. Paths are followed to where they lead, commands are compared as a whole
and run without a shell, and the harness file, `.git` and the session's own files cannot
be written at all. There is no sandbox behind that: a command you allow has your rights.
[Access and trust](https://github.com/xwings/kerness/blob/main/docs/access.md) says what
holds and what does not.

Kerness runs on your machine and talks to the model you name and the servers you allow.
There is no service behind it, and it reports to nobody.

## When to take something else

- For one agent that writes code with you, take Claude Code, Codex or the like. Kerness
  is good at what comes next to it: a second and third opinion, a check that is made
  every time, a task that always goes the same way.
- When the steps depend on data in ways that a list of phases cannot say, write a program.
  It can still call `kerness.run` for the steps that need judgment.
- For thousands of runs at once, or people who log in, you need a service. This is a
  library and a command.

Kerness is young. Until 1.0 a release can change the file format, and the
[changelog](https://github.com/xwings/kerness/blob/main/CHANGELOG.md) says how. It runs
on Linux and macOS, and on Windows inside WSL.

## Two artifacts, one kernel

Everything Kerness does is written in Rust, in
[`crates/kerness`](https://github.com/xwings/kerness/tree/main/crates/kerness): the crate,
and the `kerness` command in it. The Python package in
[`bindings/python`](https://github.com/xwings/kerness/tree/main/bindings/python) is a
binding to the same code, without a line of behavior of its own. It adds what Python
is expected to have: functions as tools, classes to derive from, exceptions.

## Documentation

| | |
| --- | --- |
| [The harness file](https://github.com/xwings/kerness/blob/main/docs/harness-file.md) | Every key, and the shapes that work. |
| [The command line](https://github.com/xwings/kerness/blob/main/docs/command-line.md) | Every option, pipelines, CI. |
| [Models](https://github.com/xwings/kerness/blob/main/docs/models.md) | Providers, keys, local models, one model per agent. |
| [Access and trust](https://github.com/xwings/kerness/blob/main/docs/access.md) | What agents may do, and what that does not protect you from. |
| [MCP](https://github.com/xwings/kerness/blob/main/docs/mcp.md) | Tools from servers, and harnesses as tools. |
| [Python](https://github.com/xwings/kerness/blob/main/docs/python.md) | Functions as tools, sessions, asyncio, tests. |
| [Rust](https://github.com/xwings/kerness/blob/main/docs/rust.md) | The same, as a crate. |
| [Runs](https://github.com/xwings/kerness/blob/main/docs/runs.md) | Limits, stopping, saving, approvals, leading a run yourself. |

To work on Kerness, start with
[CONTRIBUTING](https://github.com/xwings/kerness/blob/main/CONTRIBUTING.md). A security
problem goes [here](https://github.com/xwings/kerness/blob/main/SECURITY.md).

## License

MIT. See [LICENSE](https://github.com/xwings/kerness/blob/main/LICENSE).
