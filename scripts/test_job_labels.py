"""R29 isolated job label smoke. Run with an explicit binary path from the repository.

Everything runs in a short /tmp home with a private daemon, a synthetic Git
checkout and a synthetic Orca executable. No Cargo, SSH, Git command, agent
process, service manager or live host state is used.
"""
from pathlib import Path
import argparse
import json
import subprocess as sp
import tempfile

import test_settings as term

CANARY = "sensitive-fixture-7821"
LABEL = "MintTree"
DEFAULT_BINARY = Path(__file__).resolve().parents[1] / "target/debug/puffkip"


def make_orca_fixture(home, worktree):
    """Create a fake Orca CLI reporting one local worktree as JSON."""
    script = home / "orca-fixture"
    body = json.dumps({"result": {"worktree": {
        "id": "w1",
        "path": str(worktree),
        "hostId": "local",
        "identity": {"executionHostId": "local"},
    }}}, separators=(",", ":"))
    assert "'" not in body, body
    script.write_text(
        "#!/bin/sh\n"
        '[ "$1" = worktree ] && [ "$2" = current ] && [ "$3" = --json ] || exit 29\n'
        f"printf '%s\\n' '{body}'\n"
    )
    script.chmod(0o700)
    return script


def exercise(home, binary):
    term.BINARY = binary
    cwd = home / CANARY / "feature-cart"
    git = cwd / ".git"
    git.mkdir(parents=True)
    (git / "HEAD").write_text("ref: refs/heads/" + CANARY + "-branch\n")
    root = cwd.resolve()
    orca = make_orca_fixture(home, root)
    base_env = term.env_for(home)
    submit_env = base_env | {
        "CLAUDE_CODE_SESSION_ID": CANARY + "-session",
        "ORCA_CLI_COMMAND": str(orca.resolve()),
        "ORCA_TERMINAL_HANDLE": CANARY + "-terminal",
        "ORCA_STRUCTURED_SESSION": "1",
    }
    state = home / ".puffkip"
    aliases = state / "aliases.json"
    raw_tokens = ("feature-cart", CANARY, str(cwd), str(root), CANARY + "-branch",
                  CANARY + "-session", CANARY + "-terminal")

    def run(*args, cwd_for=None, env=None, timeout=8):
        result = sp.run(
            [str(binary), *args],
            cwd=cwd_for or cwd,
            env=env or base_env,
            capture_output=True,
            timeout=timeout,
        )
        combined = result.stdout + result.stderr
        assert CANARY.encode() not in combined, (args, result.stdout, result.stderr)
        return result

    def ask(*args):
        result = run(*args, "--json")
        assert result.returncode == 0, (args, result.returncode,
                                        result.stdout, result.stderr)
        return json.loads(result.stdout)

    def check_machine_privacy():
        for args in (("status",), ("status", "--group-by", "worktree"),
                     ("origin", "1")):
            result = run(*args, "--json")
            assert result.returncode == 0, (args, result.returncode,
                                            result.stdout, result.stderr)
            text = result.stdout.decode("utf-8", "replace")
            for token in (LABEL, *raw_tokens):
                assert token not in text, (args, token)

    with term.isolated_daemon(home, base_env, binary):
        host = ask("status")["host"]
        assert host, "isolated daemon returned no host"
        submitted = sp.run(
            [str(binary), "run", "--id", "example0", "--mib", "10485760",
             "--", "/usr/bin/true"],
            cwd=cwd,
            env=submit_env,
            capture_output=True,
            timeout=12,
        )
        assert CANARY.encode() not in submitted.stdout + submitted.stderr

        origin_doc = ask("origin", "1")
        assert origin_doc["ticket"] == 1, origin_doc
        origin = origin_doc["origin"]
        assert origin["agent"]["value"] == "claude", origin["agent"]
        assert origin["launcher"]["value"] == "Orca", origin["launcher"]
        # A delayed optional workspace lookup keeps the declaration at medium
        # confidence. The label must not promote it to a verified workspace.
        launcher = origin["launcher"]
        assert (launcher["source"], launcher["confidence"]) in {
            ("orca", "high"), ("declared", "medium")
        }, launcher
        assert origin["worktree"]["source"] == "git", origin["worktree"]
        digest = origin["worktree"]["value"]
        assert len(digest) == 64 and all(c in "0123456789abcdef" for c in digest)
        key = "W-" + digest
        check_machine_privacy()

        # Preview must describe the proposed label without writing anything.
        assert not aliases.exists()
        cache = state / "worktrees.json"
        assert cache.stat().st_mode & 0o077 == 0
        assert CANARY not in cache.read_text()
        assert "feature-cart" in cache.read_text()
        preview = run("alias", "1", "worktree", LABEL)
        assert preview.returncode == 0, (preview.stdout, preview.stderr)
        assert LABEL.encode() in preview.stdout and b"--yes" in preview.stdout
        assert LABEL not in json.dumps(ask("alias", "1", "worktree", LABEL))
        assert not aliases.exists(), "alias preview wrote aliases.json"

        applied = run("alias", "1", "worktree", LABEL, "--yes")
        assert applied.returncode == 0, (applied.stdout, applied.stderr)
        assert aliases.is_file(), "alias apply did not write aliases.json"
        stored_bytes = aliases.read_bytes()
        assert CANARY.encode() not in stored_bytes
        assert str(cwd).encode() not in stored_bytes
        stored = json.loads(stored_bytes)
        assert stored.get(key) == LABEL, stored
        assert ask("origin", "1") == origin_doc
        check_machine_privacy()
        call = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "status", "arguments": {"host": host, "group_by": "worktree"}}}
        reply = sp.run([binary, "mcp", "--host", host], env=base_env, cwd=cwd,
                       capture_output=True, input=json.dumps(call)+"\n", text=True,
                       check=True, timeout=10)
        page = json.loads(json.loads(reply.stdout)["result"]["content"][0]["text"])
        assert page["jobs"][0]["ticket"] == 1
        assert all(t not in reply.stdout + reply.stderr for t in (LABEL, *raw_tokens))
        with term.terminal(cwd, base_env, ["top"], width=80, height=24) as small:
            term.dashboard(small)
            small.until_screen(lambda t: "Worktree MintTree" in t and "Claude Code → Orca" in t,
                               "compact job details")
            small.send(b"q")
            small.finish()

        # Unknown tickets are refused for preview, apply and removal.
        for bad_args in (
            ("alias", "999", "worktree", "UnknownLabel"),
            ("alias", "999", "worktree", "UnknownLabel", "--yes"),
            ("alias", "999", "worktree", "--remove", "--yes"),
        ):
            refused = run(*bad_args)
            assert refused.returncode != 0, (bad_args, refused.stdout, refused.stderr)
            assert aliases.read_bytes() == stored_bytes, bad_args

        # Main dashboard (before g) shows the worktree nickname and job labels.
        pty_env = base_env | {"NO_COLOR": "1"}
        with term.terminal(cwd, pty_env, ["top"], width=140, height=40) as app:
            term.dashboard(app)
            app.until_screen(
                lambda text: ("control room" in text.splitlines()[0]
                              and "Claude → Orca · MintTree" in text),
                "MintTree, Claude and Orca on the main dashboard",
            )
            assert CANARY not in app.screen.text()

            removed = run("alias", "1", "worktree", "--remove", "--yes")
            assert removed.returncode == 0, (removed.stdout, removed.stderr)
            if aliases.exists():
                after = json.loads(aliases.read_text())
                assert key not in after and LABEL not in after.values(), after
            app.until_screen(
                lambda text: ("control room" in text.splitlines()[0]
                              and LABEL not in text and "Claude → Orca · feature-cart" in text),
                "main dashboard updating after label removal",
                timeout=10,
            )
            assert app.proc.poll() is None
            app.send(b"q")
            app.finish()

        # No automatic labels when the local privacy switch is present.
        with term.terminal(home, pty_env | {"PUFFKIP_PRIVATE": "1"}, ["top"], width=140, height=40) as app:
            term.dashboard(app)
            app.until_screen(lambda t: "Claude → Orca · W-" in t, "private worktree")
            assert "feature-cart" not in app.screen.text()
            app.send(b"q")
            app.finish()

        # A fresh dashboard also stays free of the removed nickname.
        with term.terminal(cwd, pty_env, ["top"], width=140, height=40) as app:
            term.dashboard(app)
            app.until_screen(
                lambda text: ("control room" in text.splitlines()[0]
                              and "Claude" in text and "Orca" in text
                              and LABEL not in text),
                "main dashboard after label removal",
            )
            app.send(b"q")
            app.finish()

        check_machine_privacy()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("positional_binary", nargs="?", type=Path)
    parsed = parser.parse_args()
    if parsed.binary and parsed.positional_binary:
        parser.error("provide the binary path only once")
    chosen = (parsed.binary or parsed.positional_binary or DEFAULT_BINARY).resolve()
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-lbl-") as tmp:
        exercise(Path(tmp), chosen)
    print("Job labels preview, apply, refusal, dashboard update and JSON privacy passed")
