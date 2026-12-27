"""Python functions as tools.

A model has to be told what a tool is called, what it does and what to give it,
and a function says all of that: in its name, its docstring and its signature.
Reading those is for Python to do. The kernel registers what comes of it like
any other tool, checks the arguments against it, and calls it.
"""

from __future__ import annotations

import asyncio
import collections.abc as abc
import concurrent.futures
import dataclasses
import datetime
import enum
import functools
import inspect
import json
import re
import types
import typing
from pathlib import Path
from typing import Any, Callable, NamedTuple

from kerness._core import ToolContext, validate_arguments


class Tool(NamedTuple):
    """A function the way it is registered."""

    name: str
    description: str
    parameters: dict[str, Any]
    handler: Callable[[dict[str, Any], ToolContext], Any]


def register(session, function=None, *, name=None, description=None, preflight=None):
    """The body of :meth:`Session.tool`."""
    if function is None:
        return functools.partial(
            register, session, name=name, description=description, preflight=preflight
        )
    session.add_contextual_tool(
        *describe(function, name, description), preflight=preflight
    )
    return function


def describe(function, name=None, description=None) -> Tool:
    """Read *function*, or raise a ``TypeError`` that says what is in the way."""
    if not callable(function):
        raise TypeError(f"A tool is a function, and this is none: {function!r}")
    own_name, text = _about(function)
    name = name or own_name
    text, said = _docstring(text)
    description = description or text
    if not description:
        raise TypeError(
            f"{name}() has no docstring, and a model goes by what that says. Write one, "
            "or give a description."
        )
    try:
        kinds, required, context, definitions = _parameters(function, name, said)
    except NameError as error:
        raise TypeError(
            f"{name}() has a type that cannot be looked up: {error}. It has to be there "
            "when the function is registered, and not for a type checker alone."
        ) from error
    except RecursionError as error:
        raise TypeError(
            f"{name}() takes a type that contains itself. A pydantic model can do that."
        ) from error
    called = _record(kinds, required, function)
    if definitions:
        called.schema["$defs"] = definitions

    def handler(arguments, tool_context):
        if context is not None:
            arguments = {**arguments, context: tool_context}
        return called.take(arguments)

    return Tool(name, description, called.schema, handler)


def written(value) -> str:
    """What any tool returned, for a model to read: text as it is, and anything
    else as JSON, because Python's own way of writing data is nobody else's."""
    data = _data(_finished(value))
    if data is None:
        return ""
    return data if isinstance(data, str) else json.dumps(data, ensure_ascii=False)


def _data(value) -> Any:
    """*value* in what JSON has, as text when there is nothing better."""
    if isinstance(value, enum.Enum):
        return _member(value)
    if value is None or isinstance(value, (str, int, float)):
        return value
    if isinstance(value, (bytes, bytearray)):
        return value.decode("utf-8", "replace")
    if isinstance(value, (datetime.date, datetime.time)):
        return value.isoformat()
    if hasattr(value, "model_dump"):
        return value.model_dump(mode="json")
    if hasattr(value, "_asdict"):
        value = value._asdict()
    elif dataclasses.is_dataclass(value) and not isinstance(value, type):
        fields = dataclasses.fields(value)
        value = {field.name: getattr(value, field.name) for field in fields}
    if isinstance(value, abc.Mapping):
        return {str(_data(key)): _data(entry) for key, entry in value.items()}
    if isinstance(value, (list, tuple, abc.Set, abc.ValuesView, abc.Iterator)):
        return [_data(item) for item in value]
    return str(value)


def _member(member) -> str:
    """What a model calls a member of an enum: its value where that is a word,
    and its name otherwise. A 3 says nothing."""
    return member.value if isinstance(member.value, str) else member.name


def _finished(value) -> Any:
    """*value*, and what an async function comes to."""
    if not inspect.iscoroutine(value):
        return value
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return asyncio.run(value)
    # The session was started by a coroutine, or in a notebook, and holds up the
    # event loop there is.
    with concurrent.futures.ThreadPoolExecutor(1) as pool:
        return pool.submit(asyncio.run, value).result()


def _about(function) -> tuple[str, str]:
    """The name of *function* and its docstring."""
    while isinstance(function, functools.partial):
        function = function.func
    if hasattr(function, "__name__"):
        return function.__name__, function.__doc__ or ""
    # An object that can be called.
    kind = type(function)
    return kind.__name__, kind.__call__.__doc__ or kind.__doc__ or ""


_ARGUMENT = re.compile(r"(\s+)\*{0,2}(\w+)(?:\s*\(.*?\))?\s*:\s*(.*)")


