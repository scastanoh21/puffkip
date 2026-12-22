#!/usr/bin/env python3
"""Black-box acceptance for Puffkip shims using temporary homes and fake mise tools."""
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/debug/puffkip"
STANDARD = ["pnpm", "cargo", "tsc", "vite", "vitest", "docker", "docker-compose"]
EXTENDED = [*STANDARD, "node", "rustc"]
POLYGLOT = ["npm", "yarn", "bun", "go", "npx"]
STANDARD_LINKS = [*STANDARD, "npx"]
MANAGED = [*EXTENDED, *POLYGLOT]
PERF_REPS = 10
BASH = "/bin/bash" if Path("/bin/bash").is_file() else shutil.which("bash")


def clean_env(home, path_dirs, **extra):
    tmp = home / "tmp"
    tmp.mkdir(mode=0o700, exist_ok=True)
    env = {
        "HOME": str(home),
        "PATH": os.pathsep.join([*(str(path) for path in path_dirs), "/usr/bin", "/bin"]),
        "TMPDIR": str(tmp),
        "MISE_FIXTURE": "active",
    }
    env.update({key: str(value) for key, value in extra.items()})
    return env


def run_command(args, home, env, cwd=None, timeout=20):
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


def cli(home, env, *args, cwd=None, timeout=20):
    return run_command([BINARY, *args], home, env, cwd=cwd, timeout=timeout)


def expect_ok(result, label):
    assert result.returncode == 0, (
        f"{label} exited {result.returncode}\n"
        f"stdout: {result.stdout!r}\nstderr: {result.stderr!r}"
    )


def write_fake_tools(directory, label):
    """Create mise-like tool shims that report cwd, environment and exact argv."""
    directory.mkdir(parents=True, exist_ok=True)
    for tool in MANAGED:
        path = directory / tool
        path.write_text(
            f"""#!/bin/sh
test "${{MISE_FIXTURE:-}}" = active || exit 91
printf 'bin=<%s>\\n' '{label}'
printf 'name=<%s>\\n' "${{0##*/}}"
printf 'cwd=<%s>\\n' "$PWD"
printf 'env=<%s>\\n' "${{SHIM_PASSTHROUGH:-unset}}"
for arg in "$@"; do
  printf 'arg=<%s>\\n' "$arg"
done
if [ -n "${{SHIM_STDERR:-}}" ]; then
  printf 'err=<%s>\\n' "$SHIM_STDERR" >&2
fi
exit "${{SHIM_EXIT:-0}}"
"""
        )
        path.chmod(0o755)


def parse_fake(result, tool, label, cwd, args, env_value="unset"):
    lines = result.stdout.splitlines()
    assert len(lines) == 4 + len(args), (result.stdout, args)
    assert lines[0] == f"bin=<{label}>", lines
    assert lines[1] == f"name=<{tool}>", lines
    assert lines[2] == f"cwd=<{cwd}>", lines
    assert lines[3] == f"env=<{env_value}>", lines
    actual = []
    for line in lines[4:]:
        assert line.startswith("arg=<") and line.endswith(">"), line
        actual.append(line[5:-1])
    assert actual == args, (actual, args)


def expect_fake(result, tool, label, cwd, args, env_value="unset"):
    expect_ok(result, f"{tool} through shim")
    parse_fake(result, tool, label, cwd, args, env_value)


def bash_rc(home, env, script, args=(), cwd=None):
    assert BASH is not None, "bash is required"
    return subprocess.run(
        [BASH, "--noprofile", "--norc", "-c", script, "puffkip-shims-fixture", *args],
        cwd=str(cwd if cwd is not None else home),
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="surrogateescape",
        timeout=20,
    )


def path_after_rc(home, env, cwd=None):
    result = bash_rc(
        home, env, '. "$HOME/.bashrc"\nprintf "%s\\n" "$PATH"', cwd=cwd
    )
    expect_ok(result, "source .bashrc")
    lines = result.stdout.splitlines()
    assert lines, "expected PATH output after sourcing .bashrc"
    return lines[0].split(os.pathsep)


