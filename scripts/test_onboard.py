"""One temporary HOME, a fake Cellar and an offline archive. No real manager."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

sys.dont_write_bytecode = True
from test_install import artifact, ROOT
from test_origin import CLI, daemon


def snapshot(home):
    return {str(p.relative_to(home)): (p.lstat().st_mode, os.readlink(p) if p.is_symlink()
            else hashlib.sha256(p.read_bytes()).digest() if p.is_file() else None)
            for p in home.rglob("*")}


def test(home):
    home.mkdir(mode=0o700)
    prefix = home / "example brew"
    tools = prefix / "bin"
    tools.mkdir(parents=True)
    env = dict(PATH=f"{tools}:/usr/bin:/bin", HOME=str(home), TMPDIR=str(home),
               PUFFKIP_NO_PROCESS_SCAN="1", HOMEBREW_PREFIX=str(prefix))
    for name in ("brew", "launchctl", "systemctl", "curl"):
        tool = tools / name
        tool.write_text('#!/bin/sh\necho invoked >> "$HOME/unexpected"\nexit 99\n')
        tool.chmod(0o700)

    def invoke(*args, ok=True):
        result = sp.run(args, cwd=home, env=env, capture_output=True, timeout=40, text=True)
        assert (result.returncode == 0) == ok, (args, result.stderr, result.stdout)
        return result.stdout

    def preview(binary, *args, conflict=False):
        before = snapshot(home)
        report = json.loads(invoke(binary, "onboard", "--json", "--dry-run", *args,
                                   ok=not conflict))
        assert report["preview"] and report["conflict"] == conflict, report
        assert snapshot(home) == before
        return report

    target = {("Darwin", "arm64"): "aarch64-apple-darwin",
              ("Linux", "x86_64"): "x86_64-unknown-linux-musl",
              ("Linux", "aarch64"): "aarch64-unknown-linux-musl"}[(os.uname().sysname, os.uname().machine)]
    archive = artifact(home, CLI, target)
    install = ["/bin/sh", ROOT / "install.sh", "--from", archive]
    entry = home / ".local/bin/puffkip"
    assert preview(CLI)["owner"] == "standalone"
    invoke(*install)
    assert preview(entry)["owner"] == "release"
    defs = (["Library/LaunchAgents/io.puffkip.daemon.plist", "Library/LaunchAgents/io.puffkip.schedule.plist"]
            if sys.platform == "darwin" else [".config/systemd/user/io.puffkip.daemon.service",
                                             ".config/systemd/user/io.puffkip.schedule.timer"])
    # mkdir(parents=True, mode=...) leaves intermediate directories at
    # the caller's umask. Build this private tree one component at a time.
    directory = home
    for part in Path(defs[0]).parent.parts:
        directory /= part
        directory.mkdir(mode=0o700, exist_ok=True)
    for filename in defs:
        file = home / filename
        assert file.parent == directory
        file.write_text("foreign definition")
        report = preview(entry, conflict=True)
        assert "unverified" in (report["service"], report["updates"]), report
        assert file.read_text() == "foreign definition"
        file.unlink()
    # Even absent definitions must not make an unsafe parent trustworthy.
    directory.chmod(0o775)
    try:
        assert preview(entry, conflict=True)["updates"] == "unverified"
    finally:
        directory.chmod(0o700)
    assert preview(entry)["updates"] == "off"
    invoke(*install)
    assert preview(entry, "--to", "homebrew")["owner"] == "release"
    assert not (home / ".agents").exists()
    with daemon(entry, env, home):
        invoke(entry, "run", "--id", "example", "--mib", "10485760", "--", "/usr/bin/true", ok=False)
        host = json.loads(invoke(entry, "status", "--json"))["host"]
        assert "Rejected" in invoke(entry, "why", "example", "--json")
    db = home / ".puffkip/puffkip.db"
    data = db.read_bytes()
    # A foreign executable must block setup and a second install, even through a symlink.
    foreign = home / "other tool"
    foreign.write_text("#!/bin/sh\nexit 98\n")
    foreign.chmod(0o700)
    link = tools / "puffkip"
    link.symlink_to(foreign)
    assert preview(entry, "--to", "homebrew", conflict=True)["competitors"]
    before = snapshot(home)
    invoke(entry, "init", "--auto", "--yes", ok=False)
    invoke(entry, "update", "--from", archive, ok=False)
    invoke(*install, ok=False)
    assert snapshot(home) == before
    link.unlink()
    invoke(entry, "uninstall", "--yes")
    assert not entry.exists() and db.read_bytes() == data

    # Simulate the owning package manager's install and link operations.
    keg = prefix / "Cellar/puffkip/0.24.1"
    (keg / "bin").mkdir(parents=True)
    (keg / "INSTALL_RECEIPT.json").write_text("{}")
    shutil.copy2(CLI, keg / "bin/puffkip")
    opt = prefix / "opt/puffkip"
    opt.parent.mkdir()
    opt.symlink_to(keg)
    link.symlink_to(opt / "bin/puffkip")
    report = preview(link, "--to", "release")
    assert report["owner"] == "homebrew" and report["updates"] == "off", report
    before = snapshot(home)
    for args in (["update"], ["rollback"], ["uninstall", "--yes"],
                 ["updates", "enable", "--mode", "apply", "--yes"]):
        invoke(link, *args, ok=False)
    invoke(*install, ok=False)
    assert snapshot(home) == before
    for _ in range(2):
        invoke(link, "shims", "enable", "standard", "--yes")
    assert preview(link)["shims"] == "standard"
    shim = home / ".local/share/puffkip/shims/pnpm"
    assert os.readlink(shim) == str(opt / "bin/puffkip")
    assert not (home / ".agents").exists()
    # A broken opt link during an interrupted upgrade is not a clean install.
    opt.unlink()
    preview(keg / "bin/puffkip", conflict=True)
    invoke(*install, ok=False)
    opt.symlink_to(keg)
    assert preview(link)["owner"] == "homebrew"
    preview(link, "--detach")
    before = snapshot(home)
    invoke(link, "onboard", "--detach")
    assert snapshot(home) == before
    invoke(link, "onboard", "--detach", "--yes")
    assert not shim.is_symlink() and link.exists()
    link.unlink()
    opt.unlink()
    shutil.rmtree(keg)
    invoke(*install)
    assert preview(entry)["owner"] == "release"
    assert db.read_bytes() == data
    with daemon(entry, env, home):
        assert json.loads(invoke(entry, "status", "--json"))["host"] == host
        assert "Rejected" in invoke(entry, "why", "example", "--json")
    invoke(entry, "uninstall", "--yes")
    assert db.exists() and foreign.read_text().endswith("exit 98\n")
    assert not (home / "unexpected").exists()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        test(Path(tmp).resolve() / "owner & test")
    print("Release to simulated Cellar and back, conflict, interrupted link, private identity and history passed")
