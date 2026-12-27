"""Python functions as tools: what a model is told of one, what it is called
with, and what comes back."""

import asyncio
import dataclasses
import datetime
import enum
import functools
from pathlib import Path
from typing import Annotated, Any, Literal, NamedTuple, NewType, Optional, TypedDict

import pytest
from pydantic import BaseModel, Field

import kerness
from kerness import AccessPolicy, Session, SessionError, ToolContext, ToolSpec
from kerness._functions import describe

from .conftest import CaptureChannel, SequenceMockProvider

SOLO = "---\nname: solo\n---\nAnswer.\n"
CALL = '```tool_calls\n{"tool_calls": [{"id": "c1", "type": "function", "function": %s}]}\n```'


class Colour(str, enum.Enum):
    RED = "red"
    BLUE = "blue"


class Level(enum.Enum):
    LOW = 1
    HIGH = 2


@dataclasses.dataclass
class Point:
    x: float
    y: Annotated[float, "Up is positive."] = 0.0


class Page(TypedDict, total=False):
    size: int


class Address(BaseModel):
    street: str


class Person(BaseModel):
    name: str
    home: Address


class Pair(NamedTuple):
    a: int
    b: str


class Connection:
    """Nothing a model could come up with."""


@dataclasses.dataclass
class Node:
    children: list["Node"]


UserId = NewType("UserId", int)


def _called(name, arguments):
    return CALL % f'{{"name": "{name}", "arguments": {arguments}}}'


def _session(tmp_path, provider, **options):
    harness = tmp_path / "solo.md"
    harness.write_text(SOLO, encoding="utf-8")
    options.setdefault("channel", CaptureChannel())
    return Session(str(harness), "the tide", provider=provider, model="m", memory=None, **options)


def _answer(tmp_path, register, name="ask", arguments="{}", **options) -> str:
    """What a model reads when it calls the tool that *register* adds."""
    provider = SequenceMockProvider([_called(name, arguments), "Done."])
    session = _session(tmp_path, provider, **options)
    register(session)
    assert session.run().final_summary == "Done."
    results = [
        message["content"] for message in provider.calls[-1]["messages"]
        if message["content"].startswith(f"[Tool:{name}] ")
    ]
    assert len(results) == 1
    return results[0].removeprefix(f"[Tool:{name}] ")