def _docstring(text) -> tuple[str, dict[str, str]]:
    """What *text* says, and apart from it what it says of each parameter under
    ``Args:``."""
    kept: list[str] = []
    said: dict[str, str] = {}
    indent, current, inside = "", "", False
    for line in inspect.cleandoc(text).splitlines():
        if line.rstrip() in ("Args:", "Arguments:", "Parameters:"):
            inside, current = True, ""
        elif inside and (not line.strip() or line[0].isspace()):
            entry = _ARGUMENT.fullmatch(line)
            if entry and (not current or len(entry[1]) <= len(indent)):
                indent, current, said[entry[2]] = entry[1], entry[2], entry[3]
            elif current:
                said[current] = f"{said[current]} {line.strip()}".strip()
        else:
            inside = False
            kept.append(line)
    return re.sub(r"\n{3,}", "\n\n", "\n".join(kept)).strip(), said


class _Kind(NamedTuple):
    """How a model is told of a type, and how a value of it is made of JSON."""

    schema: dict[str, Any]
    read: Callable[..., Any] | None = None

    def take(self, value: Any) -> Any:
        return value if self.read is None else self.read(value)


def _parameters(function, name, said):
    """What a model gives *function*: every parameter, which are required, where
    the ``ToolContext`` goes, and what the schemas of all of them refer to."""
    # Whatever is bound already is nobody else's to give.
    bound = function.keywords if isinstance(function, functools.partial) else {}
    kinds: dict[str, _Kind] = {}
    required: list[str] = []
    context = None
    definitions: dict[str, Any] = {}
    try:
        # Written as strings or not, they are read as they are meant.
        signature = inspect.signature(function, eval_str=True)
    except ValueError as error:
        raise TypeError(f"{name}() does not say what it takes: {error}") from error
    for parameter in signature.parameters.values():
        if parameter.name in bound:
            continue
        if parameter.annotation is ToolContext:
            context = parameter.name
            continue
        if parameter.kind not in (parameter.POSITIONAL_OR_KEYWORD, parameter.KEYWORD_ONLY):
            raise TypeError(
                f"{name}() has a {parameter.kind.description} parameter, "
                f"'{parameter.name}', and a model gives every value by its name."
            )
        annotation = parameter.annotation
        kind = _kind(Any if annotation is parameter.empty else annotation, definitions)
        if kind is None:
            raise TypeError(
                f"{name}() takes '{parameter.name}' as "
                f"{inspect.formatannotation(annotation)}, which a model cannot write. It can "
                "write text, numbers, true and false, dates, one of several values, and "
                "lists, dicts, dataclasses and pydantic models of those. To give it "
                f"yourself, register functools.partial({name}, {parameter.name}=...)."
            )
        schema = dict(kind.schema)
        if parameter.name in said:
            schema.setdefault("description", said[parameter.name])
        default = parameter.default
        if default is parameter.empty:
            required.append(parameter.name)
        elif isinstance(default, (str, int, float, enum.Enum, Path, datetime.date)):
            schema["default"] = _data(default)
        kinds[parameter.name] = kind._replace(schema=schema)
    return kinds, required, context, definitions


def _record(kinds, required, make) -> _Kind:
    """Something that has a value of each of *kinds*, and that *make* makes of
    them. The kernel has seen to it that they are the right ones, so a name that
    is none of theirs did not come from a model."""

    def read(entries):
        known = {name: kinds.get(name, _PLAIN[Any]) for name in entries}
        return make(**{name: known[name].take(entry) for name, entry in entries.items()})

    schema = {
        "type": "object",
        "properties": {name: kind.schema for name, kind in kinds.items()},
        "required": [name for name in kinds if name in required],
        "additionalProperties": False,
    }
    return _Kind(schema, read)


def _moment(text) -> datetime.datetime:
    # Python 3.10 has no Z.
    return datetime.datetime.fromisoformat(re.sub("[zZ]$", "+00:00", text))


_PLAIN = {
    str: _Kind({"type": "string"}),
    int: _Kind({"type": "integer"}),
    # A model writes 3 for 3.0.
    float: _Kind({"type": "number"}, float),
    bool: _Kind({"type": "boolean"}),
    None: _Kind({"type": "null"}),
    type(None): _Kind({"type": "null"}),
    Any: _Kind({}),
    object: _Kind({}),
    Path: _Kind({"type": "string"}, Path),
    datetime.date: _Kind({"type": "string", "format": "date"}, datetime.date.fromisoformat),
    datetime.datetime: _Kind({"type": "string", "format": "date-time"}, _moment),
}
_LISTS = {
    list: list, tuple: tuple, set: set, frozenset: frozenset, abc.Set: set,
    abc.Sequence: list, abc.Collection: list, abc.Iterable: list,
}
_DICTS = (dict, abc.Mapping, abc.MutableMapping)


