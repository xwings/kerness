"""The compiled module, for type checkers and editors, which cannot look into it.

A test holds this file to what the module really has.
"""

import os
from collections.abc import Callable, Iterable, Mapping, Sequence
from pathlib import Path
from typing import Any, Literal, TypedDict, TypeVar, final, overload

from typing_extensions import Self

from kerness._enums import ToolDialect
from kerness.access import AccessPolicy
from kerness.channel import Channel
from kerness.memory import MemoryStore
from kerness.provider import Provider

_F = TypeVar("_F", bound=Callable[..., Any])
_T = TypeVar("_T")
_Path = str | os.PathLike[str]
_Json = dict[str, Any]
_Effort = Literal["minimal", "low", "medium", "high", "xhigh", "max"]
_Position = Literal["participant", "orchestrator"]
_Preflight = Callable[[_Json, _Json], _Json | None]

class _Budget(TypedDict, total=False):
    max_provider_operations: int | None
    max_tool_calls: int | None
    max_tokens: int | None
    max_cost_microusd: int | None
    max_elapsed_ms: int | None
    mode: Literal["measured_threshold", "hard"]

# ---------------------------------------------------------------------- session

@final
class Session:
    """A harness, and what a run of it needs: a task, models, tools and limits.

    *gameplan* is the name of a built-in harness, the path of a file, or the
    text itself. What it leaves open is filled in by the other arguments, and
    what is said is printed as it comes unless *channel* takes it elsewhere.
    """
    def __init__(
        self,
        gameplan: str = "debate",
        topic: str = "",
        provider: Provider | None = None,
        model: str | None = None,
        reasoning_effort: _Effort | None = None,
        persona: str | None = None,
        language: str | None = None,
        channel: _Channel | None = None,
        memory: str | None = "memory.md",
        memory_write: bool = False,
        memory_store: _Store | None = None,
        session_file: str | None = None,
        max_context_tokens: int = ...,
        access_policy: AccessPolicy | None = None,
        max_rounds: int | None = None,
        max_turns: int | None = None,
        max_tool_iterations: int | None = None,
        turn_delay_sec: float = 0.0,
        show_reasoning: bool | None = None,
        system_prompt: str | None = None,
        orchestrator_retries: int | None = None,
        tool_results_in_history: bool = False,
        memory_filter: Callable[[str, str], str | None] | None = None,
        trust_harness: bool = False,
    ) -> None: ...
    @property
    def team(self) -> list[Agent]:
        """The agents the harness file declares, under `team:`.

        They are seated at `run()` when nobody has been added. To change one of
        them, add them yourself: `session.add_agent(agent, model=...)`. Adding
        anyone leaves the rest of the cast to you.
        """
    @property
    def memory(self) -> SessionMemory:
        """The session-level memory, live: reading it after `run()` reads what
        the run wrote.
        """
    @property
    def exec(self) -> list[str]:
        """The allowed command regex patterns."""
    @exec.setter
    def exec(self, value: Sequence[str]) -> None: ...
    @property
    def _agents(self) -> list[Agent]: ...
    @property
    def _max_rounds(self) -> int: ...
    def add_agent(
        self,
        name: str | Agent,
        model: str | None = None,
        reasoning_effort: _Effort | None = None,
        persona: str | None = None,
        role: str | None = None,
        language: str | None = None,
        system_prompt: str | None = None,
        provider: Provider | None = None,
        skills: Sequence[str] | None = None,
        tools: Sequence[str] | None = None,
        memory: str | None = None,
        workspace: str | None = None,
    ) -> Self:
        """Add an agent to the session: by name, or as an `Agent` such as those in
        `team`. A keyword replaces what the `Agent` had.

        Every keyword defaults to `None`, meaning *unset*: the session's value
        fills it at `run()`. An empty string is a value, not an absence.

        `role` is the exception — it has no session-level default, because a
        session-wide role would make every agent the orchestrator at once.
        Unset seats a participant. A built-in name or a path to a `.md` role
        file is read here and now, so a typo raises at this call; anything else
        is that agent's job written out as prose, and prose always seats a
        participant.
        """
    def add_skill(self, name: str) -> Self:
        """Attach a skill to the session."""
    @overload
    def tool(
        self,
        function: _F,
        *,
        name: str | None = None,
        description: str | None = None,
        preflight: _Preflight | None = None,
    ) -> _F:
        '''Make a function a tool, as a decorator or called with one.

            @session.tool
            def ticket(number: int) -> str:
                """Read one ticket of the tracker."""

        Its name, its docstring and its type hints tell a model all it needs; an
        `Args:` section, or `Annotated[int, "..."]`, says what a parameter is
        for. It is called with values of the types it names. A parameter of the
        type `ToolContext` is given that instead of being shown to a model. The
        function itself is returned as it was.
        '''
    @overload
    def tool(
        self,
        function: None = None,
        *,
        name: str | None = None,
        description: str | None = None,
        preflight: _Preflight | None = None,
    ) -> Callable[[_F], _F]: ...
    def add_tool(
        self, name: str, description: str, parameters: _Json, handler: Callable[[_Json], Any]
    ) -> Self:
        """Register a callable tool for agents to invoke."""
    def add_tool_spec(self, spec: ToolSpec) -> Self:
        """Register a complete ToolSpec, preserving its actor-aware handler."""
    def add_contextual_tool(
        self,
        name: str,
        description: str,
        parameters: _Json,
        handler: Callable[[_Json, ToolContext], Any],
        *,
        preflight: _Preflight | None = None,
    ) -> Self:
        """Register handler(arguments, context) and optional preflight(arguments, identity)."""
    def add_mcp_server(
        self,
        name: str | McpServer,
        address: str | Sequence[str] | None = None,
        *,
        env: dict[str, str] | None = None,
        headers: dict[str, str] | None = None,
        tools: Sequence[str] | None = None,
        timeout_sec: int | None = None,
    ) -> Self:
        """Take the tools of a Model Context Protocol server when a run starts.

        *name* is what they are called after, and *address* the URL of a service
        or the command that starts a program. A complete McpServer goes in place
        of both.
        """
    def add_context(self, name: str, source: Callable[[str], str]) -> Self:
        """Register standing background text for agents to read.

        *source* is called with one argument, the agent's name, once per agent
        at the top of :meth:`run`.
        """
    def run_command(
        self,
        command: str,
        *,
        cwd: _Path | None = None,
        timeout_sec: float | None = ...,
        actor: str = "",
    ) -> str:
        """Run an external command with access control."""
    def read_file(self, path: _Path, *, actor: str = "") -> str:
        """Read a file with access control."""
    def list_dir(self, path: _Path, *, actor: str = "") -> list[str]:
        """List a directory with access control."""
    def start(
        self,
        *,
        mode: Literal["automatic", "host_driven"] = "automatic",
        approvals: Literal["external", "callback"] = "external",
        budget: _Budget | _Json | None = None,
        pricing: _Json | None = None,
        event_sink: Callable[[_Json], object] | None = None,
        delta_sink: Callable[[_Json], object] | None = None,
        result_validation: Literal["strict", "legacy_coercion"] = "strict",
        binding_version: str = "",
        adapt: bool = False,
    ) -> SessionRun:
        """Transfer this configuration into an owned run controlled through step().
        This Session is consumed even when Rust preparation fails.

        A saved run goes on only under the setup it had. With *adapt* it goes on
        under this one, and turns that were open start over.
        """
    def run(self) -> SessionResult:
        """Execute the session, blocking until the loop terminates."""

