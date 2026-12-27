#!/usr/bin/env python3
"""A committee that weighs a bid, and hands its decision over as an object.

What a harness declares under `result:` comes back by name and type, from any
model, and is held against the declaration first. From there it is one step into
a model of the program, which adds the limits that only it knows.

    pip install 'kerness[structured]'
    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    python structured_output_application.py
"""

from pydantic import BaseModel, Field

import kerness

COMMITTEE = """---
name: bid-review
team:
  procurement: Weigh the commercial terms and the risk of a late delivery.
  architect: Judge what it takes to build, to integrate and to live with.
  finance: Judge whether the price is real, and what it does to the budget.
  chair: Decide, on nothing but what the others have shown.
loop:
  phases:
    - name: assess
      parallel: true
      agents: [procurement, architect, finance]
      instruction: Assess the bid from your side, with the reasons that carry it.
    - name: answer
      parallel: true
      agents: [procurement, architect, finance]
      instruction: Say where another assessment changes yours, and where it does not.
    - name: decide
      agents: [chair]
result:
  pass_gate: {type: bool, description: Whether the bid enters the final round.}
  score: {type: int, description: From 0 to 100.}
  recommended_bid_cny: {type: int, description: The price to offer in return.}
  key_risks: {type: list, description: 'What can go wrong, the worst first.'}
  rationale: {type: str, description: The decision in two or three sentences.}
---

This is about one bid. Hold on to what it says, and name what it leaves out.
"""

BID = """\
Project: Customer support ticket routing
Vendor: Northstar Software

Requirements: live in 2 months, on-prem, integrated with the CRM we have, at most
CNY 450,000 a year, an answer within 4 hours when it is down.

Proposal: CNY 520,000, live in 6 weeks, on-prem. The CRM takes about 3 weeks of
work on top. An answer within 8 hours when it is down. Two similar projects
delivered."""


class BidDecision(BaseModel):
    pass_gate: bool
    score: int = Field(ge=0, le=100)
    recommended_bid_cny: int = Field(gt=0)
    key_risks: list[str]
    rationale: str


def main() -> None:
    result = kerness.run(COMMITTEE, BID)
    decision = BidDecision.model_validate(result.fields)

    print("\n--- Decision ---")
    print(decision.model_dump_json(indent=2))


if __name__ == "__main__":
    main()
