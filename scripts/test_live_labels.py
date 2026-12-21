"""Probe a synthetic agent in an isolated HOME. Never print observed host rows."""
from pathlib import Path
import re
import subprocess as sp
import sys
import tempfile
import time

from test_origin import daemon


def exercise(binary, home):
    tools = home / "tools"
    tools.mkdir()
    (tools / "pnpm").symlink_to("/usr/bin/true")
    # macOS may redact the environment of platform binaries. Use a
    # locally compiled sleeper there, supplied explicitly by the caller.
    sleeper = Path(sys.argv[2]).resolve() if sys.platform == "darwin" else Path(sys.executable)
    (tools / "codex").symlink_to(sleeper)
    env = dict(HOME=str(home), PATH=f"{tools}:/usr/bin:/bin")
    private = "private-session-canary"
    child = dict(env, CODEX_THREAD_ID=private, ORCA_STRUCTURED_SESSION="1")

    def cli(*args):
        return sp.check_output([binary, *args], env=env, cwd=home, timeout=8, text=True)

    cli("shims", "enable", "standard", "--yes")
    wrapper = home / "wrapped"
    wrapper.write_text(cli("launcher", "codex"))
    wrapper.chmod(0o700)
    with daemon(binary, env, home):
        procs = []
        try:
            for program in ("codex", str(wrapper)):
                procs.append(sp.Popen([program, "-S", "-c", "import time; time.sleep(20)"], env=child, cwd=home))
            for _ in range(12):
                report = cli("doctor")
                assert private not in report
                states = {}
                for state, token in re.findall(
                    r"agent=codex path=(missing|covered) herdr=no orca=yes session=(S-[a-f0-9]{12})",
                    report,
                ):
                    states.setdefault(token, set()).add(state)
                if any(len(values) == 2 for values in states.values()):
                    print("Same private session observed with stale and repaired PATH")
                    return
                time.sleep(0.15)
            raise AssertionError("Expected two agent processes sharing a salted session")
        finally:
            for proc in procs:
                if proc.poll() is None:
                    proc.terminate()
                proc.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(sys.argv[1]).resolve(), Path(directory).resolve())
