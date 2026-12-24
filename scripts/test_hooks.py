#!/usr/bin/env python3
"""Black-box acceptance for agent hooks using temporary homes and fake tools."""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BINARY = ROOT / "target/debug/puffkip"
# The OpenCode plugin gives up after three seconds.
MAX_TIME = 3.0


def clean_env(home, path_dirs, **extra):
    tmp = home / "tmp"
    tmp.mkdir(mode=0o700, exist_ok=True)
    env = {
        "HOME": str(home),
        "PATH": os.pathsep.join(str(path) for path in path_dirs),
        "TMPDIR": str(tmp),
        "LANG": "C",
    }
    env.update({key: str(value) for key, value in extra.items()})
    return env


def timed(args, home, env, payload=None, timeout=8):
    start = time.monotonic()
    result = subprocess.run(
        [str(arg) for arg in args],
        cwd=str(home),
        env=env,
        input=payload,
        capture_output=True,
        timeout=timeout,
    )
    elapsed = time.monotonic() - start
    assert elapsed < MAX_TIME, f"{args} took {elapsed:.3f}s"
    return result


def cli(args, home, env):
    result = timed([BINARY, *args], home, env)
    assert result.returncode == 0, (args, result.returncode, result.stderr)
    assert result.stderr == b"", (args, result.stderr)
    return result.stdout.decode("utf-8")


def hook(agent, payload, home, env):
    if isinstance(payload, str):
        payload = payload.encode()
    result = timed([BINARY, "hook", agent], home, env, payload=payload)
    assert result.returncode == 0, (agent, result.returncode, result.stdout, result.stderr)
    assert result.stderr == b"", (agent, result.stderr)
    return result.stdout


def write_fake_tools(directory, names):
    directory.mkdir(parents=True, exist_ok=True)
    for name in names:
        path = directory / name
        path.write_text("#!/bin/sh\nexit 0\n")
        path.chmod(0o755)


def pre_tool(command, **tool_input):
    fields = {"command": command, **tool_input}
    return {
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "cwd": "/tmp/project",
        "session_id": "synthetic",
        "tool_input": fields,
    }


def assert_empty(output, label):
    assert output == b"", (label, output)


def test_protocol_edges(home, env):
    for agent in ("claude", "codex"):
        for label, payload in [
            ("empty", b""),
            ("bad json", b"{"),
            ("not object", b"[]"),
            ("null", b"null"),
            ("wrong event", json.dumps({
                "hook_event_name": "PostToolUse",
                "tool_name": "Bash",
                "cwd": "/tmp/project",
                "tool_input": {"command": "pnpm test"},
            })),
            ("other tool", json.dumps({
                "hook_event_name": "PreToolUse",
                "tool_name": "Edit",
                "cwd": "/tmp/project",
                "tool_input": {"command": "pnpm test"},
            })),
            ("missing cwd", json.dumps({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "tool_input": {"command": "pnpm test"},
            })),
            ("missing tool_input", json.dumps({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "cwd": "/tmp/project",
            })),
            ("missing command", json.dumps({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "cwd": "/tmp/project",
                "tool_input": {"description": "no command"},
            })),
            ("command type", json.dumps({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "cwd": "/tmp/project",
                "tool_input": {"command": 42},
            })),
        ]:
            assert_empty(hook(agent, payload, home, env), (agent, label))

    for label, payload in [
        ("empty", b""),
        ("bad json", b"{"),
        ("not object", b"[]"),
        ("missing command", json.dumps({"cwd": "/tmp/project"})),
        ("missing cwd", json.dumps({"command": "pnpm test"})),
        ("command type", json.dumps({"command": 1, "cwd": "/tmp/project"})),
        ("cwd type", json.dumps({"command": "pnpm test", "cwd": None})),
    ]:
        assert_empty(hook("opencode", payload, home, env), ("opencode", label))

    big = b"x" * (1024 * 1024 + 16)
    assert_empty(
        hook("claude", b'{"hook_event_name":"PreToolUse","tool_name":"Bash","cwd":"","tool_input":{"command":"' + big + b'"}}', home, env),
        "claude big",
    )
    assert_empty(
        hook("opencode", b'{"command":"' + big + b'","cwd":""}', home, env),
        "opencode big",
    )

    off = clean_env(home, env["PATH"].split(os.pathsep), PUFFKIP_HOOK="off")
    for agent, event in [
        ("claude", pre_tool("pnpm test")),
        ("codex", pre_tool("pnpm test")),
        ("opencode", {"command": "pnpm test", "cwd": "/tmp/project"}),
    ]:
        assert_empty(hook(agent, json.dumps(event), home, off), (agent, "disabled"))


