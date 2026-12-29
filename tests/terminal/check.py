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
        open_window("--yolo")
        expect("2/2 online")
        type_line("/open @alpha")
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
        if "+after edit" in compact:
            raise RuntimeError(f"Diff expanded by default\n{compact}")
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
        expect("2/2 online")
        type_line("separate conversation")
        expect("separate conversation")
        close()

        open_window("-c")
        expect("2/2 online")
        expect("separate conversation")
        close()

        config.write_text("expand_tool_results = true\n" + config.read_text())
        open_window("--resume")
        expect("begin handoff")
        expect("separate conversation")
        tmux("send-keys", "-l", "handoff")
        expect("begin handoff", absent="separate conversation")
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
    print("Terminal navigation, scrolling, routing, recovery and decisions passed.")
