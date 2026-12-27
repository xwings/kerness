"""The programs in the pages, each run to its end.

What a page says is copied by people who have nothing to compare it with. Every block
of Python in the README and under docs/ is a program of its own, and here it is run
against a model API on this machine that gives everybody the same answer.
"""

import re
import shutil
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
PAGES = [ROOT / "README.md", *sorted((ROOT / "docs").glob("*.md"))]


def _programs():
    found = []
    for page in PAGES:
        text = page.read_text(encoding="utf-8")
        for block in re.finditer(r"^```python\n(.*?)^```$", text, re.S | re.M):
            line = text[: block.start()].count("\n") + 1
            found.append(pytest.param(block[1], id=f"{page.name}:{line}"))
    return found


def test_the_pages_have_programs_to_run():
    assert len(_programs()) > 15


#: What some of them are there to show happens only when the model does its part:
#: a line of the program, what the model does, and what is printed then.
POINTS = {
    'approvals="external"': ([("cmd", {"command": "git --version"})], "May it run"),
    "except kerness.ProviderHTTPError": ([401], "The service said no: 401"),
    "delta_sink=show": ([], "Said."),
    "class Parrot": ([], ""),
}


@pytest.mark.parametrize("program", _programs())
def test_a_program_in_a_page_does_what_it_is_there_for(program, model, run_script, tmp_path):
    shutil.copytree(ROOT / "examples", tmp_path / "here" / "examples")
    path = tmp_path / "program.py"
    path.write_text(program, encoding="utf-8")
    printed = ""
    for line, (steps, point) in POINTS.items():
        if line in program:
            model.steps, printed = list(steps), point
    if "tools=[stock]" in program:
        model.steps = [("stock", {"article": "A-1043"})]
    done = run_script(path)
    assert done.returncode == 0, done.stdout + done.stderr
    assert printed in done.stdout, done.stdout + done.stderr
    # A field that the answer does not have, or something Kerness had to remark.
    assert "None" not in done.stdout, done.stdout
    assert not done.stderr, done.stderr
    if "tools=[stock]" in program:
        assert model.requests[-1][1]["messages"][-1]["content"] == "12"
