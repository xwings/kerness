"""Shared test fixtures."""

import json
import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

from kerness.channel import Channel
from kerness.provider import Provider, ProviderResponse

# A debate whose every turn an orchestrator calls for. The bundled one calls on
# its participants itself, so what routing does is tested on this one.
ROUTED = str(
    Path(__file__).resolve().parents[3] / "crates/kerness/tests/fixtures/debate.md"
)


class MockProvider(Provider):
    """Provider that returns canned responses and tracks calls."""

    def __init__(self, responses: list[str] | None = None,
                 response_map: dict[str, str] | None = None) -> None:
        super().__init__(retries=0, backoff_sec=0)
        self._responses = list(responses) if responses else []
        self._response_map = response_map or {}
        self._call_index = 0
        self.calls: list[dict] = []

    def chat(self, model: str, messages: list[dict[str, str]]) -> ProviderResponse:
        self.calls.append({"model": model, "messages": messages})
        content = self._get_response()
        return ProviderResponse(content=content, model=model)

    def _get_response(self) -> str:
        if self._responses:
            idx = min(self._call_index, len(self._responses) - 1)
            self._call_index += 1
            return self._responses[idx]
        self._call_index += 1
        return f"Mock response {self._call_index}"


class PurposeMockProvider(Provider):
    """Provider that returns different responses based on the purpose string."""

    def __init__(self, purpose_map: dict[str, str],
                 default: str = "Mock response") -> None:
        super().__init__(retries=0, backoff_sec=0)
        self._purpose_map = purpose_map
        self._default = default
        self.calls: list[dict] = []

    def chat(self, model: str, messages: list[dict[str, str]]) -> ProviderResponse:
        self.calls.append({"model": model, "messages": messages})
        return ProviderResponse(content=self._default, model=model)

    def chat_with_retries(self, model: str, messages: list[dict[str, str]],
                          purpose: str = "") -> ProviderResponse:
        self.calls.append({"model": model, "messages": messages, "purpose": purpose})
        for key, response in self._purpose_map.items():
            if key in purpose:
                return ProviderResponse(content=response, model=model)
        return ProviderResponse(content=self._default, model=model)


class SequenceMockProvider(Provider):
    """Provider that returns responses in order, cycling through the list."""

    def __init__(self, responses: list[str]) -> None:
        super().__init__(retries=0, backoff_sec=0)
        self._responses = responses
        self._call_index = 0
        self.calls: list[dict] = []

    def chat(self, model: str, messages: list[dict[str, str]]) -> ProviderResponse:
        self.calls.append({"model": model, "messages": messages})
        return self._next_response(model)

    def chat_with_retries(self, model: str, messages: list[dict[str, str]],
                          purpose: str = "") -> ProviderResponse:
        self.calls.append({"model": model, "messages": messages, "purpose": purpose})
        return self._next_response(model)

    def _next_response(self, model: str) -> ProviderResponse:
        if not self._responses:
            return ProviderResponse(content="(no responses configured)", model=model)
        idx = min(self._call_index, len(self._responses) - 1)
        self._call_index += 1
        return ProviderResponse(content=self._responses[idx], model=model)


class CaptureChannel(Channel):
    """Channel that records all messages to a list."""

    def __init__(self) -> None:
        self.messages: list[dict[str, str]] = []

    def send(self, sender: str, message: str) -> None:
        self.messages.append({"type": "send", "sender": sender, "message": message})

    def send_system(self, message: str) -> None:
        self.messages.append({"type": "system", "sender": "system", "message": message})


@pytest.fixture
def mock_provider():
    return MockProvider(responses=["Mock response"])


@pytest.fixture
def capture_channel():
    return CaptureChannel()


#: Every result that the examples and the pages declare, so that one answer will do
#: for all.
ANSWER = "Said.\n\n```json\n" + json.dumps({
    "answer": "Grace did.", "consensus": True, "summary": "It holds.",
    "findings": ["One."], "limitations": "The rest.", "open_questions": ["Why?"],
    "pass_gate": True, "score": 71, "recommended_bid_cny": 450000,
    "key_risks": ["It rains."], "rationale": "The price is right.",
    "winner": "Mina", "hands": [{"hand": 1, "winner": "Mina"}],
    "verdict": "approve", "team": "shipping", "urgent": True,
    "breaking": [], "highlights": ["It is faster."],
}) + "\n```"

#: Stands in for python-telegram-bot, and prints what would be sent.
TELEGRAM = """
class Bot:
    def __init__(self, token):
        assert token == "of-telegram"

    async def send_message(self, chat_id, text, disable_web_page_preview):
        print(f"to {chat_id}: {text}")
"""


class _Model(BaseHTTPRequestHandler):
    """Takes the steps it was given, one for each request, and then gives the
    same answer to everybody. A step is a text, the call of a tool, or the status
    of a refusal."""

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, request))
        step = self.server.steps.pop(0) if self.server.steps else ANSWER
        if isinstance(step, int):
            return self._send(step, "application/json", '{"error": "Not with this key."}')
        if isinstance(step, str):
            message = {"role": "assistant", "content": step}
        else:
            name, arguments = step
            function = {"name": name, "arguments": json.dumps(arguments)}
            message = {"role": "assistant", "content": None, "tool_calls": [
                {"index": 0, "id": f"call-{len(self.server.requests)}", "type": "function",
                 "function": function},
            ]}
        kind = "application/json"
        if self.path == "/v1/messages":
            answer = {"type": "message", "role": "assistant", "stop_reason": "end_turn",
                      "content": [{"type": "text", "text": step}]}
        else:
            answer = {"choices": [{"index": 0, "message": message}]}
        body = json.dumps(answer)
        if request.get("stream"):
            kind = "text/event-stream"
            chunk = {"choices": [{"index": 0, "delta": message}]}
            body = f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n"
        self._send(200, kind, body)

    def _send(self, status, kind, body):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body.encode())))
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass


@pytest.fixture
def model():
    """The API of the only model there is, for programs that are run as such."""
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Model)
    server.daemon_threads = True
    server.steps = []
    server.requests = []
    threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True).start()
    yield server
    server.shutdown()


@pytest.fixture
def run_script(model, tmp_path):
    """Run a script in a directory of its own, with nothing of the environment these
    tests run in: a key that somebody has set would be used."""

    def run(path, typed=""):
        stubs = tmp_path / "stubs" / "telegram"
        stubs.mkdir(parents=True)
        (stubs / "__init__.py").write_text(TELEGRAM)
        (stubs / "error.py").write_text("class TelegramError(Exception): pass\n")
        here = tmp_path / "here"
        here.mkdir(exist_ok=True)
        address = f"http://127.0.0.1:{model.server_port}"
        return subprocess.run(
            [sys.executable, path],
            cwd=here,
            env={
                "PATH": os.environ.get("PATH", ""),
                "PYTHONPATH": str(stubs.parent),
                "KERNESS_MODEL": "custom/mock-1",
                "KERNESS_BASE_URL": f"{address}/v1",
                # For those that name their models themselves.
                "OPENAI_API_KEY": "of-openai",
                "OPENAI_BASE_URL": f"{address}/v1",
                "ANTHROPIC_API_KEY": "of-anthropic",
                "ANTHROPIC_BASE_URL": address,
                "TELEGRAM_BOT_TOKEN": "of-telegram",
                "TELEGRAM_CHAT_ID": "42",
            },
            input=typed,
            capture_output=True,
            text=True,
            timeout=60,
        )

    return run
