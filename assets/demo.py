"""Make demo.svg, the picture in the README: python3 assets/demo.py PATH/TO/kerness

It is a recording. The program reviews a real change with the built-in ``review``
harness, on a terminal of its own, and only the model is a stand-in: its words are
in ``CAST`` below, and its name on the screen says so.
"""

from __future__ import annotations

import html
import json
import os
import pathlib
import pty
import re
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from itertools import groupby

BEFORE = '''\
def page(items, number, size=20):
    """The items on one page. The first page is 1."""
    start = (number - 1) * size
    return items[start : start + size]
'''
AFTER = BEFORE.replace("(number - 1) * size", "number * size")

LOOK = ("read_file", {"path": "pages.py"})
SEARCH = ("search_files", {"pattern": "page\\("})

#: What everybody does and says, in order.
CAST = {
    "correctness": [
        SEARCH,
        "pages.py:3: page 1 now starts at item 20. search.py:4 asks for page 1 first, so nobody\n"
        "ever sees the first 20 results.",
    ],
    "safety": [LOOK, "Nothing. The numbers come from the program itself."],
    "simplicity": [LOOK, "No test asks for page 1, which is why this went unnoticed."],
    "lead": [
        LOOK,
        "The finding holds: the docstring calls the first page 1, and so does every caller.\n\n"
        "```json\n"
        + json.dumps(
            {
                "verdict": "changes",
                "findings": [
                    "pages.py:3 skips the first 20 items. Take (number - 1) * size again.",
                    "Add a test that asks for page 1.",
                ],
            }
        )
        + "\n```",
    ],
}
COMMAND = "git diff | kerness run review"
COLUMNS = 92


class Model(BaseHTTPRequestHandler):
    """Answers in the OpenAI protocol with the next line of whoever is asked."""

    said: dict[str, int] = {}

    def log_message(self, *_: object) -> None:
        pass

    def do_POST(self) -> None:
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = request["messages"][0]["content"]
        name = next(name for name in CAST if f"You are {name}" in prompt)
        step = CAST[name][Model.said.get(name, 0)]
        Model.said[name] = Model.said.get(name, 0) + 1
        if isinstance(step, str):
            delta, reason = {"content": step}, "stop"
        else:
            call = {"name": step[0], "arguments": json.dumps(step[1])}
            call = {"index": 0, "id": f"call_{name}", "type": "function", "function": call}
            delta, reason = {"tool_calls": [call]}, "tool_calls"
        usage = {"prompt_tokens": len(prompt) // 4, "completion_tokens": 60}
        choice = {"index": 0, "delta": delta, "finish_reason": reason}
        chunk = {"id": "demo", "model": "scripted", "choices": [choice], "usage": usage}
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())


def record(program: pathlib.Path, address: str) -> str:
    """What a terminal is sent while the program works in a repository of its own."""
    with tempfile.TemporaryDirectory() as home:
        shop = pathlib.Path(home, "shop")
        shop.mkdir()
        shop.joinpath("pages.py").write_text(BEFORE)
        shop.joinpath("search.py").write_text(
            "from pages import page\n\ndef search(shelf, words, number=1):\n"
            "    return page(shelf.find(words), number)\n"
        )
        tools = pathlib.Path(home, "bin")
        tools.mkdir()
        tools.joinpath("kerness").symlink_to(program.resolve())
        environment = {
            "HOME": home,
            "PATH": f"{tools}:{os.environ['PATH']}",
            "TERM": "xterm-256color",
            "KERNESS_MODEL": "custom/scripted",
            "KERNESS_BASE_URL": address,
        }
        me = ["-c", "user.name=demo", "-c", "user.email=demo@example.com"]
        for command in (["init", "-q"], ["add", "."], [*me, "commit", "-qm", "Pages"]):
            subprocess.run(["git", *command], cwd=shop, env=environment, check=True)
        shop.joinpath("pages.py").write_text(AFTER)
        screen, terminal = pty.openpty()
        size = f"stty cols {COLUMNS} rows 50; "
        shell = subprocess.Popen(
            ["sh", "-c", size + COMMAND],
            cwd=shop,
            env=environment,
            stdin=terminal,
            stdout=terminal,
            stderr=terminal,
        )
        os.close(terminal)
        sent = b""
        try:
            while piece := os.read(screen, 65536):
                sent += piece
        except OSError:
            pass  # How Linux says that the terminal is closed.
        shell.wait()
        return sent.decode()


