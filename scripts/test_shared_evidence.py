"""Isolated check: Vitest selections share evidence across worktrees, suites do not."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile

import test_settings as term

MIB = 1 << 20
SELECTION = ("vitest", "run", "packages/core")
SUITE = ("vitest", "run")


def exercise(home):
    env = term.env_for(home)
    tools = home / "bin"
    tools.mkdir()
    tool = tools / "vitest"
    tool.write_text("#!/bin/sh\nsleep 2\n")
    tool.chmod(0o700)
    env["PATH"] = f"{tools}:{env['PATH']}"

    def git(*args):
        subprocess.run(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
            cwd=home / "main", env=env, check=True, capture_output=True, timeout=20)

    main = home / "main"
    main.mkdir()
    git("init", "-q")
    (main / "package.json").write_text('{"name":"synthetic"}')
    git("add", ".")
    git("commit", "-qm", "synthetic")
    trees = [home / name for name in ("one", "two", "fresh")]
    for tree in trees:
        git("worktree", "add", "-q", "--detach", str(tree))
    one, two, fresh = trees

    def size(tree, command):
        plan = term.cli_json(env, tree, "--json", "plan", "--", *command)
        return plan["result"]["Plan"]["evidence"]["requested"]

    # Without the adaptive policy, a busy CPU cannot hold back the real run.
    with term.isolated_daemon(home, env):
        done = term.run_cli(env, one, "run", "--mib", "64", "--", *SELECTION, timeout=45)
        assert done.returncode == 0, done

    # One real run gives the keys. Its row has no peak, because the isolated
    # environment disables process scans. Put clean rows in its place.
    clean = json.dumps(dict(peak_bytes=300 * MIB, duration_ms=3000, readings=6,
                            complete=True, success=True))
    with sqlite3.connect(home / ".puffkip/puffkip.db") as db:
        keys = db.execute(
            "SELECT DISTINCT project FROM samples WHERE project<>'' AND work='vitest'").fetchall()
        assert len(keys) == 2, keys  # This worktree and its repository.
        db.execute("DELETE FROM samples WHERE project<>''")
        db.execute("DELETE FROM profiles WHERE project<>''")
        db.executemany("INSERT INTO samples VALUES(?,'vitest',?,?)",
                       [(key, slot, clean) for (key,) in keys for slot in range(1, 11)])
    db.close()

    with term.isolated_daemon(home, env, flags=("--adaptive", "--max-active", "4")):
        term.cli_json(env, home, "--json", "learning", "set", "reduce", "--yes")
        cold = size(fresh, SUITE)
        learned = size(fresh, SELECTION)
        assert learned < cold, (learned, cold)
        assert size(one, SELECTION) == size(two, SELECTION) == learned
        # Neither a new worktree nor the measured one sizes its suite with them.
        assert size(one, SUITE) == cold
        assert size(fresh, ("vitest", "run", "packages")) == cold
        assert size(fresh, (*SELECTION, "--maxWorkers=2")) == cold
        print("Selection / suite MiB in a new worktree", learned // MIB, cold // MIB)


if __name__ == "__main__":
    term.BINARY = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-shared-") as directory:
        exercise(Path(directory).resolve())
