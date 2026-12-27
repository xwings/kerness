"""Ctrl-C, and what else ends a program, while a session is under way.

Python acts on a signal only while its main thread runs Python, and a session
spends its time waiting in Rust. So these send real signals, to this process.
"""

import json
import signal
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from kerness import Session
from kerness.access import AccessPolicy
from kerness.memory import FileMemory
from kerness.provider import CustomProvider

from .conftest import CaptureChannel, SequenceMockProvider

SOON = 5
FOR_EVER = 30

SOLO = "---\nname: solo\n---\nAnswer.\n"
PANEL = (
    "---\nname: panel\nteam: [Ann, Ben, Cid]\nloop:\n  phases:\n"
    "    - {name: think, parallel: true}\n---\nAnswer.\n"
)
CALL = (
    '```tool_calls\n{"tool_calls": [{"id": "c1", "type": "function", '
    '"function": {"name": "%s", "arguments": %s}}]}\n```'
)


class _Model(BaseHTTPRequestHandler):
    """Reads the question, and says nothing for as long as its server is silent."""

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.server.asked.release()
        if self.server.silent:
            self.server.gone.wait(FOR_EVER)
        reply = json.dumps({"choices": [{"message": {"content": "Noon."}}]}).encode()
        try:
            self.send_response(200)
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)
        except OSError:
            pass

    def log_message(self, *args):
        pass


@pytest.fixture
def model():
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Model)
    server.daemon_threads = True
    server.silent = True
    server.gone = threading.Event()
    server.asked = threading.Semaphore(0)
    server.provider = CustomProvider(url=f"http://127.0.0.1:{server.server_port}/v1")
    threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True).start()
    yield server
    server.gone.set()
    server.shutdown()


@contextmanager
def pressed(ready, times=1, signum=signal.SIGINT):
    """Send this process a signal once *ready* was released *times* times, and
    see to it that whatever goes on in here ends soon after."""
    sent = []

    def press():
        if all(ready.acquire(timeout=FOR_EVER) for _ in range(times)):
            sent.append(time.monotonic())
            signal.pthread_kill(threading.main_thread().ident, signum)

    presser = threading.Thread(target=press)
    presser.start()
    yield
    presser.join()
    assert sent and time.monotonic() - sent[0] < SOON


def _session(tmp_path, harness, provider, **options):
    path = tmp_path / "harness.md"
    path.write_text(harness)
    return Session(
        str(path), "the tide", provider=provider, model="m",
        channel=options.pop("channel", CaptureChannel()), turn_delay_sec=0,
        memory=options.pop("memory", None), **options,
    )


@pytest.mark.parametrize(
    ("harness", "agents"), [(SOLO, 1), (PANEL, 3)], ids=["alone", "in parallel"]
)
def test_a_silent_model_does_not_hold_up_ctrl_c(tmp_path, model, harness, agents):
    session = _session(tmp_path, harness, model.provider)
    with pressed(model.asked, agents), pytest.raises(KeyboardInterrupt):
        session.run()
    # The request is not taken for a failed one and sent again.
    assert not model.asked.acquire(timeout=0.2)


def test_an_interrupted_run_can_be_taken_up_again(tmp_path, model):
    run = _session(tmp_path, SOLO, model.provider).start(delta_sink=lambda delta: None)
    with pressed(model.asked), pytest.raises(KeyboardInterrupt):
        run.run()
    assert run.outcome()["reason"] == {"kind": "cancelled"}
    model.silent = False
    run.reopen()
    outcome = run.run()
    assert outcome["reason"] == {"kind": "completed"}
    assert outcome["result"]["final_summary"] == "Noon."


def test_a_provider_used_by_itself_can_be_interrupted(model):
    with pressed(model.asked), pytest.raises(KeyboardInterrupt):
        model.provider.chat_with_retries("m", [{"role": "user", "content": "x"}])
    assert not model.asked.acquire(timeout=0.2)


def test_a_limit_a_program_sets_itself_raises_what_its_handler_raises(tmp_path, model):
    def too_long(signum, frame):
        raise TimeoutError("That took too long.")

    before = signal.signal(signal.SIGALRM, too_long)
    try:
        session = _session(tmp_path, SOLO, model.provider)
        with pressed(model.asked, signum=signal.SIGALRM):
            with pytest.raises(TimeoutError, match="took too long"):
                session.run()
    finally:
        signal.signal(signal.SIGALRM, before)


@pytest.mark.parametrize("error", [KeyboardInterrupt, SystemExit])
@pytest.mark.parametrize("place", ["tool", "channel", "approver", "filter", "store"])
def test_what_ends_a_program_is_no_failure_of_a_callback(tmp_path, place, error):
    """Not told to a model as the result of a tool, no denial of a command, and no
    note that somebody did not want to keep."""

    def end(*args):
        raise error(3)

    class Store(FileMemory):
        age = end if place == "store" else FileMemory.age

    call = CALL % {
        "tool": ("work", '"{}"'),
        "filter": ("write_memory", '"{\\"note\\": \\"High at noon.\\"}"'),
    }.get(place, ("cmd", '"{\\"command\\": \\"make\\"}"'))
    provider = SequenceMockProvider([call, "I was told, and went on."])
    channel = CaptureChannel()
    if place == "channel":
        channel.send_system = end
    policy = AccessPolicy(
        workspace=str(tmp_path),
        approve_prompt=end if place == "approver" else lambda request: False,
    )
    if place in ("filter", "store"):
        (tmp_path / "memory.md").write_text("The tide is late.")
        memory = {
            "memory": str(tmp_path / "memory.md"), "memory_write": True,
            "memory_store": Store(), "memory_filter": end if place == "filter" else None,
        }
    else:
        memory = {}
    session = _session(
        tmp_path, SOLO, provider, channel=channel, access_policy=policy, **memory
    )
    session.add_tool("work", "Works.", {"type": "object", "properties": {}}, end)
    with pytest.raises(error) as raised:
        session.run()
    assert raised.value.args == (3,)
    # How old a memory is goes into the first question.
    assert len(provider.calls) == (0 if place == "store" else 1)


def test_a_tool_may_deal_with_an_interrupt_of_its_own_work(tmp_path, model):
    """A session within a tool ends, and the one around it goes on."""

    def ask(args):
        inner = _session(tmp_path / "inner", SOLO, model.provider)
        try:
            return inner.run().final_summary
        except KeyboardInterrupt:
            return "Nobody waited for it."

    (tmp_path / "inner").mkdir()
    provider = SequenceMockProvider([CALL % ("ask", '"{}"'), "Then without it."])
    session = _session(tmp_path, SOLO, provider)
    session.add_tool("ask", "Asks.", {"type": "object", "properties": {}}, ask)
    with pressed(model.asked):
        assert session.run().final_summary == "Then without it."
    assert "Nobody waited for it." in json.dumps(provider.calls[-1]["messages"])


def test_a_model_reads_what_kind_of_error_a_tool_raised(tmp_path):
    """All a KeyError says is the key."""
    provider = SequenceMockProvider([CALL % ("work", '"{}"'), "I see."])
    session = _session(tmp_path, SOLO, provider)
    session.add_tool(
        "work", "Works.", {"type": "object", "properties": {}}, lambda args: args["port"]
    )
    session.run()
    told = json.dumps(provider.calls[-1]["messages"])
    assert "work: KeyError: 'port'" in told
