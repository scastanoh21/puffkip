//! Keep the queue live until it is idle. Persist drain before changing
//! executables, and only reopen after authenticating the replacement.
use super::{Install, invalid, stopped};
use crate::{
    identity::{self, Identity},
    ipc,
    protocol::{Phase, Reply, Request, Response},
    runtime, service,
};
use std::{
    fs::{self, File},
    io,
    os::unix::net::UnixStream,
    path::Path,
    thread,
    time::{Duration, Instant},
};

struct Snapshot {
    host: String,
    identity: Identity,
    drained: bool,
    busy: bool,
}

fn offline(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    )
}

fn connect() -> io::Result<Option<(UnixStream, Identity)>> {
    let dir = match runtime::existing_directory() {
        Ok(d) => d,
        Err(e) if offline(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let stream = match UnixStream::connect(dir.join("socket")) {
        Ok(s) => s,
        Err(e) if offline(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let pid = ipc::authenticate(&stream)?;
    let process =
        identity::inspect(pid)?.ok_or_else(|| invalid("daemon exited during authentication"))?;
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok(Some((stream, process)))
}
fn snapshot() -> io::Result<Option<Snapshot>> {
    let Some((mut socket, identity)) = connect()? else {
        return Ok(None);
    };
    ipc::send(&mut socket, &Request::Status)?;
    let response: Response = ipc::receive(&mut socket)?;
    let Reply::Status { draining, jobs, .. } = response.result else {
        return Err(invalid("unexpected status reply"));
    };
    crate::setup::validate_host(&response.host)?;
    if jobs.iter().any(|j| j.phase == Phase::Uncertain) {
        return Err(invalid("resolve uncertain jobs before maintenance"));
    }
    Ok(Some(Snapshot {
        host: response.host,
        identity,
        drained: draining,
        busy: jobs
            .iter()
            .any(|j| matches!(j.phase, Phase::Running | Phase::Queued)),
    }))
}

pub(super) fn busy() -> io::Result<bool> {
    Ok(snapshot()?.is_some_and(|s| s.busy))
}

#[cfg(target_os = "linux")]
fn executable(pid: u32) -> io::Result<std::path::PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe"))
}
#[cfg(target_os = "macos")]
fn executable(pid: u32) -> io::Result<std::path::PathBuf> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        fn proc_pidpath(pid: libc::c_int, buf: *mut libc::c_void, len: u32) -> libc::c_int;
    }
    let mut buf = [0u8; 4096];
    // SAFETY: libproc receives a writable buffer with the given capacity.
    let len = unsafe { proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return Err(io::Error::last_os_error());
    }
    let end = buf
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| invalid("invalid daemon path"))?;
    Ok(OsStr::from_bytes(&buf[..end]).into())
}
impl Snapshot {
    fn managed(&self, expected: &Path) -> io::Result<()> {
        let pid = self.identity.pid;
        if service::managed_pid()? != Some(pid)
            || executable(pid)?.canonicalize()? != expected.canonicalize()?
            || !identity::inspect(pid)?.is_some_and(|p| identity::same_process(&self.identity, &p))
        {
            return Err(invalid(
                "daemon is external or identity differs, stop it manually after draining",
            ));
        }
        Ok(())
    }
    fn same(&self, next: &Self) -> io::Result<()> {
        if self.host != next.host || !identity::same_process(&self.identity, &next.identity) {
            return Err(invalid("scheduler host or process changed"));
        }
        Ok(())
    }
    fn set(&self, draining: bool, legacy: bool) -> io::Result<()> {
        let (mut socket, peer) = connect()?.ok_or_else(|| invalid("daemon stopped"))?;
        if !identity::same_process(&self.identity, &peer) {
            return Err(invalid("daemon identity changed"));
        }
        let request = if legacy && !draining {
            Request::Resume
        } else {
            Request::Maintenance {
                host: self.host.clone(),
                expected: self.drained,
                draining,
            }
        };
        ipc::send(&mut socket, &request)?;
        let reply: Response = ipc::receive(&mut socket)?;
        if reply.host != self.host || !matches!(reply.result, Reply::Ok) {
            return Err(invalid("queue changed during maintenance"));
        }
        Ok(())
    }
}

