#!/usr/bin/env python3
"""A scripted ACP peer for check.py. Exercises the real MCP subprocess."""

import json
import subprocess
import sys
from itertools import count
from pathlib import Path


def emit(**message):
    print(json.dumps(dict(jsonrpc="2.0", **message)), flush=True)


def receive(stream):
    return json.loads(stream.readline())


class Chat:
    def __init__(self, server):
        self.child = subprocess.Popen(
            [server["command"], *server["args"]],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        self.ids = count(1)
        self.call(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "terminal-test", "version": "1"},
            },
        )
        self.send(method="notifications/initialized")

    def send(self, **message):
        print(
            json.dumps(dict(jsonrpc="2.0", **message)),
            file=self.child.stdin,
            flush=True,
        )

    def call(self, method, params):
        key = next(self.ids)
        self.send(id=key, method=method, params=params)
        while True:
            message = receive(self.child.stdout)
            if message.get("id") == key:
                return message["result"]

    def tool(self, name, /, **arguments):
        response = self.call("tools/call", {"name": name, "arguments": arguments})
        if response.get("isError"):
            raise RuntimeError(response)
        return json.loads(response["content"][0]["text"])

    def post(self, to, text):
        self.tool("send_message", to=to, message=text)

    def close(self):
        self.child.stdin.close()
        self.child.wait(timeout=5)


def prompt(chat, text):
    if "begin handoff" in text:
        chat.tool("create_chat", name="#pair", participants=["@beta"])
        chat.post("#pair", "inspect this group")
    elif "inspect this group" in text:
        history = chat.tool("read_history", chat="#pair")
        chat.post(history[-1]["from"], "review done")
    elif "review done" in text:
        roster = chat.tool("list_chats")
        chat.post(roster["human"], "private handoff complete")
    elif "emit sample results" in text:
        emit(
            method="session/update",
            params={
                "sessionId": "fixture",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "sample",
                    "status": "completed",
                    "content": [
                        {
                            "type": "content",
                            "content": {
                                "type": "text",
                                "text": "\n".join(
                                    f"report item {i}" for i in range(80)
                                ),
                            },
                        },
                        {
                            "type": "diff",
                            "path": "sample.rs",
                            "oldText": "before edit\n",
                            "newText": "after edit\n",
                        },
                    ],
                },
            },
        )
        chat.post("@operator", "sample ready")
    elif "ask permission" in text:
        emit(
            id="approval",
            method="session/request_permission",
            params={
                "sessionId": "fixture",
                "toolCall": {"toolCallId": "example", "title": "Create a sample file"},
                "options": [
                    {"optionId": "no", "kind": "reject_once", "name": "Reject"},
                    {"optionId": "yes", "kind": "allow_once", "name": "Allow"},
                ],
            },
        )
        answer = receive(sys.stdin)["result"]["outcome"]
        chat.post("@operator", f"permission {answer['optionId']}")
    elif "wait for cancellation" in text:
        emit(
            method="session/update",
            params={
                "sessionId": "fixture",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Waiting for the interrupt"},
                },
            },
        )
        if receive(sys.stdin)["method"] != "session/cancel":
            raise RuntimeError("expected an interrupt")
        return "cancelled"
    elif "record then disconnect" in text:
        # An external side effect can precede the loss of the client connection.
        with Path("effects").open("a") as effects:
            effects.write("recorded\n")
        if len(Path("effects").read_text().splitlines()) == 1:
            sys.exit("fixture disconnected after writing")
        chat.post("@operator", "retried explicitly")
    elif "while offline" in text:
        chat.post("@operator", "queue drained")
    elif "context check" in text:
        chat.post("@operator", "new context ready")
    elif "report permissions" in text:
        mode = (
            "unrestricted" if "--dangerously-skip-permissions" in sys.argv else "native"
        )
        chat.post("@operator", f"running with {mode} permissions")
    elif "separate conversation" in text:
        roster = chat.tool("list_chats")
        chat.post(roster["human"], f"acknowledged as {roster['you']}")
    return "end_turn"


def main():
    if sys.argv[1:] == ["models"]:
        print("test-high\tTest (High)")
        print("test-low\tTest (Low)")
        return
    chat = None
    first = False
    try:
        for line in sys.stdin:
            message = json.loads(line)
            method = message["method"]
            params = message["params"]
            if method == "initialize":
                result = {"protocolVersion": 1, "agentCapabilities": {}}
            elif method in ("session/new", "session/resume"):
                first = method == "session/new"
                chat = Chat(
                    next(s for s in params["mcpServers"] if s["name"] == "narwhal")
                )
                result = {
                    "sessionId": "fixture",
                    "configOptions": [
                        {
                            "id": "model",
                            "type": "select",
                            "currentValue": "test",
                            "options": [{"value": "test", "name": "Test"}],
                        },
                        {
                            "id": "thought_level",
                            "type": "select",
                            "currentValue": "high",
                            "options": [{"value": "high"}, {"value": "low"}],
                        },
                    ],
                }
            elif method == "session/prompt":
                text = params["prompt"][0]["text"]
                if ("send_message" in text) != first:
                    raise RuntimeError(
                        "first user input must contain the roster and tool guidance exactly once"
                    )
                if first:
                    roster = chat.tool("list_chats")
                    names = [roster["human"], *(a["name"] for a in roster["agents"])]
                    if any(name not in text for name in names):
                        raise RuntimeError("incomplete roster in first input")
                first = False
                result = {"stopReason": prompt(chat, text)}
            else:
                raise RuntimeError(f"unexpected method {method}")
            emit(id=message["id"], result=result)
    finally:
        if chat:
            chat.close()


if __name__ == "__main__":
    main()