class TestWhatAModelIsTold:
    def test_the_name_the_docstring_and_the_signature_say_it_all(self):
        def ticket(number: int, project: str = "main", *, closed=False, note: str | None = None):
            """Read one ticket of the tracker.

            Slow for old ones.

            Args:
                number (int): Which one: as it is
                    written in the title.
                project: Whose tracker.

            Returns:
                The text of it.
            """

        told = describe(ticket)
        assert told.name == "ticket"
        assert told.description == (
            "Read one ticket of the tracker.\n\nSlow for old ones.\n\n"
            "Returns:\n    The text of it."
        )
        assert told.parameters == {
            "type": "object",
            "properties": {
                "number": {
                    "type": "integer",
                    "description": "Which one: as it is written in the title.",
                },
                "project": {
                    "type": "string", "description": "Whose tracker.", "default": "main",
                },
                "closed": {"default": False},
                "note": {"anyOf": [{"type": "string"}, {"type": "null"}]},
            },
            "required": ["number"],
            "additionalProperties": False,
        }

    @pytest.mark.parametrize("annotation, schema, written, read", [
        (str, {"type": "string"}, "a", "a"),
        (float, {"type": "number"}, 3, 3.0),
        (Path, {"type": "string"}, "a/b", Path("a/b")),
        (UserId, {"type": "integer"}, 3, 3),
        (list, {"type": "array", "items": {}}, [1, "a"], [1, "a"]),
        (dict, {"type": "object", "additionalProperties": True}, {"a": 1}, {"a": 1}),
        (
            set[Colour],
            {"type": "array", "items": {"type": "string", "enum": ["red", "blue"]}},
            ["red", "red"], {Colour.RED},
        ),
        # The number says nothing, and the name does.
        (Level, {"type": "string", "enum": ["LOW", "HIGH"]}, "HIGH", Level.HIGH),
        (Literal["a", 1], {"enum": ["a", 1]}, 1, 1),
        (
            tuple[float, float],
            {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2},
            [1, 2], (1.0, 2.0),
        ),
        (
            dict[str, datetime.date],
            {"type": "object", "additionalProperties": {"type": "string", "format": "date"}},
            {"from": "2026-12-28"}, {"from": datetime.date(2026, 12, 28)},
        ),
        (
            datetime.datetime, {"type": "string", "format": "date-time"},
            "2026-12-28T10:00:00Z",
            datetime.datetime(2026, 12, 28, 10, tzinfo=datetime.timezone.utc),
        ),
        (
            Page,
            {
                "type": "object", "properties": {"size": {"type": "integer"}},
                "required": [], "additionalProperties": False,
            },
            {"size": 3}, {"size": 3},
        ),
        (
            list[Point],
            {"type": "array", "items": {
                "type": "object",
                "properties": {
                    "x": {"type": "number"},
                    "y": {"type": "number", "description": "Up is positive."},
                },
                "required": ["x"],
                "additionalProperties": False,
            }},
            [{"x": 1}], [Point(1.0, 0.0)],
        ),
        (
            Annotated[int, Field(ge=1, description="How many.")],
            {"type": "integer", "minimum": 1, "description": "How many."}, 2, 2,
        ),
    ])
    def test_what_it_writes_arrives_as_what_the_function_asked_for(
        self, annotation, schema, written, read
    ):
        def ask(value):
            """Ask."""
            return value

        ask.__annotations__["value"] = annotation
        told = describe(ask)
        assert told.parameters["properties"] == {"value": schema}
        arrived = told.handler({"value": written}, None)
        assert arrived == read
        assert type(arrived) is type(read)

    def test_a_value_of_several_kinds_is_read_as_the_one_it_fits(self):
        def ask(value: int | Colour | list[Person] | None):
            """Ask."""
            return value

        told = describe(ask)
        assert set(told.parameters["$defs"]) == {"Address"}
        someone = {"name": "Ann", "home": {"street": "High Street"}}
        for written, read in [
            (3, 3),
            ("blue", Colour.BLUE),
            ([someone], [Person(name="Ann", home=Address(street="High Street"))]),
            (None, None),
        ]:
            assert told.handler({"value": written}, None) == read

    @pytest.mark.parametrize("annotation, reason", [
        (Connection, "Connection, which a model cannot write"),
        (list[Connection], "Connection], which a model cannot write"),
        (tuple[int, str], "which a model cannot write"),
        (dict[int, str], "which a model cannot write"),
        (Node, "contains itself"),
        ("Nowhere", "'Nowhere' is not defined"),
    ])
    def test_what_it_could_not_write_is_refused_when_it_is_registered(
        self, annotation, reason, monkeypatch
    ):
        """And says how to hand it over instead, not when a model tries."""
        monkeypatch.setattr("kerness._functions._pydantic", lambda *_: None)

        def ask(value):
            """Ask."""

        ask.__annotations__["value"] = annotation
        with pytest.raises(TypeError, match="ask()") as error:
            describe(ask)
        assert reason in str(error.value)

    def test_a_function_that_leaves_a_model_guessing_is_refused(self):
        def silent(a: int):
            pass

        def positional(a, /):
            """Ask."""

        def anything(**options):
            """Ask."""

        for function, reason in [
            (silent, "has no docstring"),
            (positional, "positional-only parameter, 'a'"),
            (anything, "variadic keyword parameter, 'options'"),
            ("ask", "A tool is a function"),
        ]:
            with pytest.raises(TypeError, match=reason):
                describe(function)
        assert describe(silent, description="Ask.").description == "Ask."

    def test_what_is_bound_already_is_not_a_models_to_give(self):
        def query(connection: Connection, sql: str, limit: int = 10):
            """Ask the database."""
            return connection, sql, limit

        connection = Connection()
        told = describe(functools.partial(query, connection=connection, limit=3))
        assert told[:2] == ("query", "Ask the database.")
        assert list(told.parameters["properties"]) == ["sql"]
        assert told.handler({"sql": "select 1"}, None) == (connection, "select 1", 3)

    def test_whatever_can_be_called_will_do(self):
        class Search:
            """Look it up."""

            def __call__(self, words: str):
                return words

            def again(self, words: str):
                """Look it up again."""

        @functools.lru_cache
        def cached(words: str):
            """Look it up once."""

        for function, name, description in [
            (Search(), "Search", "Look it up."),
            (Search().again, "again", "Look it up again."),
            (cached, "cached", "Look it up once."),
        ]:
            told = describe(function)
            assert told[:2] == (name, description)
            assert list(told.parameters["properties"]) == ["words"]


