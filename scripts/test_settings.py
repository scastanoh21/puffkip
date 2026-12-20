"""Check the dashboard Settings editor through a real pseudo-terminal.

Everything runs in short /tmp homes with an isolated daemon when live reads
are needed. No user service, network access, agent process scan or existing
host state is used.
"""
from contextlib import contextmanager
import codecs
import unicodedata
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import tempfile
import termios
import time

BINARY = Path(__file__).resolve().parents[1] / "target/debug/puffkip"
ALT_LEAVE = b"\x1b[?1049l"
CSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
OSC = re.compile(r"\x1b\][^\x07]*(?:\x07|\x1b\\)")
ESC = re.compile(r"\x1b[@-_]")


def plain(data):
    """Strip terminal control sequences so screen text can be checked."""
    text = data.decode("utf-8", "replace") if isinstance(data, bytes) else data
    text = OSC.sub("", text)
    text = CSI.sub("", text)
    text = ESC.sub("", text)
    return "".join(ch if ch >= " " or ch == "\n" else " " for ch in text)


def env_for(home):
    return {
        "HOME": str(home),
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "PUFFKIP_NO_PROCESS_SCAN": "1",
        "PATH": "/usr/bin:/bin",
    }


def run_cli(env, home, *args, timeout=5):
    return subprocess.run(
        [str(BINARY), *args],
        cwd=home,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
    )


def cli_ok(env, home, *args):
    result = run_cli(env, home, *args)
    assert result.returncode == 0, (args, result.returncode, result.stdout, result.stderr)
    return result.stdout


def cli_json(env, home, *args):
    return json.loads(cli_ok(env, home, *args))


def disk_policy(env, home):
    return cli_json(env, home, "policy", "show", "--json")


def live_policy(env, home):
    document = cli_json(env, home, "policy", "show", "--live", "--json")
    assert isinstance(document, dict), document
    values = document.get("values")
    assert isinstance(values, dict), document
    policy = values.get("policy")
    assert isinstance(policy, dict), document
    max_active = policy.get("max_active")
    adaptive = policy.get("adaptive")
    assert type(max_active) is int, policy
    assert type(adaptive) is bool, policy
    return adaptive, max_active


def wait_live_policy(env, home, adaptive, max_active, app=None, timeout=6):
    end = time.monotonic() + timeout
    last = None
    collected = bytearray()
    while time.monotonic() < end:
        try:
            last = live_policy(env, home)
        except (AssertionError, OSError, subprocess.SubprocessError, ValueError):
            last = None
        else:
            if last == (adaptive, max_active):
                return bytes(collected)
        if app is not None:
            if app.proc.poll() is not None:
                raise RuntimeError(f"top exited while waiting for live policy: {plain(bytes(collected))[-300:]!r}")
            collected.extend(app.read_for(0.1))
        else:
            time.sleep(0.1)
    raise AssertionError(
        f"live policy did not become adaptive={adaptive} max_active={max_active}; last={last!r}"
    )


def stop_process(proc, grace=3):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            proc.kill()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass


