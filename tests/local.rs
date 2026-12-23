use puffkip::{
    daemon, ipc,
    platform::{Reading, Sampler},
    policy::Sample,
    protocol::{Phase, Reply, Request, Response},
};
use std::{
    os::unix::net::UnixStream,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct Fixed(bool);
impl Sampler for Fixed {
    fn new(_: u64) -> Self {
        Self(false)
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
            diagnostics: if self.0 {
                vec!["cpu_bp=1000".into()]
            } else {
                vec![]
            },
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
        self.worker.take().unwrap().join().unwrap().unwrap();
    }
}
impl Host {
    fn restart(&mut self) {
        self.restart_with(|_| {});
    }
    fn restart_with(&mut self, offline: impl FnOnce(&std::path::Path)) {
        self.stop.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap().unwrap();
        let path = self.dir.path().to_owned();
        offline(&path);
        std::fs::remove_file(path.join("socket")).unwrap();
        self.stop.store(false, Ordering::Release);
        let flag = self.stop.clone();
        self.worker = Some(thread::spawn(move || {
            daemon::serve_options(&path, Fixed(false), 2048 << 20, &flag, Default::default())
        }));
        let start = Instant::now();
        while UnixStream::connect(self.dir.path().join("socket")).is_err() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn new() -> Self {
        Self::configured(Default::default())
    }
    fn configured(config: puffkip::adaptive::Config) -> Self {
        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = thread::spawn(move || {
            daemon::serve_config(&path, Fixed(config.adaptive), 2048 << 20, &flag, config)
        });
        let host = Self {
            dir,
            stop,
            worker: Some(worker),
        };
        let start = Instant::now();
        while std::os::unix::net::UnixStream::connect(host.dir.path().join("socket")).is_err() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        host
    }
    fn send(&self, r: Request) -> UnixStream {
        let mut s = UnixStream::connect(self.dir.path().join("socket")).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        ipc::send(&mut s, &r).unwrap();
        s
    }
    fn call(&self, r: Request) -> Response {
        ipc::receive(&mut self.send(r)).unwrap()
    }
    fn submit(&self, i: u64) -> UnixStream {
        let mut s = self.send(Request::Submit {
            warn_duplicates: false,
            key: None,
            hint: None,
            attribution: None,
            id: i.to_string(),
            bytes: 1 << 20,
        });
        assert!(matches!(reply(&mut s),Reply::Queued(j) if j.ticket==i));
        s
    }
    fn cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_puffkip"))
            .current_dir(self.dir.path())
            .env_clear()
            .env("PUFFKIP_NO_PROCESS_SCAN", "1")
            .env("ORCA_CLI_COMMAND", "")
            .env("PUFFKIP_HOME", self.dir.path())
            .args(args)
            .output()
            .unwrap()
    }
}
#[test]
fn online_doctor_and_service_guard_use_the_isolated_host() {
    let host = Host::new();
    let result = host.cli(&["doctor", "--json"]);
    let doctor: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(
        matches!(host.call(Request::ProcessRoots).result,Reply::ProcessRoots(v) if v.is_empty())
    );
    let fields = doctor["result"]["Doctor"]["diagnostics"]
        .as_array()
        .unwrap();
    for value in [
        format!("daemon_version={}", puffkip::brand::VERSION),
        "external_builds=unknown".into(),
    ] {
        assert!(fields.iter().any(|d| d == &value));
    }
    assert!(
        fields
            .iter()
            .any(|v| v.as_str().unwrap().starts_with("sample_ms="))
    );
    assert!(
        fields
            .iter()
            .any(|v| v.as_str().unwrap().starts_with("total_bytes="))
    );
    let out = host.cli(&["service", "stop"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("drain and resolve"));
    let mut active = host.submit(1);
    grant(&mut active, 1);
    let waiting = host.submit(2);
    let health = host.call(Request::Doctor);
    assert!(
        matches!(health.result,Reply::Doctor{diagnostics,..} if diagnostics.iter().any(|d| d=="head_memory_blocked=false"))
    );
    drop(waiting);
    assert!(matches!(host.call(Request::Drain).result, Reply::Ok));
    let out = host.cli(&["service", "restart"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("drain and resolve"));
    finish(&mut active, 1);
}

#[test]
fn adapter_generation_reports_a_closed_pipe_without_panicking() {
    use std::{os::fd::OwnedFd, process::Stdio};
    let (writer, reader) = UnixStream::pair().unwrap();
    drop(reader);
    let dir = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_puffkip"))
        .current_dir(dir.path())
        .env_clear()
        .args(["adapters", "bash"])
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    let message = String::from_utf8_lossy(&result.stderr);
    assert!(
        message.contains("puffkip:") && !message.contains("panicked"),
        "{message}"
    );
}

#[test]
fn web_profiles_are_isolated_and_docker_remains_external() {
    use std::os::unix::fs::PermissionsExt;
    let h = Host::new();
    for (tool, args, profile) in [
        ("pnpm", vec!["run", "build"], "build"),
        ("tsc", vec!["-b"], "tsc"),
        ("vite", vec!["build"], "vite"),
        ("vitest", vec!["run"], "vitest"),
        ("docker", vec!["compose", "build"], "docker"),
    ] {
        let file = h.dir.path().join(tool);
        std::fs::write(&file, "#!/bin/sh\n/bin/sleep 0.02\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        let executable = format!("./{tool}");
        let mut argv = vec!["run", "--mode", "cold", "--", executable.as_str()];
        argv.extend(args);
        let out = h.cli(&argv);
        assert!(out.status.success(), "{out:?}");
        let out = h.cli(&["estimate", profile, "--mode", "cold", "--json"]);
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let estimate = &result["result"]["Read"]["estimate"];
        assert_eq!(estimate["samples"], u64::from(profile != "docker"));
        assert_eq!(
            estimate["fixed_bytes"],
            if profile == "docker" {
                6144_u64 << 20
            } else {
                5120_u64 << 20
            }
        );
    }
}

#[test]
fn delayed_helper_authenticates_before_release() {
    use std::{
        io::{Read, Write},
        os::{fd::AsRawFd, unix::process::CommandExt},
    };
    let dir = tempfile::tempdir().unwrap();
    let (mut parent, child) = UnixStream::pair().unwrap();
    let fd = child.as_raw_fd();
    let mut command = Command::new("/bin/sh");
    command.current_dir(dir.path()).env_clear().args([
        "-c",
        r#"/bin/sleep 0.05; exec "$@""#,
        "fixture",
        env!("CARGO_BIN_EXE_puffkip"),
        "__gate",
        &fd.to_string(),
        "/bin/sh",
        "-c",
        "printf x >> ran",
    ]);
    // SAFETY: fcntl is async-signal-safe and acts on the child's inherited endpoint only.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut process = command.spawn().unwrap();
    drop(child);
    parent
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut ack = [0];
    parent.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"R");
    assert!(!dir.path().join("ran").exists());
    parent.write_all(b"1").unwrap();
    drop(parent);
    assert!(process.wait().unwrap().success());
    assert_eq!(std::fs::read(dir.path().join("ran")).unwrap(), b"x");
}

#[test]
fn noninteractive_dashboard_and_recursive_heavy_shim_fail_closed() {
    let h = Host::new();
    let out = h.cli(&["dashboard"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("interactive terminal"));
    let path = h.dir.path();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_puffkip"), path.join("cargo")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_puffkip"))
        .current_dir(path)
        .env_clear()
        .env("PUFFKIP_HOME", path)
        .env("PATH", path)
        .args(["adapt", "cargo", "--", "build"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(matches!(
        h.call(Request::Status).result,
        Reply::Status { total: 0, .. }
    ));
}

#[test]
fn shell_adapters_preserve_shims_arguments_and_nested_ownership() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::Path,
    };
    for shell in ["bash", "zsh"] {
        let binary = format!("/bin/{shell}");
        if !Path::new(&binary).exists() {
            eprintln!("skipped {shell} shell fixture (executable unavailable)");
            continue;
        }
        let h = Host::new();
        let root = h.dir.path();
        let shims = root.join("mise shims");
        fs::create_dir(&shims).unwrap();
        symlink(env!("CARGO_BIN_EXE_puffkip"), shims.join("puffkip")).unwrap();
        for tool in [
            "cargo",
            "rustc",
            "docker",
            "docker-compose",
            "pnpm",
            "tsc",
            "node",
            "vite",
            "vitest",
        ] {
            let file = shims.join(tool);
            fs::write(
                &file,
                r#"#!/bin/sh
test "$MISE_FIXTURE" = active || exit 91
test -f ./wrappers || exit 92
case "$1" in
  typecheck) puffkip adapt tsc -- -b || exit 94
    if puffkip adapt docker -- compose up --build; then exit 95; fi ;;
  build) case "$0" in */cargo) puffkip adapt rustc -- nested.rs || exit 93 ;; esac ;;
  metadata) printf 'fixture-error' >&2; exit 27 ;;
esac
printf '<%s>' "$@"
"#,
            )
            .unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let script = h.cli(&["adapters", shell]);
        assert!(script.status.success());
        fs::write(root.join("wrappers"), script.stdout).unwrap();
        let run = |script: &str| {
            let now = Instant::now();
            let result = Command::new(&binary)
                .arg("-f")
                .arg("-c")
                .arg(script)
                .current_dir(root)
                .env_clear()
                .env("PATH", &shims)
                .env("HOME", root)
                .env("PUFFKIP_HOME", root)
                .env("MISE_FIXTURE", "active")
                .env("DOCKER_HOST", "tcp://127.0.0.1:1")
                .output()
                .unwrap();
            (result, now.elapsed())
        };
        if shell == "bash" {
            let (check, _) = run(r#"set -e
file=$(/usr/bin/mktemp "$HOME/puffkip.XXXXXXXX")
trap '/bin/rm -f "$file"' EXIT
puffkip adapters bash > "$file"
source "$file"
declare -F pnpm >/dev/null
declare -F docker-compose >/dev/null
puffkip_adapters_cleanup
! declare -F pnpm >/dev/null"#);
            assert!(check.status.success(), "{check:?}");
        }
        assert!(run("cargo --version").0.status.success());
        assert!(run(". ./wrappers && cargo --version").0.status.success());
        let (direct, baseline) = run("cargo --version");
        let (wrapped, bypass) = run(". ./wrappers && cargo --version");
        assert_eq!(direct.stdout, b"<--version>");
        assert_eq!(wrapped.stdout, direct.stdout);
        assert!(wrapped.status.success(), "{wrapped:?}");
        let (error, _) = run(". ./wrappers && cargo metadata");
        assert_eq!(error.status.code(), Some(27));
        assert_eq!(error.stderr, b"fixture-error");
        let (alias, _) = run("alias docker='printf untouched'; . ./wrappers && alias docker");
        assert!(
            String::from_utf8_lossy(&alias.stdout).contains("untouched"),
            "{alias:?}"
        );
        let (nested, scheduled) =
            run(r#". ./wrappers && cargo build "two words" "" '*' -- --json"#);
        assert!(nested.status.success(), "{nested:?}");
        assert_eq!(
            nested.stdout,
            b"<nested.rs><build><two words><><*><--><--json>"
        );
        let (docker, _) = run(". ./wrappers && docker -D build .");
        assert!(docker.status.success(), "{docker:?}");
        let (clean, _) = run(
            "rustc() { printf kept; }; . ./wrappers && puffkip_adapters_cleanup && rustc && cargo test",
        );
        assert_eq!(clean.stdout, b"kept<test>", "{clean:?}");
        assert!(matches!(
            h.call(Request::Status).result,
            Reply::Status { total: 2, .. }
        ));
        let state: serde_json::Value = serde_json::from_slice(&snapshot(root)).unwrap();
        assert_eq!(state["nested"].as_object().unwrap().len(), 1);
        assert_eq!(state["launches"]["2"]["external"], true);
        let (web, _) = run(r#"
set -e
. ./wrappers
. ./wrappers
export PUFFKIP_ADAPTER_MIB=32
pnpm typecheck
pnpm exec tsc -b
pnpm run build
node --max-old-space-size=256 node_modules/typescript/bin/tsc -b
tsc --noEmit
vite build
vitest run
docker --context fixture compose -f 'test file.yml' up --build -d
docker-compose -p fixture build
export PUFFKIP_ADAPTER_MIB=0
if pnpm build; then exit 96; fi
tsc --watch
vite dev
vitest --watch
pnpm exec tsc -b --watch
node server.js
docker compose up -d
function node { printf user; }
puffkip_adapters_cleanup
node
pnpm build
"#);
        assert!(web.status.success(), "{shell}: {web:?}");
        assert!(web.stdout.ends_with(b"user<build>"));
        assert!(String::from_utf8_lossy(&web.stderr).contains("PUFFKIP_ADAPTER_MIB"));
        let state: serde_json::Value = serde_json::from_slice(&snapshot(root)).unwrap();
        let jobs = state["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 11, "{shell}: {web:?}");
        for job in &jobs[2..] {
            let ticket = job["ticket"].as_u64().unwrap();
            assert_eq!(job["bytes"], 32 << 20);
            assert_eq!(
                state["launches"][ticket.to_string()]["external"],
                ticket >= 10
            );
        }
        eprintln!(
            "{shell} direct={baseline:?} adapter={bypass:?} scheduled_with_nested={scheduled:?}"
        );
    }
}

#[test]
fn estimates_survive_restart_and_never_change_fixed_admission() {
    let mut h = Host::new();
    std::os::unix::fs::symlink("/bin/sh", h.dir.path().join("cargo")).unwrap();
    let estimate = |h: &Host, mode: &str| {
        let out = h.cli(&["estimate", "cargo", "--mode", mode, "--json"]);
        assert!(out.status.success(), "{out:?}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["result"]["Read"].clone()
    };
    for code in ["0", "0", "0", "9"] {
        let out = h.cli(&[
            "run",
            "--mode",
            "cold",
            "--",
            "./cargo",
            "-c",
            &format!("/bin/sleep 0.02; exit {code}"),
        ]);
        assert_eq!(out.status.code(), Some(code.parse().unwrap()), "{out:?}");
    }
    h.restart();
    let report = estimate(&h, "cold");
    assert_eq!(report["adaptive"], false);
    assert_eq!(report["estimate"]["samples"], 3);
    assert!(report["estimate"]["predicted_bytes"].as_u64().unwrap() > 0);
    assert_eq!(report["estimate"]["fixed_bytes"], 5120_u64 << 20);
    assert_eq!(estimate(&h, "incremental")["estimate"]["samples"], 0);
    assert_eq!(estimate(&Host::new(), "cold")["estimate"]["samples"], 0);
    let state: serde_json::Value = serde_json::from_slice(&snapshot(h.dir.path())).unwrap();
    assert!(
        state["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|job| job["bytes"] == 5120_u64 << 20)
    );
}

#[test]
fn mcp_stdio_pins_host_and_paginates_without_disclosing_request_ids() {
    use serde_json::{Value, json};
    use std::{io::Write, process::Stdio};
    let h = Host::new();
    let host = h.call(Request::Status).host;
    let mut socket = h.send(Request::Submit {
        warn_duplicates: false,
        key: None,
        hint: None,
        attribution: Some(puffkip::integration::Attribution {
            origin: None,
            source: puffkip::integration::Source::HerdrCore,
            terminal: Some("a".repeat(32)),
            workspace: None,
            parent: None,
            degraded: false,
        }),
        id: "privateFixture".into(),
        bytes: 1 << 20,
    });
    assert!(matches!(reply(&mut socket), Reply::Queued(_)));
    drop(socket);
    let start = Instant::now();
    while !matches!(h.call(Request::Why{id:"privateFixture".into()}).result,Reply::Job{job,..} if job.phase==Phase::Cancelled)
    {
        assert!(start.elapsed() < Duration::from_secs(5));
    }
    let before = snapshot(h.dir.path());
    let mut child = Command::new(env!("CARGO_BIN_EXE_puffkip"))
        .args(["mcp", "--host", &host])
        .env_clear()
        .env("PUFFKIP_NO_PROCESS_SCAN", "1")
        .env("PUFFKIP_HOME", h.dir.path())
        .current_dir(h.dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for (id, (name, args)) in [
        ("events", json!({"host":host,"limit":1})),
        ("events", json!({"host":host,"after":1})),
        ("events", json!({"host":host,"after":2})),
        ("why", json!({"host":host,"ticket":1})),
        ("status", json!({"host":"wrong"})),
        ("cancel", json!({"host":host,"ticket":1})),
        ("plan", json!({"host":host,"profile":"cargo"})),
        ("status", json!({"host":host})),
    ]
    .into_iter()
    .enumerate()
    {
        writeln!(input,"{}",json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let raw = String::from_utf8(output.stdout).unwrap();
    assert!(!raw.contains("privateFixture") && !raw.contains(&"a".repeat(32)));
    let replies: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let value = |i: usize| {
        serde_json::from_str::<Value>(replies[i]["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    assert_eq!(value(0)["next"], 1);
    assert_eq!(value(1)["events"][0]["seq"], 2);
    assert_eq!(value(2)["events"], json!([]));
    assert_eq!(value(3)["job"]["source"], "HerdrCore");
    for i in [4, 5] {
        assert!(replies[i]["error"].is_object());
    }
    assert_eq!(value(6)["decision"]["outcome"], "Grant");
    assert_eq!(value(7)["prevention"]["mode"], "observe");
    assert!(
        value(7)["coverage"]["action"]
            .as_str()
            .unwrap()
            .contains("unknown")
    );
    assert_eq!(before, snapshot(h.dir.path()));
}
fn reply(s: &mut UnixStream) -> Reply {
    ipc::receive::<Response>(s).unwrap().result
}
fn grant(s: &mut UnixStream, ticket: u64) {
    assert!(matches!(reply(s),Reply::Offer(j) if j.ticket==ticket));
    ipc::send(
        s,
        &Request::Confirm {
            id: ticket.to_string(),
            ticket,
        },
    )
    .unwrap();
    assert!(matches!(reply(s),Reply::Permit(j) if j.ticket==ticket && j.phase==Phase::Running));
}
fn finish(s: &mut UnixStream, ticket: u64) {
    ipc::send(
        s,
        &Request::Finish {
            id: ticket.to_string(),
            ticket,
            code: 0,
        },
    )
    .unwrap();
    assert!(matches!(reply(s), Reply::Ok));
}
#[test]
fn wrapper_forwards_term_to_its_own_synthetic_child() {
    let h = Host::new();
    let mut wrapper = Command::new(env!("CARGO_BIN_EXE_puffkip"))
        .current_dir(h.dir.path())
        .env_clear()
        .env("PUFFKIP_HOME", h.dir.path())
        .args([
            "run",
            "--mib",
            "1",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 42' TERM; : > ready; exec /bin/sleep 4",
        ])
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !h.dir.path().join("ready").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: this test owns the unreaped wrapper; no other PID is targeted.
    assert_eq!(unsafe { libc::kill(wrapper.id() as i32, libc::SIGTERM) }, 0);
    let code = wrapper.wait().unwrap().code();
    assert!(matches!(code, Some(143 | 42)), "{code:?}");
}

#[test]
fn restart_cancels_unbound_grant_without_reissuing() {
    let mut h = Host::new();
    let mut first = h.submit(1);
    grant(&mut first, 1);
    let host = h.call(Request::Status).host;
    h.restart();
    let old = h.call(Request::Submit {
        warn_duplicates: false,
        key: None,
        hint: None,
        attribution: None,
        id: "1".into(),
        bytes: 1 << 20,
    });
    assert_eq!(host, old.host);
    assert!(matches!(old.result,Reply::Job{job,..} if job.phase==Phase::Cancelled));
    let mut second = h.submit(2);
    grant(&mut second, 2);
    finish(&mut second, 2);
    let snapshot: serde_json::Value = serde_json::from_slice(&snapshot(h.dir.path())).unwrap();
    assert_eq!(snapshot["recovered"], serde_json::json!([]));
}

#[test]
fn nested_membership_reuses_parent_and_rejects_upgrades() {
    let h = Host::new();
    for (id, mib, success) in [("outer", "1", true), ("other", "3", false)] {
        let out = h.cli(&[
            "run",
            "--id",
            id,
            "--mib",
            "2",
            "--",
            env!("CARGO_BIN_EXE_puffkip"),
            "run",
            "--mib",
            mib,
            "--",
            "/bin/echo",
            "nested",
        ]);
        assert_eq!(out.status.success(), success, "{out:?}");
        if success {
            assert_eq!(out.stdout, b"nested\n");
        }
    }
    assert!(matches!(
        h.call(Request::Status).result,
        Reply::Status { total: 2, .. }
    ));
}

#[test]
fn escaped_session_vite_child_fails_oversized_and_reuses_same_size_once() {
    // Simulate Playwright's detached web server in a serial queue. A second
    // grant would deadlock. Bound the wait and reap the child on regressions.
    let h = Host::new();
    let script = r#"
import subprocess, sys
try:
    result = subprocess.run(sys.argv[1:], start_new_session=True, timeout=8)
except subprocess.TimeoutExpired:
    sys.exit(124)
sys.exit(result.returncode)
"#;
    let run = |outer, size, child| {
        h.cli(&[
            "run",
            "--id",
            outer,
            "--mib",
            size,
            "--",
            "/usr/bin/python3",
            "-c",
            script,
            env!("CARGO_BIN_EXE_puffkip"),
            "run",
            "--id",
            child,
            "--mib",
            "5",
            "--",
            "/bin/sh",
            "-c",
            "echo vite >> payload",
        ])
    };
    let payload = h.dir.path().join("payload");
    let small = run("small", "3", "oversized");
    let error = String::from_utf8_lossy(&small.stderr);
    assert!(
        error.contains("nested") && error.contains("5 MiB") && error.contains("3 MiB"),
        "{small:?}"
    );
    assert!(!small.status.success() && !payload.exists());
    let ok = run("sized", "5", "compatible");
    assert!(ok.status.success(), "{ok:?}");
    assert_eq!(std::fs::read(payload).unwrap(), b"vite\n");
    let state: serde_json::Value = serde_json::from_slice(&snapshot(h.dir.path())).unwrap();
    assert_eq!(state["jobs"].as_array().unwrap().len(), 2);
    assert_eq!(state["nested"], serde_json::json!({"compatible":2}));
    assert_eq!(
        state["launches"]["2"]["child_groups"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn finish_waits_for_detached_server_teardown_without_replaying() {
    let h = Host::new();
    let result = h.cli(&[
        "run",
        "--mib",
        "5",
        "--",
        "/usr/bin/python3",
        "-c",
        r#"
import os, subprocess, sys, time
subprocess.Popen([sys.argv[1], 'run', '--mib', '5', '--', '/bin/sh', '-c',
    'echo once >> started; sleep 0.6; echo gone >> stopped'],
    start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for _ in range(500):
    if os.path.exists('started'): sys.exit(0)
    time.sleep(0.01)
sys.exit(87)
"#,
        env!("CARGO_BIN_EXE_puffkip"),
    ]);
    assert!(result.status.success(), "{result:?}");
    for (file, expected) in [("started", "once\n"), ("stopped", "gone\n")] {
        assert_eq!(
            std::fs::read_to_string(h.dir.path().join(file)).unwrap(),
            expected
        );
    }
}

#[test]
fn restart_and_recovery_require_detached_groups_to_stop() {
    use std::{os::unix::process::CommandExt, process::Stdio};
    let mut h = Host::new();
    let done = h.cli(&["run", "--id", "outer", "--mib", "5", "--", "/usr/bin/true"]);
    assert!(done.status.success(), "{done:?}");
    let mut child = Command::new("/bin/cat")
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let group = puffkip::identity::inspect(child.id()).unwrap().unwrap();
    // Simulate a crash after the main exit was recorded, before Finish.
    h.restart_with(|dir| {
        let db = rusqlite::Connection::open(dir.join("puffkip.db")).unwrap();
        let groups = serde_json::to_string(&[group]).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE jobs SET phase='running',data=json_set(data,'$.phase','Running'),
             launch=json_set(launch,'$.child_groups',json(?)) WHERE ticket=1",
                [groups],
            )
            .unwrap(),
            1
        );
    });
    let recover = || {
        h.call(Request::Recover {
            id: "outer".into(),
            ticket: 1,
            verified_stopped: true,
        })
        .result
    };
    assert!(matches!(recover(), Reply::Error(_)));
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let start = Instant::now();
    while !matches!(h.call(Request::Why{id:"outer".into()}).result,Reply::Job{job,..} if job.phase==Phase::Finished(0))
    {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn descendants_hold_reservation_and_completed_id_does_not_repeat() {
    let h = Host::new();
    let args = [
        "run",
        "--id",
        "tree",
        "--mib",
        "2",
        "--",
        "/bin/sh",
        "-c",
        "(sleep 0.3; printf done >> evidence) </dev/null >/dev/null 2>&1 & exit 17",
    ];
    for _ in 0..2 {
        let out = h.cli(&args);
        assert_eq!(out.status.code(), Some(17), "{out:?}");
        assert_eq!(
            std::fs::read(h.dir.path().join("evidence")).unwrap(),
            b"done"
        );
    }
}

#[test]
fn disconnected_before_bind_is_cancelled_and_retired() {
    let h = Host::new();
    let mut stream = h.submit(1);
    grant(&mut stream, 1);
    drop(stream);
    let mut next = h.submit(2);
    grant(&mut next, 2);
    finish(&mut next, 2);
    let data: serde_json::Value = serde_json::from_slice(&snapshot(h.dir.path())).unwrap();
    assert_eq!(data["jobs"][0]["phase"], "Cancelled");
    assert!(
        data["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["ticket"] == 1 && e["reason"] == "never_started")
    );
    assert!(
        matches!(h.call(Request::Why{id:"1".into()}).result, Reply::Job{job,..} if job.ticket == 1 && job.phase == Phase::Cancelled)
    );
}

#[test]
fn external_failure_quarantine_survives_restart_and_preserves_exit() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Host::new();
    let file = h.dir.path().join("docker");
    std::fs::write(&file, "#!/bin/sh\nexit 17\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
    let out = h.cli(&["run", "--id", "failed", "--", "./docker", "build", "."]);
    assert_eq!(out.status.code(), Some(17), "{out:?}");
    let read =
        |h: &Host| serde_json::from_slice::<serde_json::Value>(&snapshot(h.dir.path())).unwrap();
    let data = read(&h);
    assert_eq!(data["jobs"][0]["phase"], "Uncertain");
    let deadline = data["launches"]["1"]["quarantine_until_ms"]
        .as_u64()
        .unwrap();
    assert!(
        data["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["ticket"] == 1 && e["reason"] == "external_quarantine")
    );
    h.restart();
    assert!(
        matches!(h.call(Request::Why{id:"failed".into()}).result,Reply::Job{job,..} if job.phase == Phase::Uncertain)
    );
    assert_eq!(read(&h)["launches"]["1"]["quarantine_until_ms"], deadline);
    h.restart_with(|dir| {
        let c = rusqlite::Connection::open(dir.join("puffkip.db")).unwrap();
        c.execute(
            "UPDATE jobs SET launch=json_set(launch,'$.quarantine_until_ms',1) WHERE ticket=1",
            [],
        )
        .unwrap();
    });
    assert!(
        matches!(h.call(Request::Why{id:"failed".into()}).result,Reply::Job{job,..} if job.phase == Phase::Finished(17))
    );
}

#[test]
fn external_disconnect_retains_live_group_until_verified_recovery() {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let h = Host::new();
    let mut s = h.submit(1);
    grant(&mut s, 1);
    let mut child = Command::new("/bin/cat")
        .process_group(0)
        .current_dir(h.dir.path())
        .env_clear()
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    ipc::send(
        &mut s,
        &Request::Bind {
            id: "1".into(),
            ticket: 1,
            pid: child.id(),
            external: true,
            scoped: false,
            scope_unit: None,
        },
    )
    .unwrap();
    assert!(matches!(reply(&mut s), Reply::Ok));
    drop(s);
    let start = Instant::now();
    while !matches!(h.call(Request::Why{id:"1".into()}).result,Reply::Job{job,..} if job.phase==Phase::Uncertain)
    {
        assert!(start.elapsed() < Duration::from_secs(5));
    }
    let recover = || {
        h.call(Request::Recover {
            id: "1".into(),
            ticket: 1,
            verified_stopped: true,
        })
        .result
    };
    assert!(matches!(recover(), Reply::Error(_)));
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert!(
        matches!(h.call(Request::Plan{key:None,hint:None,bytes:1}).result,Reply::Plan(d) if d.outcome==puffkip::policy::Outcome::Wait)
    );
    for (ticket, verified_stopped) in [(2, true), (1, false)] {
        assert!(matches!(
            h.call(Request::Recover {
                id: "1".into(),
                ticket,
                verified_stopped
            })
            .result,
            Reply::Error(_)
        ));
    }
    assert!(matches!(recover(), Reply::Ok));
    let snapshot: serde_json::Value = serde_json::from_slice(&snapshot(h.dir.path())).unwrap();
    assert_eq!(snapshot["recovered"], serde_json::json!([1]));
}
#[test]
fn hundred_outstanding_requests_are_exclusive_and_fifo() {
    let h = Host::new();
    let mut first = h.submit(1);
    grant(&mut first, 1);
    let waiting: Vec<_> = (2..=100).map(|i| (i, h.submit(i))).collect();
    assert!(
        matches!(h.call(Request::Status).result,Reply::Status{jobs,..} if jobs.len()==100 && jobs.iter().filter(|j|j.phase==Phase::Running).count()==1)
    );
    finish(&mut first, 1);
    for (ticket, mut socket) in waiting {
        grant(&mut socket, ticket);
        finish(&mut socket, ticket);
    }
    verify_hundred(&h);
}

#[test]
#[ignore = "bounded real CLI stress, run explicitly with --ignored"]
fn bounded_cli_flow() {
    let h = Host::new();
    let start = Instant::now();
    for base in (0..100).step_by(8) {
        let mut batch = Vec::new();
        for n in base..(base + 8).min(100) {
            let child = Command::new(env!("CARGO_BIN_EXE_puffkip"))
                .current_dir(h.dir.path())
                .env_clear()
                .env("HOME", h.dir.path())
                .env("PUFFKIP_HOME", h.dir.path())
                .env("PATH", h.dir.path())
                .args([
                    "run",
                    "--id",
                    &format!("flow-{n}"),
                    "--mib",
                    "32",
                    "--",
                    "/bin/sleep",
                    "0.03",
                ])
                .spawn()
                .unwrap();
            batch.push(child);
        }
        while !batch.is_empty() {
            if start.elapsed() > Duration::from_secs(90) {
                for mut child in batch {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                panic!("bounded flow timed out");
            }
            batch.retain_mut(|child| match child.try_wait().unwrap() {
                Some(status) => {
                    assert!(status.success(), "{status}");
                    false
                }
                None => true,
            });
            thread::sleep(Duration::from_millis(10));
        }
    }
    verify_hundred(&h);
    eprintln!(
        "100 CLI completions, 8 clients maximum, elapsed {:?}",
        start.elapsed()
    );
}

fn verify_hundred(h: &Host) {
    let data: serde_json::Value = serde_json::from_slice(&snapshot(h.dir.path())).unwrap();
    let mut active = None;
    let mut completed = 0;
    for event in data["events"].as_array().unwrap() {
        let ticket = event["ticket"].as_u64().unwrap();
        if event["phase"] == "Running" {
            assert_eq!(ticket, completed + 1);
            assert!(active.replace(ticket).is_none());
        } else if event["phase"]["Finished"] == 0 {
            assert_eq!(active.take(), Some(ticket));
            completed += 1;
        }
    }
    assert_eq!(completed, 100);
    assert!(active.is_none());
}
#[test]
fn isolated_hosts_progress_independently() {
    let a = Host::new();
    let b = Host::new();
    assert_ne!(a.call(Request::Doctor).host, b.call(Request::Doctor).host);
    let mut left = a.submit(1);
    grant(&mut left, 1);
    let mut right = b.submit(1);
    grant(&mut right, 1);
    finish(&mut right, 1);
    finish(&mut left, 1);
}
#[test]
fn client_controls_and_exact_command() {
    let h = Host::new();
    for cmd in [
        &["doctor", "--json"][..],
        &["status"],
        &["plan", "--", "cargo", "build"],
        &["drain"],
        &["resume"],
    ] {
        let out = h.cli(cmd);
        assert!(out.status.success(), "{out:?}");
    }
    let out = h.cli(&[
        "run",
        "--id",
        "alpha",
        "--mib",
        "1",
        "--",
        "/bin/sh",
        "-c",
        "printf '%s' \"$1\"; printf err >&2; exit 23",
        "fixture",
        "two words",
    ]);
    assert_eq!(out.status.code(), Some(23), "{out:?}");
    assert_eq!(out.stdout, b"two words");
    assert_eq!(out.stderr, b"err");
    assert_eq!(h.cli(&["wait", "alpha"]).status.code(), Some(23));
    assert!(h.cli(&["why", "alpha"]).status.success());
    assert!(
        !String::from_utf8(snapshot(h.dir.path()))
            .unwrap()
            .contains("two words")
    );
}
#[test]
fn disconnected_and_cancelled_waiters_never_receive_permission() {
    let h = Host::new();
    let mut one = h.submit(1);
    grant(&mut one, 1);
    drop(h.submit(2));
    let mut three = h.submit(3);
    assert!(h.cli(&["cancel", "3"]).status.success());
    assert!(matches!(reply(&mut three),Reply::Job{job,..} if job.phase==Phase::Cancelled));
    finish(&mut one, 1);
    assert!(
        matches!(h.call(Request::Why{id:"2".into()}).result,Reply::Job{job,..} if job.phase==Phase::Cancelled)
    );
    for (ticket, reason) in [("2", "disconnected"), ("3", "requested")] {
        let out = h.cli(&["timeline", ticket, "--json"]);
        let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(row["cancel"], reason);
        assert!(row["wait_ms"].is_u64() && row["run_ms"].is_null());
    }
    let report = h.cli(&["performance", "--json"]);
    let stats: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(stats["cancellations"]["total"], 2);
    assert_eq!(stats["wait_ms"]["count"], 1);
}

#[test]
fn transition_preserves_legacy_host_drain_and_ticket_history() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let old = home.path().join(".esclusa");
    fs::create_dir(&old).unwrap();
    fs::set_permissions(&old, fs::Permissions::from_mode(0o700)).unwrap();
    let id = "a".repeat(32);
    let state = serde_json::json!({
        "version":1,"host":id,"draining":true,
        "jobs":[{"id":"prior","ticket":1,"bytes":1048576,"phase":{"Finished":23}}],
        "events":[{"seq":1,"ticket":1,"phase":{"Finished":23}}]
    });
    fs::write(old.join("state.json"), state.to_string()).unwrap();
    let new = home.path().join(".puffkip");
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_puffkip"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", home.path())
            .args(args)
            .output()
            .unwrap()
    };
    let refusal = cli(&["doctor"]);
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("Esclusa"));
    assert!(!new.exists());
    fs::rename(old, &new).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let worker = thread::spawn(move || daemon::serve(&new, Fixed(false), 2048 << 20, &flag));
    let start = Instant::now();
    let status = loop {
        let response = cli(&["status", "--json"]);
        if response.status.success() || start.elapsed() > Duration::from_secs(5) {
            break response;
        }
        thread::sleep(Duration::from_millis(20));
    };
    stop.store(true, Ordering::Release);
    worker.join().unwrap().unwrap();
    let response: Response = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(response.host, id);
    assert!(
        matches!(response.result,Reply::Status{draining:true,jobs,..} if jobs.len()==1 && jobs[0].ticket==1 && jobs[0].phase==Phase::Finished(23))
    );
}

#[test]
fn explicit_compose_run_skips_shim_and_books_one_external_job() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let h = Host::new();
    let home = h.dir.path();
    let shim = home.join(".local/share/puffkip/shims");
    let bin = home.join("mise");
    fs::create_dir(&bin).unwrap();
    let tool = bin.join("docker");
    fs::write(&tool, "#!/bin/sh\nprintf '%s\\n' \"$@\" >> calls\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let call = |argv: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_puffkip"))
            .current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("PUFFKIP_HOME", home)
            .env("PATH", std::env::join_paths([&shim, &bin]).unwrap())
            // An engine that cannot be measured keeps the fixed reservation.
            .env("DOCKER_HOST", "tcp://127.0.0.1:1")
            .args(argv)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    call(&["shims", "enable", "--yes"]);
    call(&["run", "--", "docker", "compose", "build", "web"]);
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "compose\nbuild\nweb\n"
    );
    let Reply::Status { jobs, .. } = h.call(Request::Status).result else {
        panic!()
    };
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].bytes, 6144 << 20);
    assert!(matches!(jobs[0].phase, Phase::Finished(0)));
}

#[test]
fn herdr_core_with_old_path_reserves_builds_only() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let h = Host::new();
    let home = h.dir.path();
    let bin = home.join("old tools");
    fs::create_dir(&bin).unwrap();
    let script = |name: &str, body: &str| {
        let p = bin.join(name);
        fs::write(&p, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
    };
    script(
        "hc",
        r#"
if [ "$1" = get ]; then echo '{"address":"t11","state":"live","parent":null}'; exit 0; fi
test "$1" = run && test "$2" = -- || exit 21
shift 2
case "$1" in /*) ;; *) exit 22;; esac
export PATH="$HOME/old tools" HC_TERMINAL_ID=t11
exec "$@""#,
    );
    for agent in ["opencode", "claude", "agy"] {
        script(
            agent,
            r#"
test "$(command -v pnpm)" = "$HOME/.local/share/puffkip/shims/pnpm"
test "$1" = 'literal $() ; *' && test "$2" = '' || exit 23
exec /bin/sh -c 'pnpm exec tsc -b && pnpm typecheck'"#,
        );
    }
    script("pnpm", r#"printf '%s\n' "$*" >> calls"#);
    let call = |argv: &[&str], ok: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_puffkip"))
            .current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("PUFFKIP_HOME", home)
            .env("PATH", &bin)
            .args(argv)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok, "{argv:?} {out:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("literal"));
    };
    call(&["herdr", "check", "--", "claude"], false);
    call(&["shims", "enable", "standard", "--yes"], true);
    call(&["herdr", "check", "--", "claude"], true);
    call(&["herdr", "check", "--", "codex"], false);
    call(&["herdr", "run", "--on", "other", "--", "claude"], false);
    for agent in ["claude", "opencode", "agy"] {
        call(&["herdr", "run", "--", agent, "literal $() ; *", ""], true);
    }
    call(&["agent", "--", "agy", "literal $() ; *", ""], true);
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "exec tsc -b\ntypecheck\n".repeat(4)
    );
    let Reply::Status { jobs, .. } = h.call(Request::Status).result else {
        panic!()
    };
    assert_eq!(jobs.len(), 8);
    assert!(
        jobs.iter()
            .all(|j| j.bytes == 5120 << 20 && j.phase == Phase::Finished(0))
    );
    fs::remove_file(bin.join("pnpm")).unwrap();
    call(
        &["herdr", "exec", "--", "claude", "literal $() ; *", ""],
        false,
    );
}

#[test]
fn wait_exposes_local_budget_and_old_decisions_deserialize() {
    let h = Host::new();
    let mut active = h.submit(1);
    grant(&mut active, 1);
    let mut queued = h.submit(2);
    h.call(Request::Drain);
    let why = h.call(Request::Why { id: "2".into() });
    let Reply::Job {
        decision: Some(decision),
        ..
    } = why.result
    else {
        panic!()
    };
    assert!(
        decision
            .reasons
            .contains(&puffkip::policy::Reason::Draining)
    );
    let evidence = decision.evidence.unwrap();
    assert_eq!(
        (evidence.requested, evidence.margin, evidence.available),
        (1 << 20, 2048 << 20, Some(8394 << 20))
    );
    assert_eq!(evidence.cpu_bp, None);
    let old: puffkip::policy::Decision = serde_json::from_str(
        r#"{"outcome":"Wait","reasons":["BehindHead"],"pending_growth":1,"budget":2}"#,
    )
    .unwrap();
    assert!(old.evidence.is_none());
    h.call(Request::Cancel { id: "2".into() });
    assert!(matches!(reply(&mut queued), Reply::Job { .. }));
    finish(&mut active, 1);
}

#[test]
fn adaptive_two_children_overlap_and_second_root_reuses_without_a_ticket() {
    let h = Host::configured(puffkip::adaptive::Config {
        adaptive: true,
        max_active: 2,
        cpu_high: 85,
        cpu_low: 65,
        backfill_mib: 256,
        max_bypasses: 2,
        fairness: None,
    });
    let home = h.dir.path();
    let launch = |id: &str| {
        Command::new(env!("CARGO_BIN_EXE_puffkip"))
            .current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("PUFFKIP_HOME", home)
            .env("PUFFKIP_NO_PROCESS_SCAN", "1")
            .env("PATH", "/usr/bin:/bin")
            .args([
                "run",
                "--id",
                id,
                "--mib",
                "32",
                "--",
                "/bin/sh",
                "-ec",
                r#"
        if [ "$0" = second ]; then
          "$1" run --id nested-small --mib 1 -- /bin/echo reused > nested
        fi
        : > "$0.ready"
        i=0
        while [ ! -f release ]; do
            i=$((i+1))
            [ "$i" -lt 200 ] || exit 55
            /bin/sleep 0.05
        done
        "#,
                id,
                env!("CARGO_BIN_EXE_puffkip"),
            ])
            .spawn()
            .unwrap()
    };
    let wait = |file: &str| {
        let now = Instant::now();
        while !home.join(file).exists() {
            assert!(now.elapsed() < Duration::from_secs(7), "missing {file}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let mut first = launch("first");
    wait("first.ready");
    // A 6320 MiB request fits only after both small reservations finish.
    let mut large = h.send(Request::Submit {
        warn_duplicates: false,
        key: None,
        hint: None,
        id: "2".into(),
        bytes: 6320 << 20,
        attribution: None,
    });
    assert!(matches!(reply(&mut large),Reply::Queued(j) if j.ticket==2));
    let Reply::Plan(d) = h
        .call(Request::Plan {
            key: None,
            hint: None,
            bytes: 32 << 20,
        })
        .result
    else {
        panic!()
    };
    assert!(d.evidence.unwrap().backfill);
    let mut second = launch("second");
    wait("second.ready");
    let status = h.call(Request::Status);
    let why = h.call(Request::Why { id: "2".into() });
    std::fs::write(home.join("release"), "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    grant(&mut large, 2);
    finish(&mut large, 2);
    assert_eq!(
        std::fs::read_to_string(home.join("nested")).unwrap(),
        "reused\n"
    );
    let Reply::Status { jobs, total, .. } = status.result else {
        panic!()
    };
    assert_eq!(total, 3);
    assert_eq!(
        jobs.iter().map(|j| j.phase.clone()).collect::<Vec<_>>(),
        [Phase::Running, Phase::Queued, Phase::Running]
    );
    let Reply::Job {
        decision: Some(d), ..
    } = why.result
    else {
        panic!()
    };
    assert_eq!(d.pending_growth, 64 << 20);
    assert_eq!(d.evidence.unwrap().bypasses, 1);
}

#[test]
fn private_learning_clear_and_off_fence_active_and_legacy_samples() {
    let h = Host::new();
    let dir = h.dir.path();
    std::os::unix::fs::symlink("/bin/sh", dir.join("cargo")).unwrap();
    let control = |args: &[&str]| {
        let mut cmd = vec!["learning", "--json"];
        cmd.extend(args);
        let result = h.cli(&cmd);
        assert!(result.status.success(), "{result:?}");
        let v: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        v["result"]["Read"].clone()
    };
    assert!(!h.cli(&["learning", "clear"]).status.success());
    for operation in [&["clear", "--yes"][..], &["set", "off", "--yes"][..]] {
        let mut child=Command::new(env!("CARGO_BIN_EXE_puffkip")).current_dir(dir)
            .env_clear().env("HOME",dir).env("PUFFKIP_HOME",dir)
            .args(["run","--mode","cold","--mib","8","--","./cargo","-c","echo ready > ready; i=0; while [ ! -f done ]; do i=$((i+1)); [ $i -lt 100 ] || exit 99; /bin/sleep .05; done"]).spawn().unwrap();
        let start = Instant::now();
        while !dir.join("ready").exists() {
            assert!(start.elapsed() < Duration::from_secs(4));
            thread::sleep(Duration::from_millis(15));
        }
        control(operation);
        control(&["set", "observe", "--yes"]);
        std::fs::write(dir.join("done"), "").unwrap();
        assert!(child.wait().unwrap().success());
        for file in ["ready", "done"] {
            std::fs::remove_file(dir.join(file)).unwrap();
        }
        assert_eq!(
            control(&["show", "cargo-cold"])["rows"],
            serde_json::json!([])
        );
        let out = h.cli(&["estimate", "cargo", "--mode", "cold", "--json"]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["result"]["Read"]["estimate"]["samples"], 0);
    }
    assert!(
        h.cli(&[
            "run",
            "--mode",
            "incremental",
            "--mib",
            "8",
            "--",
            "./cargo",
            "-c",
            "true",
            "private-marker"
        ])
        .status
        .success()
    );
    assert_eq!(
        control(&["show", "cargo-incremental"])["rows"][0]["complete"],
        false
    );
    assert_eq!(
        control(&["show", "cargo-cold"])["rows"],
        serde_json::json!([])
    );
    let bytes =
        String::from_utf8_lossy(&std::fs::read(dir.join("puffkip.db")).unwrap()).into_owned();
    assert!(!bytes.contains("private-marker") && !bytes.contains(dir.to_str().unwrap()));
}

#[test]
fn prevention_cools_only_identical_failures_without_running_the_waiter() {
    let mut h = Host::new();
    assert!(!h.cli(&["prevention", "set", "guard"]).status.success());
    assert!(
        h.cli(&["prevention", "set", "guard", "--yes"])
            .status
            .success()
    );
    h.restart();
    let script = "echo private-arg >> calls; exit 23";
    let args = ["run", "--mib", "8", "--", "/bin/sh", "-c", script];
    for _ in 0..2 {
        assert_eq!(h.cli(&args).status.code(), Some(23));
    }
    let preview = h.cli(&[
        "plan", "--json", "--mib", "8", "--", "/bin/sh", "-c", script,
    ]);
    let v: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(
        v["result"]["Plan"]["evidence"]["prevention"],
        "repeated_failure"
    );
    let mut pending = Command::new(env!("CARGO_BIN_EXE_puffkip"))
        .current_dir(h.dir.path())
        .env_clear()
        .env("PUFFKIP_HOME", h.dir.path())
        .env("PUFFKIP_NO_PROCESS_SCAN", "1")
        .args([
            "run", "--id", "retry", "--mib", "8", "--", "/bin/sh", "-c", script,
        ])
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if let Reply::Job {
            decision: Some(d), ..
        } = h.call(Request::Why { id: "retry".into() }).result
        {
            let ev = d.evidence.unwrap();
            assert!(ev.cooldown_ms.is_some_and(|n| (1..=30000).contains(&n)));
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        h.cli(&["run", "--mib", "8", "--", "/bin/sh", "-c", "true"])
            .status
            .success()
    );
    assert_eq!(
        std::fs::read_to_string(h.dir.path().join("calls"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert!(
        !String::from_utf8_lossy(&h.cli(&["prevention", "status"]).stdout).contains("private-arg")
    );
    h.call(Request::Cancel { id: "retry".into() });
    assert!(!pending.wait().unwrap().success());
    assert!(
        h.cli(&["prevention", "set", "observe", "--yes"])
            .status
            .success()
    );
    assert!(!h.dir.path().join("prevention.json").exists());
}

#[test]
fn reaped_fixture_has_no_matching_native_identity() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new("/bin/sh")
        .env_clear()
        .current_dir(home.path())
        .args(["-c", "read line || exit 0"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let before = puffkip::identity::inspect(pid).unwrap().unwrap();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let after = puffkip::identity::inspect(pid).unwrap();
    assert!(!after.is_some_and(|id| puffkip::identity::same_process(&id, &before)));
}

fn snapshot(dir: &std::path::Path) -> Vec<u8> {
    let c = rusqlite::Connection::open_with_flags(
        dir.join("puffkip.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let v: String = c
        .query_row(
            "SELECT json_object(
'jobs',(SELECT json_group_array(json(data)) FROM jobs),
'events',(SELECT json_group_array(json(data)) FROM events),
'launches',(SELECT json_group_object(ticket,json(launch)) FROM jobs WHERE launch IS NOT NULL),
'recovered',(SELECT json_group_array(ticket) FROM jobs WHERE recovered),
'nested',(SELECT json_group_object(id,ticket) FROM nested))",
            [],
            |r| r.get(0),
        )
        .unwrap();
    v.into_bytes()
}

#[test]
fn project_stats_explain_and_reduced_launch_match_the_current_root() {
    use serde_json::{Value, json};
    use std::{fs, os::unix::fs::PermissionsExt};
    let mut h = Host::new();
    let root = h.dir.path().join("private-fixture-a");
    let other = h.dir.path().join("private-fixture-b");
    for path in [&root, &other] {
        fs::create_dir_all(path.join(".git")).unwrap();
        fs::create_dir_all(path.join("child")).unwrap();
        fs::write(path.join("pnpm"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path.join("pnpm"), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let dir = h.dir.path().to_owned();
    let call = |cwd: &std::path::Path, args: &[&str]| {
        let r = Command::new(env!("CARGO_BIN_EXE_puffkip"))
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &dir)
            .env("PUFFKIP_HOME", &dir)
            .env("PUFFKIP_NO_PROCESS_SCAN", "1")
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(r.status.success(), "{args:?} {r:?}");
        if r.stdout.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice::<Value>(&r.stdout).unwrap()
        }
    };
    call(&root, &["run", "--mib", "8", "--", "./pnpm", "typecheck"]);
    let child = root.join("child");
    assert_eq!(call(&child, &["stats", "--project", "."])["total_jobs"], 1);
    assert_eq!(call(&other, &["stats", "--project", "."])["total_jobs"], 0);
    h.restart_with(|path|{
        let db=rusqlite::Connection::open(path.join("puffkip.db")).unwrap();
        let key:String=db.query_row("SELECT project FROM jobs WHERE ticket=1",[],|r|r.get(0)).unwrap();
        assert_eq!(key.len(),64);
        db.execute("DELETE FROM samples WHERE project=?",[&key]).unwrap();
        let sample=json!({"success":true,"complete":true,"readings":6,"duration_ms":3000,"peak_bytes":134217728}).to_string();
        for slot in 1..=10 {
            db.execute("INSERT INTO samples VALUES(?,'typecheck',?,?)",rusqlite::params![key,slot,sample]).unwrap();
        }
    });
    let explain = |path: &std::path::Path| {
        call(path, &["learning", "explain", "typecheck"])["result"]["Read"].clone()
    };
    let base = 5120u64 << 20;
    assert_eq!(explain(&child)["automatic_bytes"], base);
    call(&root, &["learning", "set", "reduce", "--yes"]);
    assert_eq!(
        call(&child, &["stats", "--project", "."])["workloads"]["typecheck"],
        1
    );
    let selected = explain(&child);
    let reduced = 1024u64 << 20;
    assert_eq!(selected["automatic_bytes"], reduced);
    let lock = root.join("Cargo.lock");
    std::fs::write(&lock, "changed").unwrap();
    assert_eq!(explain(&child)["automatic_bytes"], base);
    assert_eq!(call(&child, &["stats", "--project", "."])["total_jobs"], 1);
    std::fs::remove_file(lock).unwrap();
    assert_eq!(explain(&child)["automatic_bytes"], reduced);
    assert_eq!(explain(&other)["automatic_bytes"], base);
    assert_eq!(
        call(&child, &["plan", "--", "pnpm", "typecheck"])["result"]["Plan"]["evidence"]["requested"],
        reduced
    );
    // The automatic adapter must accept the reduced ticket and still verify
    // every offer and permit against that ticket. Its explicit override wins.
    for mib in [None, Some("19")] {
        let mut adapter = Command::new(env!("CARGO_BIN_EXE_puffkip"));
        adapter
            .current_dir(&child)
            .env_clear()
            .env("PATH", &root)
            .env("HOME", &dir)
            .env("PUFFKIP_HOME", &dir)
            .env("PUFFKIP_NO_PROCESS_SCAN", "1")
            .args(["adapt", "pnpm", "--", "typecheck"]);
        if let Some(value) = mib {
            adapter.env("PUFFKIP_ADAPTER_MIB", value);
        }
        assert!(adapter.status().unwrap().success());
    }
    let data: Value = serde_json::from_slice(&snapshot(&dir)).unwrap();
    assert_eq!(data["jobs"][0]["bytes"], 8 << 20);
    assert_eq!(data["jobs"][1]["bytes"], reduced);
    assert_eq!(data["jobs"][2]["bytes"], 19 << 20);
    // Fast clean runs are no-ops under R38 Reduce and preserve the learned reservation.
    assert_eq!(explain(&root)["automatic_bytes"], reduced);
    call(&root, &["learning", "clear", "--yes"]);
    assert_eq!(call(&child, &["stats", "--project", "."])["total_jobs"], 0);
    assert!(
        !String::from_utf8_lossy(&fs::read(dir.join("puffkip.db")).unwrap())
            .contains("private-fixture-a")
    );
}

#[test]
fn learned_sizes_keep_accepting_nested_automatic_work() {
    let mut h = Host::new();
    let dir = h.dir.path().to_owned();
    let root = dir.join("web");
    std::fs::create_dir(&root).unwrap();
    // Without manifests, the project of a job is also its learning key.
    std::fs::create_dir(root.join(".git")).unwrap();
    let pnpm = root.join("pnpm");
    std::fs::write(
        &pnpm,
        "#!/bin/sh\n[ \"$1\" = test ] || { echo nested; exit; }\nexec \"$TOOL\" run $SIZE -- ./pnpm typecheck\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&pnpm, std::fs::Permissions::from_mode(0o755)).unwrap();
    let call = |args: &[&str], size: &str| {
        Command::new(env!("CARGO_BIN_EXE_puffkip"))
            .current_dir(&root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &dir)
            .env("PUFFKIP_HOME", &dir)
            .env("PUFFKIP_NO_PROCESS_SCAN", "1")
            .env("TOOL", env!("CARGO_BIN_EXE_puffkip"))
            .env("SIZE", size)
            .args(args)
            .output()
            .unwrap()
    };
    let nested = |size: &str| call(&["run", "--", "./pnpm", "test"], size);
    assert!(
        call(&["learning", "set", "reduce", "--yes"], "")
            .status
            .success()
    );
    assert!(nested("").status.success());
    let seed = |path: &std::path::Path, work: &str, mib: u64| {
        let db = rusqlite::Connection::open(path.join("puffkip.db")).unwrap();
        let key: String = db
            .query_row("SELECT project FROM jobs WHERE ticket=1", [], |r| r.get(0))
            .unwrap();
        let sample = serde_json::json!({"success":true,"complete":true,"readings":6,
            "duration_ms":3000,"peak_bytes":mib << 20})
        .to_string();
        db.execute(
            "DELETE FROM samples WHERE project=? AND work=?",
            [&key, work],
        )
        .unwrap();
        for slot in 1..=10 {
            db.execute(
                "INSERT INTO samples VALUES(?,?,?,?)",
                rusqlite::params![key, work, slot, sample],
            )
            .unwrap();
        }
    };
    // The outer run now reserves 768 MiB, below any automatic nested size.
    h.restart_with(|path| seed(path, "test", 128));
    let light = nested("");
    assert!(light.status.success(), "{light:?}");
    assert!(String::from_utf8_lossy(&light.stdout).contains("nested"));
    let snapshot: serde_json::Value = serde_json::from_slice(&snapshot(&dir)).unwrap();
    let jobs = snapshot["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1]["bytes"], 768 << 20);
    // A size given by hand still has to fit.
    assert!(!nested("--mib=900").status.success());
    // So does nested work that this project has seen need more.
    h.restart_with(|path| seed(path, "typecheck", 5000));
    let heavy = nested("");
    assert!(!heavy.status.success(), "{heavy:?}");
}

fn settings_snapshot(h: &Host) -> puffkip::settings::Snapshot {
    let Reply::Read(v) = h
        .call(Request::Settings(puffkip::settings::Command::Get))
        .result
    else {
        panic!("no settings")
    };
    serde_json::from_value(v).unwrap()
}

#[test]
fn live_serial_preserves_two_running_and_waits_for_both_and_drain() {
    let h = Host::configured(puffkip::adaptive::Config {
        adaptive: true,
        max_active: 2,
        ..Default::default()
    });
    let mut a = h.submit(1);
    grant(&mut a, 1);
    let mut b = h.submit(2);
    grant(&mut b, 2);
    let mut c = h.submit(3);
    let s = settings_snapshot(&h);
    assert_eq!(s.active, 2);
    let set = h.cli(&[
        "policy",
        "set",
        "--serial",
        "--yes",
        "--if-revision",
        &s.revision,
    ]);
    assert!(set.status.success(), "{set:?}");
    let stale = h.cli(&["policy", "reset", "--yes", "--if-revision", &s.revision]);
    assert!(!stale.status.success());
    let check = |count, reason| {
        let Reply::Job {
            decision: Some(d),
            job,
        } = h.call(Request::Why { id: "3".into() }).result
        else {
            panic!()
        };
        assert_eq!(job.phase, Phase::Queued);
        assert!(d.reasons.contains(&reason), "{d:?}");
        let e = d.evidence.unwrap();
        assert_eq!(e.active, count);
        assert_eq!(e.limit, 1);
    };
    use puffkip::policy::Reason;
    check(2, Reason::AtCapacity);
    finish(&mut a, 1);
    check(1, Reason::AtCapacity);
    assert!(matches!(h.call(Request::Drain).result, Reply::Ok));
    finish(&mut b, 2);
    assert!(h.cli(&["policy", "reload", "--yes"]).status.success());
    check(0, Reason::Draining);
    assert!(matches!(h.call(Request::Resume).result, Reply::Ok));
    grant(&mut c, 3);
    finish(&mut c, 3);
}

#[test]
fn settings_compare_disk_rollback_learning_and_validate_reload() {
    use puffkip::settings::{Command as Rpc, PolicyWrite};
    let h = Host::new();
    let s = settings_snapshot(&h);
    let dir = h.dir.path();
    let path = dir.join("policy.json");
    let mut v = s.values.clone();
    v.policy.adaptive = true;
    v.policy.max_active = 3;
    v.learning = puffkip::learning::Setting::Off;
    v.prevention = puffkip::prevention::Mode::Guard;
    let save = |host: String| {
        h.call(Request::Settings(Rpc::Apply {
            host,
            revision: s.revision.clone(),
            values: v.clone(),
            policy: PolicyWrite::IfChanged,
        }))
        .result
    };
    assert!(matches!(save("wrong".into()), Reply::Error(_)));
    std::fs::write(&path, "invalid").unwrap();
    assert!(matches!(save(s.host.clone()), Reply::Error(_)));
    assert!(!h.cli(&["policy", "reload", "--yes"]).status.success());
    assert_eq!(settings_snapshot(&h).values, s.values);
    std::fs::remove_file(&path).unwrap();
    let db = rusqlite::Connection::open(dir.join("puffkip.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_write BEFORE INSERT ON meta WHEN NEW.key='learning.mode' BEGIN SELECT RAISE(ABORT,'test'); END; CREATE TRIGGER fail_update BEFORE UPDATE ON meta WHEN NEW.key='learning.mode' BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    assert!(matches!(save(s.host.clone()),Reply::Error(e) if e.contains("Learning write failed")));
    assert_eq!(settings_snapshot(&h), s);
    assert!(!path.exists() && !dir.join("prevention.json").exists());
    db.execute_batch("DROP TRIGGER fail_write;DROP TRIGGER fail_update;")
        .unwrap();
    assert!(matches!(save(s.host.clone()), Reply::Read(_)));
    assert_eq!(settings_snapshot(&h).values, v);
    assert!(matches!(save(s.host.clone()), Reply::Error(_)));
    std::fs::write(path, serde_json::to_vec(&s.values.policy).unwrap()).unwrap();
    assert!(h.cli(&["policy", "reload", "--yes"]).status.success());
    let after = settings_snapshot(&h);
    assert_eq!(after.values.policy, s.values.policy);
    assert_eq!(after.values.learning, v.learning);
    assert_eq!(after.values.prevention, v.prevention);
}

#[test]
fn grouped_live_queue_separates_reservation_from_requests_and_reports_drain() {
    let host = Host::new();
    let mut active = host.submit(1);
    grant(&mut active, 1);
    let waiting = [host.submit(2), host.submit(3)];
    let status = || {
        let r = host.cli(&["status", "--group-by", "session", "--json"]);
        assert!(r.status.success(), "{r:?}");
        serde_json::from_slice::<serde_json::Value>(&r.stdout).unwrap()
    };
    let result = status();
    assert_eq!(result["total"], 3);
    let group = &result["groups"][0];
    assert_eq!(group["key"], "unknown");
    assert_eq!(group["queued"], 2);
    assert_eq!(group["running"], 1);
    assert_eq!(group["reserved_bytes"], 1 << 20);
    assert!(group["rss_bytes"].is_null());
    assert_eq!(result["jobs"][1]["reason"], "Concurrency limit reached");
    assert!(matches!(host.call(Request::Drain).result, Reply::Ok));
    for job in &status()["jobs"].as_array().unwrap()[1..] {
        assert_eq!(job["reason"], "Queue draining");
    }
    drop(waiting);
    finish(&mut active, 1);
}

#[test]
fn live_rotation_preserves_policy_and_restart_fences_outstanding_tickets() {
    use puffkip::{
        integration::{Attribution, Source},
        origin::{Confidence, Evidence, Field, Origin},
    };
    let mut h = Host::new();
    for args in [
        &[
            "--adaptive",
            "--fair",
            "--max-passes",
            "2",
            "--aging-seconds",
            "120",
        ][..],
        &["--max-active", "3"],
        &["--adaptive", "--max-active", "4"],
        &["--serial"],
    ] {
        let out = h.cli(&[&["policy", "set"][..], args, &["--yes"]].concat());
        assert!(out.status.success(), "{:?}", out);
        let f = settings_snapshot(&h).values.policy.fairness.unwrap();
        assert_eq!((f.max_passes, f.aging_seconds), (2, 120));
    }
    h.restart();
    assert_eq!(
        settings_snapshot(&h)
            .values
            .policy
            .fairness
            .unwrap()
            .aging_seconds,
        120
    );
    let submit = |ticket: u64, id: &str| {
        let session = Field {
            value: Some(id.repeat(64)),
            source: Evidence::Declared,
            confidence: Confidence::Medium,
        };
        let mut s = h.send(Request::Submit {
            warn_duplicates: false,
            key: None,
            hint: None,
            attribution: Some(Attribution {
                origin: Some(Box::new(Origin {
                    version: 1,
                    session,
                    ..Default::default()
                })),
                source: Source::Shell,
                terminal: None,
                parent: None,
                workspace: None,
                degraded: false,
            }),
            id: ticket.to_string(),
            bytes: 1 << 20,
        });
        assert!(matches!(reply(&mut s),Reply::Queued(j) if j.ticket==ticket));
        s
    };
    let mut first = submit(1, "a");
    grant(&mut first, 1);
    let mut a = submit(2, "a");
    let mut b = submit(3, "b");
    let mut c = submit(4, "c");
    let _last = submit(5, "a");
    finish(&mut first, 1);
    grant(&mut b, 3);
    finish(&mut b, 3);
    grant(&mut c, 4);
    let Reply::Job {
        decision: Some(d), ..
    } = h.call(Request::Why { id: "2".into() }).result
    else {
        panic!()
    };
    let f = d.evidence.unwrap().fairness.unwrap();
    assert!(f.protected && f.passes == 2 && f.wait_ms > 0);
    finish(&mut c, 4);
    grant(&mut a, 2);
    h.restart();
    for (id, phase) in [("2", Phase::Cancelled), ("5", Phase::Cancelled)] {
        assert!(
            matches!(h.call(Request::Why{id:id.into()}).result,Reply::Job{job,..} if job.phase==phase)
        );
    }
    let mut new = h.submit(6);
    grant(&mut new, 6);
    let mut waiting = h.submit(7);
    let Reply::Job {
        decision: Some(d), ..
    } = h.call(Request::Why { id: "7".into() }).result
    else {
        panic!()
    };
    assert_eq!(d.outcome, puffkip::policy::Outcome::Wait);
    let e = d.evidence.unwrap();
    assert!(!e.uncertain);
    assert_eq!(e.fairness.unwrap().passes, 0);
    finish(&mut new, 6);
    grant(&mut waiting, 7);
    finish(&mut waiting, 7);
}

#[test]
fn queued_deadline_cancels_without_launching_or_writing_stdout() {
    let host = Host::new();
    let mut held = host.submit(1);
    grant(&mut held, 1);
    let output = Command::new(env!("CARGO_BIN_EXE_puffkip"))
        .current_dir(host.dir.path())
        .env_clear()
        .env("PUFFKIP_HOME", host.dir.path())
        .env("PUFFKIP_MAX_WAIT_SECS", "1")
        .args([
            "run",
            "--id",
            "deadline",
            "--mib",
            "1",
            "--",
            "/bin/echo",
            "unexpected",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ticket #2 queued") && stderr.contains("PUFFKIP_MAX_WAIT_SECS"),
        "{stderr}"
    );
    assert!(
        matches!(host.call(Request::Why{id:"deadline".into()}).result,Reply::Job{job,..} if job.phase==Phase::Cancelled)
    );
    finish(&mut held, 1);
}

#[test]
fn daemon_down_requires_explicit_bypass() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_puffkip"));
    cmd.env_clear()
        .env("PUFFKIP_HOME", home.path())
        .current_dir(home.path())
        .args([
            "run",
            "--mib",
            "1",
            "--",
            "/bin/sh",
            "-c",
            "printf fixture; exit 23",
        ]);
    let denied = cmd.output().unwrap();
    assert!(!denied.status.success() && denied.stdout.is_empty());
    let allowed = cmd
        .env("PUFFKIP_ON_DAEMON_DOWN", "bypass")
        .output()
        .unwrap();
    assert_eq!(allowed.status.code(), Some(23));
    assert_eq!(allowed.stdout, b"fixture");
    assert!(String::from_utf8_lossy(&allowed.stderr).contains("bypassing"));
}

#[test]
fn wal_sidecars_remain_private() {
    use std::os::unix::fs::PermissionsExt;
    let host = Host::new();
    host.call(Request::Status);
    let db = rusqlite::Connection::open(host.dir.path().join("puffkip.db")).unwrap();
    assert_eq!(
        db.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    for name in ["puffkip.db", "puffkip.db-wal", "puffkip.db-shm"] {
        assert_eq!(
            host.dir
                .path()
                .join(name)
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn slow_new_peers_cannot_starve_active_finish() {
    let host = Host::new();
    let mut active = host.submit(1);
    grant(&mut active, 1);
    let _idle: Vec<_> = (0..6)
        .map(|_| UnixStream::connect(host.dir.path().join("socket")).unwrap())
        .collect();
    thread::sleep(Duration::from_millis(30));
    active
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    finish(&mut active, 1);
}

#[test]
fn trim_remaps_running_and_waiting_streams_by_ticket() {
    let mut host = Host::new();
    host.restart_with(|dir|{
        let db=rusqlite::Connection::open(dir.join("puffkip.db")).unwrap();
        db.execute_batch("BEGIN;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<4095)
            INSERT INTO jobs(ticket,phase,bytes,data,recovered)
            SELECT i,'finished','1',json_object('id','fixture'||i,'ticket',i,'bytes',1,'phase',json_object('Finished',0)),0 FROM n;
            UPDATE meta SET value='4095' WHERE key='count';
            UPDATE meta SET value='4096' WHERE key='next_ticket';
            COMMIT;").unwrap();
    });
    let mut first = host.submit(4096);
    grant(&mut first, 4096);
    let mut second = host.submit(4097);
    let db = rusqlite::Connection::open(host.dir.path().join("puffkip.db")).unwrap();
    let start = Instant::now();
    loop {
        let count = db
            .query_row("SELECT count(*) FROM jobs", [], |r| r.get::<_, usize>(0))
            .unwrap();
        if count <= 4096 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(10));
    }
    finish(&mut first, 4096);
    grant(&mut second, 4097);
    finish(&mut second, 4097);
    assert!(matches!(
        host.call(Request::Submit {
            id: "fixture1".into(),
            bytes: 1,
            key: None,
            hint: None,
            attribution: None,
            warn_duplicates: false
        })
        .result,
        Reply::Error(_)
    ));
}

#[test]
fn late_answers_keep_their_place_and_departing_peers_never_stop_the_host() {
    let h = Host::new();
    let mut one = h.submit(1);
    assert!(matches!(reply(&mut one), Reply::Offer(j) if j.ticket == 1));
    thread::sleep(Duration::from_millis(900));
    // Peers that vanish at every stage while the answer is outstanding.
    for i in 0..200 {
        // A burst can fill the listen backlog, which macOS reports as refused.
        let start = Instant::now();
        let mut s = loop {
            match UnixStream::connect(h.dir.path().join("socket")) {
                Ok(s) => break s,
                Err(e) => assert!(start.elapsed() < Duration::from_secs(5), "{e}"),
            }
            thread::sleep(Duration::from_millis(5));
        };
        if i % 2 == 0 {
            ipc::send(&mut s, &Request::Status).unwrap();
        }
        let _ = s.shutdown(std::net::Shutdown::Both);
    }
    // Another job is served meanwhile.
    let mut two = h.submit(2);
    grant(&mut two, 2);
    finish(&mut two, 2);
    ipc::send(
        &mut one,
        &Request::Confirm {
            id: "1".into(),
            ticket: 1,
        },
    )
    .unwrap();
    assert!(matches!(reply(&mut one), Reply::Queued(j) if j.ticket == 1));
    grant(&mut one, 1);
    finish(&mut one, 1);
}

#[test]
fn controls_accept_a_ticket_when_no_request_has_that_id() {
    let h = Host::new();
    let submit = |id: &str| {
        let mut s = h.send(Request::Submit {
            warn_duplicates: false,
            key: None,
            hint: None,
            attribution: None,
            id: id.into(),
            bytes: 1 << 20,
        });
        assert!(matches!(reply(&mut s), Reply::Queued(_)));
        s
    };
    let mut one = submit("first");
    assert!(matches!(reply(&mut one), Reply::Offer(j) if j.ticket == 1));
    ipc::send(
        &mut one,
        &Request::Confirm {
            id: "first".into(),
            ticket: 1,
        },
    )
    .unwrap();
    assert!(matches!(reply(&mut one), Reply::Permit(_)));
    // Ticket 2 is called "3", and ticket 3 has a plain name.
    let _two = submit("3");
    let mut three = submit("third");
    let why = |name: &str| {
        let out = h.cli(&["why", name, "--json"]);
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    assert_eq!(why("1")["result"]["Job"]["job"]["id"], "first");
    // An exact request ID wins over a ticket.
    assert_eq!(why("3")["result"]["Job"]["job"]["ticket"], 2);
    assert!(h.cli(&["cancel", "2"]).status.success());
    assert!(!h.cli(&["cancel", "1"]).status.success());
    assert!(h.cli(&["cancel", "third"]).status.success());
    assert!(matches!(reply(&mut three), Reply::Job { .. }));
    assert_eq!(h.cli(&["wait", "2"]).status.code(), Some(1));
    // Marks the version and policy of this host once.
    let trend = h.cli(&["trend", "--by", "policy", "--json"]);
    let value: serde_json::Value = serde_json::from_slice(&trend.stdout).unwrap();
    assert_eq!(value["periods"].as_array().unwrap().len(), 1, "{value}");
    assert_eq!(value["periods"][0]["jobs"], 3);
    assert!(h.cli(&["trend"]).status.success());
}
