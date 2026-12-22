"""Build, check and stage a native Puffkip archive. No installation or upload."""

import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import sys

sys.dont_write_bytecode = True
from release_assets import check_version

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "target/dist"
FILES = (
    "CHANGELOG.md",
    "LICENSE",
    "README.md",
    "THIRD_PARTY_LICENSES",
    "assets/puffkip.svg",
    "docs/CALIBRATION.md",
    "docs/COMPARISON.md",
    "docs/DESIGN.md",
    "docs/INTEGRATIONS.md",
    "docs/OPERATIONS.md",
    "docs/ROADMAP.md",
    "docs/THREAT_MODEL.md",
    "skills/puffkip/SKILL.md",
)


def build(target):
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    ))
    version = next(p["version"] for p in metadata["packages"] if p["name"] == "puffkip")
    check_version(version, (ROOT / "install.sh").read_bytes())
    rustc = subprocess.check_output(["rustc", "-vV"], text=True)
    host = next(line.split()[1] for line in rustc.splitlines() if line.startswith("host: "))
    home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    flags = [f"--remap-path-prefix={ROOT}=/puffkip", f"--remap-path-prefix={home}=/cargo"]
    env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS="\x1f".join(flags))
    env.pop("CARGO_BUILD_TARGET", None)
    env.setdefault("CARGO_BUILD_JOBS", "2")
    extra = []
    if target:
        toolchain = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
        if target.endswith("-linux-musl"):
            suffix = target.replace("-", "_")
            env.setdefault("CC_" + suffix, str(ROOT / "scripts/zig-musl-cc"))
            env.setdefault("AR_" + suffix, str(ROOT / "scripts/zig-musl-ar"))
        linker = toolchain / "lib/rustlib" / host / "bin/rust-lld"
        env["CARGO_TARGET_" + target.upper().replace("-", "_") + "_LINKER"] = str(linker)
        extra = ["--target", target]
    messages = subprocess.check_output(
        ["cargo", "build", "--release", "--locked", "--bin", "puffkip",
         "--target-dir", "target", "--message-format=json-render-diagnostics", *extra], env=env
    )
    targets = [Path(m["executable"]) for m in map(json.loads, messages.splitlines())
               if m.get("executable") and m["target"]["name"] == "puffkip"]
    if targets != [ROOT / "target" / (target or "") / "release/puffkip"]:
        raise ValueError("expected one native release build without a target override")
    binary = targets[0].read_bytes()
    if any(os.fsencode(path) in binary for path in (ROOT, home)):
        raise ValueError("binary includes local build paths")
    return version, target or host, binary


def pack(name, files):
    output = io.BytesIO()
    with gzip.GzipFile(fileobj=output, mode="wb", mtime=0) as compressed:
        with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
            for path, content in sorted(files.items()):
                entry = tarfile.TarInfo(f"{name}/{path}")
                entry.mode = 0o755 if path == "bin/puffkip" else 0o644
                entry.size = len(content)
                tar.addfile(entry, io.BytesIO(content))
    return output.getvalue()


def verify(data, name, files, version, directory, emulator=None):
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
        if tar.getnames() != [f"{name}/{p}" for p in sorted(files)]:
            raise ValueError("unexpected archive manifest")
        for entry in tar:
            path = entry.name.split("/", 1)[1]
            if not entry.isfile() or tar.extractfile(entry).read() != files[path]:
                raise ValueError(f"invalid archive entry {path}")
            dest = directory / path
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(files[path])
            dest.chmod(entry.mode)

    def cli(*args):
        return subprocess.run(
            ([emulator] if emulator else []) + [directory / "bin/puffkip", *args], cwd=directory,
            env={"HOME": str(directory), "PUFFKIP_HOME": str(directory), "PATH": str(directory / "bin")},
            capture_output=True, timeout=10, text=True, stdin=subprocess.DEVNULL,
        )

    result = cli("--version")
    if result.returncode or result.stdout.strip() != f"puffkip {version}":
        raise ValueError("packaged version mismatch")
    for command in ("daemon", "run", "mcp", "dashboard", "herdr", "adapters", "recover", "init", "service", "update", "uninstall", "rollback"):
        cli(command, "--help").check_returncode()
    frame = cli("top", "--demo", "--snapshot", "80x24")
    if frame.returncode or not all(text in frame.stdout for text in ("DEMO", "Puffkip", "Check jobs", "age 12 ms", "Swap", "external builds", f"daemon {version}")):
        raise ValueError("packaged demo failed")
    if emulator:
        # QEMU user-mode cannot faithfully exercise native process identity and IPC.
        return
    result = cli("run", "--mib", "0", "--", "/bin/sh", "-c",
                 'printf "%s" "$1"; exit 23', "fixture", "two words")
    if result.returncode != 23 or result.stdout != "two words":
        raise ValueError("packaged CLI lost argv or exit status")
    result = cli("run", "--mib", "1", "--", "/bin/echo", "unexpected")
    if result.returncode == 0 or result.stdout or not result.stderr:
        raise ValueError("scheduled work must fail closed without a daemon")


def main():
    os.chdir(ROOT)
    files = {path: Path(path).read_bytes() for path in FILES}
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", choices=["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"])
    parser.add_argument("--emulator", help="absolute path to the user-mode emulator for smoke tests")
    args = parser.parse_args()
    version, host, files["bin/puffkip"] = build(args.target)
    name = f"puffkip-{version}-{host}"
    data = pack(name, files)
    if data != pack(name, files):
        raise ValueError("non-deterministic archive")
    DIST.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        verify(data, name, files, version, Path(tmp), args.emulator)
    with tempfile.TemporaryDirectory(dir=DIST) as tmp:
        stage = Path(tmp)
        installer = stage / "install.sh"
        installer.write_bytes((ROOT / "install.sh").read_bytes())
        digest = stage / "install.sh.sha256"
        digest.write_text(hashlib.sha256(installer.read_bytes()).hexdigest() + "  install.sh\n", encoding="ascii")
        digest.replace(DIST / digest.name)
        installer.replace(DIST / installer.name)
        archive = stage / f"{name}.tar.gz"
        archive.write_bytes(data)
        checksum = stage / f"{archive.name}.sha256"
        line = f"{hashlib.sha256(data).hexdigest()}  {archive.name}"
        checksum.write_text(line + "\n", encoding="ascii")
        archive.replace(DIST / archive.name)
        checksum.replace(DIST / checksum.name)
        print(line)


if __name__ == "__main__":
    main()
