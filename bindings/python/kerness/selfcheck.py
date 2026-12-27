"""Environment self-check: ``python3 -m kerness.selfcheck``.

Answers one question — is this installation usable, and which optional
features are available? Exits 0 when every core subsystem imports and its
built-in assets load, 1 otherwise. Optional features report their status
without affecting the exit code.
"""

from __future__ import annotations

import importlib
import importlib.resources
import sys

# (module, label) pairs that must import for the package to be usable.
_CORE_MODULES: list[tuple[str, str]] = [
    ("kerness._core", "core"),
    ("kerness.exceptions", "exceptions"),
    ("kerness.jsonschema", "jsonschema"),
    ("kerness.utils", "utils"),
    ("kerness.tooling", "tooling"),
    ("kerness._functions", "functions"),
    ("kerness.toolschema", "toolschema"),
    ("kerness.provider", "provider"),
    ("kerness.stream", "stream"),
    ("kerness.agent", "agent"),
    ("kerness.access", "access"),
    ("kerness.mcp", "mcp"),
    ("kerness.memory", "memory"),
    ("kerness.channel", "channel"),
    ("kerness.role_loader", "role"),
    ("kerness.persona_loader", "persona"),
    ("kerness.skill_loader", "skill-loader"),
    ("kerness.harness", "harness"),
    ("kerness.gameplan_loader", "gameplan"),
    ("kerness.prompting", "prompting"),
    ("kerness.conversation", "conversation"),
    ("kerness.compaction", "compaction"),
    ("kerness.sessionfile", "sessionfile"),
    ("kerness.toolkit", "toolkit"),
    ("kerness.agent_runtime", "agent-runtime"),
    ("kerness.skill_runtime", "skill-runtime"),
    ("kerness.loop", "loop"),
    ("kerness.session", "session"),
]

# (import target, label, what it enables) — absence is reported, not fatal.
_OPTIONAL: list[tuple[str, str, str]] = [
    ("pydantic", "pydantic", "structured output (OpenAIProvider(output_type=...))"),
]


def _check_imports(failures: list[str]) -> None:
    for module, label in _CORE_MODULES:
        try:
            importlib.import_module(module)
        except Exception as exc:  # noqa: BLE001 - report anything at all
            print(f"FAIL {label}: {type(exc).__name__}: {exc}")
            failures.append(label)
        else:
            print(f"PASS {label}")


def _check_types(failures: list[str]) -> None:
    """Nothing fails without them but the type checker of whoever uses the package."""
    package = importlib.resources.files("kerness")
    missing = [n for n in ("py.typed", "_core.pyi") if not (package / n).is_file()]
    if missing:
        print(f"FAIL types: {', '.join(missing)} not in the package")
        failures.append("types")
    else:
        print("PASS types")


def _check_assets(failures: list[str]) -> None:
    """Built-in gameplans, roles, personas, and skills must load, not merely exist."""
    try:
        from kerness.gameplan_loader import (
            list_builtin_gameplans,
            load_gameplan,
        )

        names = list_builtin_gameplans()
        for name in names:
            gameplan = load_gameplan(name)
            if not gameplan.harness.loop.terminate_on:
                raise ValueError(f"gameplan '{name}' declares no terminate_on")
        print(f"PASS gameplans ({', '.join(names)})")
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL gameplans: {type(exc).__name__}: {exc}")
        failures.append("gameplans")

    try:
        from kerness.skill_loader import list_builtin_skills, load_skill

        names = list_builtin_skills()
        for name in names:
            load_skill(name)
        print(f"PASS skills ({', '.join(names)})")
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL skills: {type(exc).__name__}: {exc}")
        failures.append("skill-assets")

    try:
        from kerness.role_loader import list_builtin_roles, load_role

        names = list_builtin_roles()
        for name in names:
            role = load_role(f"{name}.md")
            if not role.content:
                raise ValueError(f"role '{name}' has no body, so it is no prompt")
        print(f"PASS roles ({', '.join(names)})")
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL roles: {type(exc).__name__}: {exc}")
        failures.append("roles")

    try:
        from kerness.persona_loader import list_builtin_personas, load_persona

        names = list_builtin_personas()
        for name in names:
            load_persona(f"{name}.md")
        print(f"PASS personas ({', '.join(names)})")
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL personas: {type(exc).__name__}: {exc}")
        failures.append("personas")


def _check_optional() -> None:
    for module, label, enables in _OPTIONAL:
        try:
            importlib.import_module(module)
        except ImportError:
            print(f"SKIP {label}: not installed — {enables} unavailable")
        else:
            print(f"PASS {label}: {enables} available")


def main() -> int:
    """Run every check and return a process exit code."""
    import platform

    print(f"kerness selfcheck (python {platform.python_version()})")
    print("-" * 52)

    failures: list[str] = []
    _check_imports(failures)
    _check_types(failures)
    _check_assets(failures)
    print("-" * 52)
    _check_optional()
    print("-" * 52)

    if failures:
        print(f"FAILED: {len(failures)} check(s): {', '.join(failures)}")
        return 1
    print("OK: all core checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
