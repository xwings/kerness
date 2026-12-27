# The harness file

A harness is one Markdown file. The header between the two `---` lines is a
contract: who works, in what order, with what, and what comes out. Kerness checks
it before anything is sent to a model, and holds the run to it. The text under
the header is for the agents to read.

```yaml
---
description: One agent writes, another one checks, until it holds.
model: anthropic/claude-opus-5-6
team:
  author: Write what the task asks for, and rework it when the critic objects.
  critic: Look for what is wrong, missing or unproven.
loop:
  phases:
    - name: work
      agents: [author, critic]
      rounds: 3
      advance_on: APPROVED
    - name: deliver
      agents: [author]
      instruction: Give the final version, whole and ready to use.
result:
  open_points:
    type: list
    description: What the critic still objects to. Empty when nothing is left.
---

The author writes for the reader the task names, in plain words.

The critic answers with a list: the place, what is wrong with it, and what would
put it right. When nothing is left that matters, the critic writes APPROVED on a
line of its own.
```

Three commands help with writing one:

```sh
kerness new review.md      # a commented file to start from
kerness check review.md    # what it would do, without asking a model
kerness run review.md "…"  # do it
```

Everything in the header is optional. A file that is nothing but text is one
agent that does the task once. A key that does not exist, a phase that calls on
nobody, a tool that is not there: those are errors before the first request, and
they say what was probably meant.

## Every key

