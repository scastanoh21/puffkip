"""Job control and signals of `puffkip run` on a real pseudo-terminal."""
import os
from pathlib import Path
import pty
import re
import select
import signal
import subprocess as sp
import sys
import tempfile
import time

binary = Path(sys.argv[1]).resolve(strict=True)
PROMPT = "READY> "


class Shell:
    """An interactive shell that owns its terminal, like a user's tab."""

    def __init__(self, env, cwd):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            # A background caller leaves these ignored, and exec keeps that.
            for number in (signal.SIGINT, signal.SIGQUIT):
                signal.signal(number, signal.SIG_DFL)
            os.execve("/bin/bash", ["bash", "--noprofile", "--norc", "-i"], env)
        self.text = ""
        self.expect(PROMPT)

    def send(self, text):
        os.write(self.fd, text.encode())

    def expect(self, pattern, seconds=30):
        """Consume output through `pattern` and return the match."""
        deadline = time.monotonic() + seconds
        while True:
            match = re.search(pattern, self.text)
            if match:
                self.text = self.text[match.end():]
                return match
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.fd], [], [], left)[0]:
                raise AssertionError(f"no {pattern!r} in {self.text!r}")
            self.text += os.read(self.fd, 65536).decode(errors="replace")

    def close(self):
        os.close(self.fd)
        try:
            os.kill(self.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(self.pid, 0)


with tempfile.TemporaryDirectory(prefix="pkterm-", dir="/tmp") as tmp:
    home = Path(tmp)
    env = dict(HOME=tmp, PATH="/usr/bin:/bin", PUFFKIP_NO_PROCESS_SCAN="1", PS1=PROMPT,
               TERM="dumb", BASH_SILENCE_DEPRECATION_WARNING="1", R=f"{binary} run --mib 50 --")
    opts = dict(cwd=tmp, env=env, text=True)
    daemon = sp.Popen([binary, "daemon", "--serial", "--margin-mib", "64",
                       "--swap-floor-mib", "1"], **opts, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
    shell = None
    try:
        for _ in range(100):
            if (home / ".puffkip/socket").exists():
                break
            time.sleep(.05)
        shell = Shell(env, tmp)

        # Ctrl-Z returns the prompt, and fg resumes the same run.
        shell.send("$R sh -c 'echo g''o; sleep 2; echo do''ne'; echo code=$?\n")
        shell.expect(r"\bgo\b")
        shell.send("\x1a")
        shell.expect(r"(?i)stopped")
        shell.expect(PROMPT)
        shell.send("echo pro''mpt\n")
        shell.expect("prompt")
        shell.send("fg; echo code=$?\n")
        shell.expect(r"\bdone\b")
        shell.expect(r"code=0\b")
        print("Ctrl-Z and fg keep one run", flush=True)

        # Ctrl-C reaches the build and its code reaches the shell.
        shell.send("$R sh -c 'echo g''o; exec sleep 30'; echo code=$?\n")
        shell.expect(r"\bgo\b")
        shell.send("\x03")
        shell.expect(r"code=130\b|" + re.escape(PROMPT), 10)
        shell.send("echo af''ter\n")
        shell.expect("after")
        print("Ctrl-C ends the run at once", flush=True)

        # A pager later in the pipeline can read the terminal.
        shell.send("$R sh -c 'echo x; sleep 1' | (read a </dev/tty; echo pager=$a)\n")
        time.sleep(1)
        shell.send("typed\n")
        shell.expect(r"pager=typed", 15)
        shell.expect(PROMPT)
        # So can the build, when it is the one that asks.
        shell.send("$R sh -c 'read a </dev/tty; echo build=$a' | cat\n")
        time.sleep(1)
        shell.send("typed\n")
        shell.expect(r"build=typed", 15)
        shell.expect(PROMPT)
        print("Pipelines keep the terminal with its reader", flush=True)

        # Ctrl-Z also stops a build whose output feeds a pipeline.
        shell.send("$R sh -c 'echo $$ > piped; echo g''o; sleep 2; echo do''ne' | cat\n")
        shell.expect(r"\bgo\b")
        shell.send("\x1a")
        shell.expect(r"(?i)stopped")
        shell.expect(PROMPT)
        build = (home / "piped").read_text().strip()
        for _ in range(40):
            state = sp.run(["ps", "-o", "stat=", "-p", build], **opts, capture_output=True).stdout
            if state.startswith("T"):
                break
            time.sleep(.05)
        assert state.startswith("T"), state
        shell.send("fg\n")
        shell.expect(r"\bdone\b")
        shell.expect(PROMPT)
        print("Ctrl-Z stops a piped build", flush=True)

        # One SIGTERM ends a run whose main process already finished.
        run = sp.Popen([binary, "run", "--id", "leftover", "--mib", "50", "--", "/bin/sh", "-c",
                        "sleep 60 & echo $! > helper"], **opts, start_new_session=True)
        helper = home / "helper"
        deadline = time.monotonic() + 20
        while not (helper.exists() and helper.read_text().strip()):
            assert time.monotonic() < deadline
            time.sleep(.05)
        time.sleep(.5)
        assert run.poll() is None
        run.terminate()
        run.wait(timeout=10)
        status = sp.run([binary, "wait", "leftover"], **opts, timeout=20, capture_output=True)
        assert "running" not in status.stdout, status.stdout
        try:
            os.kill(int(helper.read_text()), 0)
            raise AssertionError("helper survived")
        except ProcessLookupError:
            pass
        print("SIGTERM reaches a leftover group", flush=True)

        # An ordinary command replaces the client, so signals hit it directly.
        plain = sp.Popen([binary, "run", "--", "/bin/sh", "-c", "echo $$; exit 7"],
                         **opts, stdout=sp.PIPE)
        out, _ = plain.communicate(timeout=20)
        assert (int(out), plain.returncode) == (plain.pid, 7), (out, plain.pid, plain.returncode)
        print("Ordinary commands keep the client's PID and code", flush=True)
    finally:
        if shell:
            shell.close()
        daemon.terminate()
        daemon.wait(timeout=5)
