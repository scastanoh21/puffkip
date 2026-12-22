#!/usr/bin/env python3
"""Isolated black-box agent PATH and Herdr check coverage.

Runs an explicit Puffkip binary against temporary homes and fake executables.
No real agents, daemon, SSH or live host state are used.
"""
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BINARY = ROOT / "target/debug/puffkip"
STANDARD = ["pnpm", "cargo", "tsc", "vite", "vitest", "docker", "docker-compose"]
EXTENDED = [*STANDARD, "node", "rustc"]
POLYGLOT = ["npm", "yarn", "bun", "go", "npx"]
MANAGED = [*EXTENDED, *POLYGLOT]
AGENT = "codex"
TIMEOUT = 20

FAKE_CODEX = f"""#!/bin/sh
printf 'bin=<fake-codex>\\n'
printf 'name=<%s>\\n' "${{0##*/}}"
printf 'cwd=<%s>\\n' "$PWD"
printf 'agent=<%s>\\n' "${{PUFFKIP_LAUNCHED_AGENT:-unset}}"
printf 'env=<%s>\\n' "${{COVERAGE_PASSTHROUGH:-unset}}"
printf 'path=<%s>\\n' "$PATH"
for tool in {" ".join(STANDARD)}; do
  where=$(command -v "$tool" 2>/dev/null || printf 'missing')
  printf 'tool=%s where=<%s>\\n' "$tool" "$where"
done
for arg in "$@"; do
  printf 'arg=<%s>\\n' "$arg"
done
printf 'err=<%s>\\n' 'fake codex stderr with spaces' >&2
if [ -n "${{COVERAGE_SENTINEL:-}}" ]; then
  printf 'ran\\n' > "$COVERAGE_SENTINEL"
fi
exit "${{COVERAGE_EXIT:-0}}"
"""

MOCK_HC = """#!/bin/sh
printf 'hc0=<%s>\\n' "$0"
for arg in "$@"; do
  printf 'arg=<%s>\\n' "$arg"
done
printf 'err=<mock hc stderr>\\n' >&2
exit "${HC_EXIT:-0}"
"""


def resolve_binary():
    if len(sys.argv) > 1:
        binary = Path(sys.argv[1]).resolve()
    else:
        binary = DEFAULT_BINARY.resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(
            f"missing executable {binary}; pass an explicit puffkip binary argument"
        )
    return binary


def clean_env(home, path_dirs, **extra):
    tmp = home / "tmp"
    tmp.mkdir(mode=0o700, exist_ok=True)
    env = {
        "HOME": str(home),
        "PATH": os.pathsep.join(str(path) for path in path_dirs),
        "TMPDIR": str(tmp),
        "PUFFKIP_NO_PROCESS_SCAN": "1",
        "NO_COLOR": "1",
    }
    env.update({key: str(value) for key, value in extra.items()})
    return env


def run_command(args, home, env, cwd=None, timeout=TIMEOUT):
    return subprocess.run(
        [str(arg) for arg in args],
        cwd=str(cwd if cwd is not None else home),
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="surrogateescape",
        timeout=timeout,
    )


def expect_ok(result, label):
    assert result.returncode == 0, (
        f"{label} exited {result.returncode}\n"
        f"stdout: {result.stdout!r}\nstderr: {result.stderr!r}"
    )


def write_executable(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body)
    path.chmod(0o755)


def assert_enabled_shims(managed, binary, expected):
    assert managed.is_dir(), f"missing managed shim directory {managed}"
    for tool in expected:
        link = managed / tool
        assert link.is_symlink(), f"{link} is not a symlink"
        assert link.exists(), f"{link} is a broken symlink"
        assert link.resolve() == binary, (
            f"{link} -> {link.resolve()}, expected {binary}"
        )
    for tool in set(MANAGED) - set(expected):
        assert not os.path.lexists(managed / tool), (
            f"unexpected managed shim {managed / tool}"
        )


def assert_enabled_standard_shims(managed, binary):
    assert_enabled_shims(managed, binary, [*STANDARD, "npx"])


