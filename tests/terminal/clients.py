#!/usr/bin/env python3
"""Exercise the installed Claude and OpenCode ACP clients with local model replies."""

import argparse
import json
import os
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class Provider(BaseHTTPRequestHandler):
    """Ask each client to invoke its real Narwhal MCP tool once per user turn."""

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "count_tokens" in self.path:
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"input_tokens":1}')
            return
        messages = [m for m in request.get("messages", []) if m["role"] != "system"]
        if not messages:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        latest = messages[-1]
        call = (
            request.get("tools")
            and latest["role"] == "user"
            and "tool_result" not in str(latest["content"])
        )
        if "messages" in self.path:
            self.anthropic(request["model"], call)
        else:
            self.openai(call)

    def event(self, data):
        if "type" in data:
            self.wfile.write(f"event: {data['type']}\n".encode())
        self.wfile.write(f"data: {json.dumps(data)}\n\n".encode())

    def anthropic(self, model, call):
        self.event(
            {
                "type": "message_start",
                "message": {
                    "id": "msg_" + uuid.uuid4().hex,
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": None,
                    "stop_sequence": None,
                    "usage": {"input_tokens": 1, "output_tokens": 1},
                },
            }
        )
        if call:
            block = {
                "type": "tool_use",
                "id": "toolu_" + uuid.uuid4().hex,
                "name": "mcp__narwhal__send_message",
                "input": {},
            }
            delta = {
                "type": "input_json_delta",
                "partial_json": json.dumps({"to": "@human", "message": "Claude reply"}),
            }
        else:
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": "Done"}
        self.event({"type": "content_block_start", "index": 0, "content_block": block})
        self.event({"type": "content_block_delta", "index": 0, "delta": delta})
        self.event({"type": "content_block_stop", "index": 0})
        self.event(
            {
                "type": "message_delta",
                "delta": {
                    "stop_reason": "tool_use" if call else "end_turn",
                    "stop_sequence": None,
                },
                "usage": {"output_tokens": 5},
            }
        )
        self.event({"type": "message_stop"})

    def openai(self, call):
        reply_id = "chatcmpl-" + uuid.uuid4().hex

        def chunk(delta, stop=None):
            self.event(
                {
                    "id": reply_id,
                    "object": "chat.completion.chunk",
                    "created": int(time.time()),
                    "model": "test",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": stop}],
                }
            )

        chunk({"role": "assistant"})
        if call:
            # OpenCode exposes MCP servers to its model through Code Mode.
            code = 'return await tools.narwhal.send_message({to:"@human",message:"OpenCode reply"})'
            function = {"name": "execute", "arguments": json.dumps({"code": code})}
            chunk(
                {
                    "tool_calls": [
                        {
                            "index": 0,
                            "type": "function",
                            "id": "call_" + uuid.uuid4().hex,
                            "function": function,
                        }
                    ]
                }
            )
        else:
            chunk({"content": "Done"})
        chunk({}, "tool_calls" if call else "stop")
        self.wfile.write(b"data: [DONE]\n\n")


def check(binary, root, url):
    home = root / "home"
    home.mkdir()
    work = root / "work"
    work.mkdir()
    config = root / "config.toml"
    config.write_text("""human="@human"
[[agents]]
name="@cl"
backend="claude"
model="sonnet"
effort="low"
[[agents]]
name="@oc"
backend="opencode"
model="fixture/test"
effort="high"
""")
    (work / "opencode.json").write_text(
        json.dumps(
            {
                "enabled_providers": ["fixture"],
                "model": "fixture/test",
                "small_model": "fixture/test",
                "provider": {
                    "fixture": {
                        "npm": "@ai-sdk/openai-compatible",
                        "name": "Fixture",
                        "options": {"baseURL": url + "/v1", "apiKey": "local-test"},
                        "models": {"test": {"name": "Test"}},
                    }
                },
            }
        )
    )

    def tmux(*args):
        return subprocess.check_output(
            ["tmux", "-S", str(root / "sock"), "-f", "/dev/null", *args], text=True
        )

    def wait(ready):
        deadline = time.monotonic() + 40
        while True:
            screen = tmux("capture-pane", "-p")
            if ready(screen):
                return
            if time.monotonic() > deadline or any(
                word in screen for word in ("Offline", "uncertain", "Tool permission")
            ):
                raise RuntimeError(screen)
            time.sleep(0.1)

    tmux(
        "new-session",
        "-d",
        "-x",
        "120",
        "-y",
        "34",
        "-c",
        str(work),
        "/bin/sh",
        "-c",
        "echo WAITING; cat",
    )
    try:
        for attempt in (1, 2):
            # Supply no credentials, inherited config directories or native session variables.
            tmux(
                "new-window",
                "-c",
                str(work),
                "/usr/bin/env",
                "-i",
                "PATH=" + os.environ["PATH"],
                "TERM=xterm-256color",
                "HOME=" + str(home),
                "ANTHROPIC_BASE_URL=" + url,
                "ANTHROPIC_API_KEY=local-test",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1",
                "OPENCODE_DISABLE_AUTOUPDATE=1",
                str(binary),
                "--state-dir",
                str(root / "state"),
                "--config",
                str(config),
                *(["-c"] if attempt == 2 else []),
            )
            if attempt == 1:
                wait(lambda screen: "New session" in screen)
                tmux("send-keys", "1", "2", "s")
            wait(lambda screen: "2/2 online" in screen)
            tmux("send-keys", "-l", f"Local test {attempt}")
            tmux("send-keys", "Enter")
            (database,) = (root / "state").glob("*/session.sqlite3")
            with sqlite3.connect(database, isolation_level=None) as db:
                wait(
                    lambda _, target=2 * attempt: (
                        db.execute(
                            "SELECT count(*) FROM deliveries WHERE state='done'"
                        ).fetchone()[0]
                        == target
                    )
                )
                replies = db.execute(
                    "SELECT sender, chat, body FROM messages WHERE sender != '@human' ORDER BY sender"
                ).fetchall()
                expected = [("@cl", "@cl+@human", "Claude reply")] * attempt + [
                    ("@oc", "@human+@oc", "OpenCode reply")
                ] * attempt
                if replies != expected:
                    raise RuntimeError(f"Unexpected DM routing {replies}")
                ids = db.execute(
                    "SELECT name,native_id FROM agents ORDER BY name"
                ).fetchall()
                if attempt == 1:
                    initial = ids
                elif ids != initial:
                    raise RuntimeError("Native sessions changed on resume")
            tmux("send-keys", "C-q")
            wait(lambda screen: "WAITING" in screen)
    finally:
        tmux("kill-server")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "binary", type=Path, nargs="?", default=Path("target/debug/narwhal")
    )
    with (
        tempfile.TemporaryDirectory() as root,
        ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server,
    ):
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(
                parser.parse_args().binary.resolve(strict=True),
                Path(root),
                f"http://127.0.0.1:{server.server_port}",
            )
        finally:
            server.shutdown()
    print("Claude Code and OpenCode sent private replies before and after resume.")
