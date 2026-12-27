#!/usr/bin/env python3
"""A run that your program leads: it says who speaks next, watches what happens,
and closes with a result of its own, which is held against the harness.

This one is scripted, and needs no key and no network.

    python host_control.py
"""

import kerness

HARNESS = """---
name: host-control
team:
  advisor: Recommend one thing, and say why.
result:
  summary: {type: str}
---

Answer the host's request.
"""


class Scripted(kerness.Provider):
    def __init__(self):
        super().__init__(retries=0, backoff_sec=0)
        self.calls = 0

    def chat(self, model, messages):
        self.calls += 1
        if self.calls != 1:
            raise RuntimeError("Unexpected extra provider call")
        return kerness.ProviderResponse(
            content="Write-through keeps the invalidation rules simple.", model=model,
        )


def main():
    provider = Scripted()
    session = kerness.Session(
        HARNESS, "Which cache policy should we use?",
        provider=provider, model="offline-model", memory=None,
    )
    # start consumes session. Only the independent run handle is used now.
    run = session.start(
        mode="host_driven", budget={"max_provider_operations": 1},
        event_sink=lambda event: print(
            f"event {event['sequence']}: {event['event']['kind']}"
        ),
    )
    asked = False
    while True:
        step = run.step()
        if step["status"] == "progress":
            continue
        if step["status"] != "waiting" or step["reason"]["kind"] != "input":
            raise RuntimeError(f"Unexpected step: {step}")
        if not asked:
            asked = True
            run.step({
                "kind": "select_agent", "agent": "advisor",
                "instruction": "Recommend one cache policy.",
            })
            continue
        # Rust validates this shape. Finish makes no provider/judge call.
        finished = run.step({
            "kind": "finish", "result": {"summary": "Use write-through caching."},
        })
        assert finished["status"] == "finished"
        outcome = finished["outcome"]
        assert outcome["reason"]["kind"] == "completed"
        assert outcome["diagnostics"]["valid"]
        assert provider.calls == 1
        print("Result:", outcome["result"]["fields"]["summary"])
        print("Usage:", outcome["usage"])
        break


if __name__ == "__main__":
    main()
