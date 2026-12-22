//! R24 integration coverage: advisory duplicate warnings never couple two
//! independent client launches.

use puffkip::{
    daemon,
    platform::{Reading, Sampler},
    policy::Sample,
};
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdout, Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct Fixed;
impl Sampler for Fixed {
    fn new(_: u64) -> Self {
        Self
    }
    fn read(&mut self, now: u64) -> Reading {
        Reading {
            sample: Some(Sample {
                measured_ms: now,
                total: 11671 << 20,
                available: 8394 << 20,
                ancestor_free: None,
                pressure_closed: false,
                pressure_mild: false,
            }),
            degraded: false,
            diagnostics: vec![],
        }
    }
}

struct Host {
    dir: tempfile::TempDir,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<std::io::Result<()>>>,
}
impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap().unwrap();
        }
    }
}
impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = thread::spawn(move || {
            daemon::serve_config(&path, Fixed, 2048 << 20, &flag, Default::default())
        });
        let host = Self {
            dir,
            stop,
            worker: Some(worker),
        };
        let start = Instant::now();
        while std::os::unix::net::UnixStream::connect(host.dir.path().join("socket")).is_err() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "isolated daemon did not start"
            );
            thread::sleep(Duration::from_millis(5));
        }
        host
    }
}

struct ReleaseGuard {
    path: PathBuf,
}
impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        let _ = fs::write(&self.path, b"release\n");
    }
}

