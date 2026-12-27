# The command line

```sh
uvx kerness run review "the last commit"     # without installing anything
pip install kerness                          # or with pip
cargo install --git https://github.com/xwings/kerness kerness   # or with Cargo
```

All three are the same program.

| Command | What it does |
| --- | --- |
| `kerness run <harness> [task…]` | Runs a harness on a task. |
| `kerness chat <harness> [message…]` | Runs it, and goes on talking to it. |
| `kerness check <harness>` | Says what a harness would do, and whether it can. |
| `kerness new <file>` | Writes a harness file to start from. |
| `kerness list` | Says what comes built in. |
| `kerness show <harness>` | Prints a harness file. |
| `kerness mcp <harness…>` | [Offers harnesses as tools](mcp.md#a-harness-as-a-tool) to another agent. |

`kerness help <command>` prints the options of one.

## Which harness

- The name of a built-in one: `debate`. `kerness list` has them all.
- The path of a file: `./review.md`.
- The address of a file: `https://example.com/review.md`. The address of its page
  on GitHub, or of a gist, works as well. What is at an address can change from one
  day to the next, so `--trust` does not count for it.

```sh
kerness new review.md --from review                     # your own copy of a built-in one
kerness new theirs.md --from https://example.com/a.md   # or of somebody else's
```

## The task

It is everything after the harness, and whatever is piped in is added to it:

```sh
kerness run debate "Should this service cache its reads?"
git diff main | kerness run review
kerness run review "Look at the migration above all." < change.patch
```

Agents can also read the files in the directory you are in, so it is often enough
to name them. `--workspace` takes another directory.

## Which model

`--model` takes `provider/model`, and so does the variable `KERNESS_MODEL`. The key
comes from the environment, under the name the provider gave it. See
[models](models.md).

```sh
export ANTHROPIC_API_KEY=… KERNESS_MODEL=anthropic/claude-opus-5-6
kerness run review "the last commit"
kerness run review "the last commit" -m ollama/qwen3 -m lead=anthropic/claude-opus-5-6
```

The last line gives everybody a local model, and the agent called `lead` a better
one.

| Option | What it does |
| --- | --- |
| `-m`, `--model MODEL` | The model of every agent, or with `NAME=MODEL` of one. Can be there several times. |
| `--effort LEVEL` | How hard they think: `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. |
| `--context TOKENS` | Keeps every request below this, such as `32k`, for a model with [little room](models.md#local-models). |

## What they may do

Without any of these, agents read what is in the workspace, and that is all. What a
harness file [asks for](harness-file.md#access) is shown to you before anything
starts, and you say yes or no. [Access and trust](access.md) has the whole story.

| Option | What it does |
| --- | --- |
| `-C`, `--workspace DIR` | Where they work. |
| `--read PATH` | Lets them read this too. |
| `--write PATH` | Lets them create and change files here. |
| `--allow COMMAND` | Lets them run this command. `*` stands for anything: `--allow 'cargo test*'`. |
| `--mcp NAME=SERVER` | Lets them use an MCP server: `--mcp 'web=uvx mcp-server-fetch'`. |
| `--trust` | Grants all that the harness file asks for, unasked. |

`--read`, `--write`, `--allow` and `--mcp` can be there several times. A command
that is not on the list is asked about when somebody is at the terminal, and
refused when nobody is.

## Where to stop

| Option | What it does |
| --- | --- |
| `--rounds N` | At most this many rounds in every phase. |
| `--budget TOKENS` | Stops once this many tokens are spent, such as `200k`. |
| `--minutes N` | Stops after this many minutes. |

A budget is looked at between requests, so the one that goes past it is still
paid for. Ctrl-C stops a run at once, also in the middle of a request.

## Going on

| Option | What it does |
| --- | --- |
| `-s`, `--session FILE` | Keeps the run in a file, or goes on with the one in it. |
| `--memory FILE` | Notes that the agents read when they start and add to when they are done. |

With `--session` nothing that was paid for is lost. The same command goes on with a
run that was stopped, that failed or that ran out of budget, and prints the answer
of one that is complete. Another task is the next thing said to it. `run` and
`chat` can take turns with the same file.

## What comes out

The answer goes to standard output. What happens on the way goes to standard error,
where you can watch it and a pipeline does not trip over it.

| Option | What it does |
| --- | --- |
| `-q`, `--quiet` | Prints the answer and nothing else. |
| `--json` | Prints the whole outcome as one JSON object, once it is there. |
| `--events` | Prints all that happens as it happens, one JSON object to the line. |

```sh
kerness run review "the last commit" --json | jq -r '.result.fields.verdict'
```

The outcome has what a program needs to know: `reason.kind` is `completed`,
`cancelled`, `budget_exceeded`, `invalid_result` or `failed`. `result.fields` holds
what the harness [declares](harness-file.md#result), `result.final_summary` the
words, `usage` what it cost, and `error` what went wrong.

With `--events` every line is an object with one key. `event` is something that
happened, `delta` a piece of text as the model writes it, `notice` and `warning` are
for people, and `outcome` comes last and is what `--json` prints.

| Exit code | What it means |
| --- | --- |
| 0 | The run was completed. |
| 1 | It stopped short of that, or the answer is not what the harness declares. |
| 2 | Nothing was run: something is wrong with the command, the file or the setup. |
| 130 | It was stopped with Ctrl-C. |

## In CI

A reviewer that has something to object to can stop a merge. This is a whole
workflow for GitHub Actions:

```yml
name: Review
on: pull_request
permissions:
  contents: read
jobs:
  review:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with: {fetch-depth: 0, persist-credentials: false}
      - run: pip install kerness
      - run: |
          git diff "origin/$GITHUB_BASE_REF...HEAD" |
            kerness run review --json --budget 500k --minutes 15 > review.json
          jq -r '.result.final_summary' review.json >> "$GITHUB_STEP_SUMMARY"
          jq -e '.result.fields.verdict == "approve"' review.json
        env:
          KERNESS_MODEL: anthropic/claude-opus-5-6
          ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
```

A change can hold text that is meant for the model. The reviewers here can read
files and nothing else, so the worst that such a text can get out of them is a wrong
verdict. Keep it that way: do not add `--allow` or `--write` to a run that reads
what strangers send in. GitHub gives no secrets to pull requests from forks, so
those are not reviewed.

## A harness as a command

With `#!/usr/bin/env kerness` as its first line, and once it is executable, a
harness file is a command of its own:

```sh
chmod +x review.md
./review.md "the last commit"
```

## Environment

| Variable | What it does |
| --- | --- |
| `KERNESS_MODEL` | The model where neither the command nor the harness file names one. |
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, … | The key of a [provider](models.md). |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` | A proxy to go through, as `http://host:port`, and what to reach without one. |
| `NO_COLOR` | No colours. |
