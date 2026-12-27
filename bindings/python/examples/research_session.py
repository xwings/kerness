#!/usr/bin/env python3
"""Research that keeps notes, and that can be interrupted.

Two files, for two different things. The notes are what the agents thought worth
keeping: prose that is yours, and that the next run reads as well. The run file
is where this run stands, saved at every step. Stop the program with Ctrl-C,
start it again, and it goes on where it was, without paying twice for what was
said. Delete the file to start over.

    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    python research_session.py
"""

import kerness


def main() -> None:
    session = kerness.Session(
        "research",
        "What does quantum computing mean for the cryptography in use today?",
        memory="research-notes.md",
        # Off unless asked for. Without it the agents read the notes and are
        # offered no way to add to them.
        memory_write=True,
        session_file="research-run.json",
    )

    result = session.run()

    print("\n--- What holds ---")
    for finding in result.fields["findings"] or []:
        print("-", finding)

    # Asked of the session and not of a copy from before: the agents wrote to it
    # in the meantime, and what the session came to is in there as well.
    print("\n--- research-notes.md ---")
    print(session.memory.read())


if __name__ == "__main__":
    main()
