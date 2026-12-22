//! R38 integration regression test: ephemeral child churn must not wipe
//! concurrent stable jobs or starve usage readings.

use puffkip::{
    adaptive::Config,
    daemon, ipc,
    platform::{Reading, Sampler},
    policy::Sample,
    protocol::{Phase, Reply, Request, Response},
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    os::unix::{fs::PermissionsExt, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct NativeFixed;

impl Sampler for NativeFixed {
    fn native(&self) -> bool {
        true
    }
    fn new(_: u64) -> Self {
        Self
    }
    fn read(&mut self, now_ms: u64) -> Reading {
        Reading {
            sample: Some(Sample {
                measured_ms: now_ms,
                total: 16 << 30,
                available: 12 << 30,
                ancestor_free: None,
                pressure_closed: false,
                pressure_mild: false,
            }),
            degraded: false,
            diagnostics: vec![],
        }
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let pid = self.0.id() as libc::pid_t;
        // Terminate the entire child process group so no churn children leak.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct DaemonGuard {
    dir: tempfile::TempDir,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<std::io::Result<()>>>,
}

impl DaemonGuard {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let path = dir.path().to_path_buf();
        let flag = stop.clone();
        let config = Config {
            adaptive: true,
            max_active: 2,
            cpu_high: 99,
            cpu_low: 90,
            backfill_mib: 2048,
            max_bypasses: 2,
            fairness: None,
        };
        let worker = thread::spawn(move || {
            daemon::serve_config(&path, NativeFixed, 2048 << 20, &flag, config)
        });
        let sock = dir.path().join("socket");
        let start = Instant::now();
        while !sock.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "daemon socket did not appear"
            );
            thread::sleep(Duration::from_millis(10));
        }
        Self {
            dir,
            stop,
            worker: Some(worker),
        }
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("socket")
    }

    fn call(&self, request: Request) -> Response {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        ipc::send(&mut s, &request).unwrap();
        ipc::receive(&mut s).unwrap()
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(self.socket());
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn bind_job(socket_path: &Path, id: &str, mut cmd: Command) -> (u64, UnixStream, ChildGuard) {
    let mut s = UnixStream::connect(socket_path).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    ipc::send(
        &mut s,
        &Request::Submit {
            warn_duplicates: false,
            key: None,
            hint: None,
            attribution: None,
            id: id.to_owned(),
            bytes: 128 << 20,
        },
    )
    .unwrap();
    let first: Response = ipc::receive(&mut s).unwrap();
    let offer = match first.result {
        Reply::Queued(_) => ipc::receive::<Response>(&mut s).unwrap(),
        other => Response {
            host: first.host,
            result: other,
        },
    };
    let Reply::Offer(job) = offer.result else {
        panic!("expected Offer for {id}, got {:?}", offer.result);
    };
    ipc::send(
        &mut s,
        &Request::Confirm {
            id: job.id.clone(),
            ticket: job.ticket,
        },
    )
    .unwrap();
    let granted: Response = ipc::receive(&mut s).unwrap();
    assert!(
        matches!(
            granted.result,
            Reply::Permit(ref job) if job.phase == Phase::Running
        ),
        "expected Permit(Running) for {id}, got {:?}",
        granted.result
    );

    let child = cmd
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let guard = ChildGuard(child);

    ipc::send(
        &mut s,
        &Request::Bind {
            id: job.id,
            ticket: job.ticket,
            pid,
            external: false,
            scoped: false,
            scope_unit: None,
        },
    )
    .unwrap();
    let bound: Response = ipc::receive(&mut s).unwrap();
    assert!(
        matches!(bound.result, Reply::Ok),
        "expected Bind Ok for {id}, got {:?}",
        bound.result
    );
    (job.ticket, s, guard)
}

fn short_lived_bin() -> &'static str {
    if Path::new("/usr/bin/true").exists() {
        "/usr/bin/true"
    } else if Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/bin/sh"
    }
}

