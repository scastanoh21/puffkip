"""Offline rollback fence. Optional second argument is an actual 0.10 binary."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
from test_origin import CLI, OLD, daemon


def test(home):
    env = dict(PATH="/usr/bin:/bin", SHELL="/bin/bash", HOME=str(home), PUFFKIP_NO_PROCESS_SCAN="1")
    entry = home / ".local/bin/puffkip"
    root = home / ".local/opt/puffkip"
    # The installer owns every component, including intermediate parents.
    for directory in (home / ".local", entry.parent, root.parent, root):
        directory.mkdir(mode=0o700)
        assert directory.stat().st_mode & 0o777 == 0o700
    previous = root / "previous"
    for src, version, link in [(CLI, "0.24.0", entry), (OLD, "0.10.0", previous)]:
        digest = hashlib.sha256(src.read_bytes()).hexdigest()
        target = root / f"puffkip-{version}-{digest}"
        shutil.copy2(src, target)
        link.symlink_to(target)

    def cli(*args):
        return sp.check_output([entry, *args], env=env, cwd=home, timeout=30, text=True)

    cli("policy", "set", "--adaptive", "--max-active", "3", "--cpu-high", "88",
        "--backfill-mib", "33", "--fair", "--yes")
    policy = home / ".puffkip/policy.json"
    before = (entry.readlink(), previous.readlink(), policy.read_bytes())
    result = sp.run([entry, "rollback"], env=env, cwd=home, capture_output=True, timeout=30)
    assert result.returncode and b"--no-fair" in result.stderr, result
    assert (entry.readlink(), previous.readlink(), policy.read_bytes()) == before
    cli("policy", "set", "--no-fair", "--yes")
    expected = json.loads(before[2])
    del expected["fairness"]
    assert json.loads(policy.read_bytes()) == expected
    cli("shims", "enable", "standard", "--shell", "bash", "--yes")
    npx = home / ".local/share/puffkip/shims/npx"
    result = sp.run([entry, "rollback"], env=env, cwd=home, capture_output=True, timeout=30)
    assert result.returncode and b"npx" in result.stderr, result
    assert (entry.readlink(), previous.readlink()) == before[:2] and npx.is_symlink()
    npx.unlink()
    cli("integrations", "enable", "claude", "--hooks", "--yes")
    hooks = home / ".claude/settings.json"
    assert hooks.is_file()
    result = sp.run([entry, "rollback"], env=env, cwd=home, capture_output=True, timeout=30)
    assert result.returncode and b"Rollback blocked. Versions before 0.23 cannot read agent hooks." in result.stderr, result
    assert b"puffkip integrations disable all --hooks --yes and retry rollback." in result.stderr, result
    assert (entry.readlink(), previous.readlink()) == before[:2] and hooks.is_file()
    cli("integrations", "disable", "all", "--hooks", "--yes")
    assert not hooks.exists()
    # A pre-extension binary would reject a manifest with either new key.
    old = previous.readlink()
    pre_extension = root / old.name.replace("0.10.0", "0.23.1")
    if not pre_extension.exists():
        shutil.copy2(old, pre_extension)
    previous.unlink()
    previous.symlink_to(pre_extension)
    for name in ("pi", "omp"):
        cli("integrations", "enable", name, "--hooks", "--yes")
        result = sp.run([entry, "rollback"], env=env, cwd=home, capture_output=True, timeout=30)
        assert result.returncode and b"Pi and OMP" in result.stderr, result
        assert entry.readlink() == before[0]
        cli("integrations", "disable", name, "--hooks", "--yes")
    previous.unlink()
    previous.symlink_to(old)
    cli("rollback")
    assert (entry.readlink(), previous.readlink()) == (before[1], before[0])
    if CLI != OLD:
        assert "0.10.0" in cli("--version")
    with daemon(entry, env, home):
        assert json.loads(cli("policy", "show", "--live", "--json"))["values"]["policy"] == expected


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        test(Path(tmp).resolve())
    print("Offline rollback fence, explicit removal and startup OK. Real 0.10 =", CLI != OLD)
