"""Synthetic provenance, cutover and recovery. No real agents or host state."""
from contextlib import contextmanager, closing
from pathlib import Path
import json
import sqlite3
import subprocess as sp
import sys
import tempfile
import time

CLI = Path(sys.argv[1]).resolve() if len(sys.argv)>1 else Path(__file__).resolve().parents[1]/"target/debug/puffkip"
OLD = Path(sys.argv[2]).resolve() if len(sys.argv)>2 else CLI
CANARY = "sensitive-fixture-7821"


@contextmanager
def daemon(binary, env, cwd):
    proc = sp.Popen([binary,"daemon"], cwd=cwd, env=env, stderr=sp.PIPE)
    try:
        until = time.monotonic()+12
        while proc.poll() is None and time.monotonic()<until:
            if sp.run([binary,"status"], env=env, cwd=cwd, capture_output=True, timeout=4).returncode==0:
                yield
                return
            time.sleep(.1)
        raise AssertionError("isolated daemon unavailable")
    finally:
        if proc.poll() is None:
            proc.terminate()
        _, err = proc.communicate(timeout=6)
        assert CANARY.encode() not in err


def exercise(home):
    cwd = home/CANARY
    git = cwd/".git"
    git.mkdir(parents=True)
    head = git/"HEAD"
    head.write_text("ref: refs/heads/"+CANARY+"\n")
    hc = home/"hc"
    hc.write_text("""#!/bin/sh
printf '{"address":"%s","state":"live","parent":"tcf"}\\n' "$3"
""")
    hc.chmod(0o700)
    env = dict(HOME=str(home), PATH=str(home)+":/usr/bin:/bin", PUFFKIP_NO_PROCESS_SCAN="1")
    state = home/".puffkip"
    db = state/"puffkip.db"

    def ask(*args, binary=CLI, **extra):
        r = sp.run([binary,*args,"--json"],env=env|extra,cwd=cwd,capture_output=True,timeout=6)
        assert not r.returncode, r.stderr
        assert CANARY.encode() not in r.stdout+r.stderr
        return json.loads(r.stdout)

    def submit(binary, key, extra):
        # A request larger than physical RAM is recorded even if it cannot run.
        r = sp.run([binary,"run","--id",key,"--mib","10485760","--","/usr/bin/true"],
                   cwd=cwd,env=env|extra,capture_output=True,timeout=10)
        assert CANARY.encode() not in r.stdout+r.stderr
        return ask("why",key,binary=binary)["result"]["Job"]["job"]["ticket"]

    def snapshot(c):
        return [c.execute(q).fetchall() for q in (
            "SELECT key,value FROM meta WHERE key='host'",
            "SELECT ticket,phase,attribution FROM jobs ORDER BY ticket",
            "SELECT seq,ticket,data FROM events ORDER BY seq")]

    with daemon(OLD,env,cwd):
        host = ask("status",binary=OLD)["host"]
        first = submit(OLD,"first",{})
    with closing(sqlite3.connect(db)) as c:
        # Without an old binary emulate its extension-free schema and attribution.
        if OLD==CLI:
            c.execute("DELETE FROM meta WHERE key='origin.version'")
            c.execute("DROP INDEX jobs_attributed")
            c.execute("UPDATE jobs SET attribution=NULL")
        c.execute("""CREATE TRIGGER interrupt BEFORE INSERT ON meta
                  WHEN NEW.key='origin.version' BEGIN SELECT RAISE(ABORT,'cut'); END""")
        c.commit()
        before = snapshot(c)
        assert before[2]
    r = sp.run([CLI,"daemon"],env=env,cwd=cwd,capture_output=True,timeout=6)
    assert r.returncode!=0
    with closing(sqlite3.connect(db)) as c:
        assert snapshot(c)==before
        assert not c.execute("SELECT 1 FROM sqlite_master WHERE name='jobs_attributed'").fetchall()
        c.execute("DROP TRIGGER interrupt")
        c.commit()
    backup = db.read_bytes()
    for _ in range(2):
        with daemon(CLI,env,cwd):
            assert ask("status")["host"]==host
            assert ask("origin",str(first))["origin"] is None
            with closing(sqlite3.connect(db)) as c:
                assert snapshot(c)==before
    db.write_bytes(backup)
    with daemon(OLD,env,cwd):
        assert ask("status",binary=OLD)["host"]==host
    extra = dict(PUFFKIP_AGENT="claude",PUFFKIP_SESSION=CANARY,HC_TERMINAL_ID="t12a")
    with daemon(CLI,env,cwd):
        ticket = submit(CLI,"second",extra)
        def preview(**e):
            return ask("origin",**e)["origin"]
        saved = ask("origin",str(ticket))["origin"]
        assert saved == preview(**extra), (saved, preview(**extra))
        assert saved["launcher"]["value"]=="Herdr Core"
        assert saved["parent"]["value"] and saved["worktree"]["value"]
        moved = preview(**(extra|dict(HC_TERMINAL_ID="t121")))
        assert moved["session"]==saved["session"] and moved["terminal"]!=saved["terminal"]
        for change in (dict(PUFFKIP_SESSION="second"),dict(PUFFKIP_AGENT="codex")):
            other = preview(**(extra|change))
            assert other["session"]!=saved["session"] and other["terminal"]==saved["terminal"]
        assert preview(**extra,CODEX_THREAD_ID="different")["session"]["source"]=="conflict"
        assert preview(CODEX_THREAD_ID=CANARY,CLAUDE_CODE_SESSION_ID=CANARY)["session"]["source"]=="conflict"
        assert preview()["session"]["value"] is None
        orca = dict(ORCA_STRUCTURED_SESSION="1",ORCA_AGENT_SESSION_ID=CANARY,ORCA_TERMINAL_HANDLE="example")
        a = preview(**orca)
        assert a["launcher"]["value"]=="Orca" and a["terminal"]["value"]
        b = preview(**orca,CODEX_THREAD_ID=CANARY)
        assert a["session"]["value"] and a["session"]!=b["session"]
        assert b["session"]==preview(CODEX_THREAD_ID=CANARY)["session"]
        head.write_text("ref: refs/heads/changed\n")
        assert saved["branch"]!=preview(**extra)["branch"]
        assert saved==ask("origin",str(ticket))["origin"]
    with daemon(CLI,env,cwd):
        assert saved==ask("origin",str(ticket))["origin"]
    assert CANARY.encode() not in db.read_bytes()
    print("Private origins, linked evidence, interrupted migration, restart and backup restore passed")


if __name__=="__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        exercise(Path(tmp))
