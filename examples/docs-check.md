---
name: docs-check
description: Tries what the documentation says against the code, and lists what is no longer true.
topic: README.md, and the pages of this repository that it links to.
team:
  reader:
    role: >-
      Find what the documentation claims that the code can settle.
  tester:
    role: >-
      Look every claim up in the code, and let nothing pass on trust.
  editor:
    role: >-
      Report what has to change, in words that can be pasted in.
loop:
  phases:
    - name: collect
      agents: [reader]
      instruction: >-
        Read the documents of the task. List every statement that the code can
        prove right or wrong: commands and their options, names, defaults,
        paths, versions, limits, what happens when something fails. Give the
        file and the line for each. Leave out opinions and plans.
    - name: try
      agents: [tester, reader]
      rounds: 2
      advance_on: SETTLED
      instruction: >-
        The tester finds the place in the code for each claim and says whether
        it holds, with the file and the line. The reader answers what is
        unclear, and adds what was missed. When every claim has an answer, the
        reader writes SETTLED on a line of its own.
    - name: report
      agents: [editor]
      instruction: >-
        For every claim that does not hold, give its place, what the code does
        instead and where, and the sentence as it should read. Mention what
        could not be settled. Say so when everything holds.
result:
  outdated:
    type: list
    description: The claims that do not hold, each as file:line and what is true instead.
  unsettled:
    type: list
    description: The claims that the code could not settle. Empty when there are none.
---

This compares documents with the code they are about. Where the two differ, the
code is right about what happens, and the document may still be right about what
was meant: say which of the two should change when that is not obvious.

A claim counts as checked when somebody has seen the place in the code that
settles it. Remembering how such things usually work is no check.
