//! Gated process-group launcher for a single CLI invocation.
//!
//! The child starts as this executable with a hidden `__gate` helper invocation,
//! blocks on an inherited Unix stream, and only replaces itself with the requested
//! argv after an explicit release byte. Signal forwarding and terminal foreground
//! ownership stay with the owned process group for the lifetime of [`Running`].
use crate::identity::{self, Identity};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;

const GATE_MARKER: &str = "__gate";
const GATE_READY: u8 = b'R';
const GATE_RELEASE: u8 = b'1';
/// SIGTSTP arrives when a pipeline or a resumed job keeps the terminal in our
/// own group. The build stops first and then [`Foreground::child_stopped`]
/// stops us.
const FORWARDED_SIGNALS: [libc::c_int; 5] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGTSTP,
];

/// A prepared child blocked in its own process group until [`Gated::start`].
pub struct Gated {
    child: Option<Child>,
    pid: u32,
    gate: Option<UnixStream>,
}

impl Gated {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Release the gate and begin forwarding signals and terminal ownership.
    pub fn start(mut self) -> io::Result<Running> {
        let pid = self.pid;
        let signals = SignalForward::install(pid)?;
        let foreground = Foreground::give(pid);
        let mut gate = self
            .gate
            .take()
            .ok_or_else(|| io::Error::other("gate already closed"))?;
        if let Err(error) = gate.write_all(&[GATE_RELEASE]) {
            drop(gate);
            return Err(error);
        }
        drop(gate);
        let child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("missing child process"))?;
        Ok(Running {
            child: Some(child),
            pid,
            status: None,
            peak_bytes: None,
            signals: Some(signals),
            foreground,
        })
    }
}

