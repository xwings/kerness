"""`_core.pyi` is all that editors and type checkers know of the compiled
module, and nobody compiles it. These hold it to what is really there."""

import ast
import inspect
from pathlib import Path

import pytest

import kerness
from kerness import _core

PACKAGE = Path(kerness.__file__).parent
STUB = ast.parse((PACKAGE / "_core.pyi").read_text(encoding="utf-8"))


def _public(names) -> set[str]:
    return {name for name in names if not name.startswith("_")}


def _declared(body) -> dict[str, list[ast.stmt]]:
    """What a module or a class of the stub declares, by name."""
    found: dict[str, list[ast.stmt]] = {}
    for node in body:
        if isinstance(node, ast.AnnAssign):
            found.setdefault(node.target.id, []).append(node)
        elif isinstance(node, (ast.FunctionDef, ast.ClassDef)):
            found.setdefault(node.name, []).append(node)
    return found


def _written(node: ast.FunctionDef) -> list[tuple]:
    """The parameters of a function in the stub: name, kind and default."""
    taken = node.args
    first = [*taken.posonlyargs, *taken.args]
    defaults = [None] * (len(first) - len(taken.defaults)) + taken.defaults
    found = [("positional", *pair) for pair in zip(first, defaults)]
    if taken.vararg:
        found.append(("all others", taken.vararg, None))
    found += [("keyword", *pair) for pair in zip(taken.kwonlyargs, taken.kw_defaults)]
    return [
        (name.arg, kind, default and ast.literal_eval(default)) if default else
        (name.arg, kind, inspect.Parameter.empty)
        for kind, name, default in found if name.arg not in ("self", "cls")
    ]


def _real(function) -> list[tuple]:
    kinds = {
        inspect.Parameter.VAR_POSITIONAL: "all others",
        inspect.Parameter.KEYWORD_ONLY: "keyword",
    }
    return [
        (parameter.name, kinds.get(parameter.kind, "positional"), parameter.default)
        for parameter in inspect.signature(function).parameters.values()
        if parameter.name not in ("self", "cls")
    ]


def _agree(written, real) -> bool:
    """Whether the two are one signature. A default that has no literal is `...`
    on either side."""
    return len(written) == len(real) and all(
        ours[:2] == theirs[:2]
        and (ours[2] is inspect.Parameter.empty) == (theirs[2] is inspect.Parameter.empty)
        and (... in (ours[2], theirs[2]) or ours[2] == theirs[2])
        for ours, theirs in zip(written, real)
    )


DECLARED = _declared(STUB.body)
CLASSES = sorted(name for name in dir(_core) if inspect.isclass(getattr(_core, name)))


def test_it_names_all_there_is_and_nothing_else():
    assert _public(DECLARED) == _public(dir(_core))
    # What makes a checker look at the types of the package at all.
    assert (PACKAGE / "py.typed").exists()


@pytest.mark.parametrize("name", CLASSES)
def test_a_class_has_the_members_it_says(name):
    real, members = getattr(_core, name), _declared(DECLARED[name][0].body)
    assert _public(members) == _public(vars(real))
    # One that nothing can be derived from.
    final = any(ast.unparse(mark) == "final" for mark in DECLARED[name][0].decorator_list)
    assert final != bool(real.__flags__ & 1 << 10)
    for member, nodes in members.items():
        if member == "__init__":
            assert _agree(_written(nodes[0]), _real(real)), member
        elif member.startswith("__") or isinstance(nodes[0], ast.AnnAssign):
            continue
        elif any(isinstance(mark, ast.Name) and mark.id == "property"
                 for mark in nodes[0].decorator_list):
            assert inspect.isdatadescriptor(vars(real)[member]), member
        elif len(nodes) == 1:
            assert _agree(_written(nodes[0]), _real(getattr(real, member))), member
        else:  # The overloads of one say more than it can itself.
            for node in nodes:
                assert [each[:2] for each in _written(node)] == [
                    each[:2] for each in _real(getattr(real, member))
                ], member


def test_a_function_takes_what_it_says():
    for name, nodes in DECLARED.items():
        if isinstance(nodes[0], ast.FunctionDef):
            assert _agree(_written(nodes[0]), _real(getattr(_core, name))), name


def test_what_it_explains_is_what_the_module_explains():
    explained = 0
    for name in CLASSES:
        real, node = getattr(_core, name), DECLARED[name][0]
        for said, thing in [(node, real)] + [
            (member, getattr(real, member.name)) for member in node.body
            if isinstance(member, ast.FunctionDef)
        ]:
            if ast.get_docstring(said) is not None:
                explained += 1
                assert ast.get_docstring(said) == inspect.getdoc(thing), (name, said.name)
    assert explained > 40