@final
class SessionResult:
    """What a completed run reports."""
    def __init__(
        self,
        topic: str = "",
        turns_completed: int = 0,
        consensus_reached: bool = False,
        history: Sequence[Message] = ...,
        final_summary: str = "",
        fields: _Json | None = None,
        rounds_run: int = 0,
        phase_reached: str = "",
        end_reason: str = "",
    ) -> None: ...
    @property
    def topic(self) -> str: ...
    @property
    def fields(self) -> _Json:
        """The gameplan's declared `result:` fields, read out of the closing turn."""
    @property
    def summary(self) -> str:
        """The final summary, under its shorter name."""
    @property
    def final_summary(self) -> str: ...
    @property
    def history(self) -> list[Message]: ...
    @property
    def turns_completed(self) -> int: ...
    @property
    def rounds_run(self) -> int: ...
    @property
    def phase_reached(self) -> str: ...
    @property
    def end_reason(self) -> str: ...
    @property
    def consensus_reached(self) -> bool: ...

@final
class SessionRun:
    """An owned Rust run. Inputs and outcomes use the engine's JSON schemas."""
    def step(self, input: _Json | None = None) -> _Json:
        """Advance one engine-selected operation or report a waiting/terminal state."""
    def run(self) -> _Json:
        """Go on until the run is over, and return its outcome. A run that needs an
        answer is for `step`, which takes one.
        """
    def control(self) -> RunControl: ...
    def checkpoint(self) -> None: ...
    def reopen(self) -> None:
        """Go on with a run that stopped short: one that was cancelled, that failed,
        or that ran out of budget. A run that is still going is left alone.
        """
    def follow_up(self, text: str) -> None:
        """Say something more: to a complete run, which goes round again, or to
        whoever is in the middle of a turn.
        """
    def set_budget(self, budget: _Budget | _Json) -> None:
        """Give the run other limits. They count from its beginning."""
    @property
    def agents(self) -> list[Agent]:
        """Who is in the run, with every default filled in."""
    def drain_events(self) -> list[_Json]: ...
    def outcome(self) -> _Json | None: ...
    @property
    def error(self) -> Exception | None:
        """Why the run failed, as the exception that `Session.run` would have
        raised. `None` for one that did not fail, or is not over.
        """
    def usage(self) -> _Json: ...

@final
class RunControl:
    """Cancellation independent of a borrowed SessionRun."""
    def cancel(self) -> None: ...
    def is_cancelled(self) -> bool: ...

@final
class ToolContext:
    """Trusted invocation identity and capabilities that expire after the callback."""
    @property
    def actor(self) -> str: ...
    @property
    def run_id(self) -> str: ...
    @property
    def turn_id(self) -> int: ...
    @property
    def call_id(self) -> str: ...
    def is_cancelled(self) -> bool: ...
    def read_file(self, path: _Path) -> str: ...
    def list_dir(self, path: _Path) -> list[str]: ...
    def read_memory(self) -> str: ...
    def write_memory(self, note: str) -> bool: ...
    def run_command(
        self, command: str, *, cwd: _Path | None = None, timeout_sec: float | None = ...
    ) -> str: ...

