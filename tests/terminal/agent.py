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


def private_text(text, message_id="response"):
    emit(
        method="session/update",
        params={
            "sessionId": "fixture",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": message_id,
                "content": {"type": "text", "text": text},
            },
        },
    )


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

    def expect_rejection(self, name, /, **arguments):
        response = self.call("tools/call", {"name": name, "arguments": arguments})
        if not response.get("isError"):
            raise RuntimeError(f"unexpected success for {name} {arguments}")

    def cancel_question(self):
        key = next(self.ids)
        self.send(
            id=key,
            method="tools/call",
            params={
                "name": "ask_question",
                "arguments": {
                    "async": False,
                    "questions": [{"question": "Will this wait be cancelled?"}],
                },
            },
        )
        # The operator steers the same native turn while its MCP call is open.
        followup = receive(sys.stdin)
        if followup["method"] != "session/prompt":
            raise RuntimeError("expected a follow-up")
        if "drop the connection" in followup["params"]["prompt"][0]["text"]:
            self.close()
            private_text("MCP relay closed")
        else:
            self.send(method="notifications/cancelled", params={"requestId": key})
            self.post("@operator", "cancelled only the tool")
        # Keep the turn alive until the UI verifies the tool left the inbox.
        if receive(sys.stdin)["method"] != "session/cancel":
            raise RuntimeError("expected a turn interrupt")
        emit(id=followup["id"], result={"stopReason": "cancelled"})

    def close(self):
        self.child.stdin.close()
        self.child.wait(timeout=5)


def ask_permission():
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
    return answer


def run_review(chat, introduction, text):
    roster = chat.tool("list_chats")
    if roster["you"] != "@worker" or roster["common"] or roster["spawn_templates"]:
        raise RuntimeError("incorrect worker identity or scope")
    if "Reviewer directions" not in introduction or "parent-only details" in (
        introduction + text
    ):
        raise RuntimeError("wrong initial context")
    if "--dangerously-skip-permissions" in sys.argv:
        raise RuntimeError("the chosen alias changed the configured permission")
    chat.expect_rejection("send_message", to="#common", message="not subscribed")
    chat.expect_rejection("spawn_agent", template="@reviewer", task="too deep")
    chat.tool("create_chat", name="#audit", participants=["@beta"])
    chat.post("#audit", "review ping")
    private_text("private preamble", "progress")
    chat.post("@operator", "ready for a follow-up")
    update = receive(sys.stdin)
    if (
        update["method"] != "session/prompt"
        or "extra context" not in update["params"]["prompt"][0]["text"]
    ):
        raise RuntimeError("the wrong message steered the worker")
    private_text("intermediate findings", "interim")
    emit(id=update["id"], result={"stopReason": "end_turn"})
    private_text("review ", "final")
    private_text("complete", "final")


def handle_report(chat, message):
    text = message["message"]
    if message["from"] == "@temp" and text == "brief response":
        # The operator can start composing a first DM before dismissal.
        ask_permission()
        chat.tool("dismiss_agent", agent="@temp")
        return
    if message["report_kind"] == "failure":
        if (
            "private" in str(message)
            or "No such file" in str(message)
            or "[Narwhal]" not in text
        ):
            raise RuntimeError("failure notice leaked diagnostics or was unlabelled")
        if message["from"] == "@absent":
            agents = chat.tool("list_chats")["agents"]
            if not any(
                a["name"] == "@absent" and a["status"] == "offline" for a in agents
            ):
                raise RuntimeError("missing offline worker")
            chat.tool("dismiss_agent", agent="@absent")
        chat.post("@operator", "failure reported for " + message["from"])
        return
    if message["from"] != "@worker" or text not in (
        "review complete",
        "second report",
    ):
        raise RuntimeError(f"unexpected report {message}")
    chat.post("@operator", "received " + text)