impl Drop for Gated {
    fn drop(&mut self) {
        drop(self.gate.take());
        if let Some(mut child) = self.child.take() {
            loop {
                match child.wait() {
                    Ok(_) => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    }
}

/// A released gated process whose main child has not necessarily exited yet.
pub struct Running {
    child: Option<Child>,
    pid: u32,
    status: Option<i32>,
    peak_bytes: Option<u64>,
    signals: Option<SignalForward>,
    foreground: Foreground,
}

impl Running {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Peak resident set size of the main child, in bytes, once [`Self::wait_main`]
    /// has reaped it.
    ///
    /// Quality and scope: this is the kernel's cumulative high-water mark
    /// (`ru_maxrss`) sampled once when the exact main child is reaped with
    /// `wait4`. It counts resident pages, including shared pages, rather than
    /// proportional or unique memory, and does not capture later transient peaks
    /// if the kernel updates the counter coarsely. It excludes the runner daemon,
    /// descendants and grandchildren that the main child did not wait for, and
    /// any memory after the main child exits. The short-lived gate helper shares
    /// the main child's address space before `exec`, so its footprint may be
    /// included. Returns `None` before a successful wait, after a failed wait,
    /// or when the platform reading is zero, negative, overflowing, or from an
    /// unsupported OS; Linux reports KiB and macOS reports bytes.
    pub fn peak_bytes(&self) -> Option<u64> {
        self.peak_bytes
    }

    /// Wait for the main child, preserving exit codes and 128+signal.
    pub fn wait_main(&mut self) -> io::Result<i32> {
        if let Some(code) = self.status {
            return Ok(code);
        }
        let (status, usage) = loop {
            let Some(child) = self.child.as_ref() else {
                return Err(io::Error::other("missing child process"));
            };
            let pid = i32::try_from(child.id())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid child pid"))?;
            let mut raw_status: libc::c_int = 0;
            // SAFETY: wait4 targets only the exact spawned child pid with valid pointers.
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            // SAFETY: status and usage are valid writable pointers for wait4.
            let waited = unsafe { libc::wait4(pid, &mut raw_status, libc::WUNTRACED, &mut usage) };
            if waited == pid && libc::WIFSTOPPED(raw_status) {
                self.foreground
                    .child_stopped(libc::WSTOPSIG(raw_status), pid);
                continue;
            }
            if waited == pid {
                break (ExitStatus::from_raw(raw_status), usage);
            }
            if waited == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            return Err(io::Error::other("wait4 returned unexpected child"));
        };
        let code = exit_status_code(status);
        self.status = Some(code);
        self.peak_bytes = platform_rss_unit().and_then(|unit| rss_to_bytes(usage.ru_maxrss, unit));
        self.child = None;
        if let Some(target) = FORWARD_TARGET
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
        {
            target.main_exited = true;
        }
        self.foreground.restore();
        Ok(code)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RssUnit {
    LinuxKib,
    MacosBytes,
}

fn platform_rss_unit() -> Option<RssUnit> {
    if cfg!(target_os = "linux") {
        Some(RssUnit::LinuxKib)
    } else if cfg!(target_os = "macos") {
        Some(RssUnit::MacosBytes)
    } else {
        None
    }
}

fn rss_to_bytes(raw: impl Into<i64>, unit: RssUnit) -> Option<u64> {
    let raw = u64::try_from(raw.into()).ok()?;
    if raw == 0 {
        return None;
    }
    match unit {
        RssUnit::LinuxKib => raw.checked_mul(1024),
        RssUnit::MacosBytes => Some(raw),
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.foreground.restore();
        drop(self.signals.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.try_wait();
        }
    }
}

/// Prepare a gated child running this executable in a new process group.
///
/// Environment, working directory, argv (including non-UTF-8 values) and stdio
/// are inherited. The child cannot exec `argv` until [`Gated::start`].
pub fn prepare(argv: &[OsString]) -> io::Result<Gated> {
    if argv.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing command",
        ));
    }
    // macOS can return the invoking tool symlink. The internal helper
    // must re-enter the scheduler even if that symlink is a shim.
    let executable = std::env::current_exe()?.canonicalize()?;
    let (mut parent_gate, child_gate) = UnixStream::pair()?;
    let gate_fd = child_gate.as_raw_fd();
    let mut command = Command::new(executable);
    command
        .arg0(crate::brand::SLUG)
        .arg(GATE_MARKER)
        .arg(gate_fd.to_string())
        .args(argv)
        .process_group(0);
    // SAFETY: pre_exec runs in the forked child; fcntl is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(gate_fd, libc::F_GETFD);
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(gate_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    drop(child_gate);
    // macOS may discard peer credentials as soon as the other endpoint closes.
    // Wait for the authenticated helper before binding or writing any release.
    if let Err(error) = await_ready(&mut parent_gate) {
        drop(parent_gate);
        // Only our unreleased helper can exist at this point.
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::new(
            error.kind(),
            format!("gate readiness failed: {error}"),
        ));
    }
    Ok(Gated {
        child: Some(child),
        pid,
        gate: Some(parent_gate),
    })
}

fn await_ready(stream: &mut UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    let mut byte = [0];
    stream.read_exact(&mut byte)?;
    if byte[0] != GATE_READY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid gate readiness",
        ));
    }
    Ok(())
}

/// Hidden helper invoked before clap with the `__gate FD argv...` arguments.
///
/// Waits for the release byte, closes the inherited gate descriptor, then execs
/// `argv` in place with the inherited environment, cwd and stdio.
pub fn helper(mut gate: UnixStream, argv: &[OsString]) -> io::Result<()> {
    if argv.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing gated command",
        ));
    }
    validate_gate_fd(gate.as_raw_fd())?;
    gate.write_all(&[GATE_READY])?;
    await_gate(&mut gate)?;
    drop(gate);
    exec_argv(argv)
}

