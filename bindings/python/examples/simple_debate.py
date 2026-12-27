#!/usr/bin/env python3
"""One debate between the models of two vendors.

The harness brings the cast and says what each of them is there for. Which model
plays whom is for the program to say, in one string: who serves it, and what it
is called there. The keys come from the environment.

    export OPENAI_API_KEY=sk-... ANTHROPIC_API_KEY=sk-ant-...
    python simple_debate.py
"""

import kerness

MODELS = {"opponent": "openai/gpt-5.2"}
OTHERS = "anthropic/claude-opus-5-6"


def main() -> None:
    session = kerness.Session("debate", "Is pineapple acceptable on pizza?")
    for agent in session.team:
        session.add_agent(agent, model=MODELS.get(agent.name, OTHERS))

    result = session.run()

    print("\n--- Result ---")
    print("Turns:    ", result.turns_completed)
    print("Consensus:", result.fields["consensus"])
    print("In short: ", result.fields["summary"])


if __name__ == "__main__":
    main()
