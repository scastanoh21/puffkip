"""A macOS sandbox that hides the boot session must not stop a queued run."""
from pathlib import Path
import subprocess as sp
import sys
import tempfile
from test_origin import CLI, daemon

# The Codex sandbox denies this value. Everything else stays allowed here.
PROFILE = '(version 1)(allow default)(deny sysctl-read (sysctl-name "kern.bootsessionuuid"))'


def exercise(home):
    env = dict(HOME=str(home), PATH="/usr/bin:/bin", PUFFKIP_NO_PROCESS_SCAN="1",
               PUFFKIP_MAX_WAIT_SECS="60")
    confined = ["/usr/bin/sandbox-exec", "-p", PROFILE]
    probe = sp.run([*confined, "/usr/sbin/sysctl", "-n", "kern.bootsessionuuid"],
                   capture_output=True, text=True, timeout=5)
    assert probe.returncode or not probe.stdout.strip(), "the fixture sandbox hides nothing"
    with daemon(CLI, env, home):
        for extra in ([], ["--agent"]):
            r = sp.run([*confined, CLI, "run", *extra, "--mib", "1", "--",
                        "/bin/sh", "-c", "echo ran; exit 3"],
                       env=env, cwd=home, capture_output=True, text=True, timeout=75)
            assert (r.returncode, r.stdout) == (3, "ran\n"), (extra, r)
            assert "without the queue" not in r.stderr, r.stderr
        status = sp.run([CLI, "status"], env=env, cwd=home, capture_output=True, text=True,
                        timeout=8).stdout
        assert status.count("finished(3)") == 2, status
    print("Queued runs work inside a sandbox that hides the boot session")


if __name__ == "__main__":
    if sys.platform != "darwin":
        print("macOS only: sandbox check skipped")
    else:
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            exercise(Path(directory).resolve())