struct ClientProc {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}
impl ClientProc {
    fn new(mut child: Child) -> Self {
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        Self {
            child: Some(child),
            stdout,
            stderr,
        }
    }
    fn finish(mut self, deadline: Instant) -> Output {
        let status = loop {
            let state = self
                .child
                .as_mut()
                .expect("client child")
                .try_wait()
                .unwrap();
            match state {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let mut child = self.child.take().expect("client child");
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("bounded client command exceeded its deadline");
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        };
        // try_wait already reaped the child; drop the handle without signalling.
        drop(self.child.take());
        let mut stdout = Vec::new();
        if let Some(mut pipe) = self.stdout.take() {
            pipe.read_to_end(&mut stdout).unwrap();
        }
        let mut stderr = Vec::new();
        if let Some(mut pipe) = self.stderr.take() {
            pipe.read_to_end(&mut stderr).unwrap();
        }
        Output {
            status,
            stdout,
            stderr,
        }
    }
}
impl Drop for ClientProc {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn client_command(project: &Path, home: &Path, state: &Path, path_env: &OsStr) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_puffkip"));
    command
        .current_dir(project)
        .env_clear()
        .env("HOME", home)
        .env("PUFFKIP_HOME", state)
        .env("PUFFKIP_NO_PROCESS_SCAN", "1")
        .env("PATH", path_env);
    command
}

fn spawn_client(mut command: Command) -> ClientProc {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().expect("spawn isolated client");
    ClientProc::new(child)
}

fn why_json(
    project: &Path,
    home: &Path,
    state: &Path,
    path_env: &OsStr,
    id: &str,
    deadline: Instant,
) -> Output {
    let mut command = client_command(project, home, state, path_env);
    command.args(["why", id, "--json"]);
    let call_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
    spawn_client(command).finish(call_deadline)
}

fn poll_why(
    project: &Path,
    home: &Path,
    state: &Path,
    path_env: &OsStr,
    id: &str,
    deadline: Instant,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    loop {
        let output = why_json(project, home, state, path_env, id, deadline);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success()
            && let Ok(value) = serde_json::from_slice::<Value>(&output.stdout)
            && ready(&value)
        {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "why {id} did not reach the expected state: status={:?} stdout={stdout} stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_file(path: &Path, deadline: Instant, label: &str) {
    loop {
        if path.exists() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn shell_quote(path: &Path) -> String {
    format!(
        "'{}'",
        path.to_str()
            .expect("UTF-8 fixture path")
            .replace('\'', "'\\''")
    )
}

struct Outcome {
    first_ticket: u64,
    second_ticket: u64,
    order: String,
    first_stdout: String,
    second_stdout: String,
    first_code: Option<i32>,
    second_code: Option<i32>,
}

fn run_scenario(warnings: bool) -> Outcome {
    let host = Host::new();
    let home = tempfile::tempdir().unwrap();
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let project = home.path().join("project");
    let git = project.join(".git");
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/synthetic-r24\n").unwrap();
    let bin = home.path().join("bin");
    let control = home.path().join("control");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&control).unwrap();
    let release = control.join("release");
    let order = control.join("order");
    let _release_guard = ReleaseGuard {
        path: release.clone(),
    };
    let ctrl = shell_quote(&control);
    let script = format!(
        r#"#!/bin/sh
set -eu
if [ "$1" != "typecheck" ]; then
  printf 'unexpected argv\n' >&2
  exit 64
fi
CTRL={ctrl}
if mkdir "$CTRL/first.lock" 2>/dev/null; then
  role=first
  code=0
else
  role=second
  code=7
fi
printf '%s\n' "$role" >> "$CTRL/order"
: > "$CTRL/started-$role"
printf 'fixture-%s-started\n' "$role"
i=0
while [ ! -f "$CTRL/release" ]; do
  i=$((i + 1))
  if [ "$i" -ge 300 ]; then
    printf 'fixture-%s-barrier-timeout\n' "$role" >&2
    exit 70
  fi
  sleep 0.02
done
printf 'fixture-%s-done\n' "$role"
exit "$code"
"#
    );
    let pnpm = bin.join("pnpm");
    fs::write(&pnpm, script).unwrap();
    fs::set_permissions(&pnpm, fs::Permissions::from_mode(0o700)).unwrap();
    let path_env =
        std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let state = host.dir.path();
    let deadline = Instant::now() + Duration::from_secs(20);

    let first_id = if warnings {
        "dup-on-first"
    } else {
        "dup-off-first"
    };
    let second_id = if warnings {
        "dup-on-second"
    } else {
        "dup-off-second"
    };
    let submit = |id: &str, agent: &str, session: &str| {
        let mut command = client_command(&project, home.path(), state, &path_env);
        command
            .env("PUFFKIP_AGENT", agent)
            .env("PUFFKIP_SESSION", session);
        if !warnings {
            command.env("PUFFKIP_DUPLICATE_WARNINGS", "0");
        }
        command.args(["run", "--id", id, "--mib", "32", "--", "pnpm", "typecheck"]);
        spawn_client(command)
    };

    let first_proc = submit(first_id, "claude", "synthetic-r24-session-a");
    wait_for_file(
        &control.join("started-first"),
        deadline,
        "first fixture launch",
    );
    let first_why = poll_why(
        &project,
        home.path(),
        state,
        &path_env,
        first_id,
        deadline,
        |value| value["result"]["Job"]["job"]["phase"] == "Running",
    );
    let first_ticket = first_why["result"]["Job"]["job"]["ticket"]
        .as_u64()
        .expect("first ticket");
    assert_eq!(first_ticket, 1, "first fixture ticket");
    assert_eq!(first_why["result"]["Job"]["job"]["phase"], "Running");

    let second_proc = submit(second_id, "codex", "synthetic-r24-session-b");
    let second_why = poll_why(
        &project,
        home.path(),
        state,
        &path_env,
        second_id,
        deadline,
        |value| value["result"]["Job"]["job"]["phase"] == "Queued",
    );
    let second_job = &second_why["result"]["Job"]["job"];
    let second_ticket = second_job["ticket"].as_u64().expect("second ticket");
    assert_eq!(second_ticket, 2, "second fixture ticket");
    assert_eq!(second_job["phase"], "Queued");
    if warnings {
        assert_eq!(second_job["duplicate_of"].as_u64(), Some(1));
    } else {
        assert!(
            second_job.get("duplicate_of").is_none(),
            "disabled warnings must omit duplicate_of: {second_job}"
        );
    }
    assert!(!control.join("started-second").exists());
    assert_eq!(fs::read_to_string(&order).unwrap(), "first\n");

    fs::write(&release, b"release\n").unwrap();
    let first_output = first_proc.finish(deadline);
    let second_output = second_proc.finish(deadline);

    let first_code = first_output.status.code();
    let second_code = second_output.status.code();
    let first_stdout = String::from_utf8_lossy(&first_output.stdout).into_owned();
    let second_stdout = String::from_utf8_lossy(&second_output.stdout).into_owned();
    let first_stderr = String::from_utf8_lossy(&first_output.stderr).into_owned();
    let second_stderr = String::from_utf8_lossy(&second_output.stderr).into_owned();

    assert_eq!(first_code, Some(0), "first stderr: {first_stderr}");
    assert_eq!(second_code, Some(7), "second stderr: {second_stderr}");
    assert!(
        first_stdout.contains("fixture-first-started"),
        "{first_stdout:?}"
    );
    assert!(
        first_stdout.contains("fixture-first-done"),
        "{first_stdout:?}"
    );
    assert!(!first_stdout.contains("fixture-second"), "{first_stdout:?}");
    assert!(
        second_stdout.contains("fixture-second-started"),
        "{second_stdout:?}"
    );
    assert!(
        second_stdout.contains("fixture-second-done"),
        "{second_stdout:?}"
    );
    assert!(
        !second_stdout.contains("fixture-first"),
        "{second_stdout:?}"
    );
    assert!(
        !first_stderr.contains("Possible duplicate"),
        "{first_stderr}"
    );
    assert!(!first_stderr.contains("barrier-timeout"), "{first_stderr}");
    assert!(
        !second_stderr.contains("barrier-timeout"),
        "{second_stderr}"
    );
    if warnings {
        assert!(
            second_stderr.contains("Possible duplicate of ticket #1"),
            "second stderr: {second_stderr}"
        );
    } else {
        assert!(
            !second_stderr.contains("Possible duplicate"),
            "second stderr: {second_stderr}"
        );
    }
    let order = fs::read_to_string(&order).unwrap();
    assert_eq!(order, "first\nsecond\n");
    Outcome {
        first_ticket,
        second_ticket,
        order,
        first_stdout,
        second_stdout,
        first_code,
        second_code,
    }
}

#[test]
fn duplicate_warnings_are_advisory_and_preserve_grant_order() {
    let warnings_on = run_scenario(true);
    let warnings_off = run_scenario(false);
    assert_eq!(warnings_on.order, "first\nsecond\n");
    assert_eq!(warnings_off.order, warnings_on.order);
    assert_eq!(warnings_on.first_ticket, 1);
    assert_eq!(warnings_on.second_ticket, 2);
    assert_eq!(warnings_off.first_ticket, warnings_on.first_ticket);
    assert_eq!(warnings_off.second_ticket, warnings_on.second_ticket);
    assert_eq!(warnings_on.first_stdout, warnings_off.first_stdout);
    assert_eq!(warnings_on.second_stdout, warnings_off.second_stdout);
    assert_eq!(warnings_on.first_code, Some(0));
    assert_eq!(warnings_on.second_code, Some(7));
    assert_eq!(warnings_off.first_code, warnings_on.first_code);
    assert_eq!(warnings_off.second_code, warnings_on.second_code);
}
