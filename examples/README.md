# Examples

Harness files to use as they are, or to start your own from. Each is a single file
with everything in it.

| Harness | What it does | What it asks for |
| --- | --- | --- |
| [`incident.md`](incident.md) | Three theories of what broke, each put on trial, and the one that is left. | |
| [`decision.md`](decision.md) | Weighs the options for a technical decision, and writes the record of it. | To write in `docs/decisions`. |
| [`release-notes.md`](release-notes.md) | Turns what git knows about a release into notes that its users can read. | To run `git log` and the like. |
| [`docs-check.md`](docs-check.md) | Tries what the documentation says against the code, and lists what is no longer true. | |
| [`web-research.md`](web-research.md) | Answers a question from sources on the web, and checks that they say so. | To start an MCP server that fetches pages. |

They run from where they are, without a copy:

```sh
kerness run https://github.com/xwings/kerness/blob/main/examples/docs-check.md
```

Or with one, to change:

```sh
kerness new incident.md --from https://github.com/xwings/kerness/blob/main/examples/incident.md
kerness run incident.md "Checkout answers with 502 since 14:05" < app.log
```

`docs-check.md` and `release-notes.md` need no task. They have one of their own, and
another one takes its place:

```sh
kerness run release-notes.md "v1.4.0..v1.5.0" --json | jq -r '.result.final_summary'
```

More harnesses [come built in](../README.md#try-it), and what a file can say is under
[the harness file](../docs/harness-file.md).

## Programs

Harnesses that need functions of yours are in a program:

- [In Python](../bindings/python/examples): functions as tools, a chat, structured output, a
  debate that is posted to Telegram, and a game of poker in which nobody sees the cards
  of the others.
- [In Rust](../crates/kerness/examples): the same ideas, with a channel and a tool of your own,
  and an approval that is waited for across a restart.
