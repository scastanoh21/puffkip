"""R23 isolated smoke. Run with an optional binary path from the repository."""
import json
from pathlib import Path
import subprocess as sp
import tempfile

import test_settings as term
from test_origin import CLI, CANARY, daemon


def exercise(home):
    term.BINARY = CLI
    env = term.env_for(home)
    cwd = home / CANARY / "cart-checkout"
    git = cwd / ".git"
    git.mkdir(parents=True)
    (git / "HEAD").write_text("ref: refs/heads/" + CANARY + "\n")
    session = {"CLAUDE_CODE_SESSION_ID": CANARY + "-a"}

    def ask(*args, **extra):
        r = sp.run([CLI, *args, "--json"], cwd=cwd, env=env | extra,
                   capture_output=True, timeout=8, check=True)
        assert CANARY.encode() not in r.stdout + r.stderr
        assert b"cart-checkout" not in r.stdout + r.stderr
        return json.loads(r.stdout)

    with daemon(CLI, env, cwd):
        host = ask("status")["host"]
        for index, key in enumerate("aba"):
            # Impossible synthetic requests give stable tickets regardless of free RAM.
            r = sp.run([CLI, "run", "--id", f"example{index}", "--mib", "10485760",
                        "--", "/usr/bin/true"], cwd=cwd, capture_output=True,
                       env=env | {"CLAUDE_CODE_SESSION_ID": CANARY + "-" + key}, timeout=10)
            assert CANARY.encode() not in r.stdout + r.stderr
        assert b"cart-checkout" not in r.stdout + r.stderr
        full = ask("status", "--group-by", "session")
        assert full["total"] == 3 and len(full["groups"]) == 2, full
        assert full["observed"]["count"] is None
        mine = ask("status", "--mine", **session)
        assert [j["ticket"] for j in mine["jobs"]] == [1, 3]
        digest = mine["groups"][0]["key"]
        (home / ".puffkip/aliases.json").write_text(json.dumps({"S-" + digest: "LocalMint"}))
        (git / "HEAD").write_text("ref: refs/heads/changed\n")
        for cmd in ("status", "history"):
            for extra in ({}, session | {"CODEX_THREAD_ID": "different"}):
                result = ask(cmd, "--mine", **extra)
                assert result["jobs"] == [] and result["notice"]
            data = ask(cmd, "--session", digest)
            assert data["groups"] == mine["groups"] and data["jobs"] == mine["jobs"]
            assert "LocalMint" not in json.dumps(data)
            assert len(ask(cmd, "--agent", "claude", "--group-by", "project")["groups"]) == 1
            assert ask(cmd, "--worktree", "0"*64)["jobs"] == []
        assert ask("history", "--limit", "1", "--mine", **session)["next"] == 1
        assert ask("history", "--after", "1", "--mine", **session)["jobs"] == mine["jobs"][1:]

        queries = [{"group_by": "session", "after": n, "limit": 2} for n in (0, 2)]
        queries += [{"session": digest}, {"mine": True}, {"mutate": True}, {"host": "0"*32}]
        calls = "".join(json.dumps({"jsonrpc": "2.0", "id": n, "method": "tools/call",
                                     "params": {"name": "status", "arguments": {"host": host} | q}})
                        + "\n" for n, q in enumerate(queries))
        r = sp.run([CLI, "mcp", "--host", host], env=env | session, cwd=cwd, capture_output=True,
                   text=True, input=calls, timeout=12, check=True)
        for marker in (CANARY, "LocalMint", "current_branch", "example0"):
            assert marker not in r.stdout + r.stderr
        replies = list(map(json.loads, r.stdout.splitlines()))
        assert len(replies) == len(queries)
        assert all("error" in x for x in replies[3:])
        pages = [json.loads(x["result"]["content"][0]["text"]) for x in replies[:3]]
        assert [x["next"] for x in pages[:2]] == [2, None]
        assert [x["total"] for x in pages] == [3, 3, 2]
        assert pages[0]["jobs"] + pages[1]["jobs"] == full["jobs"]
        for key in ("jobs", "groups", "observed"):
            assert pages[2][key] == mine[key]

        for width, height in ((80, 24), (120, 36)):
            for colors in ({}, {"NO_COLOR": "1"}):
                with term.terminal(cwd, env | colors, ["top"], width, height) as app:
                    app.until_text("quit")
                    app.send(b"g")
                    frame = app.until_text("Observed external")
                    app.send(b"\r")
                    frame += app.until_screen(lambda text: "Branch at enqueue B-" in text and
                                              "Current branch B-" in text, "both branch labels")
                    assert CANARY.encode() not in frame
                    app.send(b"r")
                    app.until_text("Observed external")
                    term.close_to_dashboard(app)
                    app.send(b"q")
                    app.finish()
    assert ask("history", "--mine", **session)["total"] == 2


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pk-g-") as path:
        exercise(Path(path))
    print("Grouped status, offline history, MCP and four live PTYs passed")
