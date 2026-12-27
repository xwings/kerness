# MCP

The [Model Context Protocol](https://modelcontextprotocol.io) connects agents with
tools. Kerness speaks it in both directions: a harness can use the tools of any
server, and any agent can use a harness as a tool.

## Tools from a server

In the harness file, a name and where the server is:

```yaml
mcp:
  web: uvx mcp-server-fetch
  tracker:
    url: https://tracker.example.com/mcp
    headers: {Authorization: "Bearer ${TRACKER_TOKEN}"}
    tools: [search, read_issue]
```

Or on the command line, for a harness that does not know about it:

```sh
kerness run solo "What is new in the last release of SQLite?" --mcp 'web=uvx mcp-server-fetch'
```

Or in code:

```python
import kerness

session = kerness.Session("solo", "What is new in the last release of SQLite?")
session.add_mcp_server("web", "uvx mcp-server-fetch")
```

The tools are called after the server: `search` of `tracker` is `tracker_search`. In
a list of tools, the name of the server stands for all that it has:

```yaml
mcp:
  web: uvx mcp-server-fetch
team:
  scout:
    role: Find pages that answer the question, and quote them.
    tools: [web]
  writer:
    role: Write the answer.
    tools: []
```

What there is to know about servers:

- **They are started when a run begins** and stopped when it ends, in the directory
  the agents work in. `${HARNESS_DIR}` is the directory of the harness file, for a
  server that comes with it: `python ${HARNESS_DIR}/tools.py`.
- **Somebody has to agree.** A server is a program on your machine or a service that
  is told what the agents ask it. `kerness run` asks before it starts one that a
  harness file names. See [access and trust](access.md).
- **Secrets stay in the environment.** `${TRACKER_TOKEN}` is looked up when the run
  begins, and a run without it does not start. `${NAME:-text}` has something to fall
  back on. A program gets what is under `env`, and none of your other variables but
  the basics.
- **Take what you need.** Every tool is described to the model with every request.
  `tools:` under a server keeps that short.
- **A call has ten minutes**, or what `timeout_sec` says. When a server fails, the
  agent is told how and goes on.

A server that comes as a package runs whatever its newest version does. To be sure
that it is still the one you looked at, name the version, such as
`uvx mcp-server-fetch==2026.12.25`.

Kerness uses the tools of a server. It does not use its resources and prompts, does
not let it ask your model for anything, and does not log in with OAuth: a service
has to take a token from `headers`.

## A harness as a tool

`kerness mcp` makes harnesses into tools of another agent. That agent can then have
a change reviewed by a team, or a question debated, and gets the result back. This is
all it takes for Claude Code:

```sh
claude mcp add review -- uvx kerness mcp review
```

Most other clients take the same as JSON:

```json
{
  "mcpServers": {
    "review": {
      "command": "uvx",
      "args": ["kerness", "mcp", "review", "/path/to/decision.md"],
      "env": {
        "KERNESS_MODEL": "anthropic/claude-opus-5-6",
        "ANTHROPIC_API_KEY": "…"
      }
    }
  }
}
```

Each harness is one tool, called after the harness, with its `description` to say
when to use it. It takes a `task` and returns the answer, and what is under
[`result`](harness-file.md#result) as structured data.

What there is to know about it:

- **The team knows nothing of the conversation** the call was made in. The tool tells
  the other agent to put all of it into the task.
- **It costs money without anybody watching.** A call ends after an hour, unless
  `--minutes` or `--budget` says otherwise, and no more than eight run at once.
- **Nobody can be asked.** A harness that asks for more than reading needs `--trust`,
  or `--read`, `--write` and `--allow` for what it gets instead. An agent that wants
  to run anything else is refused. The description tells the other agent what the
  team may do.
- **It works on the directory it is started in.** For Claude Code that is your
  project. Give other clients `--workspace` with a full path.
- **It says what is going on**, as progress of the call, for clients that show it.

`kerness mcp` takes the same options as `kerness run`, except for those about the
output and `--session`.

## Versions

Both generations of the protocol work, in both directions: the one of 2026-07-28, in
which every request stands for itself, and those from 2024-11-05 to 2025-11-25, which
begin with a handshake. Servers can be programs that talk over standard input and
output, or services at an address (Streamable HTTP).
