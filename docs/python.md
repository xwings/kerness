# Python

```sh
pip install kerness
```

One wheel for Python 3.10 and everything after it, with the `kerness` command in it
and no other packages to install. The harness runs in Rust, and Python stays free
while a model thinks.

```python
import kerness

result = kerness.run("debate", "Should this service cache its reads?")

print(result.summary)
print(result.fields["consensus"])
```

The first argument is the name of a built-in harness, the path of a file, or the
[harness itself](harness-file.md) as a text of several lines. The model is the one
the file names, `model="anthropic/claude-opus-5-6"`, or `KERNESS_MODEL`. See
[models](models.md).

What comes back:

| | |
| --- | --- |
| `result.summary` | What was said in closing. |
| `result.fields` | What the harness declares under [`result`](harness-file.md#result), as Python values. `None` for a field the model left out. |
| `result.history` | Everything that was said, as a list of `Message` with `sender` and `content`. |
| `result.rounds_run`, `result.turns_completed` | How far it went. |
| `result.end_reason` | Why it stopped: `phases_complete`, `rounds_complete`, `keyword`, `max_rounds`, `max_turns` or `forced`. |
| `result.consensus_reached` | Whether a word for that ended it. |

## Functions as tools

```python
import kerness


def stock(article: str, warehouse: str = "main") -> int:
    """Say how many pieces of an article are left.

    Args:
        article: The number of the article, such as A-1043.
    """
    return {"A-1043": 12}.get(article, 0)


result = kerness.run("solo", "Can we send 20 pieces of A-1043 today?", tools=[stock])
```

The name, the docstring and the type hints are all that a model is told, so they are
worth some care. The arguments are checked before the function is called. When they
are wrong the model learns what is wrong with them, and tries again.

- **What it takes**: text, numbers, `bool`, `Literal`, enums, dates, paths, and
  lists, dicts, dataclasses and pydantic models of those.
- **What it returns**: text as it is, and everything else as JSON.
- **When it raises**, the model reads the message and can try something else. The run
  goes on.
- `async def` works as well. `functools.partial` fills in what is none of a model's
  business, such as a connection.
- A parameter of the type `kerness.ToolContext` is filled in too. It says which agent
  is calling, and reads files and runs commands with the rights of that agent.

For a session of your own there is a decorator, as the next example shows. A function
runs with the rights of your program, and [no access policy](access.md) limits it.

## A session

`kerness.run` is short for a `Session` that is run to its end. With a session you can
add agents, tools, skills and servers before it starts:

```python
import kerness

session = kerness.Session("review", "The last commit", model="anthropic/claude-sonnet-5-6")

# The team of the file, with a better model for whoever decides.
for agent in session.team:
    better = "anthropic/claude-opus-5-6" if agent.name == "lead" else None
    session.add_agent(agent, model=better)

# And one more reviewer.
session.add_agent("performance", role="Read the change for what it makes slower.")


@session.tool
def coverage(path: str) -> float:
    """Say how much of a file the tests cover, in percent."""
    return 81.5


result = session.run()
```

The file still has the say about who speaks when. The phases of `review` name their
agents, so for a new one to be heard they have to name it as well:
`kerness new review.md --from review` makes a copy to change.

`Session` takes what a file can say about everybody, such as `model`,
`reasoning_effort`, `persona` and `language`, and what only a program can say:

| Argument | What it is for |
| --- | --- |
| `access_policy`, `trust_harness` | What agents may do: [access and trust](access.md#in-code). |
| `channel` | Where to print what is said. |
| `memory`, `memory_write` | A file of notes, and whether agents add to it. `memory=None` for no notes. Otherwise `memory.md` is read, if there is one. |
| `session_file` | Where to keep the run, so that it can go on after a crash. |
| `max_rounds`, `max_turns` | Limits below those of the file. |
| `max_context_tokens` | How long a request can get before the older part of a conversation is summed up. |

## Watching it

By default everything that is said is printed. A channel takes it somewhere else:
`FileChannel(path)`, `LogChannel(directory)`, `MultiChannel(a, b)`, or a class of your
own. `MultiChannel()` leads nowhere, for a program that wants the result alone.

```python
import kerness


class Ticket(kerness.Channel):
    def send(self, sender: str, message: str) -> None:
        print(f"[ticket 4711] {sender}: {message}")


kerness.run("solo", "Say hello.", channel=Ticket())
```

To see the words while a model writes them, start the run and listen:

```python
import kerness


def show(piece: dict) -> None:
    if piece["kind"] == "text":
        print(piece["text"], end="", flush=True)


session = kerness.Session("solo", "Say hello.", channel=kerness.MultiChannel())
run = session.start(delta_sink=show)
run.run()
```

What `session.start` gives you is a run that can also be stopped, saved, limited and
taken up again. That is under [runs](runs.md).

## With asyncio

A run takes a thread and not the event loop:

```python
import asyncio

import kerness


async def main() -> None:
    questions = ["Should we cache reads?", "Should we shard writes?"]
    quiet = kerness.MultiChannel()
    debates = [asyncio.to_thread(kerness.run, "debate", q, channel=quiet) for q in questions]
    for question, result in zip(questions, await asyncio.gather(*debates)):
        print(question, result.summary)


asyncio.run(main())
```

## When it goes wrong

Everything that Kerness raises is a `KernessError`:

```python
import kerness

try:
    kerness.run("review", "The last commit")
except kerness.ProviderHTTPError as error:
    print("The service said no:", error.status_code, error.body)
except kerness.ProviderNetworkError as error:
    print("Nobody answered:", error.url)
except kerness.KernessError as error:
    print("Something else:", error)
```

`GameplanLoadError` is about the harness file, `AccessDeniedError` about something that
the policy refuses, `ProviderRefusedError` about a model that will not answer, and
`SessionError` about everything in between. By the time one is raised, what can be
repeated has been. Ctrl-C ends a run like any other program.

## A provider of your own

Any class with a `chat` method can stand for a model: for a service with a protocol of
its own, and for tests.

```python
import kerness


class Parrot(kerness.Provider):
    def chat(self, model: str, messages: list[dict]) -> kerness.ProviderResponse:
        return kerness.ProviderResponse(content=messages[-1]["content"], model=model)


result = kerness.run("solo", "Hello?", provider=Parrot(), model="parrot")
assert "Hello?" in result.summary
```

`OpenAIProvider`, `ClaudeProvider`, `OpenRouterProvider` and `CustomProvider` are there to
set what a string cannot say: a time limit, more headers, a temperature.

## A harness in your program

A harness can be part of the code that uses it. The text takes the place of the path:

```python
import kerness

TRIAGE = """---
name: triage
result:
  team: {type: str, description: "Either billing, shipping or product."}
  urgent: {type: bool, description: Whether somebody is waiting for it now.}
---

Decide who should answer the message. When it fits nobody, take product.
"""

result = kerness.run(TRIAGE, "My parcel was due on Monday and is not here!", memory=None)
print(result.fields["team"], result.fields["urgent"])
```

More to run and to change is in
[`bindings/python/examples`](../bindings/python/examples).
