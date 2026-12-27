#!/usr/bin/env python3
"""What agents may do on this machine, and how to let them do more.

They read the files of the directory they work in, and that is all until somebody
says otherwise. This program lets them run one command more, which is what the
`agent-browser` skill needs to look things up on the web. A command that is not
on the list is refused, and the agent is told what would be allowed instead.

It needs the `agent-browser` command. Without it the calls fail, the agents are
told so, and they answer from what they know.

    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    python sub_agent_web_research.py
"""

import kerness

TOPIC = """\
Sub-agents: what they are, and how far their development is.

Use the agent-browser skill. Open two or three sources, and cite each with its
title and its full address."""


def main() -> None:
    session = kerness.Session(
        "research",
        TOPIC,
        access_policy=kerness.AccessPolicy(allowed_commands=["agent-browser *"]),
    )
    session.add_skill("agent-browser")
    session.add_skill("fact-check")

    result = session.run()

    print("\n--- What could not be established ---")
    print(result.fields["limitations"])


if __name__ == "__main__":
    main()
