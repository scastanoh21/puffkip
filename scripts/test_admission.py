"""Isolated learning generations, local ceilings and time estimates."""
from pathlib import Path
import json
import subprocess as sp
import tempfile
from test_origin import CLI, CANARY, daemon


def exercise(home):
    cwd = home / CANARY
    (cwd / ".git").mkdir(parents=True, mode=0o700)
    env = dict(HOME=str(home), PATH="/usr/bin:/bin", PUFFKIP_NO_PROCESS_SCAN="1",
               PUFFKIP_MAX_WAIT_SECS="12")
    fake = cwd / "pnpm"
    fake.write_text("#!/bin/sh\nexit 0\n")
    fake.chmod(0o700)
    manifest = cwd / "package.json"
    manifest.write_text('{"name":"fixture"}')
    lock = cwd / "pnpm-lock.yaml"
    lock.write_text(CANARY)

    def ask(*args):
        r = sp.run([CLI, "--json", *args], env=env, cwd=cwd, timeout=8,
                   capture_output=True, text=True)
        assert not r.returncode, r.stderr
        assert CANARY not in r.stdout + r.stderr
        return json.loads(r.stdout)

    def explain():
        return ask("learning", "explain", "typecheck")["result"]["Read"]

    with daemon(CLI, env, cwd):
        e = ask("plan", "--mib", "1", "--", "./pnpm", "typecheck")["result"]["Plan"]["evidence"]
        assert e["limit"] == e["configured_limit"] == 1, e
        assert e["forecast"]["wait_ms"] in (None, 0), e
        assert e["forecast"]["confidence"]
        assert explain()["rows"] == []
        sp.run([CLI, "run", "--mib", "1", "--", "./pnpm", "typecheck"],
               env=env, cwd=cwd, timeout=18, check=True)
        previous = explain()["rows"]
        assert len(previous) == 1, explain()
        lock.write_text("changed")
        assert explain()["rows"] == []
        assert ask("stats", "--project", ".")["total_jobs"] == 1
        lock.write_text(CANARY)
        assert explain()["rows"] == previous
        lock.unlink()
        lock.symlink_to(manifest)
        assert explain()["scope"] == "host"
        assert ask("stats", "--project", ".")["total_jobs"] == 1
        print("Dependency generations, stable statistics, slot ceiling and ETA evidence OK")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        exercise(Path(directory).resolve())