def parse_fake_codex(
    result,
    *,
    cwd,
    env_value,
    expected_path,
    args,
    exit_code,
    managed,
    binary,
):
    assert result.returncode == exit_code, (
        f"fake codex exited {result.returncode}, expected {exit_code}\n"
        f"stdout: {result.stdout!r}\nstderr: {result.stderr!r}"
    )
    lines = result.stdout.splitlines()
    expected_lines = 6 + len(STANDARD) + len(args)
    assert len(lines) == expected_lines, (lines, expected_lines)
    assert lines[0] == "bin=<fake-codex>", lines
    assert lines[1] == "name=<codex>", lines
    assert lines[2] == f"cwd=<{cwd}>", lines
    assert lines[3] == "agent=<codex>", lines
    assert lines[4] == f"env=<{env_value}>", lines
    assert lines[5].startswith("path=<") and lines[5].endswith(">"), lines[5]
    actual_path = lines[5][len("path=<") : -1].split(os.pathsep)
    assert actual_path == [str(path) for path in expected_path], (
        actual_path,
        expected_path,
    )
    tools = {}
    for line in lines[6 : 6 + len(STANDARD)]:
        assert line.startswith("tool=") and " where=<" in line and line.endswith(">"), line
        name, _, rest = line.partition(" where=<")
        tools[name[len("tool=") :]] = rest[:-1]
    assert tools == {tool: str(managed / tool) for tool in STANDARD}, tools
    actual_args = []
    for line in lines[6 + len(STANDARD) :]:
        assert line.startswith("arg=<") and line.endswith(">"), line
        actual_args.append(line[len("arg=<") : -1])
    assert actual_args == args, (actual_args, args)
    assert result.stderr == "err=<fake codex stderr with spaces>\n", result.stderr
    assert_enabled_standard_shims(managed, binary)


def parse_mock_hc(result, *, exit_code, args):
    assert result.returncode == exit_code, (
        f"mock hc exited {result.returncode}, expected {exit_code}\n"
        f"stdout: {result.stdout!r}\nstderr: {result.stderr!r}"
    )
    lines = result.stdout.splitlines()
    assert len(lines) == 1 + len(args), (lines, args)
    assert lines[0].startswith("hc0=<") and lines[0].endswith(">"), lines[0]
    hc0 = lines[0][len("hc0=<") : -1]
    assert hc0 == "hc" or Path(hc0).name == "hc", hc0
    actual = []
    for line in lines[1:]:
        assert line.startswith("arg=<") and line.endswith(">"), line
        actual.append(line[len("arg=<") : -1])
    assert actual == args, (actual, args)
    assert result.stderr == "err=<mock hc stderr>\n", result.stderr


def assert_no_daemon_state(home):
    for name in ("puffkip.db", "socket", "lock"):
        assert not list(home.rglob(name)), f"unexpected daemon state {name} in {home}"


