"""Local-only R11 migration and reversible R12 acceptance with synthetic homes."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BIN = (ROOT / "target/debug/puffkip").resolve()
HOST = "ab" * 16


def check(home):
    active = home / "other profile"
    env = dict(HOME=str(home), CODEX_HOME=str(active), PATH="/usr/bin:/bin")

    def cli(*args, ok=True):
        p = subprocess.run([BIN, *args], env=env, cwd=home, capture_output=True,
                           timeout=25, text=True, stdin=subprocess.DEVNULL)
        assert (p.returncode == 0) == ok, (args, p.stdout, p.stderr)
        return p.stdout if ok else p.stderr

    def write(path, data):
        path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        path.write_text(data)

    guides = [home / ".claude/CLAUDE.md", home / ".codex/AGENTS.md", active / "AGENTS.md",
              home / ".config/opencode/AGENTS.md", home / ".pi/agent/AGENTS.md"]
    state = home / ".puffkip/integrations.json"
    claude = home / ".claude.json"
    pi = home / ".pi/agent/mcp.json"
    opencode = home / ".config/opencode/opencode.json"
    configs = [home / ".codex/config.toml", active / "config.toml"]
    skill = home / ".agents/skills/puffkip/SKILL.md"
    links = [home / ".claude/skills/puffkip", home / ".pi/agent/skills/puffkip"]
    assert "Pending local host" in cli("init", "--auto", "--dry-run")
    assert not list(home.iterdir())
    agy = home / ".gemini/config/mcp_config.json"
    write(agy, '{"other":true,"mcpServers":{"foreign":{"command":"keep"}}}')
    (home / ".gemini/antigravity-cli").mkdir()
    assert "agy · Antigravity CLI · detected" in cli("doctor")
    assert "agy.mcp" not in cli("init", "--auto", "--host", HOST, "--dry-run")
    cli("integrations", "enable", "agy", "--host", HOST, "--yes")
    cfg = json.loads(agy.read_text())
    assert cfg["mcpServers"]["puffkip"] == dict(command=str(BIN), args=["mcp","--host",HOST])
    assert skill.is_file()
    cfg["mcpServers"]["puffkip"]["args"] = ["edited"]
    original = agy.read_bytes()
    agy.write_text(json.dumps(cfg))
    cli("integrations","disable","agy","--yes",ok=False)
    assert json.loads(agy.read_text()) == cfg
    agy.write_bytes(original)
    cli("integrations","disable","antigravity","--yes")
    assert json.loads(agy.read_text()) == {"other":True,"mcpServers":{"foreign":{"command":"keep"}}}
    assert not skill.exists()
    cli("init", "--non-interactive", "--skill", "--yes")
    v1 = home / ".config/puffkip/setup-state.json"
    assert json.loads(v1.read_text())["version"] == 1
    base = dict(command=str(BIN), args=["mcp", "--host", HOST])
    write(claude, json.dumps({"untouched": 123, "mcpServers": {"puffkip": dict(base, type="stdio", env={})}}))
    write(pi, json.dumps({"mcpServers": {"puffkip": base}}))
    write(opencode, json.dumps({"mcp": {"servers": {"puffkip": {
        "type": "local", "command": [str(BIN), *base["args"]]}}}}))
    for path in configs:
        write(path, f'# retain\nmodel = "sample"\n[mcp_servers.puffkip]\ncommand = "{BIN}"\nargs = ["mcp", "--host", "{HOST}"]\n')
    for path, dest in zip(links, ["../../.agents/skills/puffkip", "../../../.agents/skills/puffkip"]):
        path.parent.mkdir(parents=True)
        path.symlink_to(dest)
        assert path.resolve() == skill.parent.resolve()
    auto = ["setup", "--auto", "--host", HOST]
    cli(*auto, "--yes", ok=False)
    cli(*auto, "--adopt", "--dry-run")
    assert not state.exists()
    before = {p: p.read_bytes() for p in (claude, pi, opencode, *configs)}
    cli(*auto, "--adopt", "--yes")
    assert all(p.read_bytes() == data for p, data in before.items())
    cli(*auto, "--yes")
    assert all(not path.exists() for path in guides)
    assert "codex-active" in cli("integrations", "list")
    del env["CODEX_HOME"]
    assert "inactive codex-active" in cli("integrations", "list")
    cli("integrations", "enable", "pi", "--instructions", "--yes")
    cli("integrations", "disable", "pi", "--instructions", "--yes")
    env["CODEX_HOME"] = str(home / "new profile")
    cli("integrations", "enable", "codex", "--host", HOST, "--yes")
    assert not (home / "new profile").exists() and configs[1].read_bytes() == before[configs[1]]
    env["CODEX_HOME"] = str(active)
    write(guides[0], "My own policy")
    cli("integrations", "enable", "all", "--instructions", "--yes")
    assert all(path.read_text().count("puffkip instructions begin") == 1 for path in guides)
    cli("integrations", "disable", "all", "--instructions", "--yes")
    assert guides[0].read_text() == "My own policy"
    assert all(not path.exists() for path in guides[1:])
    links[1].unlink()
    cli("doctor", "--fix", "--dry-run")
    assert not links[1].is_symlink()
    cli("doctor", "--fix", "--yes")
    assert links[1].is_symlink()
    saved = pi.read_bytes()
    pi.write_text(pi.read_text().replace(HOST, "ff" * 16))
    cli("integrations", "disable", "all", "--yes", ok=False)
    assert claude.read_bytes() == before[claude] and links[0].is_symlink()
    pi.write_bytes(saved)
    cli("integrations", "disable", "claude", "--yes")
    assert skill.exists() and not links[0].is_symlink()
    assert json.loads(claude.read_text())["untouched"] == 123
    cli("integrations", "disable", "all", "--yes")
    assert not state.exists() and not skill.exists()
    for path in configs:
        assert "# retain" in path.read_text() and "puffkip" not in path.read_text()
    write(opencode, '{\n// preserve\n"other": 1,\n}\n')
    cli("integrations", "enable", "all", "--yes", "--host", HOST)
    assert "// preserve" in opencode.read_text() and HOST in opencode.read_text()
    cli("integrations", "disable", "all", "--yes")
    assert "// preserve" in opencode.read_text()
    for path in (home / ".config", home / ".pi", pi.parent):
        path.chmod(0o775)
    for args in (["doctor"], ["integrations", "list"]):
        result = cli(*args)
        assert "chmod go-w" in result
        if args == ["doctor"]:
            assert str(home) not in result
    assert "chmod go-w" in cli("integrations", "enable", "pi", "--yes", "--host", HOST, ok=False)
    assert (home / ".pi").stat().st_mode & 0o777 == 0o775
    cli("integrations", "enable", "claude", "--yes", "--host", HOST)
    cli("integrations", "disable", "claude", "--yes")
    assert not state.exists()


def has_hook_command(value, needle):
    return any(
        isinstance(hook, dict) and needle in str(hook.get("command", ""))
        and "puffkip" in str(hook.get("command", ""))
        for hook in value.get("hooks", [])
    )


def hooks(home):
    active = home / "active profile"
    env = dict(HOME=str(home), CODEX_HOME=str(active), PATH="/usr/bin:/bin")

    def cli(*args, ok=True):
        p = subprocess.run([BIN, *args], env=env, cwd=home, capture_output=True,
                           timeout=25, text=True, stdin=subprocess.DEVNULL)
        assert (p.returncode == 0) == ok, (args, p.stdout, p.stderr)
        return p.stdout if ok else p.stderr

    def write_bytes(path, data):
        path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        path.write_bytes(data)

    def line(output, name):
        return next(l for l in output.splitlines() if l.startswith(name + " ·"))

    def hook_items(path):
        return json.loads(path.read_text())["hooks"]["PreToolUse"]

    state = home / ".puffkip/integrations.json"
    skill = home / ".agents/skills/puffkip/SKILL.md"
    claude_settings = home / ".claude/settings.json"
    claude_json = home / ".claude.json"
    codex_hooks = home / ".codex/hooks.json"
    active_hooks = active / "hooks.json"
    plugin = home / ".config/opencode/plugins/puffkip.js"
    link = home / ".claude/skills/puffkip"
    foreign = b'{"matcher":"Edit","hooks":[{"type":"command","command":"foreign tool"}]}'
    raw = (b'{\r\n\t"theme": "dark",\r\n\t"hooks": {\r\n\t\t"PreToolUse": [\r\n'
           b'\t\t\t' + foreign + b'\r\n\t\t]\r\n\t}\r\n}\r\n')
    write_bytes(claude_settings, raw)

    listing = cli("integrations", "list")
    for name in ("claude", "codex", "opencode"):
        assert "· hook off" in line(listing, name), line(listing, name)
    doctor = cli("doctor")
    for name in ("claude", "codex", "opencode"):
        assert "· hook off" in line(doctor, name), line(doctor, name)

    # Preview changes nothing and never asks for a host.
    preview = cli("integrations", "enable", "claude", "--hooks")
    assert "Preview only" in preview and "Enable claude.hook" in preview
    assert claude_settings.read_bytes() == raw
    assert not state.exists() and not skill.exists() and not link.is_symlink()

    # Enable and disable one client, preserving foreign hooks and exact bytes.
    result = cli("integrations", "enable", "claude", "--hooks", "--yes")
    assert "Enable claude.hook" in result
    enabled = claude_settings.read_bytes()
    assert foreign in enabled
    items = hook_items(claude_settings)
    assert json.loads(foreign) == items[0]
    assert has_hook_command(items[-1], " hook claude")
    assert skill.is_file() and link.is_symlink()
    assert "· hook managed" in line(cli("integrations", "list"), "claude")
    assert "· hook managed" in line(cli("doctor"), "claude")
    cli("integrations", "disable", "claude", "--hooks", "--yes")
    assert claude_settings.read_bytes() == raw
    assert not skill.exists() and not link.is_symlink() and not state.exists()

    # all --hooks covers only detected clients among the supported three.
    del env["CODEX_HOME"]
    cli("integrations", "enable", "all", "--hooks", "--yes")
    manifest = json.loads(state.read_text())["entries"]
    assert set(manifest) == {"claude.hook", "claude.link", "shared.skill"}
    assert claude_settings.read_bytes() != raw
    assert not codex_hooks.exists() and not active_hooks.exists() and not plugin.exists()
    cli("integrations", "disable", "all", "--hooks", "--yes")
    assert claude_settings.read_bytes() == raw and not state.exists()
    env["CODEX_HOME"] = str(active)

    # Created files are removed and Codex approval is noted in preview and result.
    preview = cli("integrations", "enable", "codex", "--hooks")
    assert "Enable codex.hook" in preview
    assert "Codex asks for approval of new hooks: open Codex and run /hooks" in preview
    assert not codex_hooks.exists() and not active_hooks.exists()
    result = cli("integrations", "enable", "codex", "--hooks", "--yes")
    assert "Codex asks for approval of new hooks: open Codex and run /hooks" in result
    assert codex_hooks.is_file() and active_hooks.is_file()
    assert has_hook_command(hook_items(codex_hooks)[-1], " hook codex")
    assert has_hook_command(hook_items(active_hooks)[-1], " hook codex")
    # Codex lists a hook by its status message.
    assert hook_items(codex_hooks)[-1]["hooks"][0]["statusMessage"].startswith("Puffkip: ")

    # CODEX_HOME active and inactive profiles.
    del env["CODEX_HOME"]
    inactive_listing = cli("integrations", "list")
    assert "inactive codex-active" in inactive_listing
    active_bytes = active_hooks.read_bytes()
    cli("doctor", "--fix", "--yes")
    assert active_hooks.read_bytes() == active_bytes
    cli("integrations", "disable", "all", "--hooks", "--yes")
    assert not codex_hooks.exists() and active_hooks.exists()
    assert "codex-active.hook" in state.read_text()
    env["CODEX_HOME"] = str(active)
    cli("integrations", "disable", "codex", "--hooks", "--yes")
    assert not active_hooks.exists() and not state.exists()

    # Opencode plugin file is created, reported, and removed.
    cli("integrations", "enable", "opencode", "--hooks", "--yes")
    assert plugin.is_file() and plugin.read_bytes()
    assert "· hook managed" in line(cli("integrations", "list"), "opencode")
    assert skill.is_file()
    cli("integrations", "disable", "opencode", "--hooks", "--yes")
    assert not plugin.exists() and not skill.exists() and not state.exists()

    # Unrecorded differing plugin files and unsupported clients are refused.
    write_bytes(plugin, b"// user plugin\n")
    cli("integrations", "enable", "opencode", "--hooks", "--yes", ok=False)
    assert plugin.read_bytes() == b"// user plugin\n"
    plugin.unlink()
    # Both shell extensions work independently of MCP, including edited files.
    for name in ("pi", "omp"):
        ext = home / f".{name}/agent/extensions/puffkip.js"
        assert not ext.exists()
        cli("integrations", "enable", name, "--hooks", "--dry-run")
        assert not ext.exists()
        cli("integrations", "enable", name, "--hooks", "--yes")
        original = ext.read_bytes()
        assert f'const CLIENT = "{name}"'.encode() in original and skill.is_file()
        assert not any(k.endswith(".mcp") for k in json.loads(state.read_text())["entries"])
        cli("integrations", "enable", name, "--hooks", "--yes")
        assert ext.read_bytes() == original
        assert "· hook managed" in line(cli("doctor"), name)
        ext.write_bytes(original + b"// custom")
        cli("integrations", "disable", name, "--hooks", "--yes", ok=False)
        assert "· hook edited" in line(cli("integrations", "list"), name)
        assert ext.read_bytes() == original + b"// custom"
        ext.write_bytes(original)
        cli("integrations", "disable", name, "--hooks", "--yes")
        assert not ext.exists() and not skill.exists() and not state.exists()
        ext.write_bytes(b"// custom")
        cli("integrations", "enable", name, "--hooks", "--yes", ok=False)
        assert ext.read_bytes() == b"// custom"
        ext.unlink()
    assert "--hooks" in cli("integrations", "enable", "omp", "--yes", ok=False)
    error = cli("integrations", "enable", "agy", "--hooks", "--yes", ok=False)
    assert "hooks are not available for agy yet" in error
    conflict = cli("integrations", "enable", "claude", "--hooks", "--instructions", "--yes", ok=False)
    assert "instructions" in conflict

    # Edited elements are reported and preserved.
    cli("integrations", "enable", "claude", "--hooks", "--yes")
    enabled = claude_settings.read_bytes()
    data = json.loads(enabled)
    ours = next(i for i in data["hooks"]["PreToolUse"] if has_hook_command(i, " hook claude"))
    ours["hooks"][0]["timeout"] = 99
    edited = json.dumps(data).encode()
    write_bytes(claude_settings, edited)
    assert "· hook edited" in line(cli("integrations", "list"), "claude")
    error = cli("integrations", "disable", "claude", "--hooks", "--yes", ok=False)
    assert "edited" in error and claude_settings.read_bytes() == edited
    assert cli("doctor", "--fix", "--yes", ok=False) and claude_settings.read_bytes() == edited
    write_bytes(claude_settings, enabled)
    cli("integrations", "disable", "claude", "--hooks", "--yes")
    assert claude_settings.read_bytes() == raw and not state.exists()

    # Missing entries are reported.
    cli("integrations", "enable", "claude", "--hooks", "--yes")
    enabled = claude_settings.read_bytes()
    claude_settings.unlink()
    assert "· hook missing" in line(cli("integrations", "list"), "claude")
    write_bytes(claude_settings, enabled)
    cli("integrations", "disable", "claude", "--hooks", "--yes")

    # Stale executable paths are repaired by doctor --fix for hooks and plugins.
    cli("integrations", "enable", "claude", "--hooks", "--yes")
    data = json.loads(claude_settings.read_text())
    ours = next(i for i in data["hooks"]["PreToolUse"] if has_hook_command(i, " hook claude"))
    ours["hooks"][0]["command"] = '"/old/place/puffkip" hook claude 2>/dev/null || true'
    write_bytes(claude_settings, json.dumps(data).encode())
    digest = hashlib.sha256(
        json.dumps(ours, separators=(",", ":"), sort_keys=True).encode()
    ).hexdigest()
    manifest = json.loads(state.read_text())
    manifest["entries"]["claude.hook"]["hash"] = digest
    write_bytes(state, json.dumps(manifest, indent=2).encode())
    assert "· hook stale" in line(cli("integrations", "list"), "claude")
    assert "· hook stale" in line(cli("doctor"), "claude")
    cli("doctor", "--fix", "--yes")
    repaired = hook_items(claude_settings)[-1]
    assert "hook claude" in repaired["hooks"][0]["command"]
    assert "old/place" not in repaired["hooks"][0]["command"]
    assert "· hook managed" in line(cli("integrations", "list"), "claude")
    cli("integrations", "disable", "claude", "--hooks", "--yes")
    assert json.loads(claude_settings.read_text()) == json.loads(raw)
    write_bytes(claude_settings, raw)

    cli("integrations", "enable", "opencode", "--hooks", "--yes")
    stale_plugin = b"// stale plugin\n"
    write_bytes(plugin, stale_plugin)
    manifest = json.loads(state.read_text())
    manifest["entries"]["opencode.hook"]["hash"] = hashlib.sha256(stale_plugin).hexdigest()
    write_bytes(state, json.dumps(manifest, indent=2).encode())
    assert "· hook stale" in line(cli("integrations", "list"), "opencode")
    cli("doctor", "--fix", "--yes")
    assert plugin.read_bytes() != stale_plugin
    assert "· hook managed" in line(cli("integrations", "list"), "opencode")
    cli("integrations", "disable", "opencode", "--hooks", "--yes")
    assert not plugin.exists()

    # Skill retention across MCP and hook combinations.
    cli("integrations", "enable", "claude", "--host", HOST, "--yes")
    assert skill.is_file() and link.is_symlink()
    assert claude_settings.read_bytes() == raw
    cli("integrations", "disable", "claude", "--yes")
    assert not skill.exists() and not link.is_symlink()

    cli("integrations", "enable", "claude", "--host", HOST, "--yes")
    cli("integrations", "enable", "claude", "--hooks", "--yes")
    cli("integrations", "disable", "claude", "--yes")
    assert skill.is_file() and link.is_symlink()
    assert has_hook_command(hook_items(claude_settings)[-1], " hook claude")
    cli("integrations", "disable", "claude", "--hooks", "--yes")
    assert not skill.exists() and not link.is_symlink()

    cli("integrations", "enable", "claude", "--host", HOST, "--yes")
    cli("integrations", "enable", "claude", "--hooks", "--yes")
    cli("integrations", "disable", "claude", "--hooks", "--yes")
    assert skill.is_file() and link.is_symlink()
    assert claude_settings.read_bytes() == raw
    cli("integrations", "disable", "claude", "--yes")
    assert not skill.exists() and not link.is_symlink()

    # disable all without --hooks keeps hooks installed, and vice versa.
    cli("integrations", "enable", "claude", "--host", HOST, "--yes")
    cli("integrations", "enable", "claude", "--hooks", "--yes")
    cli("integrations", "disable", "all", "--yes")
    assert skill.is_file() and link.is_symlink()
    assert has_hook_command(hook_items(claude_settings)[-1], " hook claude")
    cli("integrations", "disable", "all", "--hooks", "--yes")
    assert claude_settings.read_bytes() == raw
    assert not skill.exists() and not link.is_symlink() and not state.exists()

    # all --hooks across every detected hook-capable client.
    (home / ".pi/agent").mkdir(parents=True, exist_ok=True, mode=0o700)
    cli("integrations", "enable", "all", "--hooks", "--yes")
    manifest = json.loads(state.read_text())["entries"]
    for key in ("claude.hook", "codex.hook", "codex-active.hook", "opencode.hook", "pi.hook", "omp.hook"):
        assert key in manifest
    assert codex_hooks.is_file() and active_hooks.is_file() and plugin.is_file()
    cli("integrations", "disable", "all", "--hooks", "--yes")
    assert claude_settings.read_bytes() == raw
    assert not codex_hooks.exists() and not active_hooks.exists() and not plugin.exists()
    assert not skill.exists() and not link.is_symlink() and not state.exists()

    # --auto never installs hooks.
    (home / ".codex").mkdir(exist_ok=True, mode=0o700)
    (home / ".config/opencode").mkdir(parents=True, exist_ok=True, mode=0o700)
    auto = cli("init", "--auto", "--host", HOST, "--dry-run")
    assert "Enable claude.hook" not in auto and "Enable codex.hook" not in auto
    assert "Enable opencode.hook" not in auto
    assert "pi.hook" not in auto and "omp." not in auto
    assert claude_settings.read_bytes() == raw and not state.exists()


with tempfile.TemporaryDirectory() as h:
    check(Path(h))
with tempfile.TemporaryDirectory() as h:
    hooks(Path(h))
print("R11 adoption, profile isolation, optional guidance, repairs, hooks and rollback passed")