@final
class Agent:
    """An LLM-backed participant in a session."""
    def __init__(
        self,
        name: str,
        model: str | None = None,
        reasoning_effort: _Effort | None = None,
        persona: str | None = None,
        role: str | None = None,
        language: str | None = None,
        system_prompt: str | None = None,
        provider: Provider | None = None,
        skills: Sequence[str] | None = None,
        tools: Sequence[str] | None = None,
        memory: str | None = None,
        workspace: str | None = None,
    ) -> None: ...
    name: str
    model: str | None
    reasoning_effort: _Effort | None
    persona: str | None
    role: str | None
    language: str | None
    system_prompt: str | None
    provider: Provider | None
    skills: list[str] | None
    tools: list[str] | None
    memory: str | None
    workspace: str | None
    @property
    def position(self) -> _Position:
        """Where this agent sits in the loop: `"participant"` or
        `"orchestrator"`. Read-only, because it is `Session.add_agent` that
        reads `role` and decides — an agent that has not been added anywhere is
        always a participant.
        """
    @property
    def is_orchestrator(self) -> bool:
        """Whether this agent conducts the session."""
    @property
    def is_participant(self) -> bool:
        """Whether this agent speaks in the rounds."""
    def build_system_prompt(
        self, default_prompt: str = "", show_reasoning: bool | None = None, skills_prompt: str = ""
    ) -> str:
        """Build the full system prompt, falling back to *default_prompt*."""
    def build_messages(
        self,
        history: Sequence[_Json],
        default_prompt: str = "",
        show_reasoning: bool | None = None,
        skills_prompt: str = "",
    ) -> list[_Json]:
        """One provider call's messages: the system prompt, then *history*."""
    def __eq__(self, other: object, /) -> bool: ...

@final
class Message:
    """One entry in the public transcript."""
    def __init__(
        self, sender: str, content: str, round_idx: int = 0, msg_type: str = "turn"
    ) -> None: ...
    sender: str
    content: str
    round_idx: int
    msg_type: str
    def __eq__(self, other: object, /) -> bool: ...

# ------------------------------------------------------------------------ tools

