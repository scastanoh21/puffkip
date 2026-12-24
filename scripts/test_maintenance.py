"""Exercise native daemons in a private HOME with fake service managers and no network."""
from pathlib import Path
import json
import os
import shutil
import subprocess as sp
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
from test_install import artifact, ROOT


def exercise(home, target, legacy):
    home.mkdir(mode=0o700)
    bin_dir = home / "mock tools"
    bin_dir.mkdir()
    for name in "cat chmod cp grep gzip mkdir mktemp mv rm tar uname shasum sha256sum sleep".split():
        exe = shutil.which(name, path="/usr/bin:/bin")
        if exe:
            (bin_dir / name).symlink_to(exe)
    env = dict(PUFFKIP_NO_PROCESS_SCAN="1", HOME=str(home), PATH=str(bin_dir), TMPDIR=str(home))
    entry = home / ".local/bin/puffkip"
    pidfile = home / "pid"
    request = home / "action"
    failed = home / "fail-start"
    trace = []
    for manager in ("launchctl", "systemctl"):
        script = bin_dir / manager
        script.write_text("""#!/bin/sh
set -eu
cd "$HOME"
case "$*" in
    *io.puffkip.sched*) exit 0 ;;
    'print '*)
        if test -f pid; then
          echo 'state = running'
          echo "pid = $(cat pid)"
        else
          echo 'Could not find service' >&2
          exit 113
        fi
        exit 0 ;;
    '--user show '*) if test -f pid; then cat pid; else echo 0; fi; exit 0 ;;
    'bootstrap '*|'--user start '*)
        if test -f fail-start; then rm fail-start; exit 31; fi
        echo start > pending ;;
    'bootout '*|'--user stop '*) echo stop > pending ;;
    *) exit 0 ;;
esac
mv pending action
while test -e action; do sleep .02; done
""")
        script.chmod(0o700)

    def cli(*args, ok=True):
        result = sp.run([entry, *args], env=env, cwd=home, capture_output=True, text=True, timeout=30)
        assert (result.returncode == 0) == ok, (args, result.stderr, result.stdout)
        return result.stdout if ok else result.stderr

    def status():
        obj = json.loads(cli("status", "--json"))
        return obj["host"], obj["result"]["Status"]["draining"]

    curl = bin_dir / "curl"
    curl.write_text("""#!/bin/sh
echo checked >> "$HOME/lookups"
echo '{"tag_name":"v9.0.0","draft":false,"prerelease":false}'
""")
    curl.chmod(0o700)
    stop = threading.Event()
    errors = []

    def manage():
        daemon = None
        try:
            while not stop.wait(.01):
                if not request.exists():
                    continue
                action = request.read_text().strip()
                trace.append(action)
                if action == "start":
                    assert daemon is None
                    daemon = sp.Popen([entry, "daemon"], env=env, cwd=home, stdin=sp.DEVNULL)
                    pidfile.write_text(str(daemon.pid))
                    for _ in range(150):
                        assert daemon.poll() is None
                        if sp.run([entry, "status"], cwd=home, env=env, capture_output=True, timeout=4).returncode == 0:
                            break
                        time.sleep(.02)
                    else:
                        raise AssertionError("private daemon did not start")
                else:
                    assert action == "stop" and daemon is not None
                    daemon.terminate()
                    daemon.wait(timeout=4)
                    daemon = None
                    pidfile.unlink()
                request.unlink()
        except BaseException as exc:
            errors.append(exc)
        finally:
            if daemon is not None and daemon.poll() is None:
                daemon.terminate()
                daemon.wait(timeout=5)

    first = artifact(home, ROOT / "target/debug/puffkip", target)
    second = artifact(bin_dir, ROOT / "target/release/puffkip", target)
    install = ["/bin/sh", ROOT / "install.sh", "--from"]
    if legacy:
        old = artifact(home, Path(legacy).resolve(), target)
        sp.run([*install, old], env=env, check=True, stdout=sp.DEVNULL)
    sp.run([*install, first], env=env, check=True, stdout=sp.DEVNULL)
    original = entry.resolve()
    thread = threading.Thread(target=manage)
    thread.start()
    try:
        cli("service", "start")
        host, drained = status()
        assert not drained
        if legacy:
            cli("updates", "enable", "--mode", "notify", "--yes")
            cli("rollback", ok=False)
            assert trace == ["start"] and status() == (host, False)
            cli("updates", "disable", "--yes")
            cli("rollback", ok=False)
            cli("drain")
            cli("service", "stop")
            cli("db", "export-legacy", "--yes")
            cli("rollback")
            cli("service", "start")
            cli("resume")
            assert "0.5.0" in cli("--version") and status() == (host, False)
            print("Stopped JSON rollback restored open admission after disabling timer")
            return
        # A previous-version fixture must be rejected before drain or stop.
        previous = original.parent / "previous"
        old = original.with_name("puffkip-0.10.0-" + original.name.split("-")[-1])
        shutil.copy2(original, old)
        previous.symlink_to(old)
        cli("policy", "set", "--serial", "--fair", "--yes")
        policy = home / ".puffkip/policy.json"
        saved = policy.read_bytes()
        original_pid = pidfile.read_text()
        assert "--no-fair" in cli("rollback", ok=False)
        assert trace == ["start"] and status() == (host, False)
        assert entry.resolve() == original and previous.resolve() == old
        assert pidfile.read_text() == original_pid and policy.read_bytes() == saved
        cli("policy", "set", "--no-fair", "--yes")
        previous.unlink()
        old.unlink()
        cli("__scheduled", "apply", ok=False)
        cli("updates", "enable", "--mode", "notify", "--dry-run")
        cli("updates", "enable", "--mode", "notify", "--yes")
        assert json.loads(cli("updates", "status", "--json"))["mode"] == "notify"
        cli("__scheduled", "apply", ok=False)
        assert not (home / "lookups").exists()
        cli("__scheduled", "notify")
        assert "9.0.0 available" in cli("doctor")
        cli("updates", "disable", "--yes")
        assert not (home / ".puffkip/update-notice.json").exists()
        cli("updates", "enable", "--mode", "apply", "--yes")
        update = ["update", "--from", second]
        correct = pidfile.read_text()
        pidfile.write_text(str(os.getpid()))
        cli(*update, ok=False)
        pidfile.write_text(correct)
        assert trace == ["start"] and status() == (host, False)
        # A failed start must restore the original binary, service and drain.
        failed.touch()
        cli(*update, ok=False)
        assert entry.resolve() == original and status() == (host, False) and trace == ["start", "stop", "start"], trace
        cli("drain")
        cli(*update)
        assert entry.resolve() != original and status() == (host, True)
        cli("rollback")
        assert entry.resolve() == original and status() == (host, True)
        cli("resume")
        job = sp.Popen([entry, "run", "--mib", "32", "--", "/bin/sh", "-c",
                        "echo started > running; n=0; while [ ! -f release ]; do "
                        "n=$((n+1)); [ $n -le 6000 ] || exit 98; sleep .05; done; "
                        "echo done > completed"], cwd=home, env=env)
        queued = None
        release = home / "release"
        try:
            def wait_for(condition):
                until = time.monotonic() + 25
                while not condition():
                    assert time.monotonic() < until
                    time.sleep(.05)

            wait_for(lambda: (home / "running").exists())
            before = list(trace)
            running_pid = pidfile.read_text()
            queued = sp.Popen([entry, "run", "--mib", "24", "--", "/bin/sh", "-c",
                               "test -f completed && echo once >> queued-result"], cwd=home, env=env)
            def active():
                state = json.loads(cli("status", "--json"))["result"]["Status"]
                return sorted((j["ticket"], j["id"], j["bytes"], j["phase"])
                              for j in state["jobs"] if j["phase"] in ("Queued", "Running"))

            wait_for(lambda: len(active()) == 2)
            tickets = active()
            assert [x[3] for x in tickets] == ["Running", "Queued"], tickets
            assert "signature" in cli("__scheduled", "apply", ok=False).lower()
            assert (home / "lookups").read_text().splitlines() == ["checked", "checked"]
            # A different handoff generation stays on the bounded idle path.
            # A candidate failing its live probe must leave both clients attached.
            for generation, message in [("future", "queue still busy"),
                                        ("puffkip-live-1", "candidate rejected live state")]:
                fake = home / "candidate"
                fake.write_text(f"""#!/bin/sh
case "$1" in
    --version) echo 'puffkip 0.24.1' ;;
    __handoff_version) echo '{generation}' ;;
    *) exit 42 ;;
esac
""")
                fake.chmod(0o700)
                rejected = artifact(home, fake, target)
                error = cli("update", "--from", rejected, "--wait-seconds", "0", ok=False)
                assert message in error, error
                assert entry.resolve() == original and active() == tickets and trace == before
            for step, (args, expected) in enumerate([(update, False), (["rollback"], True), (update, False)]):
                if step == 2:
                    receipt = json.loads(cli(*args, "--background", "--json", "--wait-seconds", "0"))
                    log = Path(receipt["log"])
                    assert receipt["pid"] > 0 and log.stat().st_mode & 0o077 == 0
                    wait_for(lambda: "Updated puffkip" in log.read_text() or "puffkip:" in log.read_text())
                    output = log.read_text()
                else:
                    output = cli(*args, "--wait-seconds", "0")
                assert "Live upgrade complete" in output, output
                assert (entry.resolve() == original) == expected
                assert trace == before and pidfile.read_text() == running_pid
                assert status() == (host, False) and active() == tickets
                assert queued.poll() is None and job.poll() is None
            release.touch()
            assert job.wait(timeout=10) == 0 and (home / "completed").exists()
            assert queued.wait(timeout=20) == 0 and (home / "queued-result").read_text() == "once\n"
            assert not active() and status() == (host, False)
            assert trace == before
        finally:
            release.touch(exist_ok=True)
            for proc in (job, queued):
                if proc is not None and proc.poll() is None:
                    proc.wait(timeout=20)
        cli("updates", "disable", "--yes")
        print("Managed PID guard, start failure rollback, drain preservation and live upgrades passed")
    finally:
        stop.set()
        thread.join(10)
        assert not thread.is_alive() and not errors, errors


if __name__ == "__main__":
    native = sp.check_output(["rustc", "-vV"], text=True)
    target = next(line.split()[1] for line in native.splitlines() if line.startswith("host: "))
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        exercise(Path(directory).resolve() / "home with spaces & files", target,
                 sys.argv[1] if len(sys.argv) > 1 else None)