def test_agent_and_herdr_check(binary):
    with tempfile.TemporaryDirectory(prefix="puffkip-coverage-") as directory:
        base = Path(directory).resolve()
        home = base / "home with spaces & punctuation"
        home.mkdir(mode=0o700)
        tools = home / "tool's bin"
        tools.mkdir()
        project = home / "project dir & such"
        project.mkdir()
        managed = home / ".local/share/puffkip/shims"
        canary = "sensitive-fixture-9137"

        write_executable(tools / "codex", FAKE_CODEX)
        write_executable(tools / "pnpm", "#!/bin/sh\nexit 0\n")
        write_executable(tools / "hc", MOCK_HC)

        stale_path = [tools, Path("/usr/bin"), Path("/bin")]
        install_env = clean_env(home, stale_path)
        enable = run_command(
            [binary, "shims", "enable", "standard", "--yes"],
            home,
            install_env,
            cwd=home,
        )
        expect_ok(enable, "shims enable standard")
        directory = run_command([binary, "shims", "path"], home, install_env)
        expect_ok(directory, "shims path")
        assert Path(os.fsdecode(directory.stdout).strip()) == managed
        assert_enabled_standard_shims(managed, binary)

        weird_args = [
            "--version",
            "two words",
            "",
            "glob*?[x]",
            "quote's \"double\"",
            "$HOME",
            "caf\u00e9",
            "--flag=a b c",
        ]
        stale_env = clean_env(
            home,
            stale_path,
            COVERAGE_PASSTHROUGH="value with spaces",
            COVERAGE_EXIT="23",
        )
        stale_agent = run_command(
            [binary, "agent", "--", AGENT, *weird_args],
            home,
            stale_env,
            cwd=project,
        )
        parse_fake_codex(
            stale_agent,
            cwd=project,
            env_value="value with spaces",
            expected_path=[managed, *stale_path],
            args=weird_args,
            exit_code=23,
            managed=managed,
            binary=binary,
        )

        generated = run_command([binary, "launcher", AGENT], home, stale_env, cwd=project)
        expect_ok(generated, "launcher")
        launcher = project / "wrapped-codex"
        write_executable(launcher, generated.stdout)
        wrapped = run_command([launcher, *weird_args], home, stale_env, cwd=project)
        parse_fake_codex(wrapped, cwd=project, env_value="value with spaces",
                         expected_path=[managed, *stale_path], args=weird_args,
                         exit_code=23, managed=managed, binary=binary)

        duplicate_path = [
            tools,
            managed,
            tools,
            managed,
            Path("/usr/bin"),
            Path("/bin"),
        ]
        duplicate_env = clean_env(
            home,
            duplicate_path,
            COVERAGE_PASSTHROUGH="inherited duplicate",
            COVERAGE_EXIT="0",
        )
        duplicate_args = ["--model", "gpt-5.2", "prompt with spaces", ""]
        duplicate_agent = run_command(
            [binary, "agent", "--", AGENT, *duplicate_args],
            home,
            duplicate_env,
            cwd=project,
        )
        parse_fake_codex(
            duplicate_agent,
            cwd=project,
            env_value="inherited duplicate",
            expected_path=[managed, tools, tools, Path("/usr/bin"), Path("/bin")],
            args=duplicate_args,
            exit_code=0,
            managed=managed,
            binary=binary,
        )

        check_json = run_command(
            [
                binary,
                "--json",
                "herdr",
                "check",
                "--",
                AGENT,
                "--secret-token",
                canary,
            ],
            home,
            install_env,
            cwd=project,
        )
        expect_ok(check_json, "herdr check --json")
        report = json.loads(check_json.stdout)
        assert report == {
            "agent": AGENT,
            "inherited": [],
            "effective": STANDARD,
            "pnpm": True,
        }, report
        assert check_json.stderr == "", check_json.stderr
        for output in (check_json.stdout, check_json.stderr):
            assert canary not in output, output
            assert str(home) not in output, output
            assert str(managed) not in output, output

        check_text = run_command(
            [binary, "herdr", "check", "--", AGENT, "--secret-token", canary],
            home,
            install_env,
            cwd=project,
        )
        expect_ok(check_text, "herdr check text")
        expected_text = (
            f"Agent: {AGENT}\n"
            "Inherited coverage: 0/7 (none)\n"
            f"Effective coverage: 7/7 ({', '.join(STANDARD)})\n"
            "Real pnpm: available\n"
        )
        assert check_text.stdout == expected_text, check_text.stdout
        assert check_text.stderr == "", check_text.stderr
        for output in (check_text.stdout, check_text.stderr):
            assert canary not in output, output
            assert str(home) not in output, output
            assert str(managed) not in output, output

        duplicate_check = run_command(
            [binary, "--json", "herdr", "check", "--", AGENT],
            home,
            duplicate_env,
            cwd=project,
        )
        expect_ok(duplicate_check, "herdr check inherited duplicate")
        duplicate_report = json.loads(duplicate_check.stdout)
        assert duplicate_report == {
            "agent": AGENT,
            "inherited": [tool for tool in STANDARD if tool != "pnpm"],
            "effective": STANDARD,
            "pnpm": True,
        }, duplicate_report

        sentinel = home / "agent-should-not-run"
        bad_env = clean_env(home, stale_path, COVERAGE_SENTINEL=str(sentinel))
        (managed / "tsc").unlink()
        rejected_agent = run_command(
            [binary, "agent", "--", AGENT, "--version"],
            home,
            bad_env,
            cwd=project,
        )
        assert rejected_agent.returncode != 0, (
            rejected_agent.returncode,
            rejected_agent.stdout,
            rejected_agent.stderr,
        )
        assert not sentinel.exists(), "fake codex ran despite missing managed shim"
        assert "missing managed shim link for tsc" in rejected_agent.stderr, (
            rejected_agent.stderr
        )
        assert rejected_agent.stdout == "", rejected_agent.stdout
        assert str(home) not in rejected_agent.stderr, rejected_agent.stderr

        rejected_check = run_command(
            [binary, "herdr", "check", "--", AGENT],
            home,
            bad_env,
            cwd=project,
        )
        assert rejected_check.returncode != 0, (
            rejected_check.returncode,
            rejected_check.stdout,
            rejected_check.stderr,
        )
        assert "missing managed shim link for tsc" in rejected_check.stderr, (
            rejected_check.stderr
        )
        assert str(home) not in rejected_check.stderr, rejected_check.stderr

        assert_no_daemon_state(home)
        print(
            "agent stale PATH, inherited duplicate dedup, args/exit 23, "
            "shim verification and herdr check OK"
        )


