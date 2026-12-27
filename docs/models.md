# Models

A model is named as `provider/model`, in the harness file, in code, or on the
command line. The key comes from the environment, under the name the provider
itself uses.

```sh
export ANTHROPIC_API_KEY=…
kerness run review "the last commit" -m anthropic/claude-opus-5-6
```

| Provider | Key | Address, unless the variable says otherwise |
| --- | --- | --- |
| `anthropic` | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` |
| `openai` | `OPENAI_API_KEY` | `OPENAI_BASE_URL` |
| `gemini` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` | `GEMINI_BASE_URL` |
| `openrouter` | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` |
| `groq` | `GROQ_API_KEY` | `GROQ_BASE_URL` |
| `mistral` | `MISTRAL_API_KEY` | `MISTRAL_BASE_URL` |
| `deepseek` | `DEEPSEEK_API_KEY` | `DEEPSEEK_BASE_URL` |
| `xai` | `XAI_API_KEY` | `XAI_BASE_URL` |
| `together` | `TOGETHER_API_KEY` | `TOGETHER_BASE_URL` |
| `ollama` | none needed | `OLLAMA_BASE_URL`, or `http://localhost:11434/v1` |
| `lmstudio` | none needed | `LMSTUDIO_BASE_URL`, or `http://localhost:1234/v1` |
| `custom` | `KERNESS_API_KEY`, if it needs one | `KERNESS_BASE_URL` |

What follows the first slash goes to the provider as it is, so a model whose own
name has a slash is written whole: `openrouter/meta-llama/llama-4-maverick`. The
provider can be left off a name that begins with `claude-`, `gpt-` or `gemini-`.

## Which one counts

The first of these that there is:

1. `-m NAME=MODEL` on the command line, for the agent of that name.
2. `-m MODEL`, for everybody.
3. The agent's own, under `team:` in the harness file.
4. The file's `model:`.
5. `KERNESS_MODEL`.

In code, the `model` of a session takes the place of the file's `model:`. An agent
that has its own in the file keeps it, until it is added with another one.

A harness that names no model can be passed on to somebody with another provider.

A harness file can choose from this table and nothing else. It cannot say where a
provider is, so nobody can have your key sent to an address of theirs.

## Any other service

Whatever speaks the OpenAI protocol works as `custom`, and that goes for most
gateways and servers for local models:

```sh
export KERNESS_BASE_URL=https://gateway.example.com/v1 KERNESS_API_KEY=…
kerness run review "the last commit" -m custom/the-name-it-has-there
```

A service that speaks another protocol takes a class of your own:
[Python](python.md#a-provider-of-your-own), [Rust](rust.md#the-parts-to-replace).

## Local models

```sh
ollama pull qwen3
kerness run debate "Should this service cache its reads?" -m ollama/qwen3 --context 32k
```

`--context` keeps requests below what the model has room for: the older part of a
long conversation is summed up instead of being cut off by the server without a
word. Set the window of the server itself to at least the same. If you don't know what
the model holds, leave it out: where a server refuses a request as too long, Kerness
sends a shorter one, and stays below that from then on.

A model without native tool calls can still use tools. The first time that a
service refuses them, Kerness writes the tools into the prompt instead and reads the
calls out of the answer.

## How hard they think

`reasoning_effort:` in the file, `--effort` on the command line, or
`reasoning_effort=` in code: `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. A
model that knows no such setting is asked without it. High effort pays off for
whoever judges, less for whoever looks things up:

```yaml
model: anthropic/claude-sonnet-5-6
team:
  scout:
    role: Collect what the files say about it.
    reasoning_effort: low
  judge:
    role: Decide what follows from it.
    model: anthropic/claude-opus-5-6
    reasoning_effort: high
```

Newer Claude models refuse a `temperature`, so Kerness sends none unless a provider
made in code was given one.

Anthropic keeps what is sent to `claude-opus-5-6` for 30 days. An account that has
agreed on no retention at all is refused, and takes `claude-opus-5-5`.

## When it goes wrong

A request that fails on the way, or because the service is busy, is repeated twice,
with a growing pause and after as long as the service says. A refusal, a wrong key
or an unknown model ends the run with what the service said about it. Everything up
to there is kept, and with a [session file](command-line.md#going-on) the run goes on
from there.
