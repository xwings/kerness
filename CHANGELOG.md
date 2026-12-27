# Changelog

Until 1.0 a release can change the file format and the API. What you have to change
is said for each.

## 0.2.0, not released yet

Kerness was a library to build harnesses with. It is still that, and it now runs them
as well: a harness is one file with everything in it, and there is a command for it.

### New

- **A command.** `kerness run`, `chat`, `check`, `new`, `list`, `show` and `mcp`. It
  comes with `pip install kerness`, and with the crate.
- **A harness file that is complete.** `team`, `model`, `reasoning_effort`, `persona`,
  `language`, `topic`, `access`, `mcp` and `metadata` are new in the header. A
  harness no longer needs a program that seats its agents.
- **Teams that need no orchestrator.** A phase names its `agents`, lets them work at the
  same time with `parallel`, and ends on a word of whoever checks, with `advance_on`.
  Nothing is spent on asking a model whose turn it is. One agent alone is a team too.
- **Models by name**, such as `anthropic/claude-opus-5-6` or `ollama/qwen3`, for twelve
  providers. Agents of one team can use different ones.
- **MCP in both directions.** Servers are tools for a harness, and `kerness mcp` makes
  harnesses tools for any agent.
- **Tools to work with files**: `write_file`, `edit_file`, `find_files`, `search_files`,
  and `edit_memory` for notes. Writing has a list of its own, `allowed_writes`.
- **Runs that go on.** `follow_up` says something more, `reopen` takes up a run that
  was stopped, that failed or that ran out of budget, and `adapt` goes on under a new
  setup.
- **Text as it is written**, with `delta_sink`.
- **Stopping at once**: `cancel`, a time limit and Ctrl-C interrupt a request that is
  under way.
- **In Python**: `kerness.run`, functions as tools from their type hints, `async`
  functions, `kerness.McpServer`, and type stubs.
- **Built in**: `solo`, `review` and `build`, and teams for `debate`, `discussion` and
  `research`, so that all of them run as they are.
- **Models with little room.** A request that a server refuses as too long is made
  shorter and sent again, and later ones stay below that size. What fills it is mostly
  what tools returned, so the old results go first, and the latest are shortened.
- The proxy that `HTTPS_PROXY` and the like name is used.

### What to change

- **A key that a harness file does not know is an error**, with what was probably meant.
  Data of your own goes under `metadata`.
- **The built-in `debate` and `research` run by themselves.** The phases call on
  everybody, and the orchestrator is asked at the end. One that routes every turn is
  written as shown under
  [an orchestrator](https://github.com/xwings/kerness/blob/main/docs/harness-file.md#an-orchestrator).
- **`temperature` and `top_p` are not sent unless you set them**, because newer models
  refuse them. In Rust both are an `Option`, and `DEFAULT_TEMPERATURE` and
  `DEFAULT_TOP_P` are gone.
- **`reasoning_effort` is not `high` any more** unless you say so. In Rust it is an
  `Option` in `SessionConfig`.
- **There is no pause between turns.** `turn_delay` was a second, and is zero.
- **What a Python tool returns reaches the model as JSON** when it is no text. A list
  used to be joined with commas.
- **A field that the harness does not declare is dropped from the result**, and does
  not make it invalid.
- **`end_reason` is empty for a run that was stopped** before its harness was through.
- **A session that 0.1 left unfinished** can be gone on with, but only under the new
  setup: `start(adapt=True)`, or `adapt: true` in `RunOptions`.
- In Rust, `LoopSpec::max_rounds` is an `Option`, and `RunOptions`, `SessionConfig`,
  `AccessPolicy` and the parts of `HarnessSpec` have new fields: end a literal with
  `..Default::default()`.
- The built-in harnesses, roles, personas and skills are compiled in, and no longer
  files of the Python package. `kerness show NAME` prints one, and `KERNESS_ASSETS`
  still names a directory of your own.

## 0.1.2 and before

See the [history](https://github.com/xwings/kerness/commits/v0.1.2).
