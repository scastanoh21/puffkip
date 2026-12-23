"""Black-box update checks with a temporary HOME and a fake curl. No network or services."""
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
from package import ROOT, pack

BINARY = ROOT / "target/debug/puffkip"
CURRENT = "0.23.1"
NEWER = "{}.{}.{}".format(*CURRENT.split(".")[:2], int(CURRENT.split(".")[2]) + 1)
API = "https://api.github.com/repos/scastanoh21/puffkip/releases/latest"
DOWNLOAD = "https://github.com/scastanoh21/puffkip/releases/download"
GH_TOKEN = "fixture-gh-token-must-not-appear"
GITHUB_TOKEN = "fixture-github-token-must-not-appear"


def quote(value):
    return shlex.quote(str(value))


def snapshot(path):
    if not path.exists():
        return None
    entries = []
    for item in sorted(path.rglob("*"), key=lambda p: p.relative_to(path).as_posix()):
        rel = item.relative_to(path).as_posix()
        mode = stat.S_IMODE(item.lstat().st_mode)
        if item.is_symlink():
            entries.append((rel, "link", os.readlink(item)))
        elif item.is_dir():
            entries.append((rel, "dir", mode))
        else:
            entries.append((rel, "file", mode, hashlib.sha256(item.read_bytes()).digest()))
    return entries


def archive_target():
    host = os.uname()
    targets = {
        ("Darwin", "arm64"): "aarch64-apple-darwin",
        ("Linux", "x86_64"): "x86_64-unknown-linux-musl",
        ("Linux", "aarch64"): "aarch64-unknown-linux-musl",
        ("Linux", "arm64"): "aarch64-unknown-linux-musl",
    }
    key = (host.sysname, host.machine)
    assert key in targets, f"unsupported update fixture host: {key}"
    return targets[key]