def resolved_after_rc(home, env, tool, cwd=None):
    result = bash_rc(
        home, env, f'. "$HOME/.bashrc"\ncommand -v {tool}', cwd=cwd
    )
    expect_ok(result, f"resolve {tool} after sourcing .bashrc")
    return Path(result.stdout.strip())


def assert_profile(shims_dir, expected):
    assert shims_dir.is_dir(), f"missing shims directory {shims_dir}"
    active = BINARY.resolve()
    for tool in expected:
        entry = shims_dir / tool
        assert entry.is_symlink(), f"{entry} is not a symlink"
        assert entry.exists(), f"{entry} is a broken symlink"
        assert entry.resolve() == active, f"{entry} -> {entry.resolve()}, expected {active}"
    for tool in set(MANAGED) - set(expected):
        assert not os.path.lexists(shims_dir / tool), (
            f"unexpected profile entry {shims_dir / tool}"
        )


def assert_no_managed(shims_dir):
    for tool in MANAGED:
        assert not os.path.lexists(shims_dir / tool), (
            f"managed entry was not removed: {shims_dir / tool}"
        )


def snapshot(root):
    items = []
    for path in sorted(root.rglob("*")):
        rel = str(path.relative_to(root))
        if path.is_symlink():
            items.append((rel, "link", os.readlink(path)))
        elif path.is_dir():
            items.append((rel, "dir"))
        else:
            items.append((rel, "file", path.read_bytes()))
    return items