class TestARun:
    def test_a_decorated_function_is_a_tool_and_still_a_function(self, tmp_path):
        seen = []

        def register(session):
            @session.tool
            def move(to: Point, by: Colour = Colour.RED) -> Point:
                """Move the piece."""
                seen.append((to, by))
                return Point(to.x + 1, to.y)

            assert move(Point(1.0)) == Point(2.0)

        read = _answer(tmp_path, register, "move", '{"to": {"x": 3}, "by": "blue"}')
        assert read == '{"x": 4.0, "y": 0.0}'
        assert seen[-1] == (Point(3.0, 0.0), Colour.BLUE)

    def test_the_decorator_can_name_and_describe_it_otherwise(self, tmp_path):
        asked = []

        def register(session):
            @session.tool(
                name="ask", description="Ask somebody.",
                preflight=lambda arguments, identity: asked.append(arguments),
            )
            def _internal(question: str):
                return question.upper()

        read = _answer(tmp_path, register, "ask", '{"question": "why"}')
        assert read == "WHY"
        assert asked == [{"question": "why"}]

    def test_a_context_is_handed_over_and_never_shown(self, tmp_path):
        """It is what a tool reads files and runs commands with, inside of what
        the session allows. An argument of that name would be a model's word."""
        (tmp_path / "tide.txt").write_text("High at noon.", encoding="utf-8")

        def ask(context: ToolContext, file: str):
            """Read it."""
            return f"{context.actor}: {context.read_file(file)}"

        assert list(describe(ask).parameters["properties"]) == ["file"]
        policy = AccessPolicy(workspace=str(tmp_path))
        read = _answer(
            tmp_path, lambda session: session.tool(ask), "ask", '{"file": "tide.txt"}',
            access_policy=policy,
        )
        assert read == "solo: High at noon."

    @pytest.mark.parametrize("arguments, reason", [
        ('{"to": [{"x": "far"}]}', "argument 'to[0].x' must be number, got str"),
        ('{"to": [{"y": 1}]}', "missing required argument 'to[0].x'"),
        ('{"to": [], "at": 3}', "unexpected argument 'at'"),
    ])
    def test_what_does_not_fit_the_types_never_reaches_it(self, tmp_path, arguments, reason):
        def move(to: list[Point]):
            """Move the pieces."""
            raise AssertionError("called")

        read = _answer(tmp_path, lambda session: session.tool(move), "move", arguments)
        assert read.startswith("[ToolError] ") and reason in read

    def test_an_async_function_is_run_to_its_end(self, tmp_path):
        async def ask():
            """Ask somebody far away."""
            await asyncio.sleep(0)
            return ["High", "at noon"]

        def once():
            return _answer(tmp_path, lambda session: session.tool(ask))

        async def in_a_notebook():
            return once()

        assert once() == '["High", "at noon"]'
        assert asyncio.run(in_a_notebook()) == '["High", "at noon"]'

    def test_a_name_no_provider_would_take_is_refused(self, tmp_path):
        session = _session(tmp_path, SequenceMockProvider(["Done."]))
        with pytest.raises(SessionError, match="'<lambda>'"):
            session.tool(lambda: 1, description="Count.")


