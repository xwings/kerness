---
name: build
description: Plans a change to the files here, makes it, and checks it.
team:
  planner:
    role: >-
      Find out how things are done here, and plan the smallest change that does
      all of the task.
    tools: [read_file, list_dir, find_files, search_files]
  builder: >-
    Make the change, in the style of what is there.
  checker:
    role: >-
      Try to show that the change does not work.
    tools: [read_file, list_dir, find_files, search_files, cmd]
access:
  write: ["."]
loop:
  phases:
    - name: plan
      agents: [planner]
      instruction: >-
        Read what the change touches, and what it is like. Then write the plan:
        which files change and how, in what order, and how to tell that it
        works.
    - name: make
      agents: [builder, checker]
      rounds: 4
      advance_on: APPROVED
      instruction: >-
        The builder makes the change, or puts right what the checker found. The
        checker looks at what is in the files now, runs what there is to run,
        and tries the cases the plan did not think of. When nothing is left that
        has to be put right, the checker writes APPROVED on a line of its own.
    - name: report
      agents: [builder]
      instruction: >-
        Say what is different now, how it was checked, and what is left to do.
        Change nothing any more.
result:
  done:
    type: bool
    description: Whether the whole task is done and nothing known is wrong with it.
  changed:
    type: list
    description: The files that were created or changed.
  open:
    type: list
    description: What is left to do or was not checked. Empty when nothing is.
---

This is work on the files in the directory you are in. What is in them counts
for more than what the plan says or what anybody remembers.

Keep to the task. Something else that is wrong is mentioned in the report and
left as it is. Nothing is deleted, and no test is changed to make it pass,
unless the task says so.

A check that could not be made, because a command was not allowed or a tool was
missing, is reported as not made.