fn online() -> io::Result<Snapshot> {
    snapshot()?.ok_or_else(|| invalid("daemon unavailable"))
}

fn wait_stopped() -> io::Result<File> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match stopped() {
            Ok(Some(lock)) => return Ok(lock),
            Ok(None) => return Err(invalid("runtime directory disappeared")),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn restart(original: &Snapshot, binary: &Path) -> io::Result<()> {
    service::maintenance_start()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(after) = snapshot()? {
            if identity::same_process(&original.identity, &after.identity)
                || after.host != original.host
                || !after.drained
                || after.busy
            {
                return Err(invalid(
                    "unexpected host, process or admission state after restart",
                ));
            }
            after.managed(binary)?;
            if !original.drained {
                let legacy = binary
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .starts_with("puffkip-0.5.");
                after.set(false, legacy)?;
                let checked = online()?;
                after.same(&checked)?;
                if checked.drained {
                    return Err(invalid("scheduler stayed drained"));
                }
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(invalid("service start timed out"));
        }
        thread::sleep(Duration::from_millis(100))
    }
}

fn recover(
    install: &Install,
    original: &Snapshot,
    old: &Path,
    previous: Option<&Path>,
    next: &Path,
) -> io::Result<()> {
    if let Some(live) = snapshot()? {
        if live.host != original.host || live.busy {
            return Err(invalid("host changed or busy during recovery"));
        }
        if identity::same_process(&live.identity, &original.identity) {
            live.managed(old)?;
            if !original.drained && live.drained {
                live.set(false, false)?;
            }
            return Ok(());
        }
        if !live.drained {
            return Err(invalid(
                "replacement is accepting jobs, manual inspection required",
            ));
        }
        live.managed(next)?;
        service::maintenance_stop(live.identity.pid)?;
    }
    let guard = wait_stopped()?;
    if install.target(&install.link)?.as_deref() != Some(old) {
        install.activate(old)?;
        if let Some(path) = previous {
            install.point(&install.previous, path)?;
        } else if install.previous.is_symlink() {
            fs::remove_file(&install.previous)?;
        }
    }
    drop(guard);
    restart(original, old)
}

// Older daemons deserialize policy.json with deny_unknown_fields.
// Inspect the saved policy even if a live override currently masks it.
// They also answer as Puffkip, not npx, through a link they do not know.
fn compatible(install: &Install, next: &Path) -> io::Result<()> {
    let version = next
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("puffkip-"))
        .and_then(|n| n.split_once('-'))
        .map(|(v, _)| v)
        .ok_or_else(|| invalid("invalid release target"))?;
    // The entry is always HOME/.local/bin/puffkip.
    if let Some(home) = install.link.ancestors().nth(3) {
        if crate::latest::compare(version, "0.22.0")?.is_lt()
            && fs::read_link(home.join(crate::integrations::DIR).join("npx"))
                .is_ok_and(|target| target == install.link)
        {
            return Err(invalid(
                "Rollback blocked. Versions before 0.22 do not know the npx shim and would break npx. Run rm ~/.local/share/puffkip/shims/npx and retry rollback.",
            ));
        }
        let manifest = home.join(".puffkip/integrations.json");
        if !crate::latest::compare(version, "0.23.2")?.is_gt() {
            match crate::changes::read(&manifest)? {
                crate::changes::Node::Missing => {}
                crate::changes::Node::File(bytes) => {
                    let saved: serde_json::Value = serde_json::from_slice(&bytes)?;
                    let has_hook = saved
                        .get("entries")
                        .and_then(|entries| entries.as_object())
                        .is_some_and(|entries| entries.keys().any(|key| key.ends_with(".hook")));
                    if has_hook && crate::latest::compare(version, "0.23.0")?.is_lt() {
                        return Err(invalid(
                            "Rollback blocked. Versions before 0.23 cannot read agent hooks. Run puffkip integrations disable all --hooks --yes and retry rollback. For a hook in another Codex profile, set CODEX_HOME to that profile first.",
                        ));
                    }
                    if saved
                        .get("entries")
                        .and_then(|entries| entries.as_object())
                        .is_some_and(|entries| {
                            entries.contains_key("pi.hook") || entries.contains_key("omp.hook")
                        })
                    {
                        return Err(invalid(
                            "Rollback blocked. Versions through 0.23.2 cannot manage the Pi and OMP extensions. Run puffkip integrations disable pi --hooks --yes and puffkip integrations disable omp --hooks --yes before rollback.",
                        ));
                    }
                }
                crate::changes::Node::Link(_) => {
                    return Err(invalid("cannot verify linked integrations before rollback"));
                }
            }
        }
    }
    if !crate::latest::compare(version, "0.11.0")?.is_lt() {
        return Ok(());
    }
    let dir = match runtime::existing_directory() {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    match crate::changes::read(&dir.join("policy.json"))? {
        crate::changes::Node::Missing => Ok(()),
        crate::changes::Node::File(bytes) => {
            let saved: serde_json::Value = serde_json::from_slice(&bytes)?;
            if saved.get("fairness").is_some() {
                return Err(invalid(
                    "Rollback blocked. Versions before 0.11 cannot read saved fairness. Review puffkip policy show, then run puffkip policy set --no-fair --yes and retry rollback.",
                ));
            }
            serde_json::from_slice::<crate::adaptive::Config>(&bytes)?.validate()
        }
        crate::changes::Node::Link(_) => {
            Err(invalid("cannot verify linked policy before rollback"))
        }
    }
}

pub(super) fn replace(
    install: &Install,
    next: &Path,
    seconds: u64,
    automatic: bool,
) -> io::Result<bool> {
    let old = install
        .target(&install.link)?
        .ok_or_else(|| invalid("missing managed installation"))?;
    let previous = install.target(&install.previous)?;
    if old == next {
        println!("Already installed");
        return Ok(false);
    }
    if std::env::current_exe()?.canonicalize()? != old.canonicalize()? {
        return Err(invalid(
            "run the active ~/.local/bin/puffkip to change versions",
        ));
    }
    install.verify(next)?;
    compatible(install, next)?;
    let Some(mut original) = snapshot()? else {
        if service::managed_pid()?.is_some() {
            return Err(invalid(
                "managed service is running without a reachable socket",
            ));
        }
        let _lock = stopped()?;
        compatible(install, next)?;
        install.activate(next)?;
        return Ok(true);
    };
    original.managed(&old)?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while original.busy {
        if automatic {
            println!("Skipped update while busy");
            return Ok(false);
        }
        if Instant::now() >= deadline {
            return Err(invalid("queue still busy, no jobs cancelled"));
        }
        thread::sleep(Duration::from_millis(200));
        let current = online()?;
        original.same(&current)?;
        if current.drained != original.drained {
            return Err(invalid("drain state changed while waiting"));
        }
        original = current;
    }
    let admission = File::open(runtime::existing_directory()?)?;
    admission
        .try_lock()
        .map_err(|_| invalid("another admission change is active"))?;
    original.managed(&old)?;
    // The admission lock excludes live policy edits during this handoff.
    compatible(install, next)?;
    original.set(true, false)?;
    let operation = (|| {
        let drained = online()?;
        original.same(&drained)?;
        if !drained.drained || drained.busy {
            return Err(invalid("queue did not drain"));
        }
        drained.managed(&old)?;
        service::maintenance_stop(original.identity.pid)?;
        let guard = wait_stopped()?;
        install.activate(next)?;
        drop(guard);
        restart(&original, next)
    })();
    if let Err(failure) = operation {
        return match recover(install, &original, &old, previous.as_deref(), next) {
            Ok(()) => Err(io::Error::other(format!(
                "{failure}. Original service restored"
            ))),
            Err(recovery) => Err(io::Error::other(format!(
                "{failure}. Recovery incomplete: {recovery}. Inspect service status and drain before resuming"
            ))),
        };
    }
    Ok(true)
}
