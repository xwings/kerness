#!/usr/bin/env python3
"""People of your own in a harness that somebody else wrote.

`discussion` brings three participants and a moderator. Adding anybody leaves
the rest of the cast to the program, so this one seats a round of its own and
keeps the flow: everybody opens alone, the moderator leads through the middle,
and everybody says what changed their mind.

    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    python discussion_session.py
"""

import kerness


def main() -> None:
    session = kerness.Session("discussion", "What makes a good programming language?")
    session.add_agent("Alice", persona="Systems programmer who values performance")
    session.add_agent("Bob", persona="Web developer who values getting things done")
    session.add_agent("Carol", persona="Academic who studies the theory of languages")
    session.add_agent("Facilitator", role="orchestrator")
    # The prompt has one line for a skill, its name and what it is for. Whoever
    # needs it loads the rest.
    session.add_skill("challenge")

    result = session.run()

    # What the harness declares under `result:` arrives by name and type.
    print("\n--- Still open ---")
    for question in result.fields["open_questions"] or []:
        print("-", question)


if __name__ == "__main__":
    main()