def lines(sent: str) -> list[list[tuple[str, str]]]:
    """What is left standing on the screen: its lines, in pieces of one style."""
    page: list[list[tuple[str, str]]] = [[]]
    column, style = 0, ""
    for code, letter, character in re.findall(r"\x1b\[([\d;]*)([A-Za-z])|(.)", sent, re.S):
        if letter == "m":
            style = "" if code in ("", "0") else code
        elif letter == "K":
            del page[-1][column:]
        elif letter == "D":
            column = max(0, column - int(code or 1))
        elif character == "\r":
            column = 0
        elif character == "\n":
            page.append([])
            column = 0
        elif character:
            row = page[-1]
            row[column : column + 1] = [(character, style)]
            column += 1
    return page


#: How the program's styles look here, on the background of the logo.
COLOURS = {
    "2": "#7C8AA5",
    "31": "#F87171",
    "32": "#4ADE80",
    "33": "#FBBF24",
    "1;32": "#4ADE80",
    "1;33": "#FBBF24",
    "1;34": "#60A5FA",
    "1;35": "#E879F9",
    "1;36": "#22D3EE",
}
WIDTH, HEIGHT, MARGIN = 8.43, 21, 26


def picture(page: list[list[tuple[str, str]]]) -> str:
    """An SVG of *page* in which one line after the other appears."""
    wide = round(COLUMNS * WIDTH + 2 * MARGIN)
    high = (len(page) + 1) * HEIGHT + 2 * MARGIN
    drawn, moment = [], 0.6
    for number, row in enumerate(page):
        pieces = []
        for style, cells in groupby(enumerate(row), key=lambda cell: cell[1][1]):
            run = list(cells)
            text = html.escape("".join(character for _, (character, _) in run), quote=False)
            look = f' fill="{COLOURS[style]}"' if style else ""
            look += ' font-weight="600"' if style.startswith("1;") else ""
            pieces.append(f'<tspan x="{MARGIN + run[0][0] * WIDTH:.1f}"{look}>{text}</tspan>')
        if pieces:
            moment += 0.45
            y = MARGIN + (number + 2) * HEIGHT
            line = f'<text y="{y}" style="animation-delay:{moment:.2f}s">{"".join(pieces)}</text>'
            drawn.append(line)
    title = f"{COMMAND}: three reviewers read a change at once, and a lead decides on it"
    prompt = f'<tspan fill="#F59E0B">$</tspan> {html.escape(COMMAND)}'
    return f"""\
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {wide} {high}" width="{wide}" height="{high}" \
role="img" aria-label="{html.escape(title)}">
  <!-- Made by demo.py. The model is scripted, and the rest is what the program does. -->
  <title>{html.escape(title)}</title>
  <style>
    text {{ font: 14px ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; fill: #E2E8F0;
      white-space: pre; animation: show .01s backwards }}
    @keyframes show {{ from {{ opacity: 0 }} to {{ opacity: 1 }} }}
    @media (prefers-reduced-motion: reduce) {{ text {{ animation: none }} }}
  </style>
  <rect width="{wide}" height="{high}" rx="14" fill="#0B1120"/>
  <text x="{MARGIN}" y="{MARGIN + HEIGHT // 2}">{prompt}</text>
  {(chr(10) + "  ").join(drawn)}
</svg>
"""


if __name__ == "__main__":
    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    sent = record(pathlib.Path(sys.argv[1]), f"http://127.0.0.1:{server.server_port}/v1")
    page = lines(sent.rstrip())
    pathlib.Path(__file__).with_suffix(".svg").write_text(picture(page), encoding="utf-8")
    for row in page:
        print("".join(character for character, _ in row))