def test_extended_profile_check(binary):
    with tempfile.TemporaryDirectory(prefix="puffkip-coverage-extended-") as directory:
        base = Path(directory).resolve()
        home = base / "home with spaces & punctuation"
        home.mkdir(mode=0o700)
        tools = home / "tools bin"
        tools.mkdir()
        project = home / "project dir & such"
        project.mkdir()
        managed = home / ".local/share/puffkip/shims"
        canary = "extended-sensitive-fixture-4821"

        write_executable(tools / "codex", "#!/bin/sh\nexit 0\n")
        for tool in MANAGED:
            write_executable(tools / tool, "#!/bin/sh\nexit 0\n")

        stale_path = [tools, Path("/usr/bin"), Path("/bin")]
        env = clean_env(home, stale_path)
        expect_ok(
            run_command(
                [binary, "shims", "enable", "extended", "--yes"],
                home,
                env,
                cwd=home,
            ),
            "shims enable extended",
        )
        assert_enabled_shims(managed, binary, MANAGED)

        check_json = run_command(
            [
                binary,
                "--json",
                "herdr",
                "check",
                "--",
                "codex",
                "--secret-token",
                canary,
            ],
            home,
            env,
            cwd=project,
        )
        expect_ok(check_json, "extended herdr check --json")
        report = json.loads(check_json.stdout)
        assert report == {
            "agent": "codex",
            "inherited": [],
            "effective": STANDARD,
            "pnpm": True,
        }, report
        assert check_json.stderr == "", check_json.stderr
        for output in (check_json.stdout, check_json.stderr):
            assert canary not in output, output
            assert str(home) not in output, output
            assert str(managed) not in output, output

        expected_text = (
            "Agent: codex\n"
            "Inherited coverage: 0/7 (none)\n"
            f"Effective coverage: 7/7 ({', '.join(STANDARD)})\n"
            "Real pnpm: available\n"
        )
        check_text = run_command(
            [binary, "herdr", "check", "--", "codex", "--secret-token", canary],
            home,
            env,
            cwd=project,
        )
        expect_ok(check_text, "extended herdr check text")
        assert check_text.stdout == expected_text, check_text.stdout
        assert check_text.stderr == "", check_text.stderr
        for output in (check_text.stdout, check_text.stderr):
            assert canary not in output, output
            assert str(home) not in output, output
            assert str(managed) not in output, output

        tools_json = run_command(
            [
                binary,
                "--json",
                "herdr",
                "check",
                "--tools",
                "--",
                "codex",
                "--secret-token",
                canary,
            ],
            home,
            env,
            cwd=project,
        )
        expect_ok(tools_json, "extended herdr check --tools --json")
        detailed = json.loads(tools_json.stdout)
        assert detailed == {
            "agent": "codex",
            "inherited": [],
            "effective": STANDARD,
            "pnpm": True,
            "shims": len(MANAGED),
            "real": MANAGED,
            "tools": [
                {
                    "tool": tool,
                    "real": True,
                    "inherited": False,
                    "effective": True,
                }
                for tool in MANAGED
            ],
            "coverage": {
                "inherited": {
                    "covered": 0,
                    "total": len(MANAGED),
                    "status": "missing",
                },
                "effective": {
                    "covered": len(MANAGED),
                    "total": len(MANAGED),
                    "status": "covered",
                },
            },
        }, detailed
        assert tools_json.stderr == "", tools_json.stderr
        for output in (tools_json.stdout, tools_json.stderr):
            assert canary not in output, output
            assert str(home) not in output, output
            assert str(managed) not in output, output

        tools_text = run_command(
            [binary, "herdr", "check", "--tools", "--", "codex"],
            home,
            env,
            cwd=project,
        )
        expect_ok(tools_text, "extended herdr check --tools text")
        expected_tools_text = (
            expected_text
            + f"Real tools: {len(MANAGED)}/{len(MANAGED)} ({', '.join(MANAGED)})\n"
            + f"Installed tool coverage: inherited 0/{len(MANAGED)} (missing), "
            + f"effective {len(MANAGED)}/{len(MANAGED)} (covered)\n"
        )
        assert tools_text.stdout == expected_tools_text, tools_text.stdout
        assert tools_text.stderr == "", tools_text.stderr

        # When the managed directory precedes every real tool, all managed
        # shims are covered, yet the default arrays still contain only the
        # seven standard names while --tools reports all thirteen.
        managed_first = clean_env(
            home, [managed, tools, Path("/usr/bin"), Path("/bin")]
        )
        inherited_json = run_command(
            [binary, "--json", "herdr", "check", "--tools", "--", "codex"],
            home,
            managed_first,
            cwd=project,
        )
        expect_ok(inherited_json, "extended managed-first herdr check --tools --json")
        detailed = json.loads(inherited_json.stdout)
        assert detailed["agent"] == "codex"
        assert detailed["inherited"] == STANDARD, detailed
        assert detailed["effective"] == STANDARD, detailed
        assert detailed["pnpm"] is True, detailed
        assert detailed["shims"] == len(MANAGED), detailed
        assert detailed["real"] == MANAGED, detailed
        assert detailed["tools"] == [
            {
                "tool": tool,
                "real": True,
                "inherited": True,
                "effective": True,
            }
            for tool in MANAGED
        ], detailed
        assert detailed["coverage"] == {
            "inherited": {
                "covered": len(MANAGED),
                "total": len(MANAGED),
                "status": "covered",
            },
            "effective": {
                "covered": len(MANAGED),
                "total": len(MANAGED),
                "status": "covered",
            },
        }, detailed

        inherited_text = run_command(
            [binary, "herdr", "check", "--tools", "--", "codex"],
            home,
            managed_first,
            cwd=project,
        )
        expect_ok(inherited_text, "extended managed-first herdr check --tools text")
        expected_inherited_text = (
            "Agent: codex\n"
            f"Inherited coverage: 7/7 ({', '.join(STANDARD)})\n"
            f"Effective coverage: 7/7 ({', '.join(STANDARD)})\n"
            "Real pnpm: available\n"
            f"Real tools: {len(MANAGED)}/{len(MANAGED)} ({', '.join(MANAGED)})\n"
            f"Installed tool coverage: inherited {len(MANAGED)}/{len(MANAGED)} (covered), "
            f"effective {len(MANAGED)}/{len(MANAGED)} (covered)\n"
        )
        assert inherited_text.stdout == expected_inherited_text, inherited_text.stdout
        assert inherited_text.stderr == "", inherited_text.stderr
        assert_no_daemon_state(home)
        print(
            "extended profile default arrays stay at seven standard tools and "
            "--tools reports every managed shims OK"
        )


