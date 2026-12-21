"""R52 isolated peak-RSS regression for unclassified work.

Run from the repository with an explicit binary path, for example
``python3 -B scripts/test_peak.py target/debug/puffkip``. Everything runs in a
short /tmp home with a private daemon. A synthetic Python fixture touches
24 MiB and stays resident for 3 s so the native process scan can sample it,
while the work remains unclassified and must not add learning samples. No
Cargo, SSH, live host state or unrelated process signals are used.
"""
from pathlib import Path
import argparse
import re
import subprocess
import time
import sys
import tempfile

import test_settings as term

MIB = 1 << 20
RESERVED = 64 * MIB
TOUCHED = 24 * MIB
JOB_ID = "peak-fixture"
NO_SCAN_JOB_ID = "peak-noscan"
PROFILES = (
    "typecheck",
    "lint",
    "test",
    "cargo-cold",
    "cargo-incremental",
    "cargo",
    "rustc",
    "build",
    "vite",
    "vitest",
    "docker",
)
WORKLOAD = """import time

size = 24 * 1024 * 1024
buffer = bytearray(size)
for offset in range(0, size, 4096):
    buffer[offset] = 1
deadline = time.monotonic() + 3.0
while time.monotonic() < deadline:
    time.sleep(0.1)
print("peak-fixture-ran")
"""


def write_workload(home):
    script = home / "peak_workload.py"
    script.write_text(WORKLOAD)
    return script


def learning_snapshot(env, home):
    status = term.cli_json(env, home, "--json", "learning", "status")["result"]["Read"]
    rows = {}
    for profile in PROFILES:
        read = term.cli_json(
            env, home, "--json", "learning", "show", profile
        )["result"]["Read"]
        rows[profile] = read["rows"]
    return status, rows


def run_workload(env, home, python, script, job_id):
    result = term.run_cli(
        env,
        home,
        "run",
        "--id",
        job_id,
        "--mib",
        "64",
        "--",
        python,
        "-S",
        "-B",
        str(script),
        timeout=20,
    )
    assert result.returncode == 0, (result.returncode, result.stdout, result.stderr)
    assert "peak-fixture-ran" in result.stdout, result.stdout
    why = term.cli_json(env, home, "--json", "why", job_id)
    job = why["result"]["Job"]["job"]
    assert job["id"] == job_id, job
    assert job["bytes"] == RESERVED, job
    assert job["phase"] == {"Finished": 0}, job
    return job["ticket"]


def exercise_scan(home, python):
    env = term.env_for(home)
    env.pop("PUFFKIP_NO_PROCESS_SCAN", None)
    script = write_workload(home)
    with term.isolated_daemon(home, env):
        before = learning_snapshot(env, home)
        assert before[0]["mode"] == "observe", before
        assert all(not rows for rows in before[1].values()), before
        ticket = run_workload(env, home, python, script, JOB_ID)

        timeline = term.cli_json(env, home, "--json", "timeline", str(ticket))
        peak = timeline["peak_rss_bytes"]
        ratio = timeline["reserved_vs_peak_ratio"]
        assert timeline["ticket"] == ticket, timeline
        assert timeline["cancel"] is None, timeline
        assert timeline["reserved_bytes"] == RESERVED, timeline
        assert timeline["started_ms"] is not None, timeline
        assert timeline["ended_ms"] is not None, timeline
        assert timeline["run_ms"] is not None and timeline["run_ms"] >= 2800, timeline
        assert isinstance(peak, int) and TOUCHED <= peak < RESERVED, timeline
        assert isinstance(ratio, (int, float)) and ratio > 1.0, timeline
        assert abs(ratio - RESERVED / peak) <= 0.0005 + 1e-9, timeline

        report = term.cli_json(env, home, "--json", "performance", "--hours", "1")
        utility = report["utility"]
        assert utility["started"] == 1 and utility["successful"] == 1, utility
        assert utility["measured_peaks"] == 1, utility
        assert utility["peak_rss_bytes"] == peak, utility
        assert utility["over_reserved"] == 1 and utility["under_reserved"] == 0, utility

        after = learning_snapshot(env, home)
        assert after == before, (before, after)
        assert all(not rows for rows in after[1].values()), after

    with term.isolated_daemon(home, env):
        persisted = term.cli_json(env, home, "--json", "timeline", str(ticket))
        assert persisted["reserved_bytes"] == RESERVED, persisted
        assert persisted["peak_rss_bytes"] == peak, persisted
        assert abs(persisted["reserved_vs_peak_ratio"] - ratio) <= 1e-9, persisted
        report = term.cli_json(env, home, "--json", "performance", "--hours", "1")
        utility = report["utility"]
        assert utility["measured_peaks"] == 1, utility
        assert utility["peak_rss_bytes"] == peak, utility
    print("Unclassified Python peak timeline, ratio, performance and restart persistence: OK")


