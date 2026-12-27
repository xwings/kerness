# Runs

`kerness.run` and `Session.run` go from the start to the end and return the result.
`Session.start` hands over a run instead: one that can be watched, limited, stopped,
saved, and taken up again. The examples here are in Python. In Rust it is the same
with the same names, on [`SessionRun`](rust.md#watching-it-and-going-on).

```python
import kerness

session = kerness.Session("review", "The last commit", channel=kerness.MultiChannel())
run = session.start(budget={"max_tokens": 200_000, "mode": "measured_threshold"})
outcome = run.run()

print(outcome["reason"]["kind"])
print(outcome["result"]["fields"])
```

## How it ended

The outcome is a dict with the same shape as what `kerness run --json` prints:

| Key | What is in it |
| --- | --- |
| `reason` | `{"kind": …}`: `completed`, `cancelled`, `budget_exceeded`, `invalid_result` or `failed`. |
| `result` | What `Session.run` returns: `final_summary`, `fields`, `history` and so on. For a run that stopped short, as far as it came. |
| `diagnostics` | Whether the result is what the harness declares, and what is wrong with it. |
| `usage` | Requests, tokens and tool calls: in `totals`, and one by one in `records`. |
| `error` | What went wrong. `run.error` has it as an exception. |

A failed run raises nothing, because there is something to go on with.

## Limits

| Key of `budget` | What it limits |
| --- | --- |
| `max_provider_operations` | Requests to a model. |
| `max_tool_calls` | Calls of tools. |
| `max_elapsed_ms` | Time. |
| `max_tokens` | Tokens. Needs `"mode": "measured_threshold"`, because what a request costs is only known once it is through. The one that goes past the limit is the last. |
| `max_cost_microusd` | Millionths of a dollar. Needs the same mode, and `pricing`: Kerness knows no prices. |

A limit counts over the whole of a run, also after it was taken up again.

## Stopping

`run.control()` can be handed to anybody, on any thread. `cancel()` stops the run in
the middle of a request, and `run()` returns with the reason `cancelled`.

```python
import signal

import kerness

session = kerness.Session("solo", "Read every file here.", channel=kerness.MultiChannel())
run = session.start()

# When the service that this runs in is told to shut down.
control = run.control()
signal.signal(signal.SIGTERM, lambda signum, frame: control.cancel())

print(run.run()["reason"]["kind"])
```

A function that is used as a tool is not interrupted. One that takes long can ask its
`ToolContext` with `is_cancelled()`.

## Going on

```python
import kerness

session = kerness.Session("solo", "What does this project do?", channel=kerness.MultiChannel())
run = session.start()
run.run()
run.follow_up("And who is it for?")
print(run.run()["result"]["final_summary"])
```

- `follow_up(text)` says something more. A complete run goes round again, with all that
  was said so far. In one that is still going, whoever is at work reads it next.
- `reopen()` goes on with a run that was cancelled, that failed, or that ran out of
  budget. Give it a larger one first, with `set_budget`.

## Saving

With `session_file` a run is written to a file after every step that cost something.
A session with the same file goes on where the last one was, also after a crash:

```python
import kerness

session = kerness.Session(
    "review", "The last commit", session_file="review.json", channel=kerness.MultiChannel()
)
run = session.start()
if run.outcome() is None:
    run.run()
```

A saved run belongs to the harness, the models and the tools that it was started with,
and any other setup is refused with the difference named. `start(adapt=True)` goes on
under the new one: what was said stays, and a turn that was under way starts over. If
a tool was running when the program died, nobody knows whether it did its work, so
the run waits to be told: see `indeterminate` below.

The file holds everything that was said, in plain JSON. It is as confidential as that.

## Asking somebody

A command that is not on the list of the [policy](access.md#in-code) can wait for an
answer, for as long as it takes. `step` goes on by one step and says what is
missing:

```python
import kerness

session = kerness.Session("solo", "How old is this repository?", channel=kerness.MultiChannel())
run = session.start(approvals="external")
step = run.step()
while step["status"] != "finished":
    answer = {"kind": "continue"}
    if step["status"] == "waiting" and step["reason"]["kind"] == "approval":
        request = step["reason"]["request"]
        print("May it run", request["action"], "?")
        answer = {"kind": "approve", "request_id": request["request_id"], "approved": True}
    step = run.step(answer)
```

With a session file, the program can end in between and ask again tomorrow. With
`approvals="callback"` it is the `approve_prompt` of the policy that answers, right
away.

`status` is `progress`, `waiting` or `finished`. What a waiting run waits for is under
`reason`:

| `reason["kind"]` | What to answer |
| --- | --- |
| `approval` | `{"kind": "approve", "request_id": …, "approved": …}` |
| `indeterminate` | `{"kind": "reconcile", "action_id": …, "result": {"name": …, "content": …, "is_error": …}}`: what the tool that was interrupted came to. |
| `input` | Only in a run that you lead: who does what next. |

## Leading a run yourself

With `mode="host_driven"` your program takes the part of the phases. It says who does
what, one at a time or several at once, and when it is over:

```python
import kerness

TEAM = """---
name: estimate
team:
  ann: You know the storage of this project.
  ben: You know what running it costs.
result:
  days: int
---

Answer what you are asked, in a few sentences.
"""

session = kerness.Session(TEAM, "Moving the archive", channel=kerness.MultiChannel(), memory=None)
run = session.start(mode="host_driven")


def ask(work: dict) -> None:
    """Hand out *work*, and go on until it is done."""
    step = run.step(work)
    while step["status"] == "progress":
        step = run.step()


ask({
    "kind": "select_agents",
    "assignments": [
        {"agent": "ann", "instruction": "How long would the copy take?"},
        {"agent": "ben", "instruction": "What would it cost?"},
    ],
})
ask({"kind": "select_agent", "agent": "ann", "instruction": "Would half of it do?"})
done = run.step({"kind": "finish", "result": {"days": 3}})
print(done["outcome"]["result"]["fields"])
```

`{"kind": "user_message", "text": …}` says something to everybody, at the end of a turn.

## Watching

`event_sink` is called with everything that happens, and `delta_sink` with every piece
of text while a model writes it. Without a `delta_sink` no model is asked to stream.

An event is `{"sequence", "run_id", "turn_id", "event"}`, and the last of these has a
`kind`:

| `kind` | What comes with it |
| --- | --- |
| `started` | |
| `provider_started`, `provider_finished` | `actor`, `purpose` |
| `tool_started` | `identity` (who asks), `call` (`name`, `arguments`) |
| `tool_finished` | `identity`, `result` (`name`, `content`, `is_error`) |
| `approval_requested` | `request` |
| `turn_committed` | `actor`, `text`: what it said in the end. |
| `terminal` | `reason` |

A piece of text is `{"turn_id", "actor", "purpose", "kind", "text"}`, where `kind` is
`text`, `reasoning`, or `discard` when the connection broke and the reply starts over.
Pieces are for looking at. What counts is in the events and in the outcome.

## Notes

Agents can keep notes from one run to the next, in a file of Markdown that is yours to
read and to edit:

```python
import kerness

kerness.run("solo", "What did we decide about caching?", memory="notes.md", memory_write=True)
```

Everybody reads the notes at the start, quoted, and with a warning when they are old.
With `memory_write` they can also add to them, and the result of each run is written
down. An agent with a `memory` in the [harness file](harness-file.md#team) has notes of
its own.

Notes grow. `memory_store=kerness.SummarizingMemory(…)` sums up the older ones at the
end of a run, and `kerness.CuratedMemory(…)` lets the agents tidy up when there is no
more room. A database is a class with `read` and `append`, derived from
`kerness.MemoryStore`.
