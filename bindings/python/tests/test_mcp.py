"""Model Context Protocol servers, from Python.

The protocol is tested with the Rust crate, and against servers of every
temperament. These cover how a server is described here, and that its tools
arrive.
"""

import json
import sys

import pytest

from kerness import McpServer, Session
from kerness.exceptions import SessionError
from kerness.gameplan_loader import load_gameplan

from .conftest import CaptureChannel, SequenceMockProvider

SOLO = "---\nname: solo\n---\nAnswer.\n"

# The smallest server there is. What it is asked for beyond that, it does not know.
SERVER = '''
import json, os, sys
TOOL = {"name": "tide", "description": "When it is high.",
        "inputSchema": {"type": "object", "properties": {"port": {"type": "string"}}}}
for line in sys.stdin:
    asked = json.loads(line)
    if "id" not in asked:
        continue
    answer = {"jsonrpc": "2.0", "id": asked["id"]}
    if asked["method"] == "server/discover":
        answer["result"] = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
    elif asked["method"] == "tools/list":
        answer["result"] = {"tools": [TOOL]}
    elif asked["method"] == "tools/call":
        port = asked["params"]["arguments"]["port"]
        text = f"High in {port} at {os.environ['HOUR']}."
        answer["result"] = {"content": [{"type": "text", "text": text}]}
    else:
        answer["error"] = {"code": -32601, "message": "Unknown."}
    print(json.dumps(answer), flush=True)
'''


@pytest.fixture
def command(tmp_path):
    path = tmp_path / "server.py"
    path.write_text(SERVER)
    return [sys.executable, "-I", str(path)]


def _asks_the_server():
    call = json.dumps({
        "id": "c1", "type": "function",
        "function": {"name": "sea_tide", "arguments": '{"port": "Delfzijl"}'},
    })
    return SequenceMockProvider([
        '```tool_calls\n{"tool_calls": [%s]}\n```' % call, "At noon.",
    ])


def _session(tmp_path, provider, harness=SOLO, **options):
    path = tmp_path / "harness.md"
    path.write_text(harness)
    return Session(
        str(path), "the tide", provider=provider, model="m", channel=CaptureChannel(),
        turn_delay_sec=0, memory="", **options,
    )


def test_a_server_is_a_program_or_a_service():
    program = McpServer("sea", "npx -y 'the server' --quiet", env={"KEY": "k"}, tools=["tide"])
    assert program.name == "sea"
    assert program.address == ["npx", "-y", "the server", "--quiet"]
    assert (program.env, program.headers) == ({"KEY": "k"}, {})
    assert (program.tools, program.timeout_sec) == (["tide"], None)
    # As words, nothing in them is taken for a quote or a space.
    words = McpServer("sea", ["run", "it's here"])
    assert words.address == ["run", "it's here"]

    service = McpServer("sea", "https://sea.example/mcp", headers={"A": "b"}, timeout_sec=9)
    assert service.address == "https://sea.example/mcp"
    assert (service.headers, service.tools, service.timeout_sec) == ({"A": "b"}, None, 9)
    assert "https://sea.example/mcp" in service.request()

    assert service == McpServer("sea", service.address, headers={"A": "b"}, timeout_sec=9)
    assert service != McpServer("sea", service.address)
    assert service != "sea"
    with pytest.raises(SessionError, match="names no program"):
        McpServer("sea", "")


def test_what_a_server_is_handed_stays_out_of_its_repr():
    server = McpServer("sea", ["serve"], env={"KEY": "s3cret"})
    assert repr(server) == "McpServer(name='sea', address=['serve'])"
    server = McpServer("sea", "https://sea.example", headers={"Authorization": "s3cret"})
    assert repr(server) == "McpServer(name='sea', address='https://sea.example')"


@pytest.mark.parametrize("way", ["name", "server", "harness"])
def test_the_tools_of_a_server_reach_the_model(tmp_path, command, way):
    provider = _asks_the_server()
    if way == "harness":
        words = json.dumps(command[1:])
        harness = (
            f"---\nname: solo\nmcp:\n  sea:\n    command: {command[0]}\n    args: {words}\n"
            "    env: {HOUR: noon}\n---\nAnswer.\n"
        )
        session = _session(tmp_path, provider, harness, trust_harness=True)
    else:
        session = _session(tmp_path, provider)
        env = {"HOUR": "noon"}
        if way == "name":
            assert session.add_mcp_server("sea", command, env=env) is session
        else:
            session.add_mcp_server(McpServer("sea", command, env=env))
    assert session.run().final_summary == "At noon."
    first, second = (json.dumps(call["messages"]) for call in provider.calls)
    assert "When it is high." in first
    assert "High in Delfzijl at noon." in second


def test_a_server_is_named_once_and_completely(tmp_path, command):
    session = _session(tmp_path, SequenceMockProvider(["Never asked."]))
    for wrong in [
        lambda: session.add_mcp_server("sea"),
        lambda: session.add_mcp_server(McpServer("sea", command), command),
        lambda: session.add_mcp_server(McpServer("sea", command), env={"HOUR": "noon"}),
        lambda: session.add_mcp_server("sea", 7),
    ]:
        with pytest.raises(TypeError):
            wrong()


def test_a_server_that_is_not_there_costs_nothing(tmp_path):
    provider = SequenceMockProvider(["Never asked."])
    session = _session(tmp_path, provider).add_mcp_server("sea", ["/no/such/program"])
    with pytest.raises(SessionError, match="'sea' cannot be started"):
        session.run()
    assert provider.calls == []


def test_a_harness_says_which_servers_it_wants(tmp_path):
    path = tmp_path / "harness.md"
    path.write_text(
        "---\nname: solo\ntopic: the tide\nmcp:\n  sea: https://sea.example/mcp\n---\nAnswer.\n"
    )
    harness = load_gameplan(str(path)).harness
    assert harness.topic == "the tide"
    assert harness.mcp == (McpServer("sea", "https://sea.example/mcp"),)
    assert any("https://sea.example/mcp" in line for line in harness.requests())
    # It is a request, and nobody has said yes.
    with pytest.raises(SessionError, match="https://sea.example/mcp"):
        Session(str(path), provider=SequenceMockProvider(["Never asked."]), model="m")