class Fixture:
    def __init__(self, root):
        self.root = root
        self.root.mkdir(mode=0o700)
        self.home = root / "home"
        self.home.mkdir(mode=0o700)
        (self.home / "marker").write_text("untouched\n")
        self.tmp = root / "tmp"
        self.tmp.mkdir(mode=0o700)
        self.fixtures = root / "fixtures"
        self.fixtures.mkdir()
        self.downloads = self.fixtures / "downloads"
        self.downloads.mkdir()
        self.release = self.fixtures / "release.json"
        self.fail_file = self.fixtures / "fail"
        self.requests = root / "requests.log"
        self.managers = root / "managers.log"
        self.activity = root / "activity.log"
        self.tools = root / "tools"
        self.tools.mkdir()
        self.target = archive_target()
        self.write_curl()
        self.write_tools()
        for name in ("launchctl", "systemctl", "gh"):
            path = self.tools / name
            path.write_text(
                "#!/bin/sh\n"
                f"printf '%s %s\\n' {quote(name)} \"$*\" >> {quote(self.managers)}\n"
                "printf '%s %s\\n' \"${GH_TOKEN:-}\" \"${GITHUB_TOKEN:-}\" >&2\n"
                "exit 97\n"
            )
            path.chmod(0o700)
        self.env = {
            "HOME": str(self.home),
            "PATH": f"{self.tools}:/usr/bin:/bin",
            "TMPDIR": str(self.tmp),
            "LANG": "C",
            "LC_ALL": "C",
            "GH_TOKEN": GH_TOKEN,
            "GITHUB_TOKEN": GITHUB_TOKEN,
        }

    def write_curl(self):
        path = self.tools / "curl"
        path.write_text(
            "#!/bin/sh\n"
            "set -u\n"
            f"printf '%s\\n' \"$*\" >> {quote(self.requests)}\n"
            "out=\n"
            "url=\n"
            "while [ \"$#\" -gt 0 ]; do\n"
            "  case \"$1\" in\n"
            "    -o|--output) out=$2; shift 2 ;;\n"
            "    --output=*) out=${1#--output=}; shift ;;\n"
            "    -o*) out=${1#-o}; shift ;;\n"
            "    --url) url=$2; shift 2 ;;\n"
            "    -H|--header|-A|--user-agent|--proto|--proto-redir|--connect-timeout|--max-time|-m|--retry|--retry-delay|--max-redirs|--max-filesize|-w|--write-out|-X|--request)\n"
            "      shift 2 ;;\n"
            "    http://*|https://*) url=$1; shift ;;\n"
            "    *) shift ;;\n"
            "  esac\n"
            "done\n"
            "mode=\n"
            f"if [ -f {quote(self.fail_file)} ]; then mode=$(cat {quote(self.fail_file)}); fi\n"
            "is_meta=0\n"
            "is_dl=0\n"
            "case \"$url\" in\n"
            "  */releases/download/*) is_dl=1 ;;\n"
            "  */releases/latest*) is_meta=1 ;;\n"
            "esac\n"
            # Exercise stderr token suppression for anonymous release metadata.
            "if [ \"$is_meta\" = 1 ]; then\n"
            "  if [ -n \"${GITHUB_TOKEN:-}\" ]; then printf '%s\\n' \"$GITHUB_TOKEN\" >&2; fi\n"
            "  if [ -n \"${GH_TOKEN:-}\" ]; then printf '%s\\n' \"$GH_TOKEN\" >&2; fi\n"
            "fi\n"
            "failed=0\n"
            "case \"$mode\" in\n"
            "  all) failed=1 ;;\n"
            "  metadata) [ \"$is_meta\" = 1 ] && failed=1 ;;\n"
            "  download) [ \"$is_dl\" = 1 ] && failed=1 ;;\n"
            "esac\n"
            "if [ \"$failed\" = 1 ]; then\n"
            "  printf 'curl: (6) Could not resolve host: api.github.com\\n' >&2\n"
            "  exit 6\n"
            "fi\n"
            "if [ -z \"$url\" ]; then\n"
            "  printf 'fake curl: missing URL\\n' >&2\n"
            "  exit 2\n"
            "fi\n"
            "src=\n"
            "case \"$url\" in\n"
            "  */releases/latest*)\n"
            "    case \"$url\" in\n"
            "      */download/*) ;;\n"
            f"      *) src={quote(self.release)} ;;\n"
            "    esac ;;\n"
            "esac\n"
            "if [ -z \"$src\" ]; then\n"
            "  base=${url%%\\?*}\n"
            "  base=${base##*/}\n"
            f"  src={quote(self.downloads)}/\"$base\"\n"
            "fi\n"
            "if [ ! -f \"$src\" ]; then\n"
            "  printf 'curl: (22) The requested URL returned error: 404\\n' >&2\n"
            "  exit 22\n"
            "fi\n"
            "if [ -n \"$out\" ] && [ \"$out\" != - ]; then\n"
            "  cp \"$src\" \"$out\"\n"
            "else\n"
            "  cat \"$src\"\n"
            "fi\n"
        )
        path.chmod(0o700)

    def write_tools(self):
        real = {name: shutil.which(name) for name in
                ("tar", "chmod", "gzip", "sha256sum", "shasum")}
        for name in ("tar", "chmod", "gzip"):
            command = real[name]
            if command is None:
                continue
            self.tool_wrapper(name, f"exec {quote(command)} \"$@\"\n")
        if real["sha256sum"] is not None:
            fallback = f"exec {quote(real['sha256sum'])} \"$@\"\n"
        else:
            assert real["shasum"] is not None
            fallback = f"exec {quote(real['shasum'])} -a 256 \"$@\"\n"
        self.tool_wrapper("sha256sum", fallback)
        if real["shasum"] is not None:
            self.tool_wrapper("shasum", f"exec {quote(real['shasum'])} \"$@\"\n")

    def tool_wrapper(self, name, body):
        path = self.tools / name
        path.write_text(
            "#!/bin/sh\n"
            f"printf '%s %s\\n' {quote(name)} \"$*\" >> {quote(self.activity)}\n"
            + body
        )
        path.chmod(0o700)

    def set_release(self, tag, draft=False, prerelease=False):
        self.release.write_text(json.dumps({
            "tag_name": tag, "draft": draft, "prerelease": prerelease,
        }))

    def set_release_raw(self, raw):
        self.release.write_text(raw)

    def set_fail(self, mode=None):
        if mode is None:
            if self.fail_file.exists():
                self.fail_file.unlink()
        else:
            self.fail_file.write_text(mode)

    def install_existing(self):
        local = self.home / ".local"
        root = local / "opt" / "puffkip"
        for path in (local, local / "bin", local / "opt", root):
            path.mkdir(mode=0o700)
        data = BINARY.read_bytes()
        binary = root / f"puffkip-{CURRENT}-{hashlib.sha256(data).hexdigest()}"
        binary.write_bytes(data)
        binary.chmod(0o700)
        link = local / "bin" / "puffkip"
        link.symlink_to(binary)

    def stage_release(self, version, checksum, data=None):
        name = f"puffkip-{version}-{self.target}"
        filename = name + ".tar.gz"
        if data is None:
            probe = (
                "#!/bin/sh\n"
                f"if [ \"$1\" = --version ]; then printf 'puffkip {version}\\n'; exit 0; fi\n"
                "exit 1\n"
            ).encode()
            data = pack(name, {"bin/puffkip": probe})
        (self.downloads / filename).write_bytes(data)
        digest = hashlib.sha256(data).hexdigest()
        if checksum == "valid":
            line = f"{digest}  {filename}\n"
        elif checksum == "mismatch":
            line = f"{'0' * 64}  {filename}\n"
        else:
            line = checksum
        (self.downloads / (filename + ".sha256")).write_text(line)
        return filename

    def cli(self, *args, ok=None):
        if self.requests.exists():
            self.requests.unlink()
        if self.activity.exists():
            self.activity.unlink()
        result = subprocess.run(
            [str(self.home / ".local/bin/puffkip" if (self.home / ".local/bin/puffkip").is_symlink() else BINARY), *args], cwd=self.home, env=self.env,
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=25,
        )
        output = result.stdout + result.stderr
        assert GH_TOKEN not in output, (args, output)
        assert GITHUB_TOKEN not in output, (args, output)
        if self.requests.exists():
            log = self.requests.read_text()
            assert GH_TOKEN not in log, (args, log)
            assert GITHUB_TOKEN not in log, (args, log)
            assert "install.sh" not in log, (args, log)
        if ok is not None:
            assert (result.returncode == 0) == ok, (
                args, result.returncode, result.stdout, result.stderr,
            )
        return result

    def calls(self):
        if not self.requests.exists():
            return []
        return [line for line in self.requests.read_text().splitlines() if line]

    def activity_calls(self):
        if not self.activity.exists():
            return []
        return [line for line in self.activity.read_text().splitlines() if line]

    def assert_untouched(self, before_home, before_tmp=None, metadata_only=True):
        assert snapshot(self.home) == before_home
        if before_tmp is not None:
            assert snapshot(self.tmp) == before_tmp
        assert not self.managers.exists()
        if metadata_only:
            for call in self.calls():
                assert API in call and "/download/" not in call, call