def test_scanner_cases(home, env, prefix):
    cases = [
        ("pnpm test", f"{prefix} run --agent -- pnpm test"),
        (
            "cd a && pnpm typecheck 2>&1 | tail -3",
            f"cd a && {prefix} run --agent -- pnpm typecheck 2>&1 | tail -3",
        ),
        (
            "export PATH=/x:$PATH; node_modules/.bin/vitest run",
            f"export PATH=/x:$PATH; {prefix} run --agent -- node_modules/.bin/vitest run",
        ),
        ('git commit -m "pnpm test"', 'git commit -m "pnpm test"'),
        ("puffkip run -- pnpm test", "puffkip run -- pnpm test"),
        (
            "timeout 60 pnpm exec tsc -b",
            f"{prefix} run --agent -- timeout 60 pnpm exec tsc -b",
        ),
        ("cargo fmt", "cargo fmt"),
        ("pnpm dev", "pnpm dev"),
        (
            "pnpm test && cargo build",
            f"{prefix} run --agent -- pnpm test && {prefix} run --agent -- cargo build",
        ),
        (
            "FOO=1 cargo build --release",
            f"FOO=1 {prefix} run --agent -- cargo build --release",
        ),
        (
            "env CI=1 pnpm test",
            f"{prefix} run --agent -- env CI=1 pnpm test",
        ),
        (
            "if pnpm test; then echo ok; fi",
            f"if {prefix} run --agent -- pnpm test; then echo ok; fi",
        ),
        (
            '"$ROOT"/node_modules/.bin/vitest run',
            f'{prefix} run --agent -- "$ROOT"/node_modules/.bin/vitest run',
        ),
        ("vitest run src/a.test.ts", "vitest run src/a.test.ts"),
        ("time pnpm build", f"time {prefix} run --agent -- pnpm build"),
        ("npm run build", f"{prefix} run --agent -- npm run build"),
        ("cat file | pnpm test", f"cat file | {prefix} run --agent -- pnpm test"),
        ("echo $(pnpm test)", f"echo $({prefix} run --agent -- pnpm test)"),
        (
            "puffkip run -- pnpm test && cargo build",
            f"puffkip run -- pnpm test && {prefix} run --agent -- cargo build",
        ),
        (
            "PATH=/opt/bin cargo build",
            f"PATH=/opt/bin {prefix} run --agent -- cargo build",
        ),
        ("x=1 y=2 docker build .", f"x=1 y=2 {prefix} run --agent -- docker build ."),
        ("go test ./...", f"{prefix} run --agent -- go test ./..."),
    ]
    assert len(cases) >= 15
    for command, expected in cases:
        output = cli(["--json", "hook", "explain", command], home, env)
        data = json.loads(output)
        assert data["input"] == command, (command, data)
        # An unchanged command has no output.
        assert data["output"] == (None if expected == command else expected), (command, data)

    missing = clean_env(home, [home / "empty-bin"])
    (home / "empty-bin").mkdir(exist_ok=True)
    output = cli(["hook", "explain", "cargo build"], home, missing)
    assert "not found on PATH" in output, output
    human = cli(["hook", "explain", "pnpm test"], home, env)
    assert "queue" in human and f"{prefix} run --agent -- pnpm test" in human, human
    unchanged = cli(["hook", "explain", "cargo fmt"], home, env)
    assert "not a recognized build" in unchanged, unchanged
    small = cli(["hook", "explain", "vitest run src/a.test.ts"], home, env)
    assert "small test run" in small, small


def test_protocol_rewrites(home, env, prefix):
    expected = f"{prefix} run --agent -- pnpm test"
    claude_event = pre_tool(
        "pnpm test",
        description="run tests",
        timeout=30,
        extra={"keep": [1, 2, 3]},
    )
    output = hook("claude", json.dumps(claude_event), home, env)
    answer = json.loads(output)
    assert "permissionDecision" not in output.decode()
    hook_output = answer["hookSpecificOutput"]
    assert set(hook_output.keys()) == {"hookEventName", "updatedInput"}
    assert hook_output["hookEventName"] == "PreToolUse"
    updated = hook_output["updatedInput"]
    assert updated["command"] == expected
    original = claude_event["tool_input"]
    assert set(updated.keys()) == set(original.keys())
    for key in ("description", "timeout", "extra"):
        assert updated[key] == original[key]

    codex_event = pre_tool(
        "pnpm test",
        description="run tests",
        timeout=30,
        extra={"keep": [1, 2, 3]},
    )
    output = hook("codex", json.dumps(codex_event), home, env)
    assert json.loads(output) == {
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": {"command": expected},
        }
    }

    output = hook(
        "opencode",
        json.dumps({"command": "pnpm test", "cwd": "/tmp/project"}),
        home,
        env,
    )
    assert json.loads(output) == {"command": expected}

    for agent, event in [
        ("claude", pre_tool("cargo fmt")),
        ("codex", pre_tool("cargo fmt")),
        ("opencode", {"command": "cargo fmt", "cwd": "/tmp/project"}),
    ]:
        assert_empty(hook(agent, json.dumps(event), home, env), (agent, "unchanged"))

    off = clean_env(home, env["PATH"].split(os.pathsep), PUFFKIP_HOOK="off")
    for agent, event in [
        ("claude", pre_tool("pnpm test")),
        ("codex", pre_tool("pnpm test")),
        ("opencode", {"command": "pnpm test", "cwd": "/tmp/project"}),
    ]:
        assert_empty(hook(agent, json.dumps(event), home, off), (agent, "disabled"))


