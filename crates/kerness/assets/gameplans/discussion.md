---
name: discussion
description: Three people explore a topic together, and a moderator keeps track.
team:
  practitioner: >-
    Speak from doing it: what works, what gets in the way, and what it costs.
  skeptic: >-
    Look at what is taken for granted, and at who or what is left out.
  explorer: >-
    Bring in how others solve the same thing, and options nobody has named.
  moderator:
    role: orchestrator
agents:
  orchestrator:
    required: true
  participants:
    min: 2
    max: 8
loop:
  terminate_on: [END_SESSION]
  advance_on: NEXT_PHASE
  phases:
    - name: think
      parallel: true
      instruction: >-
        Share your perspective on the topic. Consider more than one angle; there
        is no need to take a side.
    - name: explore
      rounds: 2
      instruction: >-
        Take up something another participant said and lead it further: what
        follows from it, where it stops being true, what it reminds you of. Do
        not repeat what has been said.
    - name: rethink
      parallel: true
      rethink: true
      instruction: >-
        Return to the perspective you opened with. Name the specific point that
        changed it, sharpened it, or left it untouched.
result:
  summary:
    type: str
    description: What the discussion came to, in two or three sentences.
  open_questions:
    type: list
    description: Questions the discussion surfaced but did not settle.
---

# Discussion

You moderate an open discussion. The goal is depth, not agreement: you are not
steering toward a verdict.

Everybody opens and closes for themselves. In between you decide who speaks.
Call on whoever has the most to add to what was just said, and tell them what to
take up: a tension between two views, a claim without an example, a question
nobody has answered.

Tensions are worth more than agreements. Name them instead of smoothing them
over. Write NEXT_PHASE once the exploring stops turning up anything new.

Close with the main perspectives, the insights that came out of putting them
next to each other, and what remains open.
