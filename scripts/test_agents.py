"""Black-box coverage and launcher scopes using only a temporary home."""
import json
from pathlib import Path
import subprocess as sp
import tempfile

from test_origin import CLI, CANARY, daemon


def exercise(home):
    tools = home / "bin"
    cwd = home / CANARY
    cwd.mkdir(mode=0o700)
    tools.mkdir(mode=0o700)
    (tools / "puffkip").symlink_to(CLI)
    for name in ("claude", "codex", "omp", "hc", "orca"):
        fake = tools / name
        fake.write_text("#!/bin/sh\ntouch invoked\nexit 99\n")
        fake.chmod(0o700)
    env = dict(HOME=str(home), PATH=f"{tools}:/usr/bin:/bin", PUFFKIP_NO_PROCESS_SCAN="1")
    activate = cwd / ".puffkip/activate.sh"
    rc = home / ".zshrc"
    rc.write_text("# user\n")
    rc.chmod(0o600)

    def ask(*args, where=cwd, fail=False):
        result = sp.run([CLI, *args, "--json"], cwd=where, env=env,
                        text=True, capture_output=True, timeout=12)
        assert bool(result.returncode) == fail, (args, result.stderr)
        if not fail:
            assert CANARY not in result.stdout and str(home) not in result.stdout, result.stdout
            return json.loads(result.stdout)

    detected = ask("agents", "detect")
    assert detected["launchers"]["orca"]["executable"]
    assert {a["name"] for a in detected["agents"] if a["executable"]} >= {"claude", "codex", "omp"}
    assert not (cwd / "invoked").exists()
    ask("agents", "setup", "--scope", "manual", "--yes")
    project = ("--scope", "project")
    global_rc = ("--scope", "global", "--shell", "zsh")
    ask("agents", "setup", *project)
    ask("agents", "setup", *global_rc)
    assert not activate.exists() and not (home / ".local").exists()
    ask("agents", "setup", *project, "--yes")
    assert activate.is_file() and rc.read_text() == "# user\n"
    check = ask("agents", "check", where=home)["coverage"]
    assert check["configured"] is True and check["scan"] == "unknown", check
    script = '. .puffkip/activate.sh; . .puffkip/activate.sh; command -v cargo'
    actual = sp.check_output(["/bin/sh", "-ec", script], cwd=cwd, env=env, text=True, timeout=8)
    assert actual.strip() == str(home / ".local/share/puffkip/shims/cargo"), actual
    activate.unlink()
    ask("agents", "repair", *project)
    assert not activate.exists()
    ask("agents", "repair", *project, "--yes")
    assert activate.is_file()
    activate.write_text("# edited\n")
    ask("agents", "repair", *project, "--yes", fail=True)
    assert activate.read_text() == "# edited\n"
    for _ in range(2):
        ask("agents", "setup", *global_rc, "--yes", where=home)
    assert rc.read_text().startswith("# user\n") and rc.read_text().count("puffkip shims begin") == 1
    assert not (home / ".claude").exists()
    with daemon(CLI, env, cwd):
        assert ask("external")["count"] == 0
        assert ask("agents", "check")["coverage"]["verified_jobs"] == 0
        sp.run([CLI, "run", "--mib", "1", "--", "/usr/bin/true"], cwd=cwd,
               env=env | {"PUFFKIP_AGENT": "codex", "CODEX_THREAD_ID": CANARY, "ORCA_TERMINAL_HANDLE": CANARY,
                          "PUFFKIP_MAX_WAIT_SECS": "10"}, timeout=16, check=True)
        coverage = ask("agents", "check")["coverage"]
        assert any(g["agent"] == "codex" and g["launcher"] == "Orca"
                   and g["verified_jobs"] == 1 and g["sessions"] == 1 for g in coverage["groups"]), coverage


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        exercise(Path(tmp).resolve())
    print("Agent detection, preview, scoped activation, repair and job evidence OK")


def outside(home):
    # A sleeping process with a tool basename exercises native observation.
    # This fixture never starts a compiler and never signals a real agent.
    import time
    env = dict(HOME=str(home), PATH="/usr/bin:/bin")
    with daemon(CLI, env, home):
        proc = sp.Popen(["tsc", "22"], executable="/bin/sleep", cwd=home, env=env)
        try:
            until = time.monotonic() + 14
            while time.monotonic() < until:
                raw = sp.check_output([CLI, "external", "--json"], cwd=home, env=env, timeout=5)
                current = json.loads(raw)
                if any(r["profile"] == "tsc" for r in current["latest"]):
                    assert proc.poll() is None
                    print("Confirmed an external tree without interrupting it")
                    return
                time.sleep(.5)
            raise AssertionError("no synthetic external incident observed")
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        outside(Path(tmp).resolve())
