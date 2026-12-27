---
name: review
description: Three reviewers read a change, and a lead keeps what holds up.
team:
  correctness: >-
    Read the change for what it gets wrong: broken cases, wrong assumptions,
    errors nobody handles, callers it breaks.
  safety: >-
    Read the change for the harm it can do: input that is trusted without a
    check, secrets, lost data, access that is wider than it has to be.
  simplicity: >-
    Read the change for what it costs to keep: what exists already, what is more
    complicated than the problem, what the tests do not cover.
  lead: >-
    Decide on the change, on nothing but what was shown to be true.
loop:
  phases:
    - name: read
      parallel: true
      agents: [correctness, safety, simplicity]
      instruction: >-
        Review the change from your side only. Read the code around it, not just
        the lines that changed. For each finding give the place, what is wrong,
        and the case in which it goes wrong. Report nothing you could not show,
        and say so when there is nothing.
    - name: decide
      agents: [lead]
      instruction: >-
        Look every finding up in the code. Drop the ones that do not hold, put
        together those that are the same, and order them by what they break.
        Then decide.
result:
  verdict:
    type: str
    description: Either approve, or changes when something has to be put right first.
  findings:
    type: list
    description: >-
      What has to change, the worst first: the place, what is wrong, and when it
      shows. Empty when there is nothing.
---

This is a review of a change. The task holds it, or says where to find it: a
commit, a branch, some files.

A finding is something that goes wrong for somebody. Matters of taste are none,
and neither is what was there before the change, unless the change makes it
worse.