fn validate_gate_fd(fd: i32) -> io::Result<()> {
    if fd < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid gate descriptor",
        ));
    }
    // SAFETY: F_GETFD only reads descriptor flags for fd.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        let error = io::Error::last_os_error();
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid gate descriptor: {error}"),
        ));
    }
    let mut socket_type: libc::c_int = 0;
    let expected_len = std::mem::size_of::<libc::c_int>();
    let mut length = libc::socklen_t::try_from(expected_len)
        .map_err(|_| io::Error::other("socket option length overflow"))?;
    // SAFETY: getsockopt writes one c_int into socket_type with matching length.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut socket_type as *mut libc::c_int).cast::<libc::c_void>(),
            &mut length,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid gate descriptor: {error}"),
        ));
    }
    if socket_type != libc::SOCK_STREAM || usize::try_from(length).ok() != Some(expected_len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "gate descriptor is not a stream socket",
        ));
    }
    Ok(())
}

fn await_gate(stream: &mut UnixStream) -> io::Result<()> {
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "gate closed before release",
                ));
            }
            Ok(_) => {
                if byte[0] == GATE_RELEASE {
                    return Ok(());
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid gate release",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn exec_argv(argv: &[OsString]) -> io::Result<()> {
    let Some((program, arguments)) = argv.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing gated command",
        ));
    };
    Err(Command::new(program).args(arguments).exec())
}

fn exit_status_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    if let Some(signal) = status.signal() {
        return 128 + signal;
    }
    1
}

static SIGNALS_INSTALLED: AtomicBool = AtomicBool::new(false);
static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static FORWARD_TARGET: Mutex<Option<ForwardTarget>> = Mutex::new(None);
static SIGNAL_HUB: OnceLock<Result<SignalHub, String>> = OnceLock::new();

struct SignalHub {
    write_fd: RawFd,
}

impl SignalHub {
    fn new() -> io::Result<Self> {
        let mut fds = [-1; 2];
        // SAFETY: fds is a valid array for two pipe descriptors.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        if let Err(error) = configure_hub_pipe(read_fd, write_fd) {
            // SAFETY: both descriptors were just created and are not shared yet.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return Err(error);
        }
        let spawned = thread::Builder::new()
            .name("puffkip-signal-forward".into())
            .spawn(move || signal_loop(read_fd));
        match spawned {
            Ok(_handle) => Ok(Self { write_fd }),
            Err(error) => {
                // SAFETY: both descriptors are still owned here after spawn fails.
                unsafe {
                    libc::close(read_fd);
                    libc::close(write_fd);
                }
                Err(error)
            }
        }
    }
}