@final
class ToolSpec:
    """A tool an agent may call."""
    def __init__(
        self,
        name: str,
        description: str,
        parameters: _Json,
        handler: Callable[..., Any],
        takes_actor: bool = False,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def description(self) -> str: ...
    @property
    def parameters(self) -> _Json: ...
    @property
    def handler(self) -> Callable[..., Any]: ...
    @property
    def takes_actor(self) -> bool: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class ToolCall:
    def __init__(self, name: str, arguments: _Json | None = None, id: str = "") -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def arguments(self) -> _Json: ...
    @property
    def id(self) -> str: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class ToolResult:
    def __init__(self, name: str, content: str, is_error: bool = False) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def content(self) -> str: ...
    @property
    def is_error(self) -> bool: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class ToolDispatcher:
    def __init__(self, tools_for: Callable[[], Sequence[ToolSpec]]) -> None: ...
    def execute(self, call: ToolCall, actor: str = "") -> ToolResult: ...

@final
class McpServer:
    """A server to take tools from."""
    def __init__(
        self,
        name: str,
        address: str | Sequence[str],
        *,
        env: dict[str, str] | None = None,
        headers: dict[str, str] | None = None,
        tools: Sequence[str] | None = None,
        timeout_sec: int | None = None,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def address(self) -> str | list[str]:
        """The URL, or the words of the command."""
    @property
    def env(self) -> dict[str, str]: ...
    @property
    def headers(self) -> dict[str, str]: ...
    @property
    def tools(self) -> list[str] | None:
        """The tools to take, or `None` for all of them."""
    @property
    def timeout_sec(self) -> int | None: ...
    def request(self) -> str:
        """What taking tools from it means, for whoever has to say yes."""
    def __eq__(self, other: object, /) -> bool: ...

@final
class AccessManager:
    def __init__(self, policy: AccessPolicy | None = None) -> None: ...
    @property
    def _policy(self) -> AccessPolicy: ...
    def check_command(self, command: str, actor: str = "") -> None: ...
    def check_host(self, target: str, actor: str = "") -> None: ...
    def check_path(self, action: str, path: _Path, actor: str = "") -> Path: ...
    def check_write(self, path: _Path, actor: str = "") -> Path: ...
    def protect(self, path: _Path) -> None: ...
    def allow_dirs(self, paths: Iterable[_Path]) -> None: ...

@final
class AccessRequest:
    """A single access request, as an approver is shown it."""
    def __init__(self, kind: str, action: str, target: str, actor: str = "") -> None: ...
    @property
    def kind(self) -> str:
        """`"command"` — the only kind the framework raises."""
    @property
    def action(self) -> str:
        """`"run"`."""
    @property
    def target(self) -> str: ...
    @property
    def actor(self) -> str: ...
    def __eq__(self, other: object, /) -> bool: ...

# --------------------------------------------------------- channels and memory

class ConsoleChannel:
    def __init__(self, prefix_format: str = "[{sender}]") -> None: ...
    def send(self, sender: str, message: str) -> None: ...
    def send_system(self, message: str) -> None: ...
    def paths(self) -> list[Path]: ...

class FileChannel:
    def __init__(self, filepath: _Path) -> None: ...
    def send(self, sender: str, message: str) -> None: ...
    def send_system(self, message: str) -> None: ...
    def paths(self) -> list[Path]: ...

class LogChannel:
    def __init__(self, log_dir: _Path = ...) -> None: ...
    def send(self, sender: str, message: str) -> None: ...
    def send_system(self, message: str) -> None: ...
    def paths(self) -> list[Path]: ...

class MultiChannel:
    def __init__(self, *channels: _Channel) -> None: ...
    def send(self, sender: str, message: str) -> None: ...
    def send_system(self, message: str) -> None: ...
    def paths(self) -> list[Path]: ...

@final
class Memory:
    def __init__(self, path: _Path = ...) -> None: ...
    @property
    def path(self) -> Path: ...
    @property
    def age(self) -> int | None: ...
    def load(self) -> None: ...
    def read(self) -> str: ...
    def append(self, text: str) -> None: ...
    def append_entry(self, text: str) -> None: ...
    def write(self, content: str) -> None: ...

@final
class SessionMemory:
    @property
    def scope(self) -> str: ...
    @property
    def path(self) -> Path | None: ...
    @property
    def age(self) -> int | None: ...
    def read(self) -> str: ...
    def append(self, note: str) -> None: ...

class FileMemory:
    def __init__(self) -> None: ...
    def read(self, scope: str) -> str: ...
    def append(self, scope: str, note: str) -> None: ...
    def revise(self, scope: str, old: str, new: str) -> None: ...
    def open(self, scope: str) -> None: ...
    def age(self, scope: str) -> int | None: ...
    def path(self, scope: str) -> Path | None: ...
    def budget(self) -> int | None: ...
    def close(self) -> None: ...
    def maintenance_scopes(self) -> list[str]: ...
    def maintain_scope(self, scope: str) -> None: ...
    def close_run(self) -> None: ...

class CuratedMemory:
    def __init__(self, root: _Path, budget: int = ...) -> None: ...
    def read(self, scope: str) -> str: ...
    def append(self, scope: str, note: str) -> None: ...
    def revise(self, scope: str, old: str, new: str) -> None: ...
    def open(self, scope: str) -> None: ...
    def age(self, scope: str) -> int | None: ...
    def path(self, scope: str) -> Path | None: ...
    def budget(self) -> int | None: ...
    def close(self) -> None: ...
    def maintenance_scopes(self) -> list[str]: ...
    def maintain_scope(self, scope: str) -> None: ...
    def close_run(self) -> None: ...

class SummarizingMemory:
    def __init__(self, root: _Path, provider: Provider, model: str, keep: int = ...) -> None: ...
    def read(self, scope: str) -> str: ...
    def append(self, scope: str, note: str) -> None: ...
    def revise(self, scope: str, old: str, new: str) -> None: ...
    def open(self, scope: str) -> None: ...
    def age(self, scope: str) -> int | None: ...
    def path(self, scope: str) -> Path | None: ...
    def budget(self) -> int | None: ...
    def close(self) -> None: ...
    def maintenance_scopes(self) -> list[str]: ...
    def maintain_scope(self, scope: str) -> None: ...
    def close_run(self) -> None: ...

# The bundled ones are registered with the class to derive one's own from, which
# is something a type checker does not see.
_Channel = Channel | ConsoleChannel | FileChannel | LogChannel | MultiChannel
_Store = MemoryStore | FileMemory | SummarizingMemory | CuratedMemory

# ----------------------------------------------------------------- harness files

@final
class GameplanConfig:
    @property
    def name(self) -> str: ...
    @property
    def harness(self) -> HarnessSpec: ...
    @property
    def body(self) -> str: ...
    @property
    def raw_text(self) -> str: ...
    @property
    def path(self) -> str: ...
    @property
    def directory(self) -> Path | None: ...
    @property
    def max_rounds(self) -> int: ...
    @property
    def requires_orchestrator(self) -> bool: ...

@final
class HarnessSpec:
    def __init__(
        self,
        name: str = "",
        description: str = "",
        agents: AgentsSpec | None = None,
        loop: LoopSpec | None = None,
        tools: Sequence[str] | None = None,
        skills: Sequence[str] | None = None,
        context: Sequence[str] | None = None,
        result: Sequence[ResultField] | None = None,
        model: str | None = None,
        reasoning_effort: _Effort | None = None,
        persona: str | None = None,
        language: str | None = None,
        team: Sequence[Agent] = ...,
        access: AccessSpec | None = None,
        metadata: _Json | None = None,
        topic: str | None = None,
        mcp: Sequence[McpServer] = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def description(self) -> str: ...
    @property
    def topic(self) -> str | None: ...
    @property
    def model(self) -> str | None: ...
    @property
    def reasoning_effort(self) -> _Effort | None: ...
    @property
    def persona(self) -> str | None: ...
    @property
    def language(self) -> str | None: ...
    @property
    def team(self) -> tuple[Agent, ...]: ...
    @property
    def access(self) -> AccessSpec: ...
    @property
    def agents(self) -> AgentsSpec: ...
    @property
    def loop(self) -> LoopSpec: ...
    @property
    def tools(self) -> tuple[str, ...] | None: ...
    @property
    def mcp(self) -> tuple[McpServer, ...]: ...
    @property
    def skills(self) -> tuple[str, ...] | None: ...
    @property
    def context(self) -> tuple[str, ...] | None: ...
    @property
    def result(self) -> tuple[ResultField, ...]: ...
    @property
    def metadata(self) -> _Json: ...
    def requests(self) -> list[str]: ...
    def resolve_tools(self, registered: Sequence[str]) -> list[str]: ...
    def resolve_context(self, registered: Sequence[str]) -> list[str]: ...
    def resolve_skills(self, session_skills: Sequence[str]) -> list[str]: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class AccessSpec:
    def __init__(
        self,
        read: Sequence[str] = ...,
        write: Sequence[str] = ...,
        commands: Sequence[str] = ...,
        hosts: Sequence[str] = ...,
    ) -> None: ...
    @property
    def read(self) -> tuple[str, ...]: ...
    @property
    def write(self) -> tuple[str, ...]: ...
    @property
    def commands(self) -> tuple[str, ...]: ...
    @property
    def hosts(self) -> tuple[str, ...]: ...
    def asks(self) -> bool: ...
    def lines(self) -> list[str]: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class AgentsSpec:
    def __init__(
        self,
        orchestrator: OrchestratorSpec | None = None,
        participants: ParticipantSpec | None = None,
    ) -> None: ...
    @property
    def orchestrator(self) -> OrchestratorSpec: ...
    @property
    def participants(self) -> ParticipantSpec: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class OrchestratorSpec:
    def __init__(self, required: bool = False, instruction: str = "") -> None: ...
    @property
    def required(self) -> bool: ...
    @property
    def instruction(self) -> str: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class ParticipantSpec:
    def __init__(self, min: int = 1, max: int | None = None) -> None: ...
    @property
    def min(self) -> int: ...
    @property
    def max(self) -> int | None: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class LoopSpec:
    def __init__(
        self,
        max_turns: int = 50,
        max_rounds: int | None = None,
        terminate_on: Sequence[str] | None = None,
        phases: Sequence[PhaseSpec] | None = None,
        advance_on: str = "NEXT_PHASE",
        orchestrator_retries: int = 2,
        verdict_rethink: bool = True,
        max_concurrent_agents: int = 1,
    ) -> None: ...
    @property
    def max_turns(self) -> int: ...
    @property
    def max_rounds(self) -> int | None: ...
    @property
    def terminate_on(self) -> tuple[str, ...]: ...
    @property
    def consensus_keyword(self) -> str | None: ...
    @property
    def phases(self) -> tuple[PhaseSpec, ...]: ...
    @property
    def advance_on(self) -> str: ...
    @property
    def orchestrator_retries(self) -> int: ...
    @property
    def verdict_rethink(self) -> bool: ...
    @property
    def max_concurrent_agents(self) -> int: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class PhaseSpec:
    def __init__(
        self,
        name: str = "",
        instruction: str = "",
        rounds: int = 1,
        rethink: bool = False,
        agents: Sequence[str] = ...,
        parallel: bool | int = False,
        advance_on: str | None = None,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def instruction(self) -> str: ...
    @property
    def rounds(self) -> int: ...
    @property
    def rethink(self) -> bool: ...
    @property
    def agents(self) -> tuple[str, ...]: ...
    @property
    def parallel(self) -> bool | int: ...
    @property
    def advance_on(self) -> str | None: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class ResultField:
    def __init__(self, name: str, type_name: str = "str", description: str = "") -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def type_name(self) -> str: ...
    @property
    def py_type(self) -> type[Any]: ...
    @property
    def description(self) -> str: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class Permitted:
    def __init__(self, tools: Sequence[str] = ..., context: Sequence[str] = ...) -> None: ...
    @property
    def tools(self) -> tuple[str, ...]: ...
    @property
    def context(self) -> tuple[str, ...]: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class RoleConfig:
    def __init__(
        self,
        name: str = "",
        position: _Position = "participant",
        description: str = "",
        content: str = "",
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def position(self) -> _Position: ...
    @property
    def description(self) -> str: ...
    @property
    def content(self) -> str: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class PersonaConfig:
    def __init__(
        self, name: str = "", persona: str = "", background: str = "", communication_style: str = ""
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def persona(self) -> str: ...
    @property
    def background(self) -> str: ...
    @property
    def communication_style(self) -> str: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class SkillConfig:
    def __init__(
        self,
        name: str,
        description: str = "",
        content: str = "",
        allowed_tools: Sequence[str] | None = None,
        requires_tools: Sequence[str] = ...,
        base_dir: _Path | None = None,
        builtin: bool = False,
        trusted: bool = False,
    ) -> None: ...
    name: str
    description: str
    content: str
    builtin: bool
    trusted: bool
    @property
    def allowed_tools(self) -> tuple[str, ...] | None: ...
    @allowed_tools.setter
    def allowed_tools(self, value: Sequence[str] | None) -> None: ...
    @property
    def requires_tools(self) -> tuple[str, ...]: ...
    @requires_tools.setter
    def requires_tools(self, value: Sequence[str]) -> None: ...
    @property
    def base_dir(self) -> Path | None: ...
    @base_dir.setter
    def base_dir(self, value: _Path | None) -> None: ...
    def bundle_paths(self) -> list[Path]: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class SkillActivation:
    def __init__(
        self,
        skills: dict[str, SkillConfig],
        grant_paths: Callable[[list[Path]], object] | None = None,
    ) -> None: ...
    @property
    def names(self) -> list[str]: ...
    @property
    def gate(self) -> set[str] | None: ...
    def load(self, name: str) -> str: ...

@final
class SkillRegistry:
    def __init__(
        self,
        skills_for: Callable[[str], dict[str, SkillConfig]],
        grant_paths: Callable[[list[Path]], object] | None = None,
    ) -> None: ...
    def activation_for(self, agent_name: str) -> SkillActivation: ...
    def build_tool(self, activation: SkillActivation) -> ToolSpec | None: ...

# -------------------------------------------------------------------- providers

@final
class ProviderResponse:
    def __init__(
        self,
        content: str,
        model: str = "",
        usage: Mapping[str, Any] | None = None,
        raw: Any = None,
        structured: Any = None,
        tool_calls: Sequence[ToolCall] | None = None,
        stop_reason: str = "",
    ) -> None: ...
    @property
    def content(self) -> str: ...
    @property
    def model(self) -> str: ...
    @property
    def usage(self) -> _Json: ...
    @property
    def raw(self) -> Any: ...
    structured: Any
    @property
    def tool_calls(self) -> list[ToolCall]: ...
    @property
    def stop_reason(self) -> str: ...

@final
class ProviderCore:
    def __init__(
        self,
        retries: int = ...,
        backoff_sec: float = ...,
        interval_sec: float | None = None,
        context_window: int | None = None,
    ) -> None: ...
    @staticmethod
    def openrouter(
        api_key: str,
        base_url: str = ...,
        timeout_sec: int = ...,
        retries: int = ...,
        backoff_sec: float = ...,
        interval_sec: float | None = None,
        temperature: float | None = None,
        top_p: float | None = None,
        max_tokens: int | None = None,
        app_url: str = "",
        app_name: str = "",
        context_window: int | None = None,
    ) -> ProviderCore: ...
    @staticmethod
    def openai(
        api_key: str,
        base_url: str = ...,
        timeout_sec: int = ...,
        retries: int = ...,
        backoff_sec: float = ...,
        interval_sec: float | None = None,
        temperature: float | None = None,
        top_p: float | None = None,
        max_tokens: int | None = None,
        output_schema: _Json | None = None,
        strict_json_schema: bool = True,
        output_schema_name: str = "",
        context_window: int | None = None,
    ) -> ProviderCore: ...
    @staticmethod
    def claude(
        api_key: str,
        base_url: str = ...,
        timeout_sec: int = ...,
        retries: int = ...,
        backoff_sec: float = ...,
        interval_sec: float | None = None,
        temperature: float | None = None,
        max_tokens: int = ...,
        oauth: bool = False,
        context_window: int | None = None,
        extra_headers: Mapping[str, str] | None = None,
        extra_body: _Json | None = None,
    ) -> ProviderCore: ...
    @staticmethod
    def custom(
        url: str,
        api_key: str,
        model_config: _Json | None = None,
        timeout_sec: int = ...,
        retries: int = ...,
        backoff_sec: float = ...,
        interval_sec: float | None = None,
        temperature: float | None = None,
        top_p: float | None = None,
        max_tokens: int | None = None,
        extra_headers: Mapping[str, str] | None = None,
        extra_body: _Json | None = None,
        context_window: int | None = None,
    ) -> ProviderCore: ...
    @property
    def model_config(self) -> Any: ...
    def chat(
        self,
        model: str,
        messages: Sequence[_Json],
        tools: Sequence[ToolSpec] | None = None,
        reasoning_effort: str | None = None,
    ) -> ProviderResponse: ...
    def chat_dispatch(
        self,
        owner: Provider,
        model: str,
        messages: Sequence[_Json],
        tools: Sequence[ToolSpec] | None = None,
        reasoning_effort: str | None = None,
    ) -> ProviderResponse: ...
    def chat_with_retries(
        self,
        owner: Provider,
        model: str,
        messages: Sequence[_Json],
        purpose: str = "",
        tools: Sequence[ToolSpec] | None = None,
        reasoning_effort: str | None = None,
    ) -> ProviderResponse: ...
    def effective_dialect(self, owner: Provider) -> ToolDialect: ...
    def effective_effort(
        self, owner: Provider, reasoning_effort: str | None = None
    ) -> str | None: ...
    def context_window(self, owner: Provider, model: str) -> int | None: ...
    def note_native_tools_rejected(self, owner: Provider, error: BaseException) -> bool: ...
    def note_reasoning_effort_rejected(self, owner: Provider, error: BaseException) -> bool: ...

# ---------------------------------------------------- what a session is made of

@final
class Turn:
    def __init__(
        self, role: str, speaker: str, content: str, round_idx: int = 0, msg_type: str = "turn"
    ) -> None: ...
    @property
    def role(self) -> str: ...
    @property
    def speaker(self) -> str: ...
    @property
    def content(self) -> str: ...
    @property
    def round_idx(self) -> int: ...
    @property
    def msg_type(self) -> str: ...
    def render(self, viewer: str = "") -> _Json: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class Conversation:
    def __init__(self) -> None: ...
    def __len__(self) -> int: ...
    def directive(self, content: str) -> None: ...
    def raw(self, role: str, content: str) -> None: ...
    def say(
        self, speaker: str, content: str, round_idx: int = 0, msg_type: str = "turn"
    ) -> None: ...
    def note(self, content: str) -> None: ...
    def render(self, viewer: str = "") -> list[_Json]: ...
    def turns(self) -> list[Turn]: ...
    def transcript(self) -> list[Message]: ...
    def replace_turns(self, turns: Sequence[Turn]) -> None: ...
    def restore(self, turns: Sequence[Turn], transcript: Sequence[Message]) -> None: ...

@final
class SessionSnapshot:
    def __init__(
        self,
        identity: _Json | None = None,
        turns: Sequence[Turn] | None = None,
        transcript: Sequence[Message] | None = None,
        loop: _Json | None = None,
        compactions: int = 0,
    ) -> None: ...
    @property
    def identity(self) -> _Json: ...
    @property
    def turns(self) -> list[Turn]: ...
    @property
    def transcript(self) -> list[Message]: ...
    @property
    def loop(self) -> _Json: ...
    @property
    def compactions(self) -> int: ...
    def __eq__(self, other: object, /) -> bool: ...

@final
class PromptAssembler:
    def __init__(
        self,
        *,
        skills_for: Callable[[Agent], str],
        memory_for: Callable[[Agent], Any],
        tools_for: Callable[[], Sequence[ToolSpec]],
        show_reasoning: bool | None = None,
        dialect_for: Callable[[Agent], ToolDialect] | None = None,
        context_for: Callable[[Agent], str] | None = None,
        memory_writable: bool = False,
    ) -> None: ...
    def orchestrator_system(self, agent: Agent, base_prompt: str) -> str: ...
    def participant_messages(
        self, agent: Agent, history: Sequence[_Json], base_prompt: str
    ) -> list[_Json]: ...
    def messages_for(
        self, agent: Agent, history: Sequence[_Json], base_prompt: str
    ) -> list[_Json]: ...

@final
class AgentRunner:
    def __init__(
        self,
        *,
        agent: Agent,
        provider: Provider,
        messages_for: Callable[[Agent, list[_Json], str], Sequence[_Json]],
        dispatcher: ToolDispatcher,
        base_prompt: str,
        max_tool_iterations: int | None = None,
        record_tool_exchange: Callable[..., object] | None = None,
        tools_for: Callable[[], Sequence[ToolSpec]] | None = None,
    ) -> None: ...
    def run(
        self, history: Sequence[_Json], purpose: str, instruction: str | None = None
    ) -> str: ...

@final
class OrchestratorLoop:
    def __init__(
        self,
        *,
        spec: LoopSpec,
        host: Any,
        orchestrator_name: str,
        participant_names: Sequence[str],
        result_fields: Sequence[ResultField] | None = None,
        max_turns: int | None = None,
        retries: int | None = None,
        resume_state: _Json | None = None,
    ) -> None: ...
    def run(self) -> LoopState: ...
    def snapshot(self) -> _Json: ...

@final
class LoopState:
    @property
    def turn_count(self) -> int: ...
    @property
    def rounds_run(self) -> int: ...
    @property
    def phase_reached(self) -> str: ...
    @property
    def end_reason(self) -> str: ...
    @property
    def consensus_reached(self) -> bool: ...
    @property
    def final_summary(self) -> str: ...
    @property
    def fields(self) -> _Json: ...

# -------------------------------------------------------------------- functions

def bootstrap(exceptions: Any, dialect: type[ToolDialect]) -> None: ...
def cli_main(args: Sequence[str]) -> int: ...
def list_builtin_gameplans() -> list[str]: ...
def list_builtin_personas() -> list[str]: ...
def list_builtin_roles() -> list[str]: ...
def list_builtin_skills() -> list[str]: ...
def load_gameplan(name_or_path: str) -> GameplanConfig: ...
def load_persona(path: str, *, search: Sequence[_Path] | None = None) -> PersonaConfig: ...
def load_role(path: str, *, search: Sequence[_Path] | None = None) -> RoleConfig: ...
def load_skill(name_or_path: str, *, search: Sequence[_Path] | None = None) -> SkillConfig: ...
def resolve_persona_path(path: str, *, search: Sequence[_Path] | None = None) -> Path: ...
def resolve_role_path(path: str, *, search: Sequence[_Path] | None = None) -> Path | None: ...
def parse_harness(data: Any, *, source: str) -> HarnessSpec: ...
def validate_harness(
    spec: HarnessSpec,
    *,
    participants: Sequence[str],
    orchestrator: str | None,
    registered_tools: Sequence[str],
    registered_context: Sequence[str] = ...,
) -> Permitted: ...
def format_persona_for_prompt(config: PersonaConfig) -> str: ...
def format_skills_index(skills: Sequence[SkillConfig]) -> str: ...
def format_tools_prompt(tools: Sequence[ToolSpec]) -> str: ...
def apply_gate(tools: Sequence[ToolSpec], gate: set[str] | None = None) -> list[ToolSpec]: ...
def resolve(tools: Sequence[ToolSpec], allowed: Sequence[str] | None = None) -> list[ToolSpec]: ...
def validate_arguments(schema: _Json, arguments: _Json) -> list[str]: ...
def ensure_strict(json_schema: _Json) -> _Json: ...
def parse_tool_calls(text: str) -> list[ToolCall]: ...
def parse_anthropic_tool_calls(response: _Json) -> list[ToolCall]: ...
def parse_openai_tool_calls(message: _Json) -> list[ToolCall]: ...
def render_assistant_turn(dialect: ToolDialect, response: ProviderResponse) -> _Json: ...
def render_tool_result(dialect: ToolDialect, call: ToolCall, result: ToolResult) -> _Json: ...
def tool_schemas(dialect: ToolDialect, tools: Sequence[ToolSpec]) -> list[_Json] | None: ...
def to_anthropic_tool(spec: ToolSpec) -> _Json: ...
def to_openai_tool(spec: ToolSpec) -> _Json: ...
def _convert_messages_for_claude(messages: Sequence[_Json]) -> tuple[Any, list[_Json]]: ...
def prompt_on_console(request: AccessRequest) -> bool: ...
def http_post_json(
    url: str, payload: _Json, headers: Mapping[str, str] | None = None, timeout: int = ...
) -> Any: ...
def is_context_overflow(status_code: int, body: str) -> bool: ...
def retry(
    fn_: Callable[[], _T],
    retries: int = 2,
    backoff_sec: float = 2.0,
    interval_sec: float | None = None,
) -> _T: ...
def stream_discard() -> None: ...
def stream_emit(text: str, *, reasoning: bool = False) -> None: ...
def stream_listening() -> bool: ...
def stream_stopped() -> bool: ...
def context_block(entries: Sequence[tuple[str, str]]) -> str: ...
def memory_block(memory: str | None, *, writable: bool = False) -> str: ...
def memory_freshness(days: int) -> str: ...
def parse_memory_markers(text: str) -> tuple[str, list[str]]: ...
def render_turn(turn: Turn, viewer: str = "") -> _Json: ...
def estimate_tokens(text: str) -> int: ...
def estimate_turns(turns: Sequence[Turn]) -> int: ...
def compact(
    turns: Sequence[Turn], *, limit: int, summarize: Callable[[list[Turn]], str]
) -> list[Turn] | None: ...
def summary_request(turns: Sequence[Turn]) -> list[_Json]: ...
def closing_prompt(fields: Sequence[ResultField]) -> str: ...
def verdict_rethink_prompt(draft: str, fields: Sequence[ResultField]) -> str: ...
def parse_result_fields(text: str, fields: Sequence[ResultField]) -> _Json: ...
def strip_result_block(text: str) -> str: ...
def keyword_in_text(text: str, keyword: str) -> bool: ...
def parse_orchestrator_call(text: str, agent_names: Sequence[str]) -> tuple[str, str] | None: ...
def parse_session_end(text: str, keywords: Sequence[str] | None = None) -> str | None: ...
def identity_for(
    *, gameplan: str, topic: str, participants: Sequence[str], orchestrator: str
) -> _Json: ...
def check_identity(saved: _Json, current: _Json) -> None: ...
def save_snapshot(path: _Path, snapshot: SessionSnapshot) -> None: ...
def load_snapshot(path: _Path) -> SessionSnapshot | None: ...

# -------------------------------------------------------------------- constants

__version__: str
BUNDLE_DIRS: tuple[str, ...]
CHARS_PER_TOKEN: int
CLAUDE_BASE_URL: str
COMPACT_TO_FRACTION: float
CONSOLIDATED_PREFIX: str
CONSOLIDATE_PROMPT: str
CONTEXT_HEADER: str
DEFAULT_BACKOFF_SEC: float
DEFAULT_CLAUDE_MAX_TOKENS: int
DEFAULT_KEEP_ENTRIES: int
DEFAULT_MAX_CONTEXT_TOKENS: int
DEFAULT_MEMORY_BUDGET: int
DEFAULT_REQUEST_TIMEOUT_SEC: int
DEFAULT_RETRIES: int
DEFAULT_ROLE_FILE: str
DEFAULT_TERMINATORS: tuple[str, ...]
DEFAULT_TIMEOUT_SEC: float
ENTRY_SEPARATOR: str
FOLLOWUP_PROMPT: str
FORCED_END_NOTE: str
INVALID_CALL: str
MAX_INVALID_CALLS: int
MAX_REPEATED_FAILURES: int
MEMORY_HEADER: str
MEMORY_STALE_AFTER_DAYS: int
MEMORY_WRITE_HINT: str
OPENAI_BASE_URL: str
OPENROUTER_BASE_URL: str
OVERFLOW_RETRY_FRACTION: float
RESERVED_TOOL_NAMES: tuple[str, ...]
REVISE_UNSUPPORTED: str
SCHEMA_VERSION: int
SKILL_TOOL_NAME: str
SUMMARY_PREFIX: str
SUMMARY_PROMPT: str
VERSION: str