| Key | What it says | When it is left out |
| --- | --- | --- |
| `name` | What the harness is called: small letters, digits, `-` and `_`. | The name of the file. |
| `description` | What it does, in one line. An agent that is offered the harness as a tool decides by it. | |
| `topic` | The task, for a harness that always does the same job. A task that is given wins. | The run needs a task. |
| [`team`](#team) | The agents, and what each of them is there for. | One agent, unless a program adds others. |
| [`loop`](#loop) | The phases, the limits, and the words that end them. | Everybody takes turns for three rounds. One agent alone answers once. |
| [`result`](#result) | Fields that the run has to report, for programs. | There is only the text. |
| [`access`](#access) | What the agents need to read, write and run. | They read the files they are started in. |
| [`mcp`](#mcp) | Servers to take more tools from. | |
| [`tools`](#tools-and-skills) | The only tools there are in this harness. | Every tool. |
| [`skills`](#tools-and-skills) | Instructions that agents load when they need them. | |
| `context` | Which of the background texts a program supplies are used. | All of them. |
| `model`, `reasoning_effort` | Who thinks, and how hard: [models](models.md). An agent can have its own. | `--model` or `KERNESS_MODEL`. |
| `persona`, `language` | Who every agent is, and what they answer in. An agent can have its own. | |
| [`agents`](#agents) | How many agents there have to be, for a harness that is given its team by a program. | At least one. |
| `metadata` | Anything of your own. Kerness reads none of it. | |

## team

A name and a sentence is enough for an agent. The sentence is said to the agent
itself, so write it as an instruction.

```yaml
team:
  scout: Find sources, the original ones where there are any, and read them.
  checker:
    role: Open every source that is quoted, and see whether it says so.
    model: openai/gpt-5.2
    reasoning_effort: high
    tools: [read_file, search_files]
```

A plain list, such as `team: [ann, ben]`, will do when the text under the header
says what everybody does. These are the keys an agent can have:

| Key of an agent | What it says |
| --- | --- |
| `role` | The job, in words. Or the name of a built-in role, or the path of a role file: only a file can seat an [orchestrator](#an-orchestrator). |
| `persona` | Who the agent is, in words or as the path of a persona file. It changes how things are said, and `role` what is done. |
| `model`, `reasoning_effort` | Its own model, and how hard it thinks. A team of different models finds different mistakes. |
| `tools` | The only tools it has. The name of an MCP server stands for all of its tools, and `[]` for none at all. |
| `skills` | The only skills it can load. |
| `workspace` | A directory inside the workspace that it is confined to. |
| `memory` | A file for notes of its own. It counts as something the harness [asks for](#access). |
| `language` | What it answers in. |
| `system_prompt` | Takes the place of the standard prompt, for full control over it. |

## loop

Phases run from the first to the last, and in each the agents it names. What one
agent says is read by those after it.

```yaml
team: [builder, checker, lead]
loop:
  phases:
    - name: make
      agents: [builder, checker]
      rounds: 4
      advance_on: APPROVED
      instruction: >-
        The builder makes the change, or puts right what the checker found. The
        checker tries to break it, and writes APPROVED when that fails.
    - name: decide
      agents: [lead]
```

| Key of a phase | What it says | When it is left out |
| --- | --- | --- |
| `name` | What the phase is called. Everybody is told where they are. | It is required. |
| `instruction` | What is to be done in it, said to each agent whose turn it is. | The text under the header has to be enough. |
| `agents` | Who works in it, in the order they speak. | Everybody. |
| `rounds` | How often everybody gets a turn. | 1 |
| `advance_on` | The word that ends the phase before its rounds are up. | The one of `loop`. |
| `parallel` | `true` for everybody at the same time, or how many. Nobody sees what the others say before the round is over. | One after another. |
| `rethink` | `true` tells everybody to go back to what they said first, and to say whether it still stands. | `false` |

A phase ends early when the last agent of a round writes the word on a line of
its own. Whoever works does not get to approve it: put the one who checks last.
Where everybody works at the same time, all of them have to write it.

| Key of `loop` | What it says | When it is left out |
| --- | --- | --- |
| `phases` | The list of them. | One phase without a name. |
| `max_rounds` | How many rounds there are without phases, and the most that any phase gets. | 3 without phases. |
| `max_turns` | The most turns in the whole run. | 50 |
| `terminate_on` | Words that end the whole run, in the way that `advance_on` ends a phase. | `END_SESSION` |
| `advance_on` | The word that ends any phase that names none itself. | `NEXT_PHASE` |

Four shapes cover most of what teams do:

- **One after another.** A phase for each step, with one agent in it.
- **Until it holds.** A maker and a checker in one phase, with `rounds` and
  `advance_on`.
- **Independent opinions.** `parallel: true`. Three reviewers that cannot read
  each other's findings do not agree out of politeness.
- **A decision.** A last phase with one agent, who judges and does not take part.

## result

What a program wants to know goes here. It is asked of whoever speaks last,
checked, and handed over as typed values: `fields` in Python and Rust, and
`result.fields` in the output of `kerness run --json`.

```yaml
result:
  verdict:
    type: str
    description: Either approve, or changes when something has to be put right.
  findings:
    type: list
    description: What has to change, the worst first. Empty when nothing has to.
  open: list
```

The types are `str`, `int`, `float`, `bool`, `list` and `dict`. The description
is what the model goes by, so say what is in the field when there is nothing to
report. An answer with a field missing, or with one of the wrong type, is sent
back once. If it is still not right, `kerness run` says what is wrong with it and
ends with the exit code 1, and `Session.run` returns `None` for that field.

## access

Agents can read the files in the directory they are started in. Everything beyond
that is asked for here, and granted by whoever runs the harness:

```yaml
access:
  read: [/usr/share/dict]
  write: [drafts, CHANGELOG.md]
  commands: ["git log*", "cargo test*"]
  hosts: [example.com, "*.example.com"]
```

| Key of `access` | What it asks for |
| --- | --- |
| `read` | Files and directories outside the workspace. |
| `write` | Files and directories to create and change. `.` is all of the workspace. |
| `commands` | Commands, as patterns over the whole line in which `*` stands for anything. There is no shell, so `&&`, pipes and redirection do nothing. |
| `hosts` | The only hosts that the addresses in a command may name. This one takes away, and is never asked about. |

`kerness run` shows the list and asks. What the answer means, and what this does
and does not protect you from, is under [access and trust](access.md).

## mcp

Tools from [Model Context Protocol](mcp.md) servers. A command line or an address
is enough, and the rest is optional:

```yaml
mcp:
  web: uvx mcp-server-fetch
  tracker:
    url: https://tracker.example.com/mcp
    headers: {Authorization: "Bearer ${TRACKER_TOKEN}"}
    tools: [search, read_issue]
    timeout_sec: 60
  files:
    command: npx
    args: [-y, "@modelcontextprotocol/server-filesystem", .]
    env: {LOG_LEVEL: warn}
```

| Key of a server | What it says |
| --- | --- |
| `command`, `args` | The program to start: one line, or one word and a list. |
| `url`, `headers` | The service to reach, and what to send along. |
| `env` | What the program finds in its environment. Of yours it only gets the basics, such as `PATH` and `HOME`. |
| `tools` | The only tools to take. |
| `timeout_sec` | How long a call may take. |

`${NAME}` stands for a variable of the environment, so that no key has to be in
the file.

## tools and skills

Every agent has these tools, as far as the access it was given lets them do
anything:

| Tools | What for |
| --- | --- |
| `read_file`, `list_dir`, `find_files`, `search_files` | To look at files. |
| `write_file`, `edit_file` | To change them, once something may be written. |
| `cmd` | To run a command, once one is allowed or somebody can be asked. |
| `read_memory`, `write_memory`, `edit_memory` | To keep notes from one run to the next, once a file for them was given. |

`tools:` at the top names the only ones there are in the harness, and under an
agent the only ones it has. An agent that never needs to write is better off
without the tool. A program can add [tools of its own](python.md#functions-as-tools).

A skill is a text with instructions that an agent loads when it needs them, so
that not everybody has to read it every time:

```yaml
skills: [fact-check]
team:
  writer: Write the page.
  checker:
    role: Check every number in it.
    skills: [fact-check]
```

The name is that of a directory with a `SKILL.md` in it: `skills/fact-check/SKILL.md`
beside the harness file, or else one that is built in. `kerness list` has those.

## An orchestrator

The phases decide who speaks. Where that cannot be known beforehand, seat an agent
that decides it as the run goes on:

```yaml
---
team:
  ann: Answer questions about the storage.
  ben: Answer questions about the network.
  chair:
    role: orchestrator
loop:
  max_rounds: 5
  terminate_on: [SETTLED]
---

You lead an investigation. Call on whoever can bring it forward, and say what you
want to know from them. Write SETTLED when the cause is known.
```

The text under the header is now for the orchestrator, and the others go by their
roles. The orchestrator is asked before every turn who should speak and about
what, and gives the last word on the whole. That is one more request for each
turn. Phases that work in `parallel` need no such decision, and with nothing but
those the orchestrator is only asked at the end, as a judge: the built-in
`debate` works like that.

| Key of `loop` | What it says | When it is left out |
| --- | --- | --- |
| `max_concurrent_agents` | How many agents it may set to work at the same time. | 1 |
| `orchestrator_retries` | How often it is asked again when it calls on nobody. | 2 |
| `verdict_rethink` | Whether it reads its verdict over once more before it counts. | `true` |

## agents

`team` says who is there. For a harness that is given its team by a program,
`agents` says who has to be, and a session with too few is refused:

```yaml
agents:
  orchestrator:
    required: true
    instruction: Ask everybody at least once.
  participants: {min: 2, max: 6}
```

## The text

Without an orchestrator every agent reads all of it. Say what holds for all of
them: what counts as good work here, what is not wanted, when it is done. What
one agent alone has to know goes under `role`, and what is to be done at one point
goes under `instruction`.

## YAML

- Words that YAML reads as true or false have to be in quotes when they are meant
  as words: `advance_on: "YES"`. The same goes for `no`, `on` and `off`.
- `>-` starts a text over several lines, and is the easiest way to write one that
  has a colon in it.
- Between `{` and `}` a comma ends a text, so one that has a comma in it has to be
  in quotes: `{type: str, description: "What broke, in one sentence."}`.
- Something that two agents share can be written once: `role: &player …` and then
  `role: *player`.
- A key that is there twice is an error.
- A first line `#!/usr/bin/env kerness` makes the file a program of its own, once it
  is executable.
