//! A planned re-exec keeps the process, scheduler lock and connected sockets.
//! SQLite remains authoritative for jobs. Only the volatile half of a turn
//! crosses exec, in an anonymous file inherited by this process alone.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::MetadataExt, process::CommandExt},
    },
    process::Command,
};

/// Change this when the live image, daemon arguments, IPC or on-disk
/// representation require a cold restart.
pub const HANDOFF_VERSION: &str = "puffkip-live-1";
const MAX_IMAGE: u64 = 80 << 20;

fn ago(duration: Duration) -> io::Result<Instant> {
    Instant::now()
        .checked_sub(duration)
        .ok_or_else(|| io::Error::other("invalid handoff clock"))
}
pub(crate) mod elapsed {
    use super::*;
    pub fn serialize<S: serde::Serializer>(at: &Instant, s: S) -> Result<S::Ok, S::Error> {
        at.elapsed().serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Instant, D::Error> {
        ago(Duration::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}
pub(crate) mod age {
    use super::*;
    pub fn serialize<S: serde::Serializer>(at: &Option<Instant>, s: S) -> Result<S::Ok, S::Error> {
        at.map(|t| t.elapsed()).serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Instant>, D::Error> {
        Option::<Duration>::deserialize(d)?
            .map(ago)
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    version: String,
    pid: u32,
    host: String,
    epoch: String,
    generation: u64,
    lock: RawFd,
    listener: RawFd,
    ack: RawFd,
    streams: BTreeMap<usize, (RawFd, u64)>,
    incoming: Vec<(RawFd, u32, Duration, ipc::Incoming)>,
    frames: BTreeMap<usize, ipc::Incoming>,
    issued: BTreeMap<usize, Duration>,
    finishing: BTreeMap<usize, (Duration, Request)>,
    unanswered: BTreeSet<u64>,
    config: crate::adaptive::Config,
    margin: u64,
    uptime: Duration,
    turns: fair::Turns,
    overtakes: BTreeMap<u64, u32>,
    duplicates: crate::duplicates::Index,
    keys: BTreeMap<u64, crate::prevention::Key>,
    protection: crate::prevention::Protection,
    hints: BTreeMap<usize, crate::learning::Hint>,
    measurements: BTreeMap<usize, crate::learning::Capture>,
    observations: BTreeMap<usize, crate::calibration::Observation>,
    peaks: BTreeMap<u64, u64>,
    ignore_before: usize,
    cpu: crate::cpu_gate::Gate,
    mild: crate::policy::MildPressure,
    elastic: crate::elastic::Elastic,
}

fn snapshot(
    q: &Queue,
    listener: &UnixListener,
    lock: &File,
    ack: &UnixStream,
) -> io::Result<Vec<u8>> {
    let streams: BTreeMap<_, _> = q
        .streams
        .iter()
        .map(|(&i, s)| (i, (s.as_raw_fd(), q.state.jobs[i].ticket)))
        .collect();
    let incoming: Vec<_> = q
        .incoming
        .iter()
        .map(|p| (p.socket.as_raw_fd(), p.pid, p.accepted.elapsed(), &p.frame))
        .collect();
    let issued: BTreeMap<_, _> = q.issued.iter().map(|(&i, t)| (i, t.elapsed())).collect();
    let finishing: BTreeMap<_, _> = q
        .finishing
        .iter()
        .map(|(&i, (t, r))| (i, (t.elapsed(), r)))
        .collect();
    Ok(serde_json::to_vec(&serde_json::json!({
        "version":HANDOFF_VERSION,"pid":std::process::id(),"host":q.state.host,
        "lock":lock.as_raw_fd(),"listener":listener.as_raw_fd(),"ack":ack.as_raw_fd(),
        "streams":streams,"incoming":incoming,"frames":q.frames,"issued":issued,
        "finishing":finishing,"unanswered":q.unanswered,"epoch":q.epoch,"generation":q.generation,
        "config":q.config,"margin":q.margin,"uptime":q.start.elapsed(),"turns":q.turns,
        "overtakes":q.overtakes,"duplicates":q.duplicates,"keys":q.keys,"protection":q.protection,
        "hints":q.hints,"measurements":q.measurements,"observations":q.observations,
        "peaks":q.usage.peaks,"ignore_before":q.ignore_before,"cpu":q.cpu,"mild":q.mild,"elastic":q.elastic,
    }))?)
}

fn command(path: &Path, fd: RawFd, recover: bool) -> Command {
    let mut cmd = Command::new(path);
    cmd.args(std::env::args_os().skip(1).filter(|arg| {
        !arg.as_encoded_bytes().starts_with(b"--handoff-fd=") && arg != "--handoff-recovery"
    }))
    .arg(format!("--handoff-fd={fd}"));
    if recover {
        cmd.arg("--handoff-recovery");
    }
    cmd
}
fn flags(fd: RawFd, flags: i32) -> io::Result<()> {
    // SAFETY: F_SETFD accepts an integer descriptor flag word.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
struct Inherit(Vec<RawFd>);
impl Drop for Inherit {
    fn drop(&mut self) {
        for &fd in &self.0 {
            let _ = flags(fd, libc::FD_CLOEXEC);
        }
    }
}
pub(super) fn replace(
    q: &Queue,
    listener: &UnixListener,
    lock: &File,
    ack: &UnixStream,
    target: &str,
) -> io::Error {
    fn attempt(
        q: &Queue,
        listener: &UnixListener,
        lock: &File,
        ack: &UnixStream,
        target: &str,
    ) -> io::Result<()> {
        use std::io::Write;
        let next = crate::distribution::handoff_binary(Some(target))?;
        let bytes = snapshot(q, listener, lock, ack)?;
        if bytes.len() as u64 > MAX_IMAGE {
            return Err(io::Error::other("handoff image too large"));
        }
        // Fail before touching live descriptors on an encoding error.
        let _: Image = serde_json::from_slice(&bytes)?;
        let mut file = tempfile::tempfile_in(runtime::existing_directory()?)?;
        file.write_all(&bytes)?;
        file.rewind()?;
        let mut inherit = Inherit(vec![]);
        for fd in [
            file.as_raw_fd(),
            lock.as_raw_fd(),
            listener.as_raw_fd(),
            ack.as_raw_fd(),
        ]
        .into_iter()
        .chain(q.streams.values().map(AsRawFd::as_raw_fd))
        .chain(q.incoming.iter().map(|p| p.socket.as_raw_fd()))
        {
            flags(fd, 0)?;
            inherit.0.push(fd);
        }
        // Exercise the actual candidate with the full image and descriptor
        // set. A probe never polls a client, schedules work or writes the DB.
        // In particular, a CLI or loader failure here leaves the old loop live.
        let mut probe = command(&next, file.as_raw_fd(), false)
            .arg("--handoff-check")
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(exit) = probe.try_wait()? {
                if !exit.success() {
                    return Err(io::Error::other("candidate rejected live state"));
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = probe.kill();
                let _ = probe.wait();
                return Err(io::Error::other("handoff probe timed out"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(command(&next, file.as_raw_fd(), false).exec())
    }
    attempt(q, listener, lock, ack, target).expect_err("exec never returns on success")
}

// Keep the inherited originals untouched until the candidate is ready.
// An initialization error can then re-exec the previous image exactly once.
#[derive(Default)]
struct Inherited(BTreeSet<RawFd>);
impl Inherited {
    fn copy(&mut self, fd: RawFd) -> io::Result<OwnedFd> {
        // SAFETY: F_GETFD takes no third argument and checks the raw descriptor.
        if fd < 3 || !self.0.insert(fd) || unsafe { libc::fcntl(fd, libc::F_GETFD) } != 0 {
            return Err(io::Error::other("invalid or repeated inherited descriptor"));
        }
        // SAFETY: this gives the caller a new descriptor with exclusive ownership.
        let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if new < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: new is a fresh descriptor and is owned exactly once.
        Ok(unsafe { OwnedFd::from_raw_fd(new) })
    }
    fn commit(self) {
        for fd in self.0 {
            // SAFETY: these are distinct inherited descriptors, never adopted
            // by a Rust owner. The scheduler uses only their owned copies.
            unsafe {
                libc::close(fd);
            }
        }
    }
}

struct Ready {
    queue: Queue,
    listener: UnixListener,
    lock: File,
    ack: UnixStream,
    inherited: Inherited,
}
fn restore(dir: &Path, fd: RawFd, probe: bool, monitor: &mut impl Sampler) -> io::Result<Ready> {
    let mut inherited = Inherited::default();
    let mut file = File::from(inherited.copy(fd)?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 0 || meta.len() > MAX_IMAGE {
        return Err(io::Error::other("invalid anonymous handoff file"));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take(MAX_IMAGE + 1).read_to_end(&mut bytes)?;
    let image: Image = serde_json::from_slice(&bytes)?;
    // SAFETY: getppid has no preconditions.
    let owner = if probe {
        (unsafe { libc::getppid() }) as u32
    } else {
        std::process::id()
    };
    if image.version != HANDOFF_VERSION || image.pid != owner {
        return Err(io::Error::other("incompatible handoff"));
    }
    let lock = File::from(inherited.copy(image.lock)?);
    let expected = dir.join("lock").symlink_metadata()?;
    let actual = lock.metadata()?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
        return Err(io::Error::other("handoff lock changed"));
    }
    lock.try_lock().map_err(io::Error::from)?;
    let listener = UnixListener::from(inherited.copy(image.listener)?);
    if listener.local_addr()?.as_pathname() != Some(dir.join("socket").as_path()) {
        return Err(io::Error::other("handoff listener changed"));
    }
    let ack = UnixStream::from(inherited.copy(image.ack)?);
    let state = State::resume(dir)?;
    if state.host != image.host {
        return Err(io::Error::other("handoff host changed"));
    }
    let mut streams = BTreeMap::new();
    for (i, (socket, ticket)) in image.streams {
        if state.jobs.get(i).is_none_or(|j| {
            j.ticket != ticket || !matches!(j.phase, Phase::Running | Phase::Queued)
        }) {
            return Err(io::Error::other("handoff ticket changed"));
        }
        streams.insert(i, UnixStream::from(inherited.copy(socket)?));
    }
    if state.jobs.iter().enumerate().any(|(i, j)| {
        matches!(j.phase, Phase::Queued | Phase::Running) && !streams.contains_key(&i)
    }) {
        return Err(io::Error::other("missing handoff stream"));
    }
    let mut incoming = Vec::new();
    for (socket, pid, age, frame) in image.incoming {
        incoming.push(Peer {
            socket: UnixStream::from(inherited.copy(socket)?),
            pid,
            accepted: ago(age)?,
            frame,
        });
    }
    if image
        .measurements
        .keys()
        .chain(image.frames.keys())
        .chain(image.issued.keys())
        .chain(image.finishing.keys())
        .any(|i| !streams.contains_key(i))
    {
        return Err(io::Error::other("missing live stream for handoff metadata"));
    }
    let mut protection = image.protection;
    protection.path = dir.join("prevention.json");
    let mut usage = crate::usage::Tracker::default();
    usage.peaks.extend(image.peaks);
    let start = ago(image.uptime)?;
    let reading = monitor.read(image.uptime.as_millis() as u64);
    image.config.validate()?;
    let queue = Queue {
        incoming,
        frames: image.frames,
        upgrade: None,
        strict_uncertain: std::env::var_os("PUFFKIP_STRICT_UNCERTAIN").is_some(),
        epoch: image.epoch,
        generation: image.generation,
        turns: image.turns,
        duplicates: image.duplicates,
        protection,
        keys: image.keys,
        book: crate::learning::Book::open(dir)?,
        measurements: image.measurements,
        hints: image.hints,
        ignore_before: image.ignore_before,
        config: image.config,
        elastic: image.elastic,
        cpu: image.cpu,
        mild: image.mild,
        overtakes: image.overtakes,
        usage,
        observations: image.observations,
        state,
        streams,
        reading,
        margin: image.margin,
        start,
        issued: image
            .issued
            .into_iter()
            .map(|(i, d)| Ok((i, ago(d)?)))
            .collect::<io::Result<_>>()?,
        unanswered: image.unanswered,
        finishing: image
            .finishing
            .into_iter()
            .map(|(i, (d, r))| Ok((i, (ago(d)?, r))))
            .collect::<io::Result<_>>()?,
    };
    Ok(Ready {
        queue,
        listener,
        lock,
        ack,
        inherited,
    })
}

/// Entry for a daemon invoked by a planned re-exec.
pub fn resume(
    dir: &Path,
    fd: RawFd,
    recovery: bool,
    probe: bool,
    mut monitor: impl Sampler,
) -> io::Result<()> {
    let Ready {
        mut queue,
        listener,
        lock,
        mut ack,
        inherited,
    } = match restore(dir, fd, probe, &mut monitor) {
        Ok(_) if probe => return Ok(()),
        Ok(ready) => ready,
        Err(e) if !recovery && !probe => {
            let old = crate::distribution::handoff_binary(None)?;
            eprintln!("handoff failed: {e}. Restoring the previous scheduler");
            return Err(command(&old, fd, true).exec());
        }
        Err(e) => return Err(e),
    };
    inherited.commit();
    let now = queue.now();
    let mut metrics = crate::metrics::Meter::default();
    if monitor.native() {
        queue.reading.diagnostics.extend(metrics.read(now));
    }
    queue.update_cpu(now);
    queue.record_epoch();
    let result = if recovery {
        Reply::Error("candidate failed to initialize, restored previous scheduler".into())
    } else {
        Reply::Ok
    };
    respond(&mut ack, &queue.state.host, result);
    drop(ack);
    super::run_loop(
        queue,
        listener,
        lock,
        monitor,
        metrics,
        &AtomicBool::new(false),
    )
}