def exercise_no_scan(home, python):
    env = term.env_for(home)
    assert env.get("PUFFKIP_NO_PROCESS_SCAN") == "1", env
    script = write_workload(home)
    with term.isolated_daemon(home, env):
        before = learning_snapshot(env, home)
        ticket = run_workload(env, home, python, script, NO_SCAN_JOB_ID)
        timeline = term.cli_json(env, home, "--json", "timeline", str(ticket))
        assert timeline["ticket"] == ticket, timeline
        assert timeline["cancel"] is None, timeline
        assert timeline["reserved_bytes"] == RESERVED, timeline
        assert timeline["run_ms"] is not None and timeline["run_ms"] >= 2800, timeline
        assert timeline["peak_rss_bytes"] is None, timeline
        assert timeline["reserved_vs_peak_ratio"] is None, timeline

        report = term.cli_json(env, home, "--json", "performance", "--hours", "1")
        utility = report["utility"]
        assert utility["started"] == 1 and utility["successful"] == 1, utility
        assert utility["measured_peaks"] == 0, utility
        assert utility["peak_rss_bytes"] is None, utility

        after = learning_snapshot(env, home)
        assert after == before, (before, after)
        assert all(not rows for rows in after[1].values()), after
    print("No-scan unclassified workload leaves peak and ratio unknown: OK")


def exercise_disconnect(home, python):
    """Disconnect only our wrapper while the bounded child is still resident."""
    env = term.env_for(home)
    env.pop("PUFFKIP_NO_PROCESS_SCAN", None)
    workload = """import time
from pathlib import Path
buf = bytearray(b'x') * (24 * 1024 * 1024)
for _ in range(150):
    if Path("release").exists():
        break
    time.sleep(0.1)
Path("done").touch()
"""
    with term.isolated_daemon(home, env):
        proc = subprocess.Popen(
            [term.BINARY, "run", "--id", "lost", "--mib", "64", "--",
             python, "-S", "-c", workload], cwd=home, env=env,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
        )
        try:
            for _ in range(50):
                assert proc.poll() is None
                reading = term.run_cli(env, home, "doctor").stdout
                match = re.search(r"usage_ticket=1 cpu_bp=\S+ rss_bytes=(\d+)", reading)
                if match and int(match[1]) >= TOUCHED:
                    break
                time.sleep(0.15)
            else:
                raise AssertionError("no resident sample")
            proc.kill()
            proc.wait(timeout=3)
            for _ in range(30):
                report = term.cli_json(env, home, "--json", "timeline", "1")
                if report["peak_rss_bytes"]:
                    break
                time.sleep(0.1)
            assert (report["peak_rss_bytes"] or 0) >= TOUCHED, report
            job = term.cli_json(env, home, "--json", "why", "lost")["result"]["Job"]["job"]
            assert job["phase"] == "Uncertain", job
        finally:
            (home / "release").touch()
            term.stop_process(proc)
            for _ in range(30):
                if (home / "done").exists():
                    break
                time.sleep(0.1)
    print("Disconnected wrapper retains sampled RSS and uncertainty: OK")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="puffkip executable under test")
    args = parser.parse_args()
    term.BINARY = args.binary.resolve()
    python = str(Path(sys.executable).resolve())
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-peak-") as directory:
        root = Path(directory).resolve()
        scan_home = root / "scan"
        scan_home.mkdir(mode=0o700)
        exercise_scan(scan_home, python)
        noscan_home = root / "noscan"
        noscan_home.mkdir(mode=0o700)
        exercise_no_scan(noscan_home, python)
        lost = root / "disconnect"
        lost.mkdir(mode=0o700)
        exercise_disconnect(lost, python)


if __name__ == "__main__":
    main()
