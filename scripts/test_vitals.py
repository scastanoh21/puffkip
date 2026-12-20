"""Read terminal cells from the local candidate with isolated state."""
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import test_settings as term


def exercise(home):
    env = term.env_for(home)
    env.pop("PUFFKIP_NO_PROCESS_SCAN")
    mac = sys.platform == "darwin"
    with term.isolated_daemon(home, env):
        fake = subprocess.Popen(["codex", "45"], executable="/bin/sleep",
                                env=env | {"ORCA_TERMINAL_HANDLE": "fixture-local-handle"}, cwd=home)
        try:
            time.sleep(1.5)
            for width, height in ((80, 24), (140, 40)):
                with term.terminal(home, env, ["top"], width=width, height=height) as app:
                    term.dashboard(app)
                    frame = app.until_screen(lambda t: ("macOS" if mac else "PSI") in t,
                                             "native host vitals").decode()
                    if mac:
                        assert "PSI" not in frame and "swap" in frame.lower()
                    assert "p " in frame.splitlines()[-1]
                    print(width, next(line for line in frame.splitlines() if ("macOS" if mac else "PSI") in line))
                    if width > 100:
                        app.send(b"e")
                        frame = app.until_screen(lambda t: "Context" in t and "Missing" in t and "Queue" not in t,
                                                 "grouped coverage").decode()
                        assert "fixture-local-handle" not in frame
                        assert any("codex" in line and "Orca" in line for line in frame.splitlines())
                        print("Agent context and privacy OK")
                    app.send(b"q")
                    app.finish()
        finally:
            term.stop_process(fake)


if __name__ == "__main__":
    term.BINARY = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-vitals-") as directory:
        exercise(Path(directory))