fn configure_hub_pipe(read_fd: RawFd, write_fd: RawFd) -> io::Result<()> {
    for fd in [read_fd, write_fd] {
        // SAFETY: fcntl operates on the freshly created pipe descriptors.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: set close-on-exec on the pipe descriptors.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: read current status flags for the signal write end.
    let flags = unsafe { libc::fcntl(write_fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: signal handlers must never block writing to the hub pipe.
    if unsafe { libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn ensure_hub() -> io::Result<RawFd> {
    let hub = SIGNAL_HUB.get_or_init(|| SignalHub::new().map_err(|error| error.to_string()));
    match hub {
        Ok(hub) => Ok(hub.write_fd),
        Err(message) => Err(io::Error::other(message.clone())),
    }
}

fn signal_loop(read_fd: RawFd) {
    let mut byte = 0u8;
    loop {
        // SAFETY: read_fd is owned by this thread and valid for one byte.
        let read = unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast::<libc::c_void>(), 1) };
        if read == 1 {
            deliver_forwarded(i32::from(byte));
        } else if read == 0 {
            break;
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    // SAFETY: read_fd is owned by this thread and no longer used afterwards.
    unsafe { libc::close(read_fd) };
}

extern "C" fn forward_signal_handler(signal: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Acquire);
    if fd < 0 {
        return;
    }
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe and targets the persistent hub pipe.
    unsafe {
        libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
    }
}

struct SignalForward {
    old_actions: Vec<(libc::c_int, libc::sigaction)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ForwardTarget {
    leader: Identity,
    /// The main child was reaped and only its process group may remain.
    main_exited: bool,
    /// A signal already reached that remaining group.
    group_signalled: bool,
}

impl SignalForward {
    fn install(pid: u32) -> io::Result<Self> {
        let pgid = i32::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid child pid"))?;
        if pgid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid child pid",
            ));
        }
        let leader = match identity::inspect(pid)? {
            Some(leader) => leader,
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "child exited before release",
                ));
            }
        };
        if leader.pid != pid || leader.group != pid {
            return Err(io::Error::other("child is not a process group leader"));
        }
        let write_fd = ensure_hub()?;
        SIGNALS_INSTALLED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| io::Error::other("signal forwarding already active"))?;
        {
            let mut target = FORWARD_TARGET
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *target = Some(ForwardTarget {
                leader,
                main_exited: false,
                group_signalled: false,
            });
        }
        SIGNAL_WRITE_FD.store(write_fd, Ordering::Release);
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        let handler: extern "C" fn(libc::c_int) = forward_signal_handler;
        action.sa_sigaction = handler as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: initialize the signal mask in the action structure.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        let mut old_actions = Vec::with_capacity(FORWARDED_SIGNALS.len());
        for &signal in &FORWARDED_SIGNALS {
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: install our handler while recording the previous action.
            let result = unsafe { libc::sigaction(signal, &action, &mut old) };
            if result != 0 {
                let error = io::Error::last_os_error();
                for (installed, previous) in &old_actions {
                    // SAFETY: restore every handler installed before the failure.
                    unsafe { libc::sigaction(*installed, previous, std::ptr::null_mut()) };
                }
                *FORWARD_TARGET
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = None;
                SIGNAL_WRITE_FD.store(-1, Ordering::Release);
                SIGNALS_INSTALLED.store(false, Ordering::Release);
                return Err(error);
            }
            if old.sa_sigaction == libc::SIG_IGN {
                // `nohup` and background jobs of scripts ignore some signals.
                // The build inherited that choice, so we keep it too.
                // SAFETY: restores the action read just above.
                unsafe { libc::sigaction(signal, &old, std::ptr::null_mut()) };
                continue;
            }
            old_actions.push((signal, old));
        }
        Ok(Self { old_actions })
    }
}

impl Drop for SignalForward {
    fn drop(&mut self) {
        *FORWARD_TARGET
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        for (signal, action) in &self.old_actions {
            // SAFETY: restore the handler saved when this guard was installed.
            unsafe { libc::sigaction(*signal, action, std::ptr::null_mut()) };
        }
        SIGNAL_WRITE_FD.store(-1, Ordering::Release);
        SIGNALS_INSTALLED.store(false, Ordering::Release);
    }
}

fn deliver_forwarded(signal: libc::c_int) {
    let mut guard = FORWARD_TARGET
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(target) = guard.as_mut() else {
        return;
    };
    let Ok(pgid) = i32::try_from(target.leader.group) else {
        return;
    };
    if pgid <= 0 {
        return;
    }
    if owns_group(target) {
        // SAFETY: the negative pid targets a group whose live leader identity was verified.
        unsafe { libc::kill(-pgid, signal) };
        return;
    }
    if !target.main_exited {
        return;
    }
    if signal == libc::SIGTSTP {
        // SAFETY: stops only this process, as the default action would.
        unsafe { libc::kill(libc::getpid(), libc::SIGSTOP) };
        return;
    }
    // The build finished but a helper it left behind may keep the group alive.
    // Ask that group once. With no group left we are about to return the exit
    // code, so the first request changes nothing. A repeated one ends the
    // wrapper. The daemon then releases the reservation only after it verifies
    // that the group is gone.
    if !target.group_signalled {
        target.group_signalled = true;
        if matches!(identity::group_alive(&target.leader), Ok(true)) {
            // SAFETY: the group still holds members started after our own
            // leader, so its id cannot have been reused.
            unsafe { libc::kill(-pgid, signal) };
        }
        return;
    }
    // SAFETY: restores the default action and signals only this process.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::kill(libc::getpid(), signal);
    }
}