def check_json(result):
    value = json.loads(result.stdout)
    assert set(value) == {"current", "latest", "available"}, value
    assert value["current"] == CURRENT, value
    assert isinstance(value["latest"], str), value
    assert isinstance(value["available"], bool), value
    return value


def test_check(fixture):
    before_home = snapshot(fixture.home)
    before_tmp = snapshot(fixture.tmp)
    fixture.set_release("v0.24.0")
    result = fixture.cli("update", "--check", "--json", ok=True)
    assert check_json(result) == {"current": CURRENT, "latest": "0.24.0", "available": True}
    calls = fixture.calls()
    assert len(calls) == 1 and API in calls[0], calls
    fixture.assert_untouched(before_home, before_tmp)

    fixture.set_release("v" + CURRENT)
    result = fixture.cli("update", "--check", "--json", ok=True)
    assert check_json(result) == {"current": CURRENT, "latest": CURRENT, "available": False}
    fixture.assert_untouched(before_home, before_tmp)

    fixture.set_release("v0.5.9")
    result = fixture.cli("update", "--check", "--json", ok=True)
    assert check_json(result) == {"current": CURRENT, "latest": "0.5.9", "available": False}
    fixture.assert_untouched(before_home, before_tmp)

    # An explicit version is compared locally, without a release lookup.
    fixture.set_fail("all")
    for version, latest, available in ((NEWER, NEWER, True), (CURRENT, CURRENT, False),
                                       ("0.5.9", "0.5.9", False)):
        result = fixture.cli("update", "--check", "--version", version, "--json", ok=True)
        assert check_json(result) == {
            "current": CURRENT, "latest": latest, "available": available,
        }
        assert fixture.calls() == []
        fixture.assert_untouched(before_home, before_tmp)
    fixture.set_fail(None)

    for bad in ("latest", "1.2", "1.2.3.4", "0.21.0-rc1", "../0.24.0", "v", "0.24.0 "):
        fixture.set_release("v0.24.0")
        result = fixture.cli("update", "--check", "--version", bad, "--json", ok=False)
        assert (result.stdout + result.stderr).strip()
        fixture.assert_untouched(before_home, before_tmp)


