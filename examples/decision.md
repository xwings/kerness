---
name: decision
description: Weighs the options for a technical decision, and writes the record of it.
team:
  builder: >-
    Judge every option by what it takes to build it here, in this code, with
    what exists already.
  operator: >-
    Judge every option by what it is like to live with: failures, upgrades,
    costs, and who gets called.
  skeptic: >-
    Judge every option by the way out of it: what it ties you to, and what it
    costs to have been wrong.
  scribe: >-
    Decide on the arguments, and write the record.
access:
  write: [docs/decisions]
loop:
  phases:
    - name: weigh
      parallel: true
      agents: [builder, operator, skeptic]
      instruction: >-
        Look at the code the decision is about. Name the options, with the one
        of leaving things as they are, and give the strongest point for and
        against each from your side. Close with the one you would take.
    - name: answer
      parallel: true
      agents: [builder, operator, skeptic]
      instruction: >-
        Answer the best point that was made against your choice, or change it.
    - name: record
      agents: [scribe]
      instruction: >-
        Write the record as a new file in docs/decisions, numbered after the
        ones there and in their form. Without any, use the headings Context,
        Options, Decision, and Consequences. Then say in two sentences what was
        decided, and why.
result:
  decision:
    type: str
    description: What was decided, in one sentence.
  file:
    type: str
    description: The path of the record.
  revisit_when:
    type: str
    description: What would have to become true for this to be decided again.
---

This is about one technical decision, the one in the task.

An argument counts when it says something about this project. What an option is
like in general is known, and does not decide anything. When a number would
settle a point, say which number and how to get it instead of guessing.

The record is written for somebody who asks in a year why it was done this way.
What spoke for the options that were not taken is the part they will need.
