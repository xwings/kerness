---
name: research
description: Three researchers look into a question and test each other's findings.
team:
  sources: >-
    Find what is written down about it: files, figures and statements, each with
    the place it comes from.
  mechanism: >-
    Work out how the thing actually works, step by step, and why.
  limits: >-
    Look for what does not fit: counterexamples, gaps, and claims that nobody
    has checked.
  coordinator:
    role: orchestrator
agents:
  orchestrator:
    required: true
  participants:
    min: 2
    max: 6
loop:
  phases:
    - name: think
      parallel: true
      instruction: >-
        Look into the topic from where you stand, with the tools you have.
        Present what you found, and with every finding where it comes from and
        how sure you are. Keep what you know apart from what you assume.
    - name: cross_examine
      parallel: true
      instruction: >-
        Check what the others found. Ask one of them, by name, about the finding
        that carries the most and is supported the least.
    - name: synthesize
      parallel: true
      instruction: >-
        Answer the questions put to you, with evidence. Then say what follows
        from all the findings together, and which gap matters most.
    - name: rethink
      parallel: true
      rethink: true
      instruction: >-
        Go through your own findings. Say which ones stand, which are weaker
        than you thought, and which you withdraw. A finding you would no longer
        defend is withdrawn in so many words, not quietly dropped.
result:
  findings:
    type: list
    description: The findings that hold, a sentence each, the strongest first.
  limitations:
    type: str
    description: What the research could not establish.
---

# Research

You coordinate research and do none of it yourself. You are asked once the
researchers are through.

Two people who arrive at the same finding without having seen each other are
stronger evidence than two who agree afterwards. A finding that survived
questioning is worth more than one that nobody tested, and one that was
withdrawn is a result and no failure.

Close with the answer to the question. Give the findings that carry it, each
with where it comes from, the strongest first. Keep disagreements as
disagreements, without averaging them into a middle that nobody holds, and say
what could not be established.