def test_herdr_run_mock_hc(binary):
    with tempfile.TemporaryDirectory(prefix="puffkip-coverage-herdr-") as directory:
        base = Path(directory).resolve()
        home = base / "home with spaces & punctuation"
        home.mkdir(mode=0o700)
        tools = home / "tools bin"
        tools.mkdir()
        work = home / "work dir & spaces"
        work.mkdir()
        write_executable(tools / "hc", MOCK_HC)
        path_dirs = [tools, Path("/usr/bin"), Path("/bin")]
        env = clean_env(home, path_dirs, HC_EXIT="19")

        args = [
            "--version",
            "two words",
            "",
            "glob*?[x]",
            "quote's \"double\"",
            "$HOME",
            "caf\u00e9",
            "--flag=a b c",
        ]
        minimal = run_command(
            [binary, "herdr", "run", "--", AGENT, *args],
            home,
            env,
            cwd=home,
        )
        assert minimal.returncode == 19, (
            minimal.returncode,
            minimal.stdout,
            minimal.stderr,
        )
        lines = minimal.stdout.splitlines()
        assert len(lines) >= 4, lines
        assert lines[1] == "arg=<run>", lines[1]
        assert lines[2] == "arg=<-->", lines[2]
        puffkip_arg = lines[3][len("arg=<") : -1]
        assert Path(puffkip_arg).resolve() == binary, (puffkip_arg, binary)
        expected = ["run", "--", puffkip_arg, "herdr", "exec", "--", AGENT, *args]
        parse_mock_hc(minimal, exit_code=19, args=expected)

        full_env = clean_env(home, path_dirs)
        name = "build name & more"
        flags = run_command(
            [
                binary,
                "herdr",
                "run",
                "--bg",
                "--name",
                name,
                "--cwd",
                str(work),
                "--",
                AGENT,
                *args,
            ],
            home,
            full_env,
            cwd=home,
        )
        parse_mock_hc(
            flags,
            exit_code=0,
            args=[
                "run",
                "--bg",
                "--name",
                name,
                "--cwd",
                str(work),
                "--",
                puffkip_arg,
                "herdr",
                "exec",
                "--",
                AGENT,
                *args,
            ],
        )
        assert_no_daemon_state(home)
        print("herdr run local mock hc argv, flags, streams and exit OK")


