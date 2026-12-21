"""Check saved policy, daemon overrides and optional 0.6 interoperability."""
from contextlib import contextmanager
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time

CLI = Path(__file__).resolve().parents[1] / "target/debug/puffkip"


def exercise(home, old):
    state = home / "queue"
    env = {"HOME": str(home), "PUFFKIP_HOME": str(state),
           "PUFFKIP_NO_PROCESS_SCAN": "1", "PATH": "/usr/bin:/bin"}

    def ask(*args, binary=CLI):
        return json.loads(subprocess.check_output(
            [binary, *args, "--json"], env=env, cwd=home, timeout=5))

    @contextmanager
    def daemon(*args, binary=CLI):
        proc = subprocess.Popen([binary, "daemon", *args], env=env, cwd=home)
        try:
            end = time.monotonic() + 6
            while proc.poll() is None and time.monotonic() < end:
                try:
                    status = ask("status")
                except subprocess.CalledProcessError:
                    time.sleep(.1)
                else:
                    yield status["host"]
                    return
            raise AssertionError("isolated daemon failed to start")
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=5)

    assert ask("policy", "show")["max_active"] == 1
    flags = ["--adaptive", "--max-active", "3", "--cpu-high", "81",
             "--cpu-low", "61", "--backfill-mib", "48", "--max-bypasses", "1"]
    assert not ask("policy", "set", *flags, "--dry-run")["applied"]
    assert not state.exists()
    assert ask("policy", "set", *flags, "--yes")["applied"]
    assert ask("policy", "show")["max_active"] == 3
    with daemon() as host:
        ev = ask("plan", "--mib", "1")["result"]["Plan"]["evidence"]
        assert ev["adaptive"] and ev["configured_limit"] == 3 and ev["bypass_limit"] == 1, ev
        assert 1 <= ev["limit"] <= ev["configured_limit"], ev
        if ev["limit"] < ev["configured_limit"]:
            assert ev["slot_reason"] in {
                "pressure", "low_memory", "cpu_high", "calm_wait", "ramp_up",
                "holding", "stale_tick", "stale_data", "missing_cpu",
            }, ev
        if old:
            ask("learning", "set", "off", "--yes")
            assert ask("plan", "--mib", "1", binary=old)["host"] == host
    with daemon("--serial") as same:
        assert same == host
        assert ask("plan", "--mib", "1")["result"]["Plan"]["evidence"]["limit"] == 1
    if old:
        ask('db','export-legacy','--yes')
        with daemon(binary=old) as same:
            assert same == host
            version = subprocess.check_output([old, "--version"], env=env, text=True).split()[1]
            assert version in ("0.6.0", "0.7.0", "0.8.0")
            plan = ask("plan", "--mib", "1")["result"]["Plan"]
            assert ("evidence" in plan) == (version != "0.6.0")
        with daemon() as same:
            assert same == host
            assert ask("learning", "status")["result"]["Read"]["mode"] == "off"
            ask("learning", "set", "reduce", "--yes")
        ask("db", "export-legacy", "--yes")
        assert json.loads((state / "learning.json").read_text())["mode"] == "observe"
        with daemon(binary=old) as same:
            assert same == host
            if version == "0.8.0":
                assert ask("learning", "status", binary=old)["result"]["Read"]["mode"] == "observe"
        with daemon() as same:
            assert same == host
            assert ask("learning", "status")["result"]["Read"]["mode"] == "observe"
    assert ask("policy", "reset", "--yes")["applied"]
    assert not (state / "policy.json").exists()
    with daemon() as same:
        assert same == host
        assert not ask("plan", "--mib", "1")["result"]["Plan"]["evidence"]["adaptive"]
    print("Saved policy, serial override, reset and identity passed. Old binary tested =", bool(old))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        home = Path(tmp) / "policy home"
        home.mkdir(mode=0o700)
        exercise(home, Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else None)