#[test]
fn ephemeral_child_churn_preserves_concurrent_stable_job_and_accumulates_readings() {
    let daemon = DaemonGuard::start();

    // Job 1: stable long-lived process with zero child churn.
    let mut stable_cmd = Command::new("/bin/sh");
    stable_cmd.args(["-c", "sleep 30"]);
    let (stable_ticket, _stable_sock, _stable_child) =
        bind_job(&daemon.socket(), "r38-stable", stable_cmd);

    // Job 2: parent process rapidly spawning and terminating short-lived children
    // to simulate rustc/esbuild process churn across multiple tracker scan ticks.
    let bin = short_lived_bin();
    let churn_script = if bin == "/bin/sh" {
        "while true; do /bin/sh -c : & /bin/sh -c : & wait; done".to_owned()
    } else {
        format!("while true; do {bin} & {bin} & {bin} & wait; done")
    };
    let mut churn_cmd = Command::new("/bin/sh");
    churn_cmd.args(["-c", &churn_script]);
    let (churn_ticket, _churn_sock, _churn_child) =
        bind_job(&daemon.socket(), "r38-churn", churn_cmd);

    let deadline = Instant::now() + Duration::from_secs(12);
    let mut stable_samples = BTreeSet::new();
    let mut churn_samples = BTreeSet::new();
    let mut stable_seen_reading = false;
    let mut stable_complete_ticks = 0u32;
    let mut stable_rss_readings = 0u32;
    let mut churn_rss_readings = 0u32;
    let mut stable_cpu_observed = false;

    while Instant::now() < deadline {
        let Reply::Read(Value::Array(metrics)) =
            daemon.call(Request::GroupMetrics { after: 0 }).result
        else {
            panic!("expected GroupMetrics array");
        };

        for entry in &metrics {
            let ticket = entry["ticket"].as_u64().unwrap();
            let rss = entry["rss_bytes"].as_u64();
            let io = &entry["io"];
            let sample = io["sample"].as_u64().unwrap_or(0);
            let missed_intervals = io["missed_intervals"].as_u64().unwrap_or(0);
            let coverage = io["coverage"].as_str().unwrap_or("unknown");

            if ticket == stable_ticket && sample > 0 {
                stable_seen_reading = true;
                assert_eq!(
                    missed_intervals, 0,
                    "global tracker reset/miss observed on stable job during churn: {entry}"
                );
                assert!(
                    rss.is_some_and(|v| v > 0),
                    "stable job lost RSS reading during churn: {entry}"
                );
                if stable_samples.insert(sample) {
                    stable_rss_readings += 1;
                    if coverage == "complete" {
                        stable_complete_ticks += 1;
                    }
                }
            } else if ticket == stable_ticket && stable_seen_reading {
                panic!("stable job sample count reset back to 0 during churn: {entry}");
            }

            if ticket == churn_ticket
                && sample > 0
                && rss.is_some_and(|v| v > 0)
                && churn_samples.insert(sample)
            {
                churn_rss_readings += 1;
            }
        }

        if let Reply::Doctor { diagnostics, .. } = daemon.call(Request::Doctor).result {
            let prefix = format!("usage_ticket={stable_ticket} ");
            if let Some(line) = diagnostics.iter().find(|d| d.starts_with(&prefix))
                && !line.contains("cpu_bp=unknown")
                && !line.contains("rss_bytes=unknown")
            {
                stable_cpu_observed = true;
            }
        }

        if stable_samples.len() >= 5
            && churn_samples.len() >= 5
            && stable_complete_ticks >= 3
            && stable_cpu_observed
        {
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }

    assert!(
        stable_samples.len() >= 5,
        "expected >= 5 advancing samples for stable job, got {:?}",
        stable_samples
    );
    assert!(
        churn_samples.len() >= 5,
        "expected >= 5 advancing samples for churning job, got {:?}",
        churn_samples
    );
    assert!(
        stable_rss_readings >= 5,
        "expected >= 5 valid RSS readings for stable job, got {stable_rss_readings}"
    );
    assert!(
        churn_rss_readings >= 5,
        "expected >= 5 valid RSS readings for churning job, got {churn_rss_readings}"
    );
    assert!(
        stable_complete_ticks >= 3,
        "expected >= 3 complete I/O ticks for stable job while peer churned, got {stable_complete_ticks}"
    );
    assert!(
        stable_cpu_observed,
        "expected valid non-unknown CPU and RSS diagnostics for stable job"
    );
}
