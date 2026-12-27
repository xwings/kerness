---
name: incident
description: Three theories of what broke, each put on trial, and the one that is left.
team:
  change:
    role: >-
      Suspect what was changed: a deployment, a setting, a migration, a
      dependency that moved.
  load:
    role: >-
      Suspect what ran out: connections, memory, disk, threads, a quota, time.
  outside:
    role: >-
      Suspect what is not ours: another service, the network, DNS,
      certificates, clocks.
  lead:
    role: >-
      Decide what to do next, for people who are awake at night because of it.
loop:
  phases:
    - name: theory
      parallel: true
      agents: [change, load, outside]
      instruction: >-
        Read the evidence from your side only. Give the best theory it supports:
        what happened, in what order, and the lines that show it, quoted. Say
        what you would expect to see besides if you were right. Say so when the
        evidence does not point your way.
    - name: trial
      parallel: true
      agents: [change, load, outside]
      instruction: >-
        Take the theory you find weakest, by name, and quote the line that it
        does not explain. Then say whether your own still stands.
    - name: decide
      agents: [lead]
      instruction: >-
        Name the cause that is left, and how sure one can be. Then give the next
        steps in order: first what stops the damage, then what proves the cause,
        then what keeps it from coming back.
result:
  cause:
    type: str
    description: The most likely cause, in one sentence.
  confidence:
    type: str
    description: Either high, medium or low.
  next_steps:
    type: list
    description: What to do now, in order, each a thing one person can do.
---

Something is broken, and this is what is known about it. The task has the
symptoms; logs and other evidence follow it, or are in the files here.

The time of an event counts for more than its loudness: the first odd line
matters, and the thousand that follow are often only its echo. Keep what the
evidence shows apart from what usually causes such things. A question that one
command could answer is worth more than another theory: write the command down.
