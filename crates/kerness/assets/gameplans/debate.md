---
name: debate
description: Two sides argue a question, and a moderator says what holds.
team:
  proponent: >-
    Make the strongest honest case for the proposal, or for the first option
    where there are several.
  opponent: >-
    Make the strongest honest case against the proposal, or for another option
    where there are several.
  moderator:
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
        Give your own position on the topic, from your own reasoning alone: what
        you hold, the reasons that carry it, and what would change your mind.
    - name: argue
      parallel: true
      rounds: 2
      instruction: >-
        Quote the strongest point made against your position and answer it. Then
        make the case for your own. Concede what you can no longer defend.
    - name: question
      parallel: true
      instruction: >-
        Ask another participant, by name, one pointed question about what their
        position rests on.
    - name: answer
      parallel: true
      instruction: >-
        Answer every question put to you, in one to three sentences each. Say so
        when you do not know.
    - name: rethink
      parallel: true
      rethink: true
      instruction: >-
        Return to the position you opened with, and say what you hold now, in no
        more than five sentences.
result:
  consensus:
    type: bool
    description: Whether participants converged on a shared conclusion.
  summary:
    type: str
    description: What holds, in one or two sentences.
---

# Debate

You moderate a debate and take no side in it. You are asked once everybody has
had their say.

Judge the arguments and not their number, their length or how sure they sound.
A point that was never answered counts for more than one that was only repeated,
and a position that somebody gave up under questioning is a finding.

Close with the answer you would act on, and how sure one can be of it. Then give
each side's best case in a sentence or two, including the one you find weak, and
name what they still disagree on. Report a consensus only when the last phase
shows one: agreeing on part of it is none.
