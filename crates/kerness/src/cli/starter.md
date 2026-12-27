---
# A harness: who works here, in what order, with what, and what comes out.

description: One agent writes, another one checks, until it holds.

# Who serves the model, and which one. The key comes from the environment, here
# from ANTHROPIC_API_KEY. Without this line it takes --model or KERNESS_MODEL.
#
# model: anthropic/claude-opus-5-6

# Everybody who takes part, and what for. It is said to the agent itself. One can
# also have a model, a persona, skills and tools of its own: write 'role:' and
# the others under its name.
team:
  author: >-
    Write what the task asks for, and rework it when the critic finds something.
  critic: >-
    Look for what is wrong, missing or unproven.

# The phases, in this order. A round is over when everybody in it has spoken,
# and the last one to speak can end the phase early with the word given here.
# Without phases everybody takes turns for three rounds.
loop:
  phases:
    - name: work
      agents: [author, critic]
      rounds: 3
      advance_on: APPROVED
    - name: deliver
      agents: [author]
      instruction: Give the final version, whole and ready to use.

# Agents read the files of the directory they are started in and nothing else.
# What they need beyond that is asked for here, and whoever runs the harness has
# to agree.
#
# access:
#   write: [drafts]
#   commands: ["git log*"]

# More tools can come from Model Context Protocol servers: programs to start, and
# services to reach. ${NAME} stands for an environment variable.
#
# mcp:
#   docs: npx -y your-docs-server
#   tracker:
#     url: https://tracker.example.com/mcp
#     headers: {Authorization: "Bearer ${TRACKER_TOKEN}"}
#     tools: [search, read_issue]

# What comes out next to the text: for --json, and for programs.
result:
  open_points:
    type: list
    description: What the critic still objects to. Empty when nothing is left.
---

Everything below the header is read by every agent.

The author writes for the reader the task names, in plain words, and no longer
than it has to be.

The critic answers with a list: the place, what is wrong with it, and what would
put it right. When nothing is left that matters, the critic writes APPROVED on a
line of its own.