def test_shell_priority(binary):
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-priority-") as tmp:
        home = Path(tmp)
        env = clean_env(home, ["/usr/bin", "/bin"])
        managed = home / ".local/share/puffkip/shims"
        assert run_command([binary, "shims", "path"], home, env).returncode
        rc = home / ".bashrc"
        rc.write_text("# operator settings\n")
        cmd = [binary, "shims", "enable", "standard", "--shell", "bash", "--yes"]
        expect_ok(run_command(cmd, home, env), "enable shell")
        stale = clean_env(home, ["/bin", managed, "/usr/bin"])
        check = run_command(["/bin/bash", "--noprofile", "--norc", "-c",
                             '. "$HOME/.bashrc"; a=$PATH; . "$HOME/.bashrc"; '
                             'test "$a" = "$PATH" && command -v pnpm'], home, stale)
        expect_ok(check, "shell priority")
        assert check.stdout.strip() == str(managed / "pnpm"), check
        expect_ok(run_command([binary, "shims", "disable", "--yes"], home, env), "disable")
        assert rc.read_text() == "# operator settings\n"
        print("Shell PATH priority, repeated sourcing and removal OK")


def main():
    binary = resolve_binary()
    test_shell_priority(binary)
    test_agent_and_herdr_check(binary)
    test_extended_profile_check(binary)
    test_herdr_run_mock_hc(binary)
    print("All agent coverage acceptance checks passed")


if __name__ == "__main__":
    main()
