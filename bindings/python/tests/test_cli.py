"""The ``kerness`` command as the package installs it.

What the command does is tested with the Rust crate. These cover the way there
from Python: the entry point, the exit code, and Ctrl-C, which the interpreter
would otherwise keep to itself.
"""

import json
import os
import signal
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.metadata import entry_points

import pytest

import kerness

HARNESS = "---\nmodel: custom/mock-1\n---\nAnswer in one line.\n"


def _chunk(text: str) -> bytes:
    choice = {"index": 0, "delta": {"content": text}, "finish_reason": None}
    return f"data: {json.dumps({'choices': [choice]})}\n\n".encode()


class _Model(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        try:
            self.wfile.write(_chunk("High at noon."))
            while self.server.endless:
                self.wfile.write(_chunk(" And again."))
                time.sleep(0.01)
            self.wfile.write(b"data: [DONE]\n\n")
        except OSError:
            pass  # it hung up, which is what stopping looks like from here

    def log_message(self, *args):
        pass


@pytest.fixture
def model():
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Model)
    server.daemon_threads = True
    server.endless = False
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server
    server.endless = False
    server.shutdown()


def _command(tmp_path, model, *args, stdin=subprocess.DEVNULL):
    environment = {
        "PATH": os.environ.get("PATH", ""),
        "KERNESS_BASE_URL": f"http://127.0.0.1:{model.server_port}/v1",
    }
    return subprocess.Popen(
        [sys.executable, "-m", "kerness", *args],
        cwd=tmp_path,
        env=environment,
        stdin=stdin,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def test_the_package_installs_the_command():
    (script,) = entry_points(group="console_scripts", name="kerness")
    assert script.value == "kerness.__main__:main"


def test_the_command_runs_a_harness(tmp_path, model):
    (tmp_path / "solo.md").write_text(HARNESS)
    process = _command(tmp_path, model, "run", "solo.md", "When is high tide?")
    out, err = process.communicate(timeout=60)
    assert (process.returncode, out) == (0, "High at noon.\n"), err
    assert "solo · custom/mock-1" in err


def test_the_exit_code_is_the_one_of_the_command(tmp_path, model):
    process = _command(tmp_path, model, "run", "gone.md", "x")
    out, err = process.communicate(timeout=60)
    assert (process.returncode, out) == (2, "")
    assert err.startswith("kerness: ")
    process = _command(tmp_path, model, "--version")
    assert process.communicate(timeout=60)[0] == f"kerness {kerness.__version__}\n"
    assert process.returncode == 0


def test_a_harness_is_served_to_other_agents(tmp_path, model):
    (tmp_path / "solo.md").write_text(HARNESS)
    process = _command(tmp_path, model, "mcp", "solo.md", stdin=subprocess.PIPE)
    call = {"name": "solo", "arguments": {"task": "When is high tide?"}}
    process.stdin.write(json.dumps({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": call,
    }) + "\n")
    process.stdin.flush()
    # Nothing but the protocol is on standard output.
    answer = json.loads(process.stdout.readline())
    assert answer["id"] == 1
    assert answer["result"]["content"][0]["text"] == "High at noon."
    # It leaves with whoever started it.
    out, err = process.communicate(timeout=60)
    assert (process.returncode, out) == (0, ""), err


def test_ctrl_c_reaches_a_run_under_python(tmp_path, model):
    (tmp_path / "solo.md").write_text(HARNESS)
    model.endless = True
    process = _command(tmp_path, model, "run", "solo.md", "x", "--events")
    # Once it writes, the run is under way.
    for line in process.stdout:
        if '"delta"' in line:
            break
    process.send_signal(signal.SIGINT)
    out, err = process.communicate(timeout=60)
    assert process.returncode == 130, err
    assert json.loads(out.splitlines()[-1])["outcome"]["reason"] == {"kind": "cancelled"}