fn owns_group(target: &ForwardTarget) -> bool {
    match identity::inspect(target.leader.pid) {
        Ok(live) => target_matches(target, live),
        Err(_) => false,
    }
}

fn target_matches(target: &ForwardTarget, live: Option<Identity>) -> bool {
    let Some(live) = live else {
        return false;
    };
    identity::same_process(&live, &target.leader) && live.group == target.leader.group
}

struct Foreground {
    tty_fd: RawFd,
    previous: libc::pid_t,
    child: libc::pid_t,
    active: bool,
}

impl Foreground {
    fn inactive() -> Self {
        Self {
            tty_fd: -1,
            previous: 0,
            child: 0,
            active: false,
        }
    }

    fn give(child_pid: u32) -> Self {
        let Ok(child) = i32::try_from(child_pid) else {
            return Self::inactive();
        };
        if child <= 0 {
            return Self::inactive();
        }
        // SAFETY: getpgrp has no preconditions.
        let own = unsafe { libc::getpgrp() };
        if shares_pipeline(own) {
            return Self::inactive();
        }
        Self::take(child, own)
    }

    /// Hand the terminal to `child` when our own group currently holds it.
    fn take(child: libc::pid_t, own: libc::pid_t) -> Self {
        let mut chosen = None;
        for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            // SAFETY: tcgetpgrp only reads terminal state for the given fd.
            let foreground = unsafe { libc::tcgetpgrp(fd) };
            if foreground >= 0 && foreground == own {
                chosen = Some((fd, foreground));
                break;
            }
        }
        let Some((tty_fd, previous)) = chosen else {
            return Self::inactive();
        };
        if set_terminal_foreground(tty_fd, child).is_err() {
            return Self::inactive();
        }
        Self {
            tty_fd,
            previous,
            child,
            active: true,
        }
    }

    /// React to a child stopped by the terminal. Any other stop is somebody
    /// else's decision and only that party may resume it.
    fn child_stopped(&mut self, signal: libc::c_int, child: libc::pid_t) {
        if !matches!(signal, libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU) {
            return;
        }
        // SAFETY: getpgrp has no preconditions.
        let own = unsafe { libc::getpgrp() };
        let resume = || {
            // SAFETY: child is our unreaped stopped child and leads its group.
            unsafe { libc::kill(-child, libc::SIGCONT) };
        };
        if signal != libc::SIGTSTP && !self.active {
            // A pipeline member that does need the terminal gets it on demand.
            *self = Self::take(child, own);
            if self.active {
                return resume();
            }
        }
        self.restore();
        let suspended = suspend_own_group();
        if suspended || signal == libc::SIGTSTP {
            // A pager later in the pipeline keeps the terminal it was using.
            if signal != libc::SIGTSTP || !shares_pipeline(own) {
                *self = Self::take(child, own);
            }
            resume();
        }
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        // SAFETY: query the current foreground group of the saved terminal fd.
        let current = unsafe { libc::tcgetpgrp(self.tty_fd) };
        if current >= 0 && current == self.child {
            let _ = set_terminal_foreground(self.tty_fd, self.previous);
        }
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        self.restore();
    }
}

static CONTINUED: AtomicBool = AtomicBool::new(false);

extern "C" fn note_continued(_: libc::c_int) {
    CONTINUED.store(true, Ordering::Release);
}

