#!/usr/bin/env python3
"""A conversation with an agent, printed while it is being written.

A run that is over can be given more to do: it goes round again, with all that
was said and done so far. And `delta_sink` hears every reply as it arrives,
which is what makes a provider stream in the first place.

    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    python chat.py
"""

import kerness

GUIDE = """---
name: guide
---

You know the project in this directory inside out, and explain it to somebody who
is new to it. Look at the files before you say anything about them, and name the
ones you mean. Keep it short, and leave room for the next question.
"""


def ask() -> str:
    try:
        return input("\n\n> ").strip()
    except EOFError:
        return ""


def show(piece: dict) -> None:
    if piece["kind"] == "text":
        print(piece["text"], end="", flush=True)
    elif piece["kind"] == "discard":
        # The connection broke, and the reply starts over.
        print("\n[again] ", end="", flush=True)


def main() -> None:
    print("Ask about the project in this directory. An empty line ends it.")
    question = ask()
    if not question:
        return
    # A channel that leads nowhere: `show` prints what is said.
    quiet = kerness.MultiChannel()
    session = kerness.Session(GUIDE, question, channel=quiet, memory=None)
    run = session.start(delta_sink=show)
    while question:
        run.run()
        if run.error:
            # It ends the attempt and not the conversation. What comes next takes
            # it up where it broke off.
            print(f"\n[{run.error}]")
        question = ask()
        if question:
            run.follow_up(question)


if __name__ == "__main__":
    main()
