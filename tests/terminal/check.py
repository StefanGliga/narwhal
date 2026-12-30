#!/usr/bin/env python3
"""Drive a real TTY, SQLite session, MCP server, and scripted ACP clients offline."""

import argparse
import json
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def check(binary, root):
    socket = root / "tmux.sock"
    config = root / "config.toml"
    config.write_text("""human = "@operator"
yolo = false
expand_tool_results = false
[[agents]]
name = "@alpha"
backend = "agy"
model = "test"
[[agents]]
name = "@beta"
backend = "agy"
model = "test"
""")
    tools = root / "bin"
    tools.mkdir()
    (tools / "python3").symlink_to(sys.executable)
    shutil.copyfile(Path(__file__).with_name("agent.py"), tools / "agy")
    (tools / "agy").chmod(0o700)

    def tmux(*args):
        return subprocess.check_output(
            ["tmux", "-S", str(socket), "-f", "/dev/null", *args],
            text=True,
        )

    def expect(fragment, absent=None):
        deadline = time.monotonic() + 12
        while True:
            screen = tmux("capture-pane", "-p")
            if fragment in screen and (not absent or absent not in screen):
                return screen
            if time.monotonic() > deadline:
                raise RuntimeError(f"Expected {fragment!r} on screen\n{screen}")
            time.sleep(0.05)

    def type_line(text):
        tmux("send-keys", "-l", text)
        tmux("send-keys", "Enter")

    def click(screen, label):
        for y, line in enumerate(screen.splitlines(), 1):
            if label in line:
                x = line.index(label) + 1
                tmux("send-keys", "-l", f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m")
                return
        raise RuntimeError(f"No {label!r} to click on screen\n{screen}")

    def wheel(button, count):
        # send-keys can inject bytes even if the TUI never asked for mouse
        # reports. Require the same negotiation a real terminal would see.
        modes = tmux("display-message", "-p", "#{mouse_any_flag} #{mouse_sgr_flag}")
        if modes.strip() != "1 1":
            raise RuntimeError("The terminal is not sending SGR mouse events")
        tmux("send-keys", "-l", f"\x1b[<{button};25;6M" * count)

    def drag_thumb(screen, target_row):
        # Grab the middle of the visible thumb and drift left of the track.
        cells = [
            (line.rindex("█") + 1, y)
            for y, line in enumerate(screen.splitlines(), 1)
            if "█" in line
        ]
        if not cells:
            raise RuntimeError(f"No scrollbar thumb on screen\n{screen}")
        x, y = cells[len(cells) // 2]
        tmux("send-keys", "-l", f"\x1b[<0;{x};{y}M\x1b[<32;{x - 4};{target_row}M")
        tmux("send-keys", "-l", f"\x1b[<0;{x - 4};{target_row}m")

    def open_window(*flags):
        # Only the test client and its Python interpreter are on the agent PATH.
        tmux(
            "new-window",
            "-n",
            "test",
            "-c",
            str(root),
            "/usr/bin/env",
            f"PATH={tools}",
            str(binary),
            "--config",
            str(config),
            "--state-dir",
            str(root / "state"),
            *flags,
        )

    def close():
        # A sent DM can be visible before the native turn acknowledges it.
        expect("Ctrl+Q", absent="Working")
        tmux("send-keys", "C-q")
        expect("SHELL_READY")

    tmux(
        "new-session",
        "-d",
        "-x",
        "120",
        "-y",
        "34",
        "-c",
        str(root),
        "/bin/sh",
        "-c",
        "echo SHELL_READY; cat",
    )
    try:
        templates = config.read_text()
        open_window()
        expect("New session")
        tmux("send-keys", "1", "1")
        click(expect("@alpha-2"), "+ Codex")
        # Codex is absent from the test PATH. A failed lookup must leave the
        # model field editable, including when there are no matching presets.
        expect("Add agent")
        type_line("custom-model-id")
        expect("custom-model-id", absent="Add agent")
        tmux("send-keys", "Escape")
        expect("SHELL_READY")
        if list((root / "state").glob("*/session.sqlite3")):
            raise RuntimeError("cancelled setup created a session")

        open_window("--yolo")
        expect("New session", absent="@alpha-2")
        tmux("send-keys", "1", "2", "s")
        expect("2/2 online")
        tmux("send-keys", "-l", "/op")
        expect("Switch to a chat or DM")
        tmux("send-keys", "Tab", "@", "Down", "Tab")
        expect("/open @beta")
        tmux("send-keys", "Enter")
        expect("To @beta")
        tmux("send-keys", "-l", "/op")
        tmux("send-keys", "Tab", "@", "a", "Tab", "Enter")
        expect("To @alpha")
        type_line("begin handoff")
        expect("private handoff complete")
        type_line("report permissions")
        expect("running with unrestricted permissions")
        type_line("/open #common")
        expect("To #common", absent="inspect this group")
        tmux("resize-window", "-x", "50", "-y", "20")
        tmux("send-keys", "Tab", "Down")
        nav = expect("#pair", absent="To #common")
        if not re.search(r"#pair\s+1\b", nav):
            raise RuntimeError(f"Hidden conversation lost its unread message\n{nav}")
        tmux("send-keys", "Enter")
        expect("inspect this group")
        tmux("resize-window", "-x", "120", "-y", "34")
        # Wait for the wide layout before using positions from the screen.
        expect("2/2 online")
        type_line("unwanted post")
        expect("You cannot post here")
        tmux("send-keys", "BTab", "Up", "Up", "Tab")
        expect("review done")
        type_line("/open @alpha")
        type_line("emit sample results")
        expect("sample ready")
        type_line("/inspect @alpha")
        compact = expect("sample.rs", absent="report item")
        click(compact, "▸ Output")
        click(expect("report item 0", absent="report item 79"), "▾ Output")
        click(expect("sample.rs", absent="report item"), "▸ Edit")
        expect("+after edit")
        type_line("/open #common")
        type_line("/inspect @alpha")
        expect("+after edit", absent="report item")
        close()

        original = next((root / "state").iterdir()).name
        open_window()
        expect("New session")
        tmux("send-keys", "1", "d", "d")
        expect("@alpha-3")
        tmux("send-keys", "Delete")
        click(expect("@alpha-2", absent="@alpha-3"), "+ Antigravity")
        expect("Enter Select")
        tmux("send-keys", "Left", "Enter")
        expect("Add agent")
        type_line("ALPHA")
        expect("already in use")
        tmux("send-keys", "C-u")
        type_line("Scout")
        click(expect("S Start", absent="Enter Save"), "S Start")
        expect("3/3 online")
        type_line("separate conversation")
        for name in ("@alpha", "@alpha-2", "@scout"):
            type_line(f"/open {name}")
            expect(f"acknowledged as {name}")
        close()

        if config.read_text() != templates:
            raise RuntimeError("session choices modified the template file")
        (other,) = (d for d in (root / "state").iterdir() if d.name != original)
        with sqlite3.connect(other / "session.sqlite3") as db:
            profiles = {
                name: json.loads(profile)
                for name, profile in db.execute("SELECT name, profile FROM agents")
            }
        if set(profiles) != {"@alpha", "@alpha-2", "@scout"}:
            raise RuntimeError(f"unexpected saved roster {profiles}")
        custom = profiles["@scout"]
        if (custom["backend"], custom["model"], custom["effort"]) != (
            "agy",
            "test",
            "high",
        ):
            raise RuntimeError(f"wrong model selection {custom}")

        open_window("-c")
        expect("3/3 online")
        expect("separate conversation")
        tmux("send-keys", "-l", "/model")
        tmux("send-keys", "Tab", "@", "s", "Tab", "t", "Tab")
        expect("/model @scout test")
        close()

        config.write_text(
            templates.replace(
                "expand_tool_results = false", "expand_tool_results = true"
            )
        )
        open_window("--resume", original)
        expect("2/2 online")
        open_window("--resume")
        expect("begin handoff")
        expect("separate conversation")
        tmux("send-keys", "-l", "handoff")
        expect("begin handoff", absent="separate conversation")
        tmux("send-keys", "Enter")
        expect("another Narwhal instance")
        tmux("last-window")
        tmux("send-keys", "C-q")
        expect("Resume session")
        tmux("send-keys", "Enter")
        expect("2/2 online")
        type_line("/inspect @alpha")
        expect("report item 79")
        tmux("send-keys", "F4")
        expect("sample.rs", absent="report item")
        type_line("/open @alpha")
        expect("private handoff complete")
        type_line("report permissions")
        expect("running with native permissions")
        for key, result in [("C-n", "no"), ("C-y", "yes")]:
            type_line("ask permission")
            expect("Review")
            tmux("send-keys", "F2")
            expect("Create a sample file")
            tmux("send-keys", key)
            expect(f"permission {result}")
        type_line("wait for cancellation")
        type_line("/inspect @alpha")
        expect("Waiting for the interrupt")
        tmux("send-keys", "C-c")
        expect("Idle", absent="Working")
        type_line("/open @alpha")
        type_line("record then disconnect")
        expect("Offline")
        type_line("while offline")
        type_line("/restart @alpha")
        expect("queue drained")
        effects = root / "effects"
        if len(effects.read_text().splitlines()) != 1:
            raise RuntimeError("uncertain delivery replayed on restart")
        tmux("send-keys", "F3")
        status = expect("/retry @alpha")
        retry = re.search(r"/retry @alpha (\d+)", status)
        if not retry:
            raise RuntimeError(f"No actionable retry ID\n{status}")
        tmux("send-keys", "Escape")
        type_line(retry[0])
        expect("retried explicitly")
        if len(effects.read_text().splitlines()) != 2:
            raise RuntimeError("explicit retry did not run exactly once")
        type_line("/fresh @alpha")
        expect("Ctrl+Y start fresh")
        tmux("send-keys", "C-y")
        type_line("context check")
        expect("new context ready")
        expect("retried explicitly")
        tmux("resize-window", "-x", "50", "-y", "16")
        type_line("/open #common")
        expect("To #common")
        tmux("send-keys", "Tab")
        expect("@beta", absent="To #common")
        tmux("send-keys", "Tab")
        expect("To #common")
        type_line("first-marker " + "wrapped text " * 70 + "last-marker")
        expect("last-marker", absent="first-marker")
        tmux("send-keys", "-l", "unsent draft")
        wheel(64, 12)
        expect("first-marker", absent="last-marker")
        wheel(65, 12)
        tail = expect("last-marker", absent="first-marker")
        drag_thumb(tail, 1)
        head = expect("first-marker", absent="last-marker")
        drag_thumb(head, 16)
        expect("last-marker", absent="first-marker")
        expect("Ctrl+Q to Quit")
        expect("Ctrl+C to interrupt")
        expect("unsent draft")
        close()
        open_window("--resume", original[:20])
        expect("last-marker")
        close()

        open_window()
        expect("New session")
        tmux("send-keys", "1", "2", "s")
        expect("2/2 online")
        type_line("/open @alpha")
        type_line("request a later decision")
        expect("continued after question #")
        tmux("send-keys", "-l", "draft kept in chat")
        expect("draft kept in chat", absent="Enter Send")
        close()

        open_window("--continue")
        expect("2/2 online")
        expect("F5 Questions")
        type_line("/open @beta")
        type_line("ask permission")
        expect("Review")
        type_line("/open @alpha")
        type_line("request a decision now")
        expect("Enter Next")
        tmux("send-keys", "Down", "Enter")
        expect("Enter Send", absent="Enter Next")
        tmux("send-keys", "-l", "canary")
        tmux("send-keys", "Escape")
        expect("Tool permission", absent="Enter Send")
        tmux("send-keys", "F2")
        expect("Create a sample file")
        tmux("send-keys", "C-n", "F5")
        inbox = expect("Enter open")
        click(inbox, "Which compiler?")
        expect("canary")
        tmux("send-keys", "Enter")
        expect("tool received Clang and canary")
        type_line("/open @beta")
        expect("permission no", absent="canary")
        type_line("/open #common")
        tmux("send-keys", "-l", "preserve this draft")
        click(expect("preserve this draft"), "F5 Questions")
        expect("Enter open")
        tmux("send-keys", "Enter")
        click(expect("Enter Send"), "BSD")
        tmux("send-keys", "Enter")
        expect("preserve this draft", absent="F5 Questions")
        tmux("send-keys", "C-n")
        expect("got the deferred reply")
        type_line("request a decision now")
        expect("Enter Next")
        tmux("send-keys", "C-n")
        expect("decision declined", absent="F5 Questions")
        type_line("request a later decision and stay busy")
        expect("F5 Questions")
        tmux("send-keys", "F5", "Enter")
        expect("Enter Send")
        tmux("send-keys", "Enter")
        expect("steered while working", absent="F5 Questions")
        type_line("cancel a blocking call")
        expect("Enter Send")
        tmux("send-keys", "Escape")
        expect("F5 Questions", absent="Enter Send")
        type_line("cancel the tool")
        expect("cancelled only the tool", absent="F5 Questions")
        tmux("send-keys", "C-c")
        expect("Idle", absent="Working")
        type_line("/open @beta")
        type_line("request a decision now")
        expect("Enter Next")
        tmux("send-keys", "Escape")
        expect("F5 Questions", absent="Enter Next")
        type_line("/open @alpha")
        type_line("cancel a blocking call")
        expect("Enter Send")
        tmux("send-keys", "Escape")
        expect("F5 Questions (2)", absent="Enter Send")
        type_line("drop the connection")
        type_line("/inspect @alpha")
        expect("MCP relay closed", absent="F5 Questions (2)")
        tmux("send-keys", "C-c")
        expect("F5 Questions (1)", absent="Working")
        tmux("send-keys", "F5", "Enter")
        expect("Enter Next")
        tmux("send-keys", "C-n")
        type_line("/open @beta")
        expect("decision declined", absent="F5 Questions")
        close()

        config.write_text("""human = "@operator"
max_spawn_depth = 1
[permissions]
"@worker" = "unrestricted"
"@reviewer" = "native"
[acp.boundary]
command = "agy"
args = ["acp", "--steering"]
[acp.reviewer]
command = "agy"
args = ["acp"]
steering = true
models = ["test"]
[[agents]]
name = "@alpha"
backend = "agy"
model = "test"
spawnable = false
[[agents]]
name = "@beta"
backend = "agy"
model = "test"
spawnable = false
[[agents]]
name = "@reviewer"
backend = "reviewer"
spawnable = true
model = "test"
effort = "high"
instructions = "Reviewer directions"
[[agents]]
name = "@missing"
backend = "codex"
spawnable = true
model = "unavailable"
""")
        existing = set((root / "state").iterdir())
        open_window()
        expect("New session")
        tmux("send-keys", "1", "2", "s")
        expect("2/2 online")
        type_line("/open @alpha")
        type_line("parent-only details, start independent review")
        expect("3/3 online")
        type_line("/open @worker")
        expect("ready for a follow-up")
        type_line("/open @alpha")
        type_line("try to dismiss reviewer")
        expect("@alpha denied dismissal of working reviewer")
        type_line("/open @beta")
        expect("review group reached peer")
        type_line("/open #common")
        type_line("broadcast after spawn")
        type_line("/open @worker")
        type_line("extra context")
        type_line("/open @alpha")
        expect("received review complete")
        type_line("/open @beta")
        type_line("try to dismiss reviewer")
        expect("@beta denied dismissal of idle reviewer")
        close()

        open_window("-c")
        expect("3/3 online")
        type_line("/open @worker")
        type_line("another review")
        type_line("/inspect @worker")
        expect("Tool permission")
        tmux("send-keys", "F2")
        expect("Create a sample file")
        tmux("send-keys", "C-n")
        expect("second report")
        type_line("/open @alpha")
        expect("received second report")
        type_line("trigger a failed launch")
        expect("failure reported for @absent")
        type_line("/open @worker")
        type_line("finish without a report")
        expect("finished silently")
        type_line("trigger a failed turn")
        type_line("/open @alpha")
        expect("failure reported for @worker")
        type_line("release reviewer")
        expect("reviewer released")
        expect("2/2 online")
        type_line("/inspect @worker")
        expect("private failure details")
        tmux("send-keys", "PPage", "PPage")
        expect("private preamble")
        type_line("/open @alpha")
        type_line("test dismissal during a draft")
        expect("Tool permission")
        type_line("/open @temp")
        tmux("send-keys", "-l", "keep this private")
        expect("keep this private")
        tmux("send-keys", "F2")
        expect("Create a sample file")
        tmux("send-keys", "C-n")
        expect("brief response", absent="keep this private")
        tmux("send-keys", "-l", "/att")
        tmux("send-keys", "Tab", "@", "t", "Tab")
        expect("/attach @temp")
        tmux("send-keys", "Enter")
        expect("3/3 online")
        type_line("/open @temp")
        expect("keep this private")
        tmux("send-keys", "C-n")
        tmux("send-keys", "-l", "/add @late bou")
        tmux("send-keys", "Tab")
        expect("/add @late boundary")
        type_line("default")
        expect("4/4 online")
        type_line("/open @late")
        type_line("check steering")
        expect("ready for steering")
        type_line("join this turn")
        expect("steering accepted")
        type_line("just missed the turn")
        expect("started follow-up turn")
        close()

        (created,) = set((root / "state").iterdir()) - existing
        with sqlite3.connect(created / "session.sqlite3") as db:
            exchange = db.execute(
                "SELECT sender, body FROM messages WHERE chat='@alpha+@worker' AND NOT failure ORDER BY id"
            ).fetchall()
            failures = db.execute(
                "SELECT sender FROM messages WHERE failure ORDER BY id"
            ).fetchall()
        if failures != [("@absent",), ("@worker",)]:
            raise RuntimeError(f"unexpected failure notices {failures}")
        if exchange != [
            ("@alpha", "audit in a clean context"),
            ("@worker", "review complete"),
            ("@worker", "second report"),
        ]:
            raise RuntimeError(f"unexpected worker exchange {exchange}")
    finally:
        tmux("kill-server")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "binary", type=Path, nargs="?", default=Path("target/debug/narwhal")
    )
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        check(args.binary.resolve(strict=True), Path(tmp))
    print(
        "Session setup, resume, activity, scrolling, routing, recovery, questions and workers passed."
    )