/// Stop our whole job as Ctrl-Z would, so the shell regains its prompt.
/// Returns after the shell resumes it, or false when no shell stopped it.
fn suspend_own_group() -> bool {
    CONTINUED.store(false, Ordering::Release);
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    let handler: extern "C" fn(libc::c_int) = note_continued;
    action.sa_sigaction = handler as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: both actions are initialized and the handler only stores a flag.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGCONT, &action, &mut previous) != 0 {
            return false;
        }
    }
    // Our own handler would forward the stop to the build again.
    let mut stop: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: reads the current action, then replaces a handler with the
    // default and signals only our own group.
    unsafe {
        libc::sigaction(libc::SIGTSTP, std::ptr::null(), &mut stop);
        if stop.sa_sigaction != libc::SIG_IGN {
            libc::signal(libc::SIGTSTP, libc::SIG_DFL);
        }
        libc::kill(0, libc::SIGTSTP);
    }
    // The stop freezes this loop. An orphaned group ignores it and times out.
    let mut resumed = false;
    for _ in 0..20 {
        resumed = CONTINUED.load(Ordering::Acquire);
        if resumed {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    // SAFETY: restores both actions saved above.
    unsafe {
        libc::sigaction(libc::SIGTSTP, &stop, std::ptr::null_mut());
        libc::sigaction(libc::SIGCONT, &previous, std::ptr::null_mut());
    }
    resumed
}

/// Report whether our output feeds another live member of the same job.
/// Such a member, for example a pager, may read the terminal itself.
fn shares_pipeline(own: libc::pid_t) -> bool {
    // SAFETY: isatty only inspects the descriptor.
    if unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1 {
        return false;
    }
    let Ok(members) = u32::try_from(own)
        .map_err(|_| io::Error::other("invalid process group"))
        .and_then(identity::group_members)
    else {
        return false;
    };
    // Shell scripts and package managers above us only wait for the result.
    let mut lineage = vec![std::process::id()];
    while lineage.len() < 64 {
        let current = lineage[lineage.len() - 1];
        match identity::inspect(current) {
            Ok(Some(process)) if process.parent > 1 => lineage.push(process.parent),
            _ => break,
        }
    }
    members.iter().any(|pid| !lineage.contains(pid))
}

fn set_terminal_foreground(fd: RawFd, pgid: libc::pid_t) -> io::Result<()> {
    let mut ignore: libc::sigaction = unsafe { std::mem::zeroed() };
    ignore.sa_sigaction = libc::SIG_IGN;
    ignore.sa_flags = 0;
    // SAFETY: initialize the signal mask for the temporary disposition.
    unsafe { libc::sigemptyset(&mut ignore.sa_mask) };
    let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: tcsetpgrp from a background group may raise SIGTTOU; ignore it.
    let saved = unsafe { libc::sigaction(libc::SIGTTOU, &ignore, &mut previous) };
    // SAFETY: fd refers to the terminal whose foreground group was observed.
    let result = unsafe { libc::tcsetpgrp(fd, pgid) };
    let error = if result == -1 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    if saved == 0 {
        // SAFETY: restore the previous SIGTTOU disposition.
        unsafe { libc::sigaction(libc::SIGTTOU, &previous, std::ptr::null_mut()) };
    }
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ForwardTarget, GATE_RELEASE, RssUnit, await_gate, exit_status_code, helper,
        platform_rss_unit, prepare, rss_to_bytes, target_matches, validate_gate_fd,
    };
    use crate::identity::Identity;
    use std::io::{self, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    #[test]
    fn readiness_precedes_release_and_rejects_bad_peers() {
        let (mut parent, mut child) = UnixStream::pair().unwrap();
        child.write_all(&[GATE_RELEASE]).unwrap();
        assert_eq!(
            super::await_ready(&mut parent).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(child);
        assert!(super::await_ready(&mut parent).is_err());
    }

    #[test]
    fn gate_requires_explicit_release_byte() {
        let (mut parent, mut child) = UnixStream::pair().unwrap();
        child.set_nonblocking(true).unwrap();
        let error = await_gate(&mut child).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        child.set_nonblocking(false).unwrap();
        parent.write_all(&[GATE_RELEASE]).unwrap();
        await_gate(&mut child).unwrap();

        let (mut parent, mut child) = UnixStream::pair().unwrap();
        parent.write_all(b"x").unwrap();
        let error = await_gate(&mut child).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let (parent, mut child) = UnixStream::pair().unwrap();
        drop(parent);
        let error = await_gate(&mut child).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn helper_and_prepare_reject_invalid_invocations_without_spawning() {
        assert_eq!(
            validate_gate_fd(-1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            validate_gate_fd(0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            helper(UnixStream::pair().unwrap().0, &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            prepare(&[]).err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn gate_descriptor_validation_does_not_take_ownership() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        validate_gate_fd(stream.as_raw_fd()).unwrap();
        assert_eq!(
            validate_gate_fd(-1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let mut fds = [-1; 2];
        // SAFETY: fds is a valid array for two pipe descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert_eq!(
            validate_gate_fd(fds[0]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // SAFETY: fcntl checks that validation left the refused descriptor open.
        assert!(unsafe { libc::fcntl(fds[0], libc::F_GETFD) } >= 0);
        // SAFETY: both descriptors belong to this test and are no longer used.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn exit_status_preserves_codes_and_signals() {
        assert_eq!(exit_status_code(ExitStatus::from_raw(0)), 0);
        assert_eq!(exit_status_code(ExitStatus::from_raw(23 << 8)), 23);
        assert_eq!(exit_status_code(ExitStatus::from_raw(9)), 137);
        assert_eq!(exit_status_code(ExitStatus::from_raw(15)), 143);
    }

    #[test]
    fn target_identity_requires_live_matching_leader() {
        let leader = Identity {
            pid: 42,
            boot: "test-boot".to_string(),
            started: 10,
            group: 42,
            parent: 1,
        };
        let target = ForwardTarget {
            leader: leader.clone(),
            main_exited: false,
            group_signalled: false,
        };
        assert!(target_matches(&target, Some(leader.clone())));

        let mut reused = leader.clone();
        reused.started = 11;
        assert!(!target_matches(&target, Some(reused)));

        let mut other_boot = leader.clone();
        other_boot.boot = "other-boot".to_string();
        assert!(!target_matches(&target, Some(other_boot)));

        let mut other_pid = leader.clone();
        other_pid.pid = 43;
        assert!(!target_matches(&target, Some(other_pid)));

        let mut other_group = leader.clone();
        other_group.group = 43;
        assert!(!target_matches(&target, Some(other_group)));

        assert!(!target_matches(&target, None));
    }

    #[test]
    fn linux_peak_rss_kib_converts_with_checked_math() {
        assert_eq!(rss_to_bytes(1, RssUnit::LinuxKib), Some(1024));
        assert_eq!(rss_to_bytes(1234, RssUnit::LinuxKib), Some(1_263_616));
        assert_eq!(
            rss_to_bytes((u64::MAX / 1024) as i64, RssUnit::LinuxKib),
            Some((u64::MAX / 1024) * 1024)
        );
        assert_eq!(rss_to_bytes(0, RssUnit::LinuxKib), None);
        assert_eq!(rss_to_bytes(-1, RssUnit::LinuxKib), None);
        assert_eq!(
            rss_to_bytes((u64::MAX / 1024 + 1) as i64, RssUnit::LinuxKib),
            None
        );
        assert_eq!(rss_to_bytes(i64::MAX, RssUnit::LinuxKib), None);
    }

    #[test]
    fn macos_peak_rss_bytes_are_preserved_and_validated() {
        assert_eq!(rss_to_bytes(1, RssUnit::MacosBytes), Some(1));
        assert_eq!(
            rss_to_bytes(1_263_616, RssUnit::MacosBytes),
            Some(1_263_616)
        );
        assert_eq!(
            rss_to_bytes(i64::MAX, RssUnit::MacosBytes),
            Some(i64::MAX as u64)
        );
        assert_eq!(rss_to_bytes(0, RssUnit::MacosBytes), None);
        assert_eq!(rss_to_bytes(-1, RssUnit::MacosBytes), None);
    }

    #[test]
    fn platform_peak_rss_unit_matches_supported_os() {
        #[cfg(target_os = "linux")]
        assert_eq!(platform_rss_unit(), Some(RssUnit::LinuxKib));
        #[cfg(target_os = "macos")]
        assert_eq!(platform_rss_unit(), Some(RssUnit::MacosBytes));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        assert_eq!(platform_rss_unit(), None);
    }
}
