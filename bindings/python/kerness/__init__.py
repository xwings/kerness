"""Kerness: framework for building multi-agent harnesses."""

from __future__ import annotations

from kerness import _core, _enums, exceptions

# The extension module needs two things it cannot declare itself: the exception
# classes and the dialect enum.
_core.bootstrap(exceptions, _enums.ToolDialect)

__version__ = _core.__version__

from kerness.access import (
    AccessManager,
    AccessPolicy,
    AccessRequest,
    prompt_on_console,
)
from kerness.agent import Agent
from kerness.channel import (
    Channel,
    ConsoleChannel,
    FileChannel,
    LogChannel,
    MultiChannel,
)
from kerness.exceptions import (
    AccessDeniedError,
    GameplanLoadError,
    KernessError,
    ProviderEmptyResponseError,
    ProviderError,
    ProviderHTTPError,
    ProviderNetworkError,
    ProviderRefusedError,
    SessionError,
)
from kerness.gameplan_loader import GameplanConfig, load_gameplan
from kerness.mcp import McpServer
from kerness.memory import (
    CuratedMemory,
    FileMemory,
    Memory,
    MemoryStore,
    SessionMemory,
    SummarizingMemory,
)
from kerness.persona_loader import (
    PersonaConfig,
    format_persona_for_prompt,
    list_builtin_personas,
    load_persona,
)
from kerness.provider import (
    ClaudeOAuthProvider,
    ClaudeProvider,
    CustomProvider,
    OpenAIOAuthProvider,
    OpenAIProvider,
    OpenRouterProvider,
    Provider,
    ProviderResponse,
)
from kerness.role_loader import (
    RoleConfig,
    list_builtin_roles,
    load_role,
)
from kerness.session import (
    Message,
    RunControl,
    Session,
    SessionResult,
    SessionRun,
    ToolContext,
    run,
)
from kerness.skill_loader import (
    SkillConfig,
    list_builtin_skills,
    load_skill,
)
from kerness.skill_runtime import SKILL_TOOL_NAME, SkillRegistry, format_skills_index
from kerness.tooling import ToolCall, ToolSpec
from kerness.toolschema import ToolDialect

__all__ = [
    # Core
    "run",
    "Session",
    "SessionResult",
    "SessionRun",
    "RunControl",
    "ToolContext",
    "Message",
    # Agent
    "Agent",
    # Provider
    "Provider",
    "OpenRouterProvider",
    "OpenAIProvider",
    "OpenAIOAuthProvider",
    "ClaudeProvider",
    "ClaudeOAuthProvider",
    "CustomProvider",
    "ProviderResponse",
    # Access
    "AccessPolicy",
    "AccessManager",
    "AccessRequest",
    "prompt_on_console",
    # Channel
    "Channel",
    "ConsoleChannel",
    "FileChannel",
    "LogChannel",
    "MultiChannel",
    # Gameplan
    "GameplanConfig",
    "load_gameplan",
    # Role
    "RoleConfig",
    "load_role",
    "list_builtin_roles",
    # Persona
    "PersonaConfig",
    "load_persona",
    "list_builtin_personas",
    "format_persona_for_prompt",
    # Skills
    "SkillConfig",
    "load_skill",
    "list_builtin_skills",
    "format_skills_index",
    "SkillRegistry",
    "SKILL_TOOL_NAME",
    # Tools
    "ToolSpec",
    "ToolCall",
    "ToolDialect",
    "McpServer",
    # Memory
    "Memory",
    "MemoryStore",
    "FileMemory",
    "SummarizingMemory",
    "CuratedMemory",
    "SessionMemory",
    # Exceptions
    "KernessError",
    "AccessDeniedError",
    "ProviderError",
    "ProviderHTTPError",
    "ProviderNetworkError",
    "ProviderEmptyResponseError",
    "ProviderRefusedError",
    "SessionError",
    "GameplanLoadError",
]