@contextmanager
def isolated_daemon(home, env, binary=None, flags=()):
    if binary is None:
        binary = BINARY
    proc = subprocess.Popen(
        [str(binary), "daemon", *flags],
        cwd=home,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        end = time.monotonic() + 8
        while True:
            if proc.poll() is not None:
                raise AssertionError(f"isolated daemon exited with {proc.returncode}")
            try:
                status = cli_json(env, home, "status", "--json")
            except (AssertionError, OSError, subprocess.SubprocessError, ValueError):
                status = None
            if isinstance(status, dict) and status.get("host"):
                break
            if time.monotonic() >= end:
                raise AssertionError("isolated daemon failed to start")
            time.sleep(0.1)
        yield proc
    finally:
        stop_process(proc, grace=4)


class Screen:
    """Reconstruct the fixed grid written by Ratatui, including split CSI/UTF-8."""
    def __init__(self, width, height):
        self.width, self.height = width, height
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.pending = ""
        self.x = self.y = 0
        self.clear()

    def clear(self):
        self.rows = [[" "] * self.width for _ in range(self.height)]

    def text(self):
        return "\n".join("".join(row) for row in self.rows)

    def feed(self, raw):
        text = self.pending + self.decoder.decode(raw)
        self.pending = ""
        i = 0
        while i < len(text):
            c = text[i]
            if c == "\x1b":
                m = CSI.match(text, i)
                if not m:
                    if text[i:] == c or text.startswith("\x1b[", i):
                        self.pending = text[i:]
                        break
                    i += 2
                    continue
                i = m.end()
                command, params = m[0][-1], m[0][2:-1]
                if command in "Hf":
                    y, x, *_ = (params + ";").split(";")
                    self.y, self.x = int(y or 1)-1, int(x or 1)-1
                elif command == "J" and params == "2":
                    self.clear()
                elif command in "ABCD":
                    n = int(params or 1)
                    self.x += n * ((command == "C") - (command == "D"))
                    self.y += n * ((command == "B") - (command == "A"))
                elif command == "G":
                    self.x = int(params or 1)-1
                elif command == "K" and 0 <= self.y < self.height:
                    for col in range(max(self.x, 0), self.width):
                        self.rows[self.y][col] = " "
                continue
            i += 1
            if c == "\r":
                self.x = 0
            elif c == "\n":
                self.y += 1
            elif c >= " " and not unicodedata.combining(c):
                width = 2 if unicodedata.east_asian_width(c) in ("W", "F") else 1
                if 0 <= self.y < self.height and 0 <= self.x < self.width:
                    row = self.rows[self.y]
                    row[self.x] = c
                    if width == 2 and self.x+1 < self.width:
                        row[self.x+1] = ""
                self.x += width


def test_repaint():
    screen = Screen(80, 24)
    screen.feed(b"\x1b[2;4H.....i..\x1b[2;")
    screen.feed(b"4HAdapt\x1b[2;10Hve")
    # Keep the existing i between the two cursor-addressed writes.
    assert "Adaptive" in screen.text() and ".....i.." not in screen.text()
    screen.feed(b"\x1b[2J")
    assert "Adaptive" not in screen.text()


class PtyApp:
    def __init__(self, proc, master, slave, initial):
        self.proc = proc
        self.master = master
        self.slave = slave
        self.initial = initial
        height, width, _, _ = struct.unpack("HHHH", fcntl.ioctl(slave, termios.TIOCGWINSZ, bytes(8)))
        self.screen = Screen(width, height)

    def send(self, data):
        if self.proc.poll() is not None:
            raise RuntimeError(f"top exited before input {data!r}")
        os.write(self.master, data)

    def until(self, check, label, timeout=8):
        data = bytearray()
        end = time.monotonic() + timeout
        while True:
            if check(bytes(data)):
                return bytes(data)
            remaining = end - time.monotonic()
            if remaining <= 0:
                raise AssertionError(f"timed out waiting for {label!r}; screen={self.screen.text()!r}")
            if select.select([self.master], [], [], min(0.1, remaining))[0]:
                try:
                    chunk = os.read(self.master, 65536)
                except OSError:
                    chunk = b""
                if chunk:
                    self.screen.feed(chunk)
                    data.extend(chunk)
                    continue
                if self.proc.poll() is not None:
                    raise RuntimeError(f"top exited before {label!r}: {plain(bytes(data))[-400:]!r}")
            elif self.proc.poll() is not None:
                raise RuntimeError(f"top exited before {label!r}: {plain(bytes(data))[-400:]!r}")

    def until_raw(self, marker, timeout=8):
        return self.until(lambda data: marker in data, repr(marker), timeout=timeout)

    def until_text(self, marker, timeout=8):
        return self.until_screen(lambda text: marker.casefold() in text.casefold(), marker, timeout)

    def until_screen(self, predicate, label, timeout=8):
        self.until(lambda data: bool(data) and predicate(self.screen.text()), label, timeout)
        return self.screen.text().encode()

    def adaptive(self):
        self.until_screen(lambda text: "Unsaved changes" in text and any(
            re.search(r"\bMode\b[^:]*\bAdaptive\b", line) for line in text.splitlines()
        ), "Mode row set to Adaptive with unsaved edits")

    def read_for(self, seconds):
        data = bytearray()
        end = time.monotonic() + seconds
        while True:
            remaining = end - time.monotonic()
            if remaining <= 0:
                break
            if select.select([self.master], [], [], min(remaining, 0.05))[0]:
                try:
                    chunk = os.read(self.master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                self.screen.feed(chunk)
                data.extend(chunk)
            elif self.proc.poll() is not None:
                break
        return bytes(data)

    def finish(self):
        self.until_raw(ALT_LEAVE, timeout=6)
        assert self.proc.wait(timeout=4) == 0
        assert termios.tcgetattr(self.slave) == self.initial, "terminal attributes not restored"
        assert self.proc.poll() == 0


@contextmanager
def terminal(home, env, args, width=120, height=36):
    master, slave = pty.openpty()
    proc = None
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        initial = termios.tcgetattr(slave)
        proc = subprocess.Popen(
            [str(BINARY), *args],
            cwd=home,
            env=env,
            stdin=slave,
            stdout=slave,
            stderr=slave,
        )
        yield PtyApp(proc, master, slave, initial)
    finally:
        if proc is not None:
            stop_process(proc, grace=3)
        os.close(slave)
        os.close(master)


def settings_row(app, row, *extra):
    def ready(text):
        lines = text.strip().splitlines()
        return ("Settings" in lines[0] and "Puffkip" in lines[0] and
                f"▸ {row}" in text and "S Review" in lines[-1] and
                all(value.casefold() in text.casefold() for value in extra))
    return app.until_screen(ready, f"Settings with {row} selected")


def open_settings(app, extra=()):
    app.until_text("quit")
    app.send(b"s")
    return settings_row(app, "Mode", *extra)


def dashboard(app, timeout=8):
    return app.until_screen(lambda t: "control room" in t.splitlines()[0] and
                            "q quit" in t.splitlines()[-1], "dashboard header and quit", timeout)


def close_to_dashboard(app):
    app.send(b"\x1b")
    frame = dashboard(app)
    assert app.proc.poll() is None, "Esc quit the dashboard instead of closing Settings"
    return frame


def test_demo():
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-set-demo-") as tmp:
        home = Path(tmp)
        env = env_for(home)
        with terminal(home, env, ["top", "--demo"]) as app:
            frame = open_settings(app)
            text = plain(frame).casefold()
            assert "serial" in text, text[-500:]
            # Editing must never write in the synthetic demo session.
            app.send(b"\x1b[C")
            app.read_for(0.3)
            app.send(b"S")
            app.read_for(0.6)
            if "confirm simulated save" in app.screen.text().casefold():
                app.send(b"\r")
                app.read_for(0.6)
            assert not (home / ".puffkip" / "policy.json").exists()
            assert not list(home.iterdir()), list(home.iterdir())
            app.send(b"\x1b")
            closed = False
            try:
                dashboard(app, timeout=2)
                closed = True
            except AssertionError:
                pass
            if not closed:
                app.send(b"\x1b")
                dashboard(app, timeout=2)
            assert app.proc.poll() is None
            app.send(b"q")
            app.finish()
            assert not list(home.iterdir()), list(home.iterdir())
    print("Settings demo opens read-only and leaves no files: OK")


def test_live_apply():
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-set-live-") as tmp:
        home = Path(tmp)
        env = env_for(home)
        with isolated_daemon(home, env):
            assert live_policy(env, home) == (False, 1)
            cli_ok(env, home, "policy", "set", "--fair", "--max-passes", "1",
                   "--aging-seconds", "42", "--yes")
            with terminal(home, env, ["top"], width=80, height=24) as app:
                open_settings(app, extra=("serial",))
                app.send(b"\x1b[C")
                app.adaptive()
                app.send(b"S")
                app.until_text("Confirm save")
                app.send(b"\r")
                output = wait_live_policy(env, home, True, 2, app=app)
                assert b"\x1b[?1049l" not in output
                assert app.proc.poll() is None
                # Still in Settings: one Esc returns to the dashboard, then q exits.
                close_to_dashboard(app)
                app.send(b"q")
                app.finish()
            assert live_policy(env, home) == (True, 2)
            disk = disk_policy(env, home)
            assert disk["adaptive"] is True and disk["max_active"] == 2, disk
            assert disk["fairness"] == {"max_passes": 1, "aging_seconds": 42}
            live = cli_json(env, home, "policy", "show", "--live", "--json")
            assert live["values"]["policy"]["fairness"] == disk["fairness"]
    print("Live Settings apply, confirm, live policy and terminal restoration: OK")


def test_esc_discards():
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-set-esc-") as tmp:
        home = Path(tmp)
        env = env_for(home)
        with isolated_daemon(home, env):
            assert live_policy(env, home) == (False, 1)
            with terminal(home, env, ["top"], width=80, height=24) as app:
                open_settings(app, extra=("serial",))
                app.send(b"\x1b[C")
                app.adaptive()
                close_to_dashboard(app)
                app.send(b"q")
                app.finish()
            assert live_policy(env, home) == (False, 1)
            disk = disk_policy(env, home)
            assert disk["adaptive"] is False and disk["max_active"] == 1, disk
            assert not (home / ".puffkip" / "policy.json").exists()
    print("Esc discards the edit and restores the terminal: OK")


def test_stale_save():
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-set-stale-") as tmp:
        home = Path(tmp)
        env = env_for(home)
        with isolated_daemon(home, env):
            assert live_policy(env, home) == (False, 1)
            with terminal(home, env, ["top"], width=80, height=24) as app:
                open_settings(app, extra=("serial",))
                app.send(b"\x1b[C")
                app.adaptive()
                # Another writer changes the saved policy while the editor is dirty.
                cli_ok(env, home, "policy", "set", "--adaptive", "--max-active", "3", "--yes")
                disk = disk_policy(env, home)
                assert disk["adaptive"] is True and disk["max_active"] == 3, disk
                app.send(b"S")
                app.until_text("Confirm save")
                app.send(b"\r")
                response = app.until_text("Settings changed")
                disk = disk_policy(env, home)
                assert disk["adaptive"] is True and disk["max_active"] == 3, (
                    "stale Save overrode the concurrent policy",
                    disk,
                    plain(response)[-300:],
                )
                assert "changed" in plain(response).casefold(), plain(response)[-500:]
                app.send(b"r")
                app.until_text("Reloaded current settings")
                close_to_dashboard(app)
                app.send(b"q")
                app.finish()
            assert live_policy(env, home) == (True, 3)
            disk = disk_policy(env, home)
            assert disk["adaptive"] is True and disk["max_active"] == 3, disk
    print("Concurrent stale Save does not override saved policy: OK")


def test_operations_preview():
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        home = Path(tmp)
        env = env_for(home)
        env["NO_COLOR"] = "1"
        with isolated_daemon(home, env), terminal(home, env, ["top"], 80, 24) as app:
            open_settings(app)
            app.send(b"\x1b[B" * 8)
            settings_row(app, "Integrations")
            app.send(b"\r")
            app.until_screen(lambda t: "Integrations" in t.splitlines()[0] and
                             "wizard with a separate preview" in t and "Esc back" in t,
                             "integrations preview")
            app.send(b"\x1b")
            settings_row(app, "Integrations")
            app.send(b"\x1b[B")
            settings_row(app, "Automatic updates")
            app.send(b"\r")

            def schedule(mode, prompt="Esc back"):
                app.until_screen(lambda t: "Automatic updates" in t.splitlines()[0] and
                                 "configured off" in t and f"◀   {mode}   ▶" in t and
                                 prompt in t, f"schedule {mode} with {prompt}")

            schedule("off")
            app.send(b"\x1b[C")
            schedule("notify")
            app.send(b"S")
            schedule("notify", "Confirm schedule change")
            app.send(b"\x1b")
            schedule("notify")
            app.send(b"\x1b")
            settings_row(app, "Automatic updates")
            close_to_dashboard(app)
            app.send(b"q")
            app.finish()
            assert not (home / ".config").exists()
            assert not (home / "Library").exists()
    print("Integrations and updates previews leave scheduler and setup untouched: OK")


def test_legacy(binary):
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        home = Path(tmp)
        env = env_for(home)
        with isolated_daemon(home, env, binary):
            result = run_cli(env, home, "policy", "set", "--adaptive", "--yes")
            assert result.returncode != 0 and not (home / ".puffkip/policy.json").exists()
            with terminal(home, env, ["top"], 80, 24) as app:
                app.until_text("quit")
                app.send(b"s")
                app.until_screen(lambda t: "Settings unavailable" in t.splitlines()[0] and
                                 "Press any key to return" in t, "legacy settings panel")
                close_to_dashboard(app)
                app.send(b"q")
                app.finish()
        with isolated_daemon(home, env):
            subprocess.run([binary, "policy", "set", "--adaptive", "--yes"],
                           cwd=home, env=env, check=True, timeout=5)
            assert live_policy(env, home) == (False, 1)
            cli_ok(env, home, "policy", "reload", "--yes")
            assert live_policy(env, home) == (True, 2)
    print("Legacy daemon refusal and explicit reload of legacy disk edit: OK")


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BINARY)
    parser.add_argument("legacy", type=Path, nargs="?")
    args = parser.parse_args()
    BINARY = args.binary.resolve()
    if args.legacy:
        test_legacy(args.legacy.resolve())
    test_repaint()
    test_operations_preview()
    test_demo()
    test_live_apply()
    test_esc_discards()
    test_stale_save()