def test_profiles_and_shell(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    project = home / "project dir & such"
    project.mkdir()
    rc = home / ".bashrc"
    original_rc = "export USER_KEEP='a b'\n# foreign shell line\nalias ll='ls -l'\n"
    rc.write_text(original_rc)
    env = clean_env(home, [mise])
    shims = home / ".local/share/puffkip/shims"

    expect_ok(
        cli(home, env, "shims", "enable", "standard", "--shell", "bash", "--yes"),
        "shims enable standard",
    )
    assert_profile(shims, STANDARD_LINKS)
    assert rc.read_text().startswith(original_rc)
    assert rc.read_text() != original_rc
    paths = path_after_rc(home, env, cwd=project)
    assert paths[0] == str(shims), paths
    assert paths.count(str(shims)) == 1, paths
    assert str(mise) in paths, paths
    assert resolved_after_rc(home, env, "cargo", cwd=project) == shims / "cargo"

    args = [
        "--version",
        "two words",
        "",
        "wild*?[x]",
        "quote's \"double\"",
        "$HOME",
        "caf\u00e9",
        "--flag=a b c",
    ]
    shell_env = clean_env(
        home, [mise], SHIM_PASSTHROUGH="value with spaces"
    )
    wrapped = bash_rc(
        home, shell_env, '. "$HOME/.bashrc"\nexec cargo "$@"', args=args, cwd=project
    )
    expect_fake(
        wrapped, "cargo", "mise", project, args, env_value="value with spaces"
    )

    direct_env = clean_env(
        home, [shims, mise], SHIM_PASSTHROUGH="value with spaces"
    )
    direct = run_command(
        [shims / "cargo", *args], home, direct_env, cwd=project
    )
    expect_fake(
        direct, "cargo", "mise", project, args, env_value="value with spaces"
    )

    expect_ok(
        cli(home, env, "shims", "enable", "extended", "--shell", "bash", "--yes"),
        "shims enable extended",
    )
    assert_profile(shims, MANAGED)
    paths = path_after_rc(home, env, cwd=project)
    assert paths[0] == str(shims) and paths.count(str(shims)) == 1, paths
    rc_extended = rc.read_text()
    expect_ok(
        cli(home, env, "shims", "enable", "extended", "--shell", "bash", "--yes"),
        "repeated shims enable extended",
    )
    assert rc.read_text() == rc_extended, "repeated enable changed .bashrc"
    paths = path_after_rc(home, env, cwd=project)
    assert paths.count(str(shims)) == 1, paths
    for tool in ("node", "rustc", *POLYGLOT):
        assert resolved_after_rc(home, env, tool, cwd=project) == shims / tool
        extra_args = ["--version", "arg with spaces", ""]
        result = bash_rc(
            home,
            clean_env(home, [mise], SHIM_PASSTHROUGH="extended"),
            f'. "$HOME/.bashrc"\nexec {tool} "$@"',
            args=extra_args,
            cwd=project,
        )
        expect_fake(
            result, tool, "mise", project, extra_args, env_value="extended"
        )

    expect_ok(
        cli(home, env, "shims", "enable", "standard", "--shell", "bash", "--yes"),
        "shims transition back to standard",
    )
    assert_profile(shims, STANDARD_LINKS)
    assert resolved_after_rc(home, env, "cargo", cwd=project) == shims / "cargo"
    for tool in set(MANAGED) - set(STANDARD_LINKS):
        assert resolved_after_rc(home, env, tool, cwd=project) == mise / tool
    paths = path_after_rc(home, env, cwd=project)
    assert paths.count(str(shims)) == 1, paths
    assert rc.read_text().startswith(original_rc)

    expect_ok(
        cli(home, env, "shims", "disable", "--yes"), "shims disable"
    )
    assert_no_managed(shims)
    assert rc.read_text() == original_rc, (rc.read_text(), original_rc)
    paths = path_after_rc(home, env, cwd=project)
    assert str(shims) not in paths, paths
    assert resolved_after_rc(home, env, "cargo", cwd=project) == mise / "cargo"
    expect_ok(
        cli(home, env, "shims", "disable", "--yes"), "repeated shims disable"
    )
    assert rc.read_text() == original_rc

    expect_ok(
        cli(home, env, "shims", "enable", "standard", "--shell", "bash", "--yes"),
        "re-enable after disable",
    )
    assert_profile(shims, STANDARD_LINKS)
    assert resolved_after_rc(home, env, "cargo", cwd=project) == shims / "cargo"
    expect_ok(cli(home, env, "shims", "disable", "--yes"), "final disable")
    assert_no_managed(shims)
    assert rc.read_text() == original_rc
    print("profiles standard -> extended -> standard -> disable -> enable -> disable OK")


def test_default_profile(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    project = home / "project dir & such"
    project.mkdir()
    env = clean_env(home, [mise])
    rc = home / ".bashrc"
    shims = home / ".local/share/puffkip/shims"
    assert not rc.exists()

    expect_ok(
        cli(home, env, "shims", "enable", "--shell", "bash", "--yes"),
        "shims enable with default profile",
    )
    assert_profile(shims, STANDARD_LINKS)
    paths = path_after_rc(home, env, cwd=project)
    assert paths[0] == str(shims) and paths.count(str(shims)) == 1, paths
    assert resolved_after_rc(home, env, "cargo", cwd=project) == shims / "cargo"
    assert resolved_after_rc(home, env, "node", cwd=project) == mise / "node"

    expect_ok(cli(home, env, "shims", "disable", "--yes"), "default disable")
    assert_no_managed(shims)
    if rc.exists():
        paths = path_after_rc(home, env, cwd=project)
    else:
        paths = env["PATH"].split(os.pathsep)
    assert str(shims) not in paths, paths
    print("default profile is standard and disable removes its PATH block OK")


def test_exec_path_argv(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    override = home / "override tools"
    write_fake_tools(override, "override")
    project = home / "work dir & spaces"
    project.mkdir()
    shims = home / ".local/share/puffkip/shims"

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
    env = clean_env(home, [mise], SHIM_PASSTHROUGH="value with spaces")
    result = cli(
        home, env, "shims", "exec", "--", "cargo", *args, cwd=project
    )
    expect_fake(
        result, "cargo", "mise", project, args, env_value="value with spaces"
    )
    assert result.stderr == "", result.stderr

    error_env = clean_env(
        home,
        [mise],
        SHIM_PASSTHROUGH="value with spaces",
        SHIM_EXIT="23",
        SHIM_STDERR="error with spaces",
    )
    error = cli(
        home, error_env, "shims", "exec", "--", "cargo", "--version", cwd=project
    )
    assert error.returncode == 23, (error.returncode, error.stdout, error.stderr)
    parse_fake(
        error, "cargo", "mise", project, ["--version"], env_value="value with spaces"
    )
    assert error.stderr == "err=<error with spaces>\n", error.stderr

    override_env = clean_env(home, [override, mise])
    chosen = cli(
        home, override_env, "shims", "exec", "--", "cargo", "--version", cwd=project
    )
    expect_fake(chosen, "cargo", "override", project, ["--version"])

    expect_ok(
        cli(home, env, "shims", "enable", "standard", "--shell", "bash", "--yes"),
        "enable before PATH-order checks",
    )
    self_env = clean_env(
        home, [shims, override, mise], SHIM_PASSTHROUGH="self first"
    )
    chosen = cli(
        home, self_env, "shims", "exec", "--", "cargo", "--version", cwd=project
    )
    expect_fake(
        chosen, "cargo", "override", project, ["--version"], env_value="self first"
    )
    direct = run_command(
        [shims / "cargo", "two words", ""], home, self_env, cwd=project
    )
    expect_fake(
        direct,
        "cargo",
        "override",
        project,
        ["two words", ""],
        env_value="self first",
    )
    print("shims exec preserves PATH order, cwd, environment, argv, streams and exit 23 OK")


def test_fast_bypass_without_daemon(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    project = home / "project dir & such"
    project.mkdir()
    env = clean_env(home, [mise])
    shims = home / ".local/share/puffkip/shims"
    expect_ok(
        cli(home, env, "shims", "enable", "extended", "--shell", "bash", "--yes"),
        "enable extended for bypass checks",
    )
    assert_profile(shims, MANAGED)
    env_self = clean_env(
        home, [shims, mise], SHIM_PASSTHROUGH="bypass"
    )
    before = snapshot(home)
    slowest = 0.0
    for tool in MANAGED:
        for command in (
            [BINARY, "shims", "exec", "--", tool, "--version"],
            [shims / tool, "--version"],
        ):
            started = time.perf_counter()
            result = run_command(command, home, env_self, cwd=project, timeout=5)
            elapsed = time.perf_counter() - started
            slowest = max(slowest, elapsed)
            expect_fake(
                result, tool, "mise", project, ["--version"], env_value="bypass"
            )
    after = snapshot(home)
    assert before == after, "ordinary bypass created scheduler or daemon files"
    print(
        f"fast bypass without daemon for {len(MANAGED)} tools (exec and installed "
        f"shim), slowest={slowest * 1000:.1f} ms, no state files created"
    )


def test_agent_fallback_and_small_vitest(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    project = home / "project dir & such"
    project.mkdir()
    env = clean_env(home, [mise])
    shims = home / ".local/share/puffkip/shims"
    expect_ok(
        cli(home, env, "shims", "enable", "extended", "--shell", "bash", "--yes"),
        "enable extended for fallback checks",
    )
    assert_profile(shims, MANAGED)

    fallback_env = clean_env(
        home, [shims, mise], SHIM_PASSTHROUGH="fallback", SHIM_EXIT="23"
    )
    args = ["build", "two words", "", "--flag=a b c"]
    before = snapshot(home)
    for command in (
        [BINARY, "shims", "exec", "--", "cargo", *args],
        [shims / "cargo", *args],
    ):
        result = run_command(command, home, fallback_env, cwd=project, timeout=5)
        assert result.returncode == 23, (
            result.returncode,
            result.stdout,
            result.stderr,
        )
        parse_fake(
            result, "cargo", "mise", project, args, env_value="fallback"
        )
        lines = result.stderr.splitlines()
        assert len(lines) == 1, result.stderr
        assert lines[0].startswith(
            "puffkip: scheduler unreachable ("
        ) and lines[0].endswith("), running without the queue"), lines[0]
    assert snapshot(home) == before, "agent fallback created scheduler state"

    fail_env = clean_env(
        home,
        [shims, mise],
        SHIM_PASSTHROUGH="fail",
        PUFFKIP_ON_DAEMON_DOWN="fail",
    )
    failed = run_command(
        [shims / "cargo", *args], home, fail_env, cwd=project, timeout=5
    )
    assert failed.returncode != 0, (failed.returncode, failed.stdout, failed.stderr)
    assert failed.stdout == "", failed.stdout
    assert snapshot(home) == before, "failed agent fallback created scheduler state"

    state_dir = home / ".puffkip"
    state_dir.mkdir(mode=0o700, exist_ok=True)
    (state_dir / "socket").write_text("not a socket")
    before_small = snapshot(home)
    small_args = ["run", "a.test.ts", "two words.spec.tsx"]
    small_env = clean_env(
        home, [shims, mise], SHIM_PASSTHROUGH="small", SHIM_EXIT="7"
    )
    for command in (
        [shims / "vitest", *small_args],
        [BINARY, "shims", "exec", "--", "vitest", *small_args],
    ):
        result = run_command(command, home, small_env, cwd=project, timeout=5)
        assert result.returncode == 7, (
            result.returncode,
            result.stdout,
            result.stderr,
        )
        parse_fake(
            result, "vitest", "mise", project, small_args, env_value="small"
        )
        assert result.stderr == "", result.stderr
    assert snapshot(home) == before_small, "small vitest run created state or a ticket"
    print(
        "agent fallback runs the real tool once with one notice and exit 23; "
        "small vitest run is direct with no notice or ticket OK"
    )


def test_non_clobber_unrelated(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    env = clean_env(home, [mise])
    rc = home / ".bashrc"
    original_rc = "export KEEP='before'\n"
    rc.write_text(original_rc)
    shims = home / ".local/share/puffkip/shims"
    shims.mkdir(parents=True)
    foreign = shims / "custom-tool"
    foreign.write_text("foreign unrelated shim\n")

    expect_ok(
        cli(home, env, "shims", "enable", "standard", "--shell", "bash", "--yes"),
        "enable with unrelated foreign file",
    )
    assert_profile(shims, STANDARD_LINKS)
    assert foreign.is_file() and not foreign.is_symlink()
    assert foreign.read_text() == "foreign unrelated shim\n"
    assert rc.read_text().startswith(original_rc)

    expect_ok(cli(home, env, "shims", "disable", "--yes"), "disable with foreign file")
    assert_no_managed(shims)
    assert foreign.is_file() and not foreign.is_symlink()
    assert foreign.read_text() == "foreign unrelated shim\n"
    assert rc.read_text() == original_rc
    print("unrelated foreign shim file survives enable and disable OK")


def test_non_clobber_collision(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    env = clean_env(home, [mise])
    rc = home / ".bashrc"
    original_rc = "export KEEP='foreign rc'\n"
    rc.write_text(original_rc)
    shims = home / ".local/share/puffkip/shims"
    shims.mkdir(parents=True)
    foreign = shims / "cargo"
    foreign.write_text("foreign cargo file\n")

    enable = cli(
        home, env, "shims", "enable", "standard", "--shell", "bash", "--yes"
    )
    assert foreign.is_file() and not foreign.is_symlink(), (
        "foreign cargo entry was replaced"
    )
    assert foreign.read_text() == "foreign cargo file\n", (
        "foreign cargo file was modified"
    )
    if enable.returncode != 0:
        assert rc.read_text() == original_rc, "refused enable edited .bashrc"
        print("foreign cargo collision refused without clobbering files")
    else:
        for tool in STANDARD:
            if tool != "cargo":
                entry = shims / tool
                assert entry.is_symlink() and entry.exists(), (
                    f"enable skipped cargo but did not install {tool}"
                )
        assert rc.read_text() != original_rc
        print("foreign cargo collision skipped without clobbering files")

    expect_ok(
        cli(home, env, "shims", "disable", "--yes"),
        "disable after foreign collision",
    )
    assert foreign.is_file() and not foreign.is_symlink(), (
        "disable removed foreign cargo file"
    )
    assert foreign.read_text() == "foreign cargo file\n"
    assert rc.read_text() == original_rc
    for tool in MANAGED:
        if tool != "cargo":
            assert not os.path.lexists(shims / tool), (
                f"managed entry remains after disable: {shims / tool}"
            )
    print("disable also preserves the colliding foreign file OK")


def test_perf_comparison(home):
    home.mkdir(mode=0o700)
    mise = home / "mise shims"
    write_fake_tools(mise, "mise")
    project = home / "project dir & such"
    project.mkdir()
    env = clean_env(home, [mise])
    shims = home / ".local/share/puffkip/shims"
    expect_ok(
        cli(home, env, "shims", "enable", "standard", "--shell", "bash", "--yes"),
        "enable standard for performance comparison",
    )
    perf_env = clean_env(
        home, [shims, mise], SHIM_PASSTHROUGH="perf"
    )
    modes = [
        ("direct", [mise / "cargo", "--version"]),
        ("shims-exec", [BINARY, "shims", "exec", "--", "cargo", "--version"]),
        ("installed-shim", [shims / "cargo", "--version"]),
    ]
    for _, command in modes:
        result = run_command(command, home, perf_env, cwd=project, timeout=20)
        expect_fake(
            result, "cargo", "mise", project, ["--version"], env_value="perf"
        )
    timings = {name: [] for name, _ in modes}
    for _ in range(PERF_REPS):
        for name, command in modes:
            started = time.perf_counter()
            result = run_command(command, home, perf_env, cwd=project, timeout=20)
            elapsed = time.perf_counter() - started
            expect_fake(
                result, "cargo", "mise", project, ["--version"], env_value="perf"
            )
            timings[name].append(elapsed)
    print(f"performance comparison ({PERF_REPS} reps, debug binary, wall-clock ms):")
    for name, _ in modes:
        samples = [value * 1000 for value in timings[name]]
        print(
            f"  {name}: median={statistics.median(samples):.2f} "
            f"mean={statistics.mean(samples):.2f} "
            f"min={min(samples):.2f} max={max(samples):.2f}"
        )
    print("performance timing reported without pass/fail thresholds")


def main():
    if not BINARY.is_file() or not os.access(BINARY, os.X_OK):
        raise SystemExit(f"missing executable {BINARY}; compile target/debug/puffkip first")
    if BASH is None:
        raise SystemExit("bash is required for shim shell integration checks")
    tests = [
        ("profiles_and_shell", test_profiles_and_shell),
        ("default_profile", test_default_profile),
        ("exec_path_argv", test_exec_path_argv),
        ("fast_bypass_without_daemon", test_fast_bypass_without_daemon),
        ("agent_fallback_and_small_vitest", test_agent_fallback_and_small_vitest),
        ("non_clobber_unrelated", test_non_clobber_unrelated),
        ("non_clobber_collision", test_non_clobber_collision),
        ("perf_comparison", test_perf_comparison),
    ]
    for name, test in tests:
        with tempfile.TemporaryDirectory(prefix="puffkip-shims-") as directory:
            home = Path(directory).resolve() / "home with spaces & punctuation"
            test(home)
        print(f"{name}: OK")
    print("All shims acceptance checks passed")


if __name__ == "__main__":
    main()