def prompt(chat, introduction, message):
    text = message["message"]
    if "report_for" in message:
        handle_report(chat, message)
    elif "start independent review" in text:
        roster = chat.tool("list_chats")
        if {t["name"] for t in roster["spawn_templates"]} != {"@reviewer", "@missing"}:
            raise RuntimeError("wrong template list")
        chat.expect_rejection("spawn_agent", template="@beta", task="unavailable")
        receipt = chat.tool(
            "spawn_agent",
            template="@reviewer",
            name="@worker",
            task="audit in a clean context",
        )
        if receipt["agent"] != "@worker":
            raise RuntimeError(receipt)
    elif text == "audit in a clean context":
        run_review(chat, introduction, text)
    elif text == "try to dismiss reviewer":
        roster = chat.tool("list_chats")
        worker = next(a for a in roster["agents"] if a["name"] == "@worker")
        chat.expect_rejection("dismiss_agent", agent="@worker")
        chat.post(
            "@operator",
            f"{roster['you']} denied dismissal of {worker['status']} reviewer",
        )
    elif text == "review ping":
        chat.post("@operator", "review group reached peer")
    elif "another review" in text:
        ask_permission()
        private_text("second report")
    elif "finish without a report" in text:
        private_text("private status before last tool")
        emit(
            method="session/update",
            params={
                "sessionId": "fixture",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "notify",
                    "title": "Send DM",
                },
            },
        )
        chat.post("@operator", "finished silently")
    elif "trigger a failed launch" in text:
        chat.tool("spawn_agent", template="@missing", name="@absent", task="unrunnable")
    elif "test dismissal during a draft" in text:
        chat.tool("spawn_agent", template="@reviewer", name="@temp", task="brief task")
    elif text == "brief task":
        private_text("brief response")
    elif "trigger a failed turn" in text:
        private_text("private text before a failure")
        return "private failure details"
    elif "release reviewer" in text:
        chat.tool("dismiss_agent", agent="@worker")
        chat.post("@operator", "reviewer released")
    elif "cancel a blocking call" in text:
        chat.cancel_question()
        return "cancelled"
    elif "request a decision now" in text:
        reply = chat.tool(
            "ask_question",
            **{
                "async": False,
                "questions": [
                    {"question": "Which compiler?", "options": ["GCC", "Clang"]},
                    {"question": "What build label?"},
                ],
            },
        )
        if reply["from"] != "@operator":
            raise RuntimeError(f"unexpected answer sender {reply}")
        if reply["status"] == "declined":
            chat.post("@operator", "decision declined")
        else:
            answers = [item["answer"] for item in reply["answers"]]
            chat.post("@operator", f"tool received {' and '.join(answers)}")
    elif "request a later decision" in text:
        receipt = chat.tool(
            "ask_question",
            **{
                "async": True,
                "questions": [
                    {"question": "Which target?", "options": ["Linux", "BSD"]}
                ],
            },
        )
        if receipt["status"] != "pending":
            raise RuntimeError(receipt)
        chat.post("@operator", f"continued after question #{receipt['question_id']}")
        if "stay busy" in text:
            followup = receive(sys.stdin)
            expected = f"Reply to question #{receipt['question_id']}"
            if (
                followup["method"] != "session/prompt"
                or expected not in followup["params"]["prompt"][0]["text"]
            ):
                raise RuntimeError("wrong follow-up for the active turn")
            emit(id=followup["id"], result={"stopReason": "end_turn"})
            chat.post("@operator", "steered while working")
    elif "Reply to question #" in text:
        if "Which target?" not in text or "BSD" not in text:
            raise RuntimeError(f"unexpected extra turn {text}")
        chat.post("@operator", "got the deferred reply")
    elif "begin handoff" in text:
        chat.tool("create_chat", name="#pair", participants=["@beta"])
        chat.post("#pair", "inspect this group")
    elif "inspect this group" in text:
        chat.post(message["from"], "review done")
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
        answer = ask_permission()
        chat.post("@operator", f"permission {answer['optionId']}")
    elif text == "check steering":
        chat.post("@operator", "ready for steering")
        for outcome in ("injected", "promptRequired"):
            request = receive(sys.stdin)
            if request["method"] != "_session/steering":
                raise RuntimeError("overlapping ACP prompts")
            emit(id=request["id"], result={"outcome": outcome})
            if outcome == "injected":
                chat.post("@operator", "steering accepted")
    elif text == "just missed the turn":
        chat.post("@operator", "started follow-up turn")
    elif "wait for cancellation" in text:
        private_text("Waiting for the interrupt")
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
                if "--steering" in sys.argv:
                    result["_meta"] = {"steering": {"supported": True}}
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
                introduction, _, incoming = text.rpartition("Incoming message:\n")
                if ("send_message" in introduction) != first:
                    raise RuntimeError(
                        "first user input must contain the roster and tool guidance exactly once"
                    )
                if first:
                    roster = chat.tool("list_chats")
                    names = [roster["human"], *(a["name"] for a in roster["agents"])]
                    if any(name not in introduction for name in names):
                        raise RuntimeError("incomplete roster in first input")
                first = False
                result = {
                    "stopReason": prompt(chat, introduction, json.loads(incoming))
                }
            else:
                raise RuntimeError(f"unexpected method {method}")
            emit(id=message["id"], result=result)
    finally:
        if chat:
            chat.close()


if __name__ == "__main__":
    main()
