"""R50-R51 isolated dashboard tabs and performance JSON smoke.

Run from the repository with an explicit binary path, for example
``python3 -B scripts/test_tabs.py target/debug/puffkip``. Everything runs in a
short /tmp home with a private daemon, a synthetic Git checkout and synthetic
privacy canaries. No Cargo, SSH, live host state or unrelated process signals
are used.
"""
from pathlib import Path
import re
import argparse
import json
import subprocess as sp
import tempfile

import test_origin
import test_settings as term

DEFAULT_BINARY = Path(__file__).resolve().parents[1] / "target/debug/puffkip"
CANARY = test_origin.CANARY
TABS = ("Overview", "Jobs", "Agents", "Learning", "History", "Settings")
TAB = b"\t"
SHIFT_TAB = b"\x1b[Z"


def body_of(screen):
    """Return body text below the persistent tab strip and above the footer."""
    lines = [line.rstrip() for line in screen.splitlines()]
    tab_rows = [
        index for index, line in enumerate(lines)
        if all(label in line for label in TABS)
    ]
    if len(tab_rows) != 1:
        return None
    footer_rows = [
        index for index, line in enumerate(lines) if "q quit" in line
    ]
    if not footer_rows:
        return None
    tab_row, footer_row = tab_rows[0], footer_rows[-1]
    if footer_row <= tab_row:
        return None
    return "\n".join(lines[tab_row + 1:footer_row])


def check_screen(screen):
    assert CANARY not in screen, "synthetic canary leaked into top frame"


def body_has(screen, marker):
    check_screen(screen)
    if not all(label in screen for label in TABS):
        return False
    body = body_of(screen)
    return body is not None and marker in body


def body_ready(screen):
    check_screen(screen)
    return all(label in screen for label in TABS) and body_of(screen) is not None


def exercise(home, binary):
    term.BINARY = binary
    cwd = home / CANARY / "feature-cart"
    git = cwd / ".git"
    git.mkdir(parents=True)
    (git / "HEAD").write_text("ref: refs/heads/" + CANARY + "-branch\n")

    base_env = term.env_for(home)
    pty_env = base_env | {"NO_COLOR": "1"}
    submit_env = base_env | {
        "CLAUDE_CODE_SESSION_ID": CANARY + "-session",
        "ORCA_TERMINAL_HANDLE": CANARY + "-terminal",
        "ORCA_STRUCTURED_SESSION": "1",
    }

    with test_origin.daemon(str(binary), base_env, cwd):
        # A tiny completed job keeps the live dashboard populated without
        # executing a real build or touching host state.
        submitted = sp.run(
            [str(binary), "run", "--id", "tabs-fixture", "--mib", "1",
             "--", "/usr/bin/true"],
            cwd=cwd,
            env=submit_env,
            capture_output=True,
            timeout=12,
        )
        assert submitted.returncode == 0, submitted.stderr
        assert CANARY.encode() not in submitted.stdout + submitted.stderr

        performance = sp.run(
            [str(binary), "performance", "--hours", "24", "--json"],
            cwd=cwd,
            env=base_env,
            capture_output=True,
            timeout=10,
        )
        assert performance.returncode == 0, (
            performance.returncode, performance.stdout, performance.stderr
        )
        raw = performance.stdout + performance.stderr
        assert CANARY.encode() not in raw
        assert str(home).encode() not in raw
        report = json.loads(performance.stdout)
        assert isinstance(report, dict), report
        assert isinstance(report.get("utility"), dict), report
        utility = report["utility"]
        assert utility["started"] == utility["successful"] == 1, utility
        assert utility["by_agent"][0]["agent"] == "claude", utility
        assert utility["by_project"][0]["project"].startswith("P-"), utility
        assert isinstance(report.get("external"), dict), report

        with term.terminal(home, pty_env, ["top"], width=140, height=40) as app:
            term.dashboard(app)
            app.until_screen(
                lambda text: all(label in text for label in TABS),
                "persistent full tab labels at 140 columns",
            )
            check_screen(app.screen.text())

            for key, marker, label in (
                (TAB, "Job", "Jobs tab body"),
                (TAB, "Agents", "Agents tab body"),
                (TAB, "Learning", "Learning tab body"),
                (TAB, "Performance", "History tab body"),
                (TAB, "Settings", "Settings tab body"),
            ):
                app.send(key)
                app.until_screen(
                    lambda text, marker=marker: body_has(text, marker),
                    label,
                    timeout=10,
                )
                if marker == "Job":
                    app.send(b"\r")
                    app.until_screen(lambda t: body_has(t, "Selected job"), "focused job")
                    app.send(b"\r")
                    app.until_screen(lambda t: body_has(t, "Jobs ("), "back to list")
                frame = app.screen.text()
                check_screen(frame)
                assert all(label in frame for label in TABS), frame

            app.send(TAB)
            app.until_screen(
                lambda text: body_ready(text) and "Settings" not in body_of(text),
                "Overview after wrapping from Settings",
                timeout=10,
            )
            check_screen(app.screen.text())
            assert all(label in app.screen.text() for label in TABS)

            app.send(SHIFT_TAB)
            app.until_screen(
                lambda text: body_has(text, "Settings"),
                "Settings after Shift+Tab from Overview",
                timeout=10,
            )
            app.send(SHIFT_TAB)
            app.until_screen(
                lambda text: body_has(text, "Performance"),
                "History after second Shift+Tab",
                timeout=10,
            )
            check_screen(app.screen.text())
            assert app.proc.poll() is None
            app.send(b"q")
            app.finish()
        # Default serial policy. Both clocks must tick in the same live list.
        children = []
        try:
            for name in ("clock-a", "clock-b"):
                children.append(sp.Popen(
                    [binary, "run", "--id", name, "--mib", "1", "--", "/bin/sleep", "6"],
                    cwd=cwd, env=submit_env, stdout=sp.DEVNULL, stderr=sp.PIPE))
            with term.terminal(home, pty_env, ["top"], width=140, height=40) as app:
                term.dashboard(app)
                app.send(TAB)
                app.until_screen(
                    lambda t: re.search(r"Run 00:0[1-9]", t) and re.search(r"Wait 00:0[1-9]", t),
                    "running and queued clocks", timeout=10)
                app.send(b"q")
                app.finish()
            for proc in children:
                _, err = proc.communicate(timeout=18)
                assert proc.returncode == 0, err
        finally:
            for proc in children:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=5)

    print("Dashboard tabs, reverse Shift+Tab and performance utility/external JSON passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("positional_binary", nargs="?", type=Path)
    parsed = parser.parse_args()
    if parsed.binary and parsed.positional_binary:
        parser.error("provide the binary path only once")
    chosen = (parsed.binary or parsed.positional_binary or DEFAULT_BINARY).resolve()
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-tabs-") as tmp:
        exercise(Path(tmp).resolve(), chosen)
