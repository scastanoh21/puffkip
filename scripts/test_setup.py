"""Exercise first-run setup on a PTY with fake managers and a private daemon."""
import fcntl
import hashlib
import shutil
import json
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import tempfile
import termios
import time

BINARY = (Path(__file__).resolve().parents[1] / "target/debug/puffkip").resolve()


def exercise(home):
    tools = home / "original tools"
    tools.mkdir()
    entry = home / ".local/bin/puffkip"
    # Use the verified managed layout, not a foreign executable at the stable path.
    target = home / ".local/opt/puffkip" / ("puffkip-0.18.0-" + hashlib.sha256(BINARY.read_bytes()).hexdigest())
    for directory in (home / ".local", entry.parent, target.parent.parent, target.parent):
        directory.mkdir(mode=0o700)
    shutil.copy2(BINARY, target)
    entry.symlink_to(target)
    env = dict(HOME=str(home), TERM="xterm-256color", PATH=str(tools), SHELL="/bin/bash",
               PUFFKIP_NO_PROCESS_SCAN="1", PUFFKIP_ADAPTER_MIB="32", NO_COLOR="1")
    for tool, body in {
        "systemctl": 'if [ "$1" = --user ] && [ "$2" = start ]; then echo started > "$HOME/started"; fi',
        "launchctl": 'case "$1" in bootstrap|kickstart) echo started > "$HOME/started" ;; esac\necho "state = running"',
        "pnpm": 'echo "pnpm $*" >> calls\ntsc -b',
        "tsc": 'echo "tsc $*" >> calls',
    }.items():
        path = tools / tool
        if tool in ("systemctl", "launchctl"):
            body = 'echo "$*" >> "$HOME/manager"\n' + body
        path.write_text("#!/bin/sh\n" + body + "\n")
        path.chmod(0o700)

    def cli(*args):
        return subprocess.check_output([entry, *args], env=env, cwd=home, timeout=30, text=True)

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    original = termios.tcgetattr(slave)
    proc = subprocess.Popen([entry, "init"], env=env, cwd=home, stdin=slave, stdout=slave, stderr=slave)
    daemon = None

    def until(marker, *, signal=None):
        # A debug build can spend seconds verifying its installed digest.
        # Drain the PTY while waiting and surface errors on early exit.
        data = bytearray()
        end = time.monotonic() + 30
        while not (signal.exists() if signal is not None else marker in data):
            if proc.poll() is not None or time.monotonic() >= end:
                if select.select([master], [], [], 0)[0]:
                    data.extend(os.read(master, 65536))
                trace = home / "manager"
                raise AssertionError((marker, proc.poll(), data[-1200:],
                                      trace.read_bytes() if trace.exists() else b"no manager call"))
            if select.select([master], [], [], 0.1)[0]:
                data.extend(os.read(master, 65536))
        return data

    try:
        until(b"shared skill")
        os.write(master, b" \r\r")
        until(b"Install and start this user service now?")
        assert not (home / "manager").exists()
        assert not (home / "started").exists()
        os.write(master, b"y\n")
        until(b"manager start", signal=home / "started")
        assert (home / "manager").is_file()
        daemon = subprocess.Popen([entry, "daemon"], env=env, cwd=home)
        until(b"Apply all selected changes?")
        assert not (home / ".claude.json").exists()
        os.write(master, b"y\n")
        assert proc.wait(timeout=6) == 0
        assert original == termios.tcgetattr(slave)
        status = json.loads(cli("status", "--json"))
        cfg = json.loads((home / ".claude.json").read_text())
        assert cfg["mcpServers"]["puffkip"]["args"] == ["mcp", "--host", status["host"]]
        assert not (home / ".claude/CLAUDE.md").exists()
        cli("shims", "enable", "standard", "--yes")
        env["PATH"] = str(home / ".local/share/puffkip/shims") + ":" + str(tools)
        subprocess.run(["pnpm", "build"], env=env, cwd=home, check=True, timeout=50)
        assert (home / "calls").read_text() == "pnpm build\ntsc -b\n"
        assert json.loads(cli("status", "--json"))["result"]["Status"]["total"] == 1
        print("First-run PTY, separate manager approval, local host discovery and one nested reservation passed")
    finally:
        for child in (proc, daemon):
            if child is not None and child.poll() is None:
                child.terminate()
                child.wait(timeout=5)
        os.close(slave)
        os.close(master)


with tempfile.TemporaryDirectory(dir="/tmp") as directory:
    exercise(Path(directory).resolve())
