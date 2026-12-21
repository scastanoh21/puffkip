#!/usr/bin/env python3
"""Live Linux check of `puffkip run --scope` limits and kernel OOM evidence.

Run it by hand on a Linux host with a systemd user manager, never in CI:

    python3 -B scripts/verify_live_scope_oom.py target/release/puffkip

It proves two things against the real kernel and the real user manager:

  (a) `puffkip run --scope --mib 128 -- ...` places the child in a transient
      `puffkip-PID-*.scope` whose memory.high, memory.max and memory.swap.max
      read back as exactly 128 MiB, with the child listed in cgroup.procs;
  (b) a bounded allocator that exceeds 128 MiB inside such a scope is killed by
      the kernel, memory.events of that scope counts an oom_kill, and Puffkip
      records a `scope_oom` incident for that ticket.

Safety. Everything runs below one fresh temporary directory: HOME, PUFFKIP_HOME,
the daemon socket and the database. The daemon is a private child of this
script, so an installed or running Puffkip is never contacted, drained or
changed. The only shared resource is the user manager, which receives two
short-lived transient scopes that contain nothing but this script's own
children. The allocator stops by itself at four times the limit, so a host
that fails to enforce the limit loses at most that much memory for a moment.

Exit status: 0 for PASS or SKIP, 1 for FAIL, 2 for an inconclusive run such as
a host too loaded to admit the job. The last line starts with that word.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True

CGROUP = Path("/sys/fs/cgroup")
SCOPE = re.compile(r"puffkip-[0-9]+-[A-Za-z0-9_.-]*\.scope")
SIGKILL_STATUS = 128 + signal.SIGKILL


class Skip(Exception):
    """The host cannot run this check. Not a failure."""


class Inconclusive(Exception):
    """The host could run it but did not reach the measured condition."""


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def available_mib():
    for line in Path("/proc/meminfo").read_text().splitlines():
        if line.startswith("MemAvailable:"):
            return int(line.split()[1]) // 1024
    raise Skip("MemAvailable is not reported")


def user_bus():
    runtime = os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}"
    socket = Path(runtime) / "bus"
    if not socket.is_socket():
        raise Skip(f"no systemd user bus at {socket}")
    return runtime, os.environ.get("DBUS_SESSION_BUS_ADDRESS") or f"unix:path={socket}"


def preflight(binary, mib):
    """Read-only. Decide whether the host can run the check at all."""
    if sys.platform != "linux":
        raise Skip(f"{sys.platform} has no systemd user scopes, limits are advisory there")
    if os.getuid() == 0:
        raise Skip("run as an ordinary user with a user manager, not as root")
    controllers = CGROUP / "cgroup.controllers"
    if not controllers.is_file():
        raise Skip("cgroup v2 unified hierarchy is not mounted")
    if not any(Path(p).is_file() for p in ("/usr/bin/busctl", "/bin/busctl")):
        raise Skip("busctl is not installed")
    runtime, address = user_bus()
    own = Path("/proc/self/cgroup").read_text().strip().splitlines()
    unified = [line.split(":", 2)[2] for line in own if line.startswith("0::")]
    if len(unified) != 1:
        raise Skip("this process is not in one cgroup v2 hierarchy")
    # Transient scopes land below user@UID.service. Memory must be delegated there.
    manager = CGROUP / f"user.slice/user-{os.getuid()}.slice/user@{os.getuid()}.service"
    delegated = manager / "cgroup.controllers"
    if not delegated.is_file() or "memory" not in delegated.read_text().split():
        raise Skip("the memory controller is not delegated to the systemd user manager")
    state = subprocess.run(
        ["systemctl", "--user", "is-system-running"], capture_output=True, text=True,
        timeout=10, stdin=subprocess.DEVNULL,
        env={"PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": runtime,
             "DBUS_SESSION_BUS_ADDRESS": address},
    ).stdout.strip()
    if state not in ("running", "degraded"):
        raise Skip(f"systemd user manager is {state or 'unreachable'}")
    if not (binary.is_file() and os.access(binary, os.X_OK)):
        raise Skip(f"no executable Puffkip binary at {binary}")
    need = mib * 8
    have = available_mib()
    if have < need:
        raise Skip(f"only {have} MiB available, want {need} MiB of slack before allocating")
    return runtime, address


class Harness:
    def __init__(self, binary, root, runtime, address, mib, timeout):
        self.binary, self.root, self.mib, self.timeout = binary, root, mib, timeout
        self.home = root / "home"
        self.state = self.home / ".puffkip"
        self.work = root / "work"
        for directory in (self.home, self.state, self.work):
            directory.mkdir(mode=0o700)
        self.env = {
            "HOME": str(self.home),
            "PUFFKIP_HOME": str(self.state),
            "PUFFKIP_NO_PROCESS_SCAN": "1",
            "PATH": "/usr/bin:/bin",
            "TMPDIR": str(root),
            "XDG_RUNTIME_DIR": runtime,
            "DBUS_SESSION_BUS_ADDRESS": address,
        }
        self.children = []
        self.scopes = []

    def cli(self, *args, timeout=15):
        return subprocess.run([str(self.binary), *args], cwd=self.work, env=self.env,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True,
                              timeout=timeout)

    def json(self, *args):
        result = self.cli(*args, "--json")
        check(result.returncode == 0, f"{args} failed: {result.stderr.strip()}")
        return json.loads(result.stdout)

    def spawn(self, *args):
        child = subprocess.Popen([str(self.binary), *args], cwd=self.work, env=self.env,
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE, text=True, start_new_session=True)
        self.children.append(child)
        return child

    def start_daemon(self):
        daemon = self.spawn("daemon")
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if daemon.poll() is not None:
                raise AssertionError(f"isolated daemon exited: {daemon.stderr.read().strip()}")
            status = self.cli("status", "--json")
            if status.returncode == 0 and json.loads(status.stdout).get("host"):
                return
            time.sleep(0.1)
        raise Inconclusive("isolated daemon did not answer within 10 s")

    def wait_for(self, path, job, what):
        deadline = time.monotonic() + self.timeout
        while not path.exists():
            if job.poll() is not None:
                error = job.stderr.read().strip()
                if "scope" in error.lower():
                    raise AssertionError(f"scope attachment failed closed: {error}")
                raise AssertionError(f"job exited {job.returncode} before {what}: {error}")
            if time.monotonic() >= deadline:
                raise Inconclusive(f"no {what} after {self.timeout} s, the job may still be queued")
            time.sleep(0.05)

    def scope_of(self, record):
        """Resolve the cgroup a child reported for itself. Accept only our own scopes."""
        lines = record.read_text().strip().splitlines()
        unified = [line.split(":", 2)[2] for line in lines if line.startswith("0::")]
        check(len(unified) == 1, f"child reported no cgroup v2 path: {lines}")
        relative = unified[0].lstrip("/")
        check(SCOPE.fullmatch(Path(relative).name),
              f"child is not in a puffkip transient scope: {unified[0]}")
        path = (CGROUP / relative).resolve()
        check(CGROUP in path.parents, "scope path escapes the cgroup root")
        self.scopes.append(path)
        return path

    def ticket(self, job_id):
        found = []

        def walk(node):
            if isinstance(node, dict):
                if node.get("id") == job_id and isinstance(node.get("ticket"), int):
                    found.append(node["ticket"])
                for value in node.values():
                    walk(value)
            elif isinstance(node, list):
                for value in node:
                    walk(value)

        walk(self.json("why", job_id))
        check(len(set(found)) == 1, f"no single ticket for {job_id}")
        return found[0]

    def incidents(self):
        return self.json("incidents", "--since", "30m").get("incidents", [])

    def readback(self):
        """(a) A live scope carries exactly the requested limits."""
        expected = self.mib * 1024 * 1024
        record, release = self.work / "a.cgroup", self.work / "a.release"
        script = (f'echo $$ > "{record}.pid"; cat /proc/self/cgroup > "{record}.tmp"; '
                  f'mv "{record}.tmp" "{record}"; n=0; '
                  f'while [ ! -e "{release}" ] && [ $n -lt 600 ]; do n=$((n+1)); sleep 0.1; done')
        job = self.spawn("run", "--id", "scope-readback", "--scope", "--mib", str(self.mib),
                         "--", "/bin/sh", "-c", script)
        try:
            self.wait_for(record, job, "scope membership")
            scope = self.scope_of(record)
            pid = int(Path(f"{record}.pid").read_text())
            for name in ("memory.high", "memory.max", "memory.swap.max"):
                value = (scope / name).read_text().strip()
                check(value == str(expected), f"{name} is {value}, expected {expected}")
            members = (scope / "cgroup.procs").read_text().split()
            check(str(pid) in members, f"child {pid} is not a member of {scope.name}")
            baseline = (scope / "memory.events").read_text()
            check(re.search(r"^oom_kill 0$", baseline, re.M), "a fresh scope already counts oom_kill")
        finally:
            release.touch()
        check(job.wait(timeout=30) == 0, f"scoped job exited {job.returncode}: {job.stderr.read()}")
        ticket = self.ticket("scope-readback")
        check(not any(i.get("ticket") == ticket for i in self.incidents()),
              "a clean scoped run produced an incident")
        print(f"ok (a) {scope.name}: memory.high = memory.max = memory.swap.max = {expected}, "
              f"pid {pid} in cgroup.procs, no incident")

    def oom(self):
        """(b) Exceeding the limit is a kernel OOM kill that Puffkip records."""
        record, status, events = (self.work / n for n in ("b.cgroup", "b.status", "b.events"))
        cap = self.mib * 4
        # Written pages, not lazily mapped zeros. The loop ends by itself at the cap.
        allocator = ("import sys\nheld = []\n"
                     f"for _ in range({cap} // 8):\n    held.append(b'\\xa5' * (8 << 20))\n"
                     "sys.exit(0)\n")
        program = self.work / "allocate.py"
        program.write_text(allocator)
        # The shell is the scope's main process. It outlives the allocator, which
        # the kernel selects as the largest member, and reads the counters of its
        # own scope before the scope disappears.
        # systemd can terminate surviving members when a sibling is OOM-killed.
        # Let this bounded observer finish reading the kernel counters.
        script = ("trap '' TERM; " f'cat /proc/self/cgroup > "{record}.tmp"; mv "{record}.tmp" "{record}"; '
                  f'/usr/bin/python3 -I -S "{program}"; code=$?; '
                  'scope=$(sed -n "s/^0:://p" /proc/self/cgroup); '
                  f'cat "/sys/fs/cgroup$scope/memory.events" > "{events}"; '
                  f'echo "$code" > "{status}"; exit "$code"')
        job = self.spawn("run", "--id", "scope-oom", "--scope", "--mib", str(self.mib),
                         "--", "/bin/sh", "-c", script)
        self.wait_for(record, job, "scope membership")
        scope = self.scope_of(record)
        try:
            code = job.wait(timeout=self.timeout)
        except subprocess.TimeoutExpired:
            raise Inconclusive(f"allocator neither finished nor was killed in {self.timeout} s")
        check(status.exists(), f"scope shell did not survive: exit {code}, {job.stderr.read()}")
        allocator_status = int(status.read_text())
        check(allocator_status != 0,
              f"allocator reached {cap} MiB inside a {self.mib} MiB scope, the limit is not enforced")
        check(allocator_status == SIGKILL_STATUS,
              f"allocator exited {allocator_status}, expected SIGKILL ({SIGKILL_STATUS})")
        counted = re.search(r"^oom_kill ([0-9]+)$", events.read_text(), re.M)
        check(counted and int(counted.group(1)) >= 1,
              f"kernel memory.events shows no oom_kill: {events.read_text()!r}")
        check(code == SIGKILL_STATUS, f"puffkip run exited {code}, expected {SIGKILL_STATUS}")
        ticket = self.ticket("scope-oom")
        matching = [i for i in self.incidents() if i.get("ticket") == ticket]
        check([i.get("kind") for i in matching] == ["scope_oom"],
              f"expected one scope_oom incident for ticket {ticket}, found {matching}")
        print(f"ok (b) {scope.name}: allocator killed with SIGKILL, kernel oom_kill = "
              f"{counted.group(1)}, Puffkip incident scope_oom for ticket {ticket}")

    def cleanup(self):
        # Only members of scopes this run created and validated by name.
        for scope in self.scopes:
            try:
                for pid in (scope / "cgroup.procs").read_text().split():
                    os.kill(int(pid), signal.SIGKILL)
            except (OSError, ValueError):
                pass
        for child in reversed(self.children):
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", nargs="?", type=Path,
                        default=Path(__file__).resolve().parents[1] / "target/release/puffkip")
    parser.add_argument("--mib", type=int, default=128, choices=range(64, 513), metavar="64..512",
                        help="scope limit in MiB (default 128)")
    parser.add_argument("--timeout", type=int, default=180, choices=range(30, 901),
                        metavar="30..900", help="seconds to wait for each phase (default 180)")
    args = parser.parse_args()
    binary = args.binary.resolve()
    try:
        runtime, address = preflight(binary, args.mib)
    except Skip as reason:
        print(f"SKIP {reason}")
        return 0
    root = Path(tempfile.mkdtemp(prefix="puffkip-live-scope-", dir="/tmp"))
    harness = Harness(binary, root, runtime, address, args.mib, args.timeout)
    try:
        harness.start_daemon()
        harness.readback()
        harness.oom()
    except Inconclusive as reason:
        print(f"INCONCLUSIVE {reason}")
        return 2
    except (AssertionError, OSError, ValueError, subprocess.SubprocessError) as failure:
        print(f"FAIL {failure}")
        return 1
    finally:
        harness.cleanup()
        shutil.rmtree(root, ignore_errors=True)
    print(f"PASS live --scope limits and kernel OOM evidence at {args.mib} MiB")
    return 0


if __name__ == "__main__":
    sys.exit(main())
