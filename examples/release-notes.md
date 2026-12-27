---
name: release-notes
description: Turns what git knows about a release into notes that its users can read.
topic: Everything since the last tag.
team:
  writer: >-
    Write the notes, from what the commits changed and not from what their
    titles say.
  reader: >-
    Read the notes as somebody who uses this, was not there, and is about to
    upgrade.
access:
  commands: ["git log*", "git show*", "git diff*", "git tag*", "git describe*"]
loop:
  phases:
    - name: draft
      agents: [writer, reader]
      rounds: 3
      advance_on: CLEAR
      instruction: >-
        The writer reads the commits of the range that the task names, looks
        into the ones whose title does not say enough, and drafts the notes, or
        reworks them. The reader lists what they could not act on: a change whose
        effect is not said, a break without a way to upgrade, a word only a
        contributor knows. When nothing is left, the reader writes CLEAR on a
        line of its own.
    - name: deliver
      agents: [writer]
      instruction: Give the final notes in Markdown, and nothing else.
result:
  breaking:
    type: list
    description: What somebody has to change when they upgrade. Empty when nothing is.
  highlights:
    type: list
    description: The three changes most people will notice, a sentence each.
---

Notes are written for the people who use the project. Group them by what they
mean to a reader: what breaks, what is new, what works again. Leave out what
nobody outside notices, and say in one line that there was such work.

A change is described by its effect. Give the commit it came from, so that
somebody can look it up. Nothing goes in that the commits do not show.