def test_invalid_releases(fixture):
    before_home = snapshot(fixture.home)
    before_tmp = snapshot(fixture.tmp)
    invalid = [
        {"tag_name": "v0.24.0", "draft": True, "prerelease": False},
        {"tag_name": "v0.24.0", "draft": False, "prerelease": True},
        {"tag_name": "V0.24.0", "draft": False, "prerelease": False},
        {"tag_name": "v01.7.0", "draft": False, "prerelease": False},
        {"tag_name": "v0.7", "draft": False, "prerelease": False},
        {"tag_name": "v0.24.0.1", "draft": False, "prerelease": False},
        {"tag_name": "v0.24.0-rc1", "draft": False, "prerelease": False},
        {"tag_name": "vnext", "draft": False, "prerelease": False},
        {"tag_name": "", "draft": False, "prerelease": False},
        {"tag_name": 7, "draft": False, "prerelease": False},
        {"draft": False, "prerelease": False},
        {"tag_name": "v0.24.0", "draft": "false", "prerelease": False},
        {"tag_name": "v0.24.0", "draft": False},
    ]
    for release in invalid:
        fixture.set_release_raw(json.dumps(release))
        for args in (("update", "--check", "--json"), ("update",)):
            result = fixture.cli(*args, ok=False)
            assert (result.stdout + result.stderr).strip(), (release, args)
            fixture.assert_untouched(before_home, before_tmp)

    for raw in ("", "{not json", "[]", '{"tag_name":'):
        fixture.set_release_raw(raw)
        for args in (("update", "--check", "--json"), ("update",)):
            result = fixture.cli(*args, ok=False)
            assert (result.stdout + result.stderr).strip(), (raw, args)
            fixture.assert_untouched(before_home, before_tmp)


def test_network_errors(fixture):
    before_home = snapshot(fixture.home)
    before_tmp = snapshot(fixture.tmp)

    fixture.set_release("v0.24.0")
    fixture.set_fail("metadata")
    for args in (("update", "--check", "--json"), ("update",)):
        result = fixture.cli(*args, ok=False)
        assert (result.stdout + result.stderr).strip()
        fixture.assert_untouched(before_home, before_tmp)
        assert len(fixture.calls()) == 1

    fixture.set_fail(None)
    fixture.release.unlink()
    for args in (("update", "--check", "--json"), ("update",)):
        fixture.cli(*args, ok=False)
        fixture.assert_untouched(before_home, before_tmp)

    fixture.install_existing()
    before_home = snapshot(fixture.home)
    before_tmp = snapshot(fixture.tmp)
    fixture.set_release("v" + NEWER)
    filename = fixture.stage_release(NEWER, "valid")
    archive_url = f"{DOWNLOAD}/v{NEWER}/{filename}"
    fixture.set_fail("download")
    fixture.cli("update", ok=False)
    calls = fixture.calls()
    assert len(calls) >= 2 and API in calls[0], calls
    assert any(archive_url in c for c in calls), calls
    assert all("install.sh" not in c for c in calls), calls
    fixture.assert_untouched(before_home, metadata_only=False)

    fixture.set_fail(None)
    (fixture.downloads / (filename + ".sha256")).unlink()
    fixture.cli("update", ok=False)
    calls = fixture.calls()
    assert any(archive_url + ".sha256" in c for c in calls), calls
    assert all("install.sh" not in c for c in calls), calls
    assert fixture.activity_calls() == [], fixture.activity_calls()
    fixture.assert_untouched(before_home, metadata_only=False)

    (fixture.downloads / filename).unlink()
    fixture.cli("update", ok=False)
    calls = fixture.calls()
    assert any(archive_url in c for c in calls), calls
    assert all("install.sh" not in c for c in calls), calls
    assert fixture.activity_calls() == [], fixture.activity_calls()
    fixture.assert_untouched(before_home, metadata_only=False)