@pytest.mark.parametrize("register", ["tool", "add_tool", "add_tool_spec", "add_contextual_tool"])
@pytest.mark.parametrize("returned, read", [
    ("as it is", "as it is"),
    (None, "(no output)"),
    ("", "(no output)"),
    (3, "3"),
    (True, "true"),
    # A comma in one of them would make two of it.
    (["Smith, Ann", "Doe, Ben"], '["Smith, Ann", "Doe, Ben"]'),
    ([], "[]"),
    ({"high": None, 3: "größer"}, '{"high": null, "3": "größer"}'),
    ({"at": datetime.date(2026, 12, 28)}, '{"at": "2026-12-28"}'),
    (Pair(1, "x"), '{"a": 1, "b": "x"}'),
    ([Point(1.0), Level.HIGH], '[{"x": 1.0, "y": 0.0}, "HIGH"]'),
    (Address(street="High Street"), '{"street": "High Street"}'),
    ((letter for letter in "ab"), '["a", "b"]'),
    (b"noon", "noon"),
    (Exception("not today"), "not today"),
])
def test_a_model_reads_data_as_data_however_the_tool_was_registered(
    tmp_path, register, returned, read
):
    """Python's own way of writing a dict is one it would have to translate."""
    schema = {"type": "object", "properties": {}}
    if hasattr(returned, "send"):  # A generator is good for one of them.
        returned = (letter for letter in "ab")
    add = {
        "tool": lambda session: session.tool(lambda: returned, name="ask", description="Ask."),
        "add_tool": lambda session: session.add_tool(
            "ask", "Ask.", schema, lambda arguments: returned),
        "add_tool_spec": lambda session: session.add_tool_spec(
            ToolSpec("ask", "Ask.", schema, lambda arguments: returned)),
        "add_contextual_tool": lambda session: session.add_contextual_tool(
            "ask", "Ask.", schema, lambda arguments, context: returned),
    }[register]
    assert _answer(tmp_path, add) == read


class TestOneCall:
    def test_a_harness_runs_with_the_functions_it_is_given(self, tmp_path):
        harness = tmp_path / "triage.md"
        harness.write_text(
            "---\nname: triage\nresult: {verdict: str}\n---\nLook into the ticket.\n",
            encoding="utf-8",
        )

        def ticket(number: int) -> dict[str, Any]:
            """Read one ticket."""
            return {"number": number, "title": "It is slow."}

        label = ToolSpec(
            "label", "Label it.", {"type": "object", "properties": {}}, lambda arguments: "ok",
        )
        provider = SequenceMockProvider([
            _called("ticket", '{"number": 7}'),
            _called("label", "{}"),
            '```json\n{"verdict": "performance"}\n```',
        ])
        result = kerness.run(
            str(harness), "ticket 7", tools=[ticket, label],
            provider=provider, model="m", channel=CaptureChannel(),
        )
        assert result.fields == {"verdict": "performance"}
        read = "\n".join(message["content"] for message in provider.calls[-1]["messages"])
        assert '[Tool:ticket] {"number": 7, "title": "It is slow."}' in read
        assert "[Tool:label] ok" in read

    def test_what_it_takes_beside_that_is_what_a_session_takes(self, tmp_path):
        harness = tmp_path / "greedy.md"
        harness.write_text(
            "---\nname: greedy\naccess: {commands: ['git .*']}\n---\nAnswer.\n", encoding="utf-8",
        )
        options = {"model": "m", "channel": CaptureChannel()}
        with pytest.raises(SessionError, match="git"):
            kerness.run(str(harness), provider=SequenceMockProvider(["Done."]), **options)
        result = kerness.run(
            str(harness), "the tide", provider=SequenceMockProvider(["Done."]),
            trust_harness=True, **options,
        )
        assert result.final_summary == "Done."
        with pytest.raises(TypeError, match="modle"):
            kerness.run(str(harness), modle="m")


def test_a_session_without_memory_reads_and_offers_none(tmp_path, monkeypatch):
    """`memory.md` is what a session reads when nothing is said."""
    monkeypatch.chdir(tmp_path)
    (tmp_path / "memory.md").write_text("The tide is late.", encoding="utf-8")
    harness = tmp_path / "solo.md"
    harness.write_text(SOLO, encoding="utf-8")

    def prompt(**options):
        provider = SequenceMockProvider(["Done."])
        Session(
            str(harness), "the tide", provider=provider, model="m",
            channel=CaptureChannel(), **options,
        ).run()
        return "\n".join(message["content"] for message in provider.calls[0]["messages"])

    assert "The tide is late." in prompt()
    without = prompt(memory=None)
    assert "The tide is late." not in without
    assert "read_memory" not in without


def test_an_optional_hint_reads_the_same_in_either_spelling():
    def old(value: Optional[int] = None):
        """Ask."""

    def new(value: int | None = None):
        """Ask."""

    assert describe(old).parameters == describe(new).parameters