def _kind(annotation, definitions) -> _Kind | None:
    """What *annotation* is to a model, or ``None`` when that is nothing it could
    write. What a schema refers to is put into *definitions*."""
    kind = _known(annotation, definitions)
    return _pydantic(annotation, definitions) if kind is None else kind


def _known(annotation, definitions) -> _Kind | None:
    origin, arguments = typing.get_origin(annotation), typing.get_args(annotation)
    if origin is typing.Annotated:
        annotation, *notes = arguments
        if any(type(note).__module__.split(".")[0] in _LIMITS for note in notes):
            return None
        kind = _kind(annotation, definitions)
        text = next((note for note in notes if isinstance(note, str)), None)
        if kind and text:
            kind = kind._replace(schema={**kind.schema, "description": text})
        return kind
    if origin is typing.Literal:
        names = {str: "string", int: "integer", bool: "boolean"}
        if any(type(argument) not in names for argument in arguments):
            return None
        return _Kind(_choices(arguments, {names[type(argument)] for argument in arguments}))
    if origin is None:
        if not isinstance(annotation, abc.Hashable):
            return None
        if annotation in _PLAIN:
            return _PLAIN[annotation]
        # `NewType`, and `type Name = ...`.
        for alias in ("__supertype__", "__value__"):
            if hasattr(annotation, alias):
                return _kind(getattr(annotation, alias), definitions)
        if inspect.isclass(annotation) and issubclass(annotation, enum.Enum):
            members = {_member(member): member for member in annotation}
            return _Kind(_choices(members, {"string"}), members.__getitem__)
        if dataclasses.is_dataclass(annotation) or typing.is_typeddict(annotation):
            return _fields(annotation, definitions)

    plain = origin or annotation
    if plain in _DICTS:
        key, entry = arguments or (str, Any)
        kind = _kind(entry, definitions)
        # The keys of an object are text.
        if kind is None or key not in (str, Any):
            return None
        read = kind.take
        return _Kind(
            {"type": "object", "additionalProperties": kind.schema or True},
            lambda entries: {key: read(entry) for key, entry in entries.items()},
        )
    if plain in _LISTS:
        size = {}
        if plain is tuple and arguments and arguments[-1] is not Ellipsis:
            size = {"minItems": len(arguments), "maxItems": len(arguments)}
            if any(argument != arguments[0] for argument in arguments):
                return None
        kind = _kind(arguments[0] if arguments else Any, definitions)
        if kind is None:
            return None
        make, read = _LISTS[plain], kind.take
        return _Kind(
            {"type": "array", "items": kind.schema, **size}, lambda values: make(map(read, values))
        )
    if origin in (typing.Union, types.UnionType):
        kinds = [_kind(argument, definitions) for argument in arguments]
        return None if None in kinds else _either(kinds, definitions)
    return None


def _choices(values, types) -> dict[str, Any]:
    schema: dict[str, Any] = {"enum": list(values)}
    return {"type": types.pop(), **schema} if len(types) == 1 else schema


def _either(kinds, definitions) -> _Kind:
    def read(value):
        for kind in kinds:
            schema = {"properties": {"value": kind.schema}, "$defs": definitions}
            if not validate_arguments(schema, {"value": value}):
                return kind.take(value)
        return value

    return _Kind({"anyOf": [kind.schema for kind in kinds]}, read)


def _fields(annotation, definitions) -> _Kind | None:
    """A dataclass or a ``TypedDict``."""
    if typing.is_typeddict(annotation):
        hints = typing.get_type_hints(annotation)
        required, make = annotation.__required_keys__, dict
    else:
        fields = [field for field in dataclasses.fields(annotation) if field.init]
        every = typing.get_type_hints(annotation, include_extras=True)
        hints = {field.name: every[field.name] for field in fields}
        missing = dataclasses.MISSING
        required = [
            field.name for field in fields
            if field.default is missing and field.default_factory is missing
        ]
        make = annotation
    kinds = {name: _kind(hint, definitions) for name, hint in hints.items()}
    return None if None in kinds.values() else _record(kinds, required, make)


# Whose notes in `Annotated` say more than a description.
_LIMITS = ("pydantic", "annotated_types")


def _pydantic(annotation, definitions) -> _Kind | None:
    """A type that pydantic knows, where that is installed: its models, what has
    limits, and a good deal else."""
    try:
        from pydantic import TypeAdapter
        from pydantic.errors import PydanticUserError
    except ImportError:
        return None
    try:
        adapter = TypeAdapter(annotation)
        schema = adapter.json_schema()
    except PydanticUserError:
        return None
    for name, definition in schema.pop("$defs", {}).items():
        if definitions.setdefault(name, definition) != definition:
            raise TypeError(f"There are two different types named {name}, and a tool can take one.")
    return _Kind(schema, adapter.validate_python)
