#!/usr/bin/env python3
"""Drive a real TTY, SQLite session, MCP server, and scripted ACP clients offline."""

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def check(binary, root):
    socket = root / "tmux.sock"
    config = root / "config.toml"
    config.write_text("""human = "@operator"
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

    def launch(*flags):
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
        expect("2/2 online")

    def close():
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
        launch("--yolo")
        type_line("/open @alpha")
        type_line("begin handoff")
        expect("private handoff complete")
        type_line("report permissions")
        expect("running with unrestricted permissions")
        type_line("/open #common")
        expect("To #common", absent="inspect this group")
        tmux("send-keys", "Tab")
        expect("inspect this group")
        type_line("unwanted post")
        expect("You cannot post here")
        tmux("send-keys", "BTab", "BTab")
        expect("review done")
        close()

        launch("--resume")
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
        close()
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
    print("Terminal, routing, resume, decisions and interruption passed.")