def test_opencode_plugin(home, env, prefix):
    node = shutil.which("node")
    if node is None:
        print("node is missing: OpenCode plugin NOT tested")
        return
    template = (ROOT / "integrations/opencode-plugin.js").read_text()
    assert "Managed by Puffkip" in template
    assert "puffkip integrations disable opencode --hooks" in template
    assert "__PUFFKIP_EXE__" in template
    harness = home / "plugin-harness.mjs"
    harness.write_text(
        """import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";
const [pluginPath, mode, expected] = process.argv.slice(2);
const plugin = (await import(pathToFileURL(pluginPath).href)).default;
assert.equal(plugin.id, "puffkip");
await plugin.setup({});
await plugin.setup({ shell: {} });
let handler = null;
const ctx = {
  shell: {
    hook: async (name, callback) => {
      assert.equal(name, "create.before");
      handler = callback;
      return { dispose: async () => {} };
    },
  },
};
await plugin.setup(ctx);
assert.equal(typeof handler, "function");
const invocation = {
  command: "pnpm test",
  cwd: process.cwd(),
  timeout: 0,
  shell: "/bin/sh",
  env: { ...process.env },
};
await handler(invocation);
if (mode === "rewrite") assert.equal(invocation.command, expected);
else assert.equal(invocation.command, "pnpm test");
"""
    )

    def run_plugin(exe, mode, expected=""):
        plugin = template.replace("__PUFFKIP_EXE__", json.dumps(exe))
        path = home / f"puffkip-plugin-{mode}-{abs(hash(exe))}.mjs"
        path.write_text(plugin)
        result = subprocess.run(
            [node, str(harness), str(path), mode, expected],
            cwd=str(home),
            env=env,
            capture_output=True,
            timeout=15,
        )
        assert result.returncode == 0, (mode, exe, result.stdout, result.stderr)

    expected = f"{prefix} run --agent -- pnpm test"
    run_plugin(str(BINARY), "rewrite", expected)
    run_plugin(str(home / "missing" / "puffkip"), "unchanged")


def test_pi_extensions(home, env, prefix):
    node = shutil.which("node")
    if node is None:
        print("node is missing: Pi and OMP extensions NOT tested")
        return
    harness = home / "extension.mjs"
    harness.write_text("""
import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";
const [file, client, prefix] = process.argv.slice(2);
const register = (await import(pathToFileURL(file).href)).default;
let call;
register({ on(name, fn) { assert.equal(name, "tool_call"); call = fn; } });
async function execute(command, toolName = "bash") {
    const event = { toolName, input: { command, timeout: 10 } };
    const result = await call(event, { cwd: process.cwd() });
    if (client === "pi") assert.equal(result, undefined);
    else assert.equal(event.input.command, command);
    const input = result?.input ?? event.input;
    assert.equal(input.timeout, 10);
    return input.command;
}
const heavy = "pnpm test";
const wrapped = prefix + " run --agent -- " + heavy;
assert.equal(await execute(heavy), wrapped);
assert.equal(await execute(wrapped), wrapped);
assert.equal(await execute("git status"), "git status");
assert.equal(await execute(heavy, "other"), heavy);
process.env.PUFFKIP_HOOK = "off";
assert.equal(await execute(heavy), heavy);
delete process.env.PUFFKIP_HOOK;
assert.equal(await execute("pnpm test"), wrapped);
""")
    for client in ("pi", "omp"):
        cli(["integrations", "enable", client, "--hooks", "--yes"], home, env)
        ext = home / f".{client}/agent/extensions/puffkip.js"
        module = home / f"{client}.mjs"
        module.write_bytes(ext.read_bytes())
        result = subprocess.run([node, harness, module, client, prefix],
                                cwd=home, env=env, capture_output=True, timeout=15)
        assert result.returncode == 0, (client, result.stderr)
        cli(["integrations", "disable", client, "--hooks", "--yes"], home, env)
        assert not ext.exists()


def main():
    binary = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else DEFAULT_BINARY.resolve()
    global BINARY
    BINARY = binary
    assert BINARY.is_file(), BINARY

    with tempfile.TemporaryDirectory(prefix="puffkip-hooks-") as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir(mode=0o700)
        bin_dir = root / "bin"
        write_fake_tools(bin_dir, ["pnpm", "cargo", "vitest", "tsc", "docker", "npm", "go"])
        env = clean_env(home, [bin_dir])

        test_protocol_edges(home, env)

        prefix = str(BINARY)
        test_scanner_cases(home, env, prefix)
        test_protocol_rewrites(home, env, prefix)
        test_opencode_plugin(home, env, prefix)
        test_pi_extensions(home, env, prefix)

    print("hook tests passed")


if __name__ == "__main__":
    main()
