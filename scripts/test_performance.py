"""Isolated learning, ticket history, window metrics and dashboard regression."""
from pathlib import Path
import sqlite3
import sys
import tempfile
import time

import test_settings as term


def exercise(home):
    env = term.env_for(home)
    (home / ".git").mkdir()
    tool = home / "pnpm"
    tool.write_text("#!/bin/sh\nexit 99\n")
    tool.chmod(0o700)
    env["PATH"] = str(home) + ":" + env["PATH"]

    def ask(*args):
        return term.cli_json(env, home, "--json", *args)

    with term.isolated_daemon(home, env, flags=("--adaptive", "--max-active", "4")):
        ask("learning", "set", "reduce", "--yes")
        profile = ask("learning", "explain", "vitest")["result"]["Read"]
        fixed = profile["fixed_bytes"]
        actual = profile["automatic_bytes"]
        assert fixed * 3 <= actual * 5 <= fixed * 5, profile
        assert profile["hardware_bytes"] == actual, profile
        plan = ask("plan", "--", "pnpm", "exec", "vitest", "run")["result"]["Plan"]
        assert plan["evidence"]["requested"] == actual, (plan, profile)
        assert ask("plan", "--mib", "7")["result"]["Plan"]["evidence"]["requested"] == 7 << 20
        ask("learning", "set", "off", "--yes")
        assert ask("learning", "explain", "vitest")["result"]["Read"]["automatic_bytes"] == fixed
        print("Vitest fixed / effective MiB", fixed >> 20, actual >> 20)
        assert ask("performance")["observed_jobs"] == 0
        with term.terminal(home, env, ["top"], width=120, height=34) as app:
            term.dashboard(app)
            app.send(b"p")
            app.until_screen(lambda t: "Peak simultaneous jobs" in t, "performance panel")
            app.send(b"p")
            app.until_screen(lambda t: "LOCAL SNAPSHOT" not in t, "back to jobs")
            app.send(b"q")

    # Populate only the disposable database, with the daemon stopped.
    now = int(time.time() * 1000)
    with sqlite3.connect(home / ".puffkip/puffkip.db") as db:
        for ticket in (1, 2, 3):
            db.execute("INSERT INTO jobs(ticket,phase,bytes,data,recovered) VALUES(?,?,?,?,0)",
                       (ticket, "cancelled" if ticket == 3 else "finished", "1", "{}"))
            db.execute("INSERT INTO timeline(ticket,queued_ms,started_ms,ended_ms,cancel,blocker) VALUES(?,?,?,?,?,?)",
                       (ticket, now - 5000, None if ticket == 3 else now - 4000,
                        now - 1000, "requested" if ticket == 3 else None, "capacity"))
        db.execute("INSERT INTO wait_log VALUES(3,?,'capacity')", (now - 4900,))
    db.close()
    ticket = ask("timeline", "3")
    assert ticket["wait_ms"] == 4000 and ticket["run_ms"] is None, ticket
    assert ticket["changes"][0]["reason"] == "capacity" and ticket["cancel"] == "requested"
    report = ask("performance", "--hours", "1")
    assert report["peak_jobs"] == 2 and report["wait_ms"]["p95"] == 1000, report
    assert report["cancellations"]["total"] == 1, report
    assert term.run_cli(env, home, "performance", "--hours", "0").returncode
    print("Performance TUI, wait history, cancellations and overlap OK")


if __name__ == "__main__":
    term.BINARY = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-perf-") as directory:
        exercise(Path(directory))
