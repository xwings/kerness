"""The public session facade, its lifecycle, and the result object."""

from __future__ import annotations

from collections.abc import Callable, Iterable
from typing import Any

from kerness._core import (
    DEFAULT_MAX_CONTEXT_TOKENS,
    DEFAULT_TIMEOUT_SEC,
    OVERFLOW_RETRY_FRACTION,
    Message,
    RunControl,
    Session,
    SessionResult,
    SessionRun,
    ToolContext,
    ToolSpec,
)


def run(
    gameplan: str,
    topic: str = "",
    *,
    tools: Iterable[Callable[..., Any] | ToolSpec] = (),
    **options: Any,
) -> SessionResult:
    """Run a harness on *topic* to its end: one of those built in, by name, a file
    by its path, or the text of one.

    *tools* are functions of yours that its agents may call, described to them by
    their docstrings and type hints: see :meth:`Session.tool`. *options* are those
    of :class:`Session`, such as ``model="anthropic/claude-opus-5-6"``.
    """
    session = Session(gameplan, topic, **options)
    for tool in tools:
        if isinstance(tool, ToolSpec):
            session.add_tool_spec(tool)
        else:
            session.tool(tool)
    return session.run()


__all__ = [
    "DEFAULT_MAX_CONTEXT_TOKENS",
    "DEFAULT_TIMEOUT_SEC",
    "OVERFLOW_RETRY_FRACTION",
    "Message",
    "Session",
    "SessionResult",
    "SessionRun",
    "RunControl",
    "ToolContext",
    "run",
]