def test_update_skip(fixture):
    before_home = snapshot(fixture.home)
    before_tmp = snapshot(fixture.tmp)
    for tag in ("v" + CURRENT, "v0.5.9"):
        fixture.set_release(tag)
        fixture.cli("update", ok=True)
        calls = fixture.calls()
        assert len(calls) == 1 and API in calls[0], calls
        fixture.assert_untouched(before_home, before_tmp)


def test_update_checksums(fixture):
    fixture.install_existing()
    before_home = snapshot(fixture.home)
    before_tmp = snapshot(fixture.tmp)
    fixture.set_release("v" + NEWER)
    filename = fixture.stage_release(NEWER, "mismatch")
    archive_url = f"{DOWNLOAD}/v{NEWER}/{filename}"
    result = fixture.cli("update", ok=False)
    text = (result.stdout + result.stderr).lower()
    assert any(word in text for word in ("checksum", "sha-256", "sha256")), text
    calls = fixture.calls()
    assert len(calls) == 3 and API in calls[0], calls
    assert any(archive_url in c for c in calls), calls
    assert any(archive_url + ".sha256" in c for c in calls), calls
    assert all("/releases/latest/download" not in c for c in calls), calls
    assert all("install.sh" not in c for c in calls), calls
    activity = fixture.activity_calls()
    assert activity and all(line.startswith(("sha256sum ", "shasum ")) for line in activity), activity
    fixture.assert_untouched(before_home, before_tmp, metadata_only=False)

    fixture.stage_release(NEWER, "not a checksum\n")
    fixture.cli("update", ok=False)
    activity = fixture.activity_calls()
    assert activity and all(line.startswith(("sha256sum ", "shasum ")) for line in activity), activity
    fixture.assert_untouched(before_home, before_tmp, metadata_only=False)

    fixture.stage_release(NEWER, "valid", data=b"not a tar archive\n")
    result = fixture.cli("update", ok=False)
    assert (result.stdout + result.stderr).strip()
    calls = fixture.calls()
    assert len(calls) == 3 and API in calls[0], calls
    assert any(archive_url in c for c in calls), calls
    assert any(archive_url + ".sha256" in c for c in calls), calls
    assert all("install.sh" not in c for c in calls), calls
    activity = fixture.activity_calls()
    assert any(line.startswith("tar ") for line in activity), activity
    assert not any(line.startswith("chmod ") for line in activity), activity
    fixture.assert_untouched(before_home, before_tmp, metadata_only=False)


def run(root):
    test_check(Fixture(root / "check"))
    test_invalid_releases(Fixture(root / "invalid"))
    test_network_errors(Fixture(root / "network"))
    test_update_skip(Fixture(root / "skip"))
    test_update_checksums(Fixture(root / "checksum"))
    print("Update checks, latest skip, pinned archive verification and token suppression passed")


if __name__ == "__main__":
    assert BINARY.is_file(), BINARY
    with tempfile.TemporaryDirectory(prefix="puffkip-updates-") as directory:
        run(Path(directory))
