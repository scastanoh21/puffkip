//! Linux systemd user transient scope attachment.
//!
//! The child is already gated by the caller. On Linux, [`attach`] asks the
//! user manager for a transient scope with memory limits and then verifies the
//! resulting cgroup v2 state by reading `memory.high`, `memory.max`,
//! `memory.swap.max`, PID membership and `memory.events` back from the cgroup
//! filesystem. Any missing controller, command failure or mismatched readback
//! fails closed. Other platforms report `Unsupported`.
//!
//! The live busctl invocation only exists in the Linux production path. Tests
//! use an isolated synthetic host fixture and never contact systemd or start
//! external processes.
//!
//! [`diagnostics`] is a read-only local capability preflight for `--scope`. It
//! reports whether the local prerequisites look available, but it never starts
//! a process or claims that limits are enforced; only a successful [`attach`]
//! with complete readback establishes the cgroup limits.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const MAX_CONTROL_FILE: u64 = 4 * 1024;
#[cfg(any(test, target_os = "linux"))]
const MAX_PROCS_FILE: u64 = 1024 * 1024;
#[cfg(target_os = "linux")]
const BUSCTL_CANDIDATES: [&str; 2] = ["/usr/bin/busctl", "/bin/busctl"];

#[cfg(any(test, target_os = "linux"))]
const MAX_PATH_BYTES: usize = 4096;
#[cfg(any(test, target_os = "linux"))]
const VERIFY_ATTEMPTS: usize = 64;
#[cfg(any(test, target_os = "linux"))]
const VERIFY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);
#[cfg(target_os = "linux")]
const MAX_COMMAND_OUTPUT: u64 = 64 * 1024;
#[cfg(target_os = "linux")]
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(target_os = "linux")]
const COMMAND_POLL: std::time::Duration = std::time::Duration::from_millis(10);

#[derive(Debug)]
pub struct Scope {
    root: PathBuf,
    relative: PathBuf,
    oom_kill_baseline: u64,
}

/// Verified state of a previously recorded scope cgroup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScopeState {
    Populated,
    Empty,
    Removed,
}

impl ScopeState {
    /// Whether the scope no longer holds work and may be reconciled.
    pub(crate) fn cleared(self) -> bool {
        !matches!(self, Self::Populated)
    }
}

enum Located {
    Present(PathBuf),
    Removed,
}

pub(crate) fn unit_for(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let path = linux_attach::check_pid_cgroup_v2(&linux_attach::RealHost, pid).ok()?;
        let name = path.file_name()?.to_str()?;
        (name.starts_with(&format!("puffkip-{pid}-")) && name.ends_with(".scope"))
            .then(|| name.to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

// Persist only a kernel-derived relative path after independent limit and membership readback.
pub(crate) fn verified_path(pid: u32, unit: &str, bytes: u64) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        if unit_for(pid).as_deref() != Some(unit) {
            return None;
        }
        linux_attach::verify_scope(&linux_attach::RealHost, pid, unit, bytes)
            .ok()
            .map(|s| s.relative)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, unit, bytes);
        None
    }
}

pub(crate) fn state(relative: &Path) -> io::Result<ScopeState> {
    Scope {
        root: "/sys/fs/cgroup".into(),
        relative: relative.into(),
        oom_kill_baseline: 0,
    }
    .state()
}

fn mounted_cgroup_root(root: &Path) -> io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(root)?;
    if !std::fs::metadata(&canonical)?.is_dir() {
        return Err(invalid("cgroup root is not a directory"));
    }
    let raw = read_control_file(&canonical.join("cgroup.controllers"), MAX_CONTROL_FILE)?;
    let text = std::str::from_utf8(&raw).map_err(|_| invalid("cgroup controllers is not utf8"))?;
    if !text.split_whitespace().any(|name| name == "memory") {
        return Err(unsupported("cgroup v2 memory controller unavailable"));
    }
    Ok(canonical)
}

impl Scope {
    /// Whether the scope's `memory.events` `oom_kill` counter increased since
    /// attachment. A missing or malformed file or a reset counter is unknown
    /// and returned as an error.
    pub fn oom_killed(&self) -> io::Result<bool> {
        let dir = self.cgroup_dir()?;
        let raw = read_control_file(&dir.join("memory.events"), MAX_CONTROL_FILE)?;
        let text = std::str::from_utf8(&raw).map_err(|_| invalid("control file is not utf8"))?;
        let current = parse_oom_kill(text)?;
        match current.cmp(&self.oom_kill_baseline) {
            std::cmp::Ordering::Greater => Ok(true),
            std::cmp::Ordering::Equal => Ok(false),
            std::cmp::Ordering::Less => Err(invalid("oom_kill counter reset")),
        }
    }

    fn state(&self) -> io::Result<ScopeState> {
        let dir = match self.locate()? {
            Located::Present(dir) => dir,
            Located::Removed => return Ok(ScopeState::Removed),
        };
        let raw = read_control_file(&dir.join("cgroup.events"), MAX_CONTROL_FILE)?;
        let text = std::str::from_utf8(&raw).map_err(|_| invalid("control file is not utf8"))?;
        match parse_control_field(text, "populated")? {
            0 => Ok(ScopeState::Empty),
            1 => Ok(ScopeState::Populated),
            _ => Err(invalid("invalid populated value")),
        }
    }

    /// Whether `cgroup.events` reports the scope as populated. A scope whose
    /// verified directory was removed under a mounted cgroup hierarchy is no
    /// longer populated; missing files or permissions remain errors.
    pub fn populated(&self) -> io::Result<bool> {
        Ok(matches!(self.state()?, ScopeState::Populated))
    }

    fn locate(&self) -> io::Result<Located> {
        validate_relative_path(&self.relative)?;
        let root = std::fs::canonicalize(&self.root)?;
        let candidate = root.join(&self.relative);
        match std::fs::canonicalize(&candidate) {
            Ok(canonical) => {
                if canonical == root || !canonical.starts_with(&root) {
                    return Err(invalid("cgroup path escapes root"));
                }
                if !std::fs::metadata(&canonical)?.is_dir() {
                    return Err(invalid("cgroup path is not a directory"));
                }
                Ok(Located::Present(canonical))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&candidate) {
                    Err(meta_error) if meta_error.kind() == io::ErrorKind::NotFound => {}
                    Err(meta_error) => return Err(meta_error),
                    Ok(_) => return Err(invalid("cgroup scope path is not a directory")),
                }
                let mounted = mounted_cgroup_root(&self.root)?;
                if mounted != root {
                    return Err(invalid("cgroup root changed"));
                }
                Ok(Located::Removed)
            }
            Err(error) => Err(error),
        }
    }

    fn cgroup_dir(&self) -> io::Result<PathBuf> {
        validate_relative_path(&self.relative)?;
        let root = std::fs::canonicalize(&self.root)?;
        let candidate = root.join(&self.relative);
        let canonical = std::fs::canonicalize(&candidate)?;
        if canonical == root || !canonical.starts_with(&root) {
            return Err(invalid("cgroup path escapes root"));
        }
        Ok(canonical)
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

fn read_capped<R: Read>(mut reader: R, limit: u64) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut overflow = false;
    let mut buffer = [0u8; 4096];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let room = limit.saturating_sub(out.len() as u64);
        let take = usize::try_from((count as u64).min(room)).unwrap_or(0);
        out.extend_from_slice(&buffer[..take]);
        if take < count {
            overflow = true;
        }
    }
    if overflow {
        Err(invalid("control file exceeds bound"))
    } else {
        Ok(out)
    }
}

fn read_control_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("control path is not a regular file"));
    }
    read_capped(file, limit)
}

fn parse_decimal_u64(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok()
}

#[cfg(any(test, target_os = "linux"))]
fn parse_memory_limit(text: &str) -> io::Result<Option<u64>> {
    let trimmed = text.trim();
    if trimmed == "max" {
        return Ok(None);
    }
    parse_decimal_u64(trimmed)
        .map(Some)
        .ok_or_else(|| invalid("invalid memory limit value"))
}

fn parse_control_field(text: &str, key: &str) -> io::Result<u64> {
    let mut found = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else {
            continue;
        };
        let Some(raw) = fields.next() else {
            return Err(invalid("malformed control file"));
        };
        if fields.next().is_some() {
            return Err(invalid("malformed control file"));
        }
        if name == key {
            if found.is_some() {
                return Err(invalid("duplicate control field"));
            }
            let value =
                parse_decimal_u64(raw).ok_or_else(|| invalid("invalid control field value"))?;
            found = Some(value);
        }
    }
    found.ok_or_else(|| invalid("missing control field"))
}

fn parse_oom_kill(text: &str) -> io::Result<u64> {
    parse_control_field(text, "oom_kill")
}

fn validate_relative_path(path: &Path) -> io::Result<()> {
    let mut any = false;
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => any = true,
            _ => return Err(invalid("invalid cgroup path")),
        }
    }
    if any {
        Ok(())
    } else {
        Err(invalid("empty cgroup path"))
    }
}

#[cfg(any(test, target_os = "linux"))]
mod capability {
    use super::MAX_CONTROL_FILE;
    use std::io;
    use std::path::{Path, PathBuf};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Capability {
        Candidate,
        Unavailable,
        Unknown,
    }

    impl Capability {
        fn as_str(self) -> &'static str {
            match self {
                Self::Candidate => "candidate",
                Self::Unavailable => "unavailable",
                Self::Unknown => "unknown",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct FileFacts {
        pub(super) is_file: bool,
        pub(super) is_executable: bool,
        pub(super) is_socket: bool,
    }

    pub(super) trait Host {
        fn controllers_path(&self) -> PathBuf;
        fn busctl_paths(&self) -> Vec<PathBuf>;
        fn user_bus_paths(&self) -> Vec<PathBuf>;
        fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>>;
        fn metadata(&self, path: &Path) -> io::Result<FileFacts>;
    }

    fn report(capability: Capability, reason: &'static str) -> Vec<String> {
        vec![
            format!("scope_capability={}", capability.as_str()),
            format!("scope_reason={reason}"),
        ]
    }

    pub(super) fn diagnostics_with(host: &dyn Host) -> Vec<String> {
        let controllers = host.controllers_path();
        let raw = match host.read(&controllers, MAX_CONTROL_FILE) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return report(
                    Capability::Unavailable,
                    "cgroup_v2_memory_controller_unavailable",
                );
            }
            Err(_) => return report(Capability::Unknown, "cgroup_v2_controllers_unreadable"),
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            return report(Capability::Unknown, "cgroup_v2_controllers_unreadable");
        };
        if !text.split_whitespace().any(|name| name == "memory") {
            return report(
                Capability::Unavailable,
                "cgroup_v2_memory_controller_unavailable",
            );
        }

        let mut busctl_found = false;
        let mut busctl_not_executable = false;
        let mut busctl_unknown = false;
        for path in host.busctl_paths() {
            match host.metadata(&path) {
                Ok(facts) if facts.is_file && facts.is_executable => {
                    busctl_found = true;
                    break;
                }
                Ok(_) => busctl_not_executable = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => busctl_unknown = true,
            }
        }
        if !busctl_found {
            if busctl_unknown {
                return report(Capability::Unknown, "busctl_availability_unknown");
            }
            if busctl_not_executable {
                return report(Capability::Unavailable, "busctl_not_executable");
            }
            return report(Capability::Unavailable, "busctl_unavailable");
        }

        let mut user_bus_found = false;
        let mut user_bus_unknown = false;
        for path in host.user_bus_paths() {
            match host.metadata(&path) {
                Ok(facts) if facts.is_socket => {
                    user_bus_found = true;
                    break;
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => user_bus_unknown = true,
            }
        }
        if !user_bus_found {
            if user_bus_unknown {
                return report(Capability::Unknown, "systemd_user_bus_status_unknown");
            }
            return report(Capability::Unavailable, "systemd_user_bus_unavailable");
        }

        report(
            Capability::Candidate,
            "prerequisites_present_attach_readback_required",
        )
    }

    #[cfg(target_os = "linux")]
    pub(super) struct RealHost;

    #[cfg(target_os = "linux")]
    impl Host for RealHost {
        fn controllers_path(&self) -> PathBuf {
            PathBuf::from("/sys/fs/cgroup/cgroup.controllers")
        }

        fn busctl_paths(&self) -> Vec<PathBuf> {
            super::BUSCTL_CANDIDATES.iter().map(PathBuf::from).collect()
        }

        fn user_bus_paths(&self) -> Vec<PathBuf> {
            system_user_bus_paths()
        }

        fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
            super::read_control_file(path, limit)
        }

        fn metadata(&self, path: &Path) -> io::Result<FileFacts> {
            use std::os::unix::fs::{FileTypeExt, PermissionsExt};
            let meta = std::fs::metadata(path)?;
            let file_type = meta.file_type();
            Ok(FileFacts {
                is_file: file_type.is_file(),
                is_executable: file_type.is_file() && meta.permissions().mode() & 0o111 != 0,
                is_socket: file_type.is_socket(),
            })
        }
    }

    #[cfg(target_os = "linux")]
    fn system_user_bus_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() {
                push_unique(&mut paths, dir.join("bus"));
            }
        }
        if let Some(address) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
            && let Some(path) = dbus_session_bus_path(&address.to_string_lossy())
            && path.is_absolute()
        {
            push_unique(&mut paths, path);
        }
        let uid = unsafe { libc::getuid() };
        push_unique(&mut paths, PathBuf::from(format!("/run/user/{uid}/bus")));
        paths
    }

    #[cfg(target_os = "linux")]
    fn dbus_session_bus_path(address: &str) -> Option<PathBuf> {
        for entry in address.split(';') {
            let Some(rest) = entry.trim().strip_prefix("unix:") else {
                continue;
            };
            for pair in rest.split(',') {
                if let Some(raw) = pair.strip_prefix("path=")
                    && !raw.is_empty()
                {
                    return Some(PathBuf::from(raw));
                }
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
mod linux_attach {
    use super::{
        MAX_CONTROL_FILE, MAX_PATH_BYTES, MAX_PROCS_FILE, Scope, VERIFY_ATTEMPTS, VERIFY_DELAY,
        invalid, parse_control_field, parse_decimal_u64, parse_memory_limit, unsupported,
        validate_relative_path,
    };
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    const PROPERTY_COUNT: &str = "4";

    pub(super) struct CommandResult {
        pub(super) status: Option<i32>,
    }

    pub(super) trait Host {
        fn cgroup_root(&self) -> PathBuf;
        fn proc_root(&self) -> PathBuf;
        fn busctl(&self) -> io::Result<PathBuf>;
        fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>>;
        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
        fn run(&self, program: &Path, args: &[OsString]) -> io::Result<CommandResult>;
        fn sleep(&self, duration: Duration);
    }

    pub(super) fn attach_with(host: &dyn Host, pid: u32, bytes: u64) -> io::Result<Scope> {
        if pid == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pid must be positive",
            ));
        }
        if bytes == 0 || bytes == u64::MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "memory bound must be between 1 and u64::MAX - 1",
            ));
        }

        check_memory_controller(host)?;
        check_pid_cgroup_v2(host, pid)?;

        let unit = new_unit_name(pid);
        let program = host.busctl()?;
        let args = start_scope_args(&unit, pid, bytes);
        let result = host.run(&program, &args)?;
        if result.status != Some(0) {
            return Err(io::Error::other("busctl StartTransientUnit failed"));
        }

        let mut last_error = None;
        for attempt in 0..VERIFY_ATTEMPTS {
            match verify_scope(host, pid, &unit, bytes) {
                Ok(scope) => return Ok(scope),
                Err(error) => {
                    last_error = Some(error);
                    if attempt + 1 < VERIFY_ATTEMPTS {
                        host.sleep(VERIFY_DELAY);
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| io::Error::other("scope verification failed")))
    }

    fn check_memory_controller(host: &dyn Host) -> io::Result<()> {
        let path = host.cgroup_root().join("cgroup.controllers");
        let raw = host
            .read(&path, MAX_CONTROL_FILE)
            .map_err(|_| unsupported("cgroup v2 memory controller unavailable"))?;
        let text = std::str::from_utf8(&raw)
            .map_err(|_| unsupported("cgroup v2 memory controller unavailable"))?;
        if !text.split_whitespace().any(|name| name == "memory") {
            return Err(unsupported("cgroup v2 memory controller unavailable"));
        }
        Ok(())
    }

    pub(super) fn check_pid_cgroup_v2(host: &dyn Host, pid: u32) -> io::Result<PathBuf> {
        let path = host.proc_root().join(pid.to_string()).join("cgroup");
        let raw = host.read(&path, MAX_CONTROL_FILE)?;
        let text = std::str::from_utf8(&raw).map_err(|_| invalid("proc cgroup is not utf8"))?;
        parse_proc_cgroup_v2(text)
    }

    fn parse_proc_cgroup_v2(text: &str) -> io::Result<PathBuf> {
        let mut found = None;
        for line in text.lines() {
            let mut parts = line.splitn(3, ':');
            let hierarchy = parts.next();
            let controllers = parts.next();
            let path = parts.next();
            if hierarchy == Some("0") && controllers == Some("") {
                if found.is_some() {
                    return Err(invalid("duplicate cgroup v2 entry"));
                }
                let Some(raw) = path else {
                    return Err(invalid("malformed proc cgroup"));
                };
                found = Some(parse_cgroup_path(raw)?);
            }
        }
        found.ok_or_else(|| unsupported("cgroup v2 unified hierarchy missing"))
    }

    fn parse_cgroup_path(raw: &str) -> io::Result<PathBuf> {
        if raw.len() > MAX_PATH_BYTES || !raw.starts_with('/') {
            return Err(invalid("invalid cgroup path"));
        }
        if raw.bytes().any(|byte| byte == 0 || byte.is_ascii_control()) {
            return Err(invalid("invalid cgroup path"));
        }
        if raw == "/" {
            return Ok(PathBuf::new());
        }
        if raw.ends_with('/') {
            return Err(invalid("invalid cgroup path"));
        }
        let mut relative = PathBuf::new();
        for segment in raw.split('/').skip(1) {
            if segment.is_empty() || segment == "." || segment == ".." || segment.len() > 255 {
                return Err(invalid("invalid cgroup path"));
            }
            relative.push(segment);
        }
        Ok(relative)
    }

    fn new_unit_name(pid: u32) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        format!("puffkip-{pid}-{nanos:x}-{sequence:x}.scope")
    }

    fn start_scope_args(unit: &str, pid: u32, bytes: u64) -> Vec<OsString> {
        let pid = pid.to_string();
        let bytes = bytes.to_string();
        [
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            unit,
            "fail",
            PROPERTY_COUNT,
            "PIDs",
            "au",
            "1",
            &pid,
            "MemoryHigh",
            "t",
            &bytes,
            "MemoryMax",
            "t",
            &bytes,
            "MemorySwapMax",
            "t",
            &bytes,
            "0",
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    pub(super) fn verify_scope(
        host: &dyn Host,
        pid: u32,
        unit: &str,
        bytes: u64,
    ) -> io::Result<Scope> {
        let relative = check_pid_cgroup_v2(host, pid)?;
        validate_relative_path(&relative)?;
        if relative.file_name().and_then(|name| name.to_str()) != Some(unit) {
            return Err(invalid("scope cgroup path mismatch"));
        }

        let root = host.canonicalize(&host.cgroup_root())?;
        let candidate = root.join(&relative);
        let canonical = host.canonicalize(&candidate)?;
        if canonical == root || !canonical.starts_with(&root) {
            return Err(invalid("cgroup path escapes root"));
        }

        for name in ["memory.high", "memory.max", "memory.swap.max"] {
            let raw = host.read(&canonical.join(name), MAX_CONTROL_FILE)?;
            let text =
                std::str::from_utf8(&raw).map_err(|_| invalid("control file is not utf8"))?;
            if parse_memory_limit(text)? != Some(bytes) {
                return Err(invalid("scope memory limit readback mismatch"));
            }
        }

        let raw = host.read(&canonical.join("cgroup.procs"), MAX_PROCS_FILE)?;
        let text = std::str::from_utf8(&raw).map_err(|_| invalid("cgroup procs is not utf8"))?;
        if !parse_procs_contains(text, pid)? {
            return Err(invalid("pid not found in scope membership"));
        }

        let raw = host.read(&canonical.join("memory.events"), MAX_CONTROL_FILE)?;
        let text = std::str::from_utf8(&raw).map_err(|_| invalid("memory events is not utf8"))?;
        let oom_kill_baseline = parse_control_field(text, "oom_kill")?;

        Ok(Scope {
            root,
            relative,
            oom_kill_baseline,
        })
    }

    fn parse_procs_contains(text: &str, pid: u32) -> io::Result<bool> {
        let mut found = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let value =
                parse_decimal_u64(trimmed).ok_or_else(|| invalid("invalid cgroup procs"))?;
            let value = u32::try_from(value).map_err(|_| invalid("invalid cgroup procs"))?;
            if value == pid {
                found = true;
            }
        }
        Ok(found)
    }

    #[cfg(target_os = "linux")]
    pub(super) struct RealHost;

    #[cfg(target_os = "linux")]
    impl Host for RealHost {
        fn cgroup_root(&self) -> PathBuf {
            PathBuf::from("/sys/fs/cgroup")
        }

        fn proc_root(&self) -> PathBuf {
            PathBuf::from("/proc")
        }

        fn busctl(&self) -> io::Result<PathBuf> {
            locate_busctl()
        }

        fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
            super::read_control_file(path, limit)
        }

        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            std::fs::canonicalize(path)
        }

        fn run(&self, program: &Path, args: &[OsString]) -> io::Result<CommandResult> {
            run_command_bounded(program, args)
        }

        fn sleep(&self, duration: Duration) {
            std::thread::sleep(duration);
        }
    }

    #[cfg(target_os = "linux")]
    fn locate_busctl() -> io::Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        for candidate in super::BUSCTL_CANDIDATES {
            let path = Path::new(candidate);
            if path
                .metadata()
                .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
            {
                return Ok(path.to_path_buf());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "busctl unavailable",
        ))
    }

    #[cfg(target_os = "linux")]
    fn run_command_bounded(program: &Path, args: &[OsString]) -> io::Result<CommandResult> {
        use super::MAX_COMMAND_OUTPUT;
        use super::read_capped;
        use std::process::{Command, Stdio};
        use std::time::Instant;

        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing stderr pipe"))?;
        let stdout_reader = std::thread::spawn(move || read_capped(stdout, MAX_COMMAND_OUTPUT));
        let stderr_reader = std::thread::spawn(move || read_capped(stderr, MAX_COMMAND_OUTPUT));

        let deadline = Instant::now() + super::COMMAND_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(io::Error::new(io::ErrorKind::TimedOut, "busctl timed out"));
            }
            std::thread::sleep(super::COMMAND_POLL);
        };

        let stdout = stdout_reader
            .join()
            .map_err(|_| io::Error::other("busctl stdout reader failed"))??;
        let stderr = stderr_reader
            .join()
            .map_err(|_| io::Error::other("busctl stderr reader failed"))??;
        let _ = (stdout, stderr);
        Ok(CommandResult {
            status: status.code(),
        })
    }
}

#[cfg(target_os = "linux")]
pub fn attach(pid: u32, bytes: u64) -> io::Result<Scope> {
    let host = linux_attach::RealHost;
    linux_attach::attach_with(&host, pid, bytes)
}

#[cfg(not(target_os = "linux"))]
pub fn attach(_pid: u32, _bytes: u64) -> io::Result<Scope> {
    Err(unsupported("systemd user scopes require Linux"))
}

/// Read-only local capability preflight for `--scope`.
///
/// The preflight checks the same prerequisites as [`attach`]: cgroup v2 memory
/// controller availability, an executable `busctl`, and user bus availability
/// hints. It never spawns a command, never contacts systemd or the user bus,
/// and never claims that limits are active. A `candidate` result only means the
/// prerequisites were observed; the actual limits must still be confirmed by
/// attach readback of `memory.high`, `memory.max`, `memory.swap.max`, cgroup
/// membership and `memory.events`. All reasons are fixed redacted codes.
#[cfg(target_os = "linux")]
pub fn diagnostics() -> Vec<String> {
    let host = capability::RealHost;
    capability::diagnostics_with(&host)
}

/// On macOS memory limits are advisory; no Linux systemd scope exists.
#[cfg(target_os = "macos")]
pub fn diagnostics() -> Vec<String> {
    vec![
        "scope_capability=unavailable".to_owned(),
        "scope_reason=macos_limits_advisory_no_linux_systemd_scope".to_owned(),
    ]
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn diagnostics() -> Vec<String> {
    vec![
        "scope_capability=unavailable".to_owned(),
        "scope_reason=systemd_user_scopes_require_linux".to_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::capability::{FileFacts, Host as CapabilityHost, diagnostics_with};
    use super::linux_attach::{CommandResult, Host, attach_with};
    use super::*;
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::rc::Rc;
    use std::time::Duration;
    use tempfile::TempDir;

    struct RecordedCommand {
        program: String,
        args: Vec<String>,
    }

    struct FixtureState {
        temp: TempDir,
        commands: Vec<RecordedCommand>,
        fail_start: bool,
        include_pid: bool,
        write_memory_events: bool,
        readback: Option<(String, String, String)>,
        oom_kill_baseline: u64,
        populated: bool,
        post_cgroup_line: Option<String>,
        last_scope: Option<PathBuf>,
    }

    impl FixtureState {
        fn root(&self) -> PathBuf {
            self.temp.path().join("cgroup")
        }

        fn proc_root(&self) -> PathBuf {
            self.temp.path().join("proc")
        }
    }

    struct FixtureHost {
        state: Rc<RefCell<FixtureState>>,
    }

    impl Host for FixtureHost {
        fn cgroup_root(&self) -> PathBuf {
            self.state.borrow().root()
        }

        fn proc_root(&self) -> PathBuf {
            self.state.borrow().proc_root()
        }

        fn busctl(&self) -> io::Result<PathBuf> {
            Ok(PathBuf::from("/usr/bin/busctl"))
        }

        fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
            read_control_file(path, limit)
        }

        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            std::fs::canonicalize(path)
        }

        fn run(&self, program: &Path, args: &[OsString]) -> io::Result<CommandResult> {
            run_fixture(&self.state, program, args)
        }

        fn sleep(&self, _duration: Duration) {}
    }

    struct Fixture {
        state: Rc<RefCell<FixtureState>>,
        host: FixtureHost,
        pid: u32,
        bytes: u64,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let state = Rc::new(RefCell::new(FixtureState {
                temp,
                commands: Vec::new(),
                fail_start: false,
                include_pid: true,
                write_memory_events: true,
                readback: None,
                oom_kill_baseline: 0,
                populated: true,
                post_cgroup_line: None,
                last_scope: None,
            }));
            let root = state.borrow().root();
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
            let pid = 4242u32;
            let proc_dir = state.borrow().proc_root().join(pid.to_string());
            std::fs::create_dir_all(&proc_dir).unwrap();
            std::fs::write(
                proc_dir.join("cgroup"),
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice\n",
            )
            .unwrap();
            let host = FixtureHost {
                state: state.clone(),
            };
            Self {
                state,
                host,
                pid,
                bytes: 64 * 1024 * 1024,
            }
        }

        fn attach(&self) -> io::Result<Scope> {
            attach_with(&self.host, self.pid, self.bytes)
        }
    }

    fn run_fixture(
        state: &Rc<RefCell<FixtureState>>,
        program: &Path,
        args: &[OsString],
    ) -> io::Result<CommandResult> {
        let mut fixture = state.borrow_mut();
        let args = args
            .iter()
            .map(|arg| {
                arg.clone()
                    .into_string()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "fixture arg"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        fixture.commands.push(RecordedCommand {
            program: program.to_string_lossy().into_owned(),
            args: args.clone(),
        });
        if fixture.fail_start {
            return Ok(CommandResult { status: Some(1) });
        }

        let method = args
            .iter()
            .position(|arg| arg == "StartTransientUnit")
            .ok_or_else(|| invalid("fixture method"))?;
        let unit = args
            .get(method + 2)
            .ok_or_else(|| invalid("fixture unit"))?
            .clone();
        if args.get(method + 3).map(String::as_str) != Some("fail") {
            return Err(invalid("fixture mode"));
        }
        let count = args
            .get(method + 4)
            .and_then(|raw| parse_decimal_u64(raw))
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| invalid("fixture property count"))?;
        let mut index = method + 5;
        let mut pid = None;
        let mut high = None;
        let mut max = None;
        let mut swap = None;
        for _ in 0..count {
            let name = args
                .get(index)
                .ok_or_else(|| invalid("fixture property name"))?;
            let signature = args
                .get(index + 1)
                .ok_or_else(|| invalid("fixture property signature"))?;
            index += 2;
            match signature.as_str() {
                "au" => {
                    let length = args
                        .get(index)
                        .and_then(|raw| parse_decimal_u64(raw))
                        .ok_or_else(|| invalid("fixture array length"))?;
                    index += 1;
                    if length != 1 || name != "PIDs" {
                        return Err(invalid("fixture PIDs shape"));
                    }
                    let value = args
                        .get(index)
                        .and_then(|raw| parse_decimal_u64(raw))
                        .and_then(|value| u32::try_from(value).ok())
                        .ok_or_else(|| invalid("fixture pid"))?;
                    index += 1;
                    pid = Some(value);
                }
                "t" => {
                    let value = args
                        .get(index)
                        .and_then(|raw| parse_decimal_u64(raw))
                        .ok_or_else(|| invalid("fixture t value"))?;
                    index += 1;
                    match name.as_str() {
                        "MemoryHigh" => high = Some(value),
                        "MemoryMax" => max = Some(value),
                        "MemorySwapMax" => swap = Some(value),
                        _ => return Err(invalid("fixture property name")),
                    }
                }
                _ => return Err(invalid("fixture property signature")),
            }
        }
        if args.get(index).map(String::as_str) != Some("0") || index + 1 != args.len() {
            return Err(invalid("fixture auxiliary array"));
        }
        let pid = pid.ok_or_else(|| invalid("fixture missing pid"))?;
        let high = high.ok_or_else(|| invalid("fixture missing MemoryHigh"))?;
        let max = max.ok_or_else(|| invalid("fixture missing MemoryMax"))?;
        let swap = swap.ok_or_else(|| invalid("fixture missing MemorySwapMax"))?;

        let root = fixture.root();
        let proc_root = fixture.proc_root();
        let base = "user.slice/user-1000.slice/user@1000.service/app.slice";
        let relative = format!("{base}/{unit}");
        let dir = root.join(&relative);
        std::fs::create_dir_all(&dir)?;

        let (high_text, max_text, swap_text) = fixture
            .readback
            .clone()
            .unwrap_or_else(|| (high.to_string(), max.to_string(), swap.to_string()));
        std::fs::write(dir.join("memory.high"), format!("{high_text}\n"))?;
        std::fs::write(dir.join("memory.max"), format!("{max_text}\n"))?;
        std::fs::write(dir.join("memory.swap.max"), format!("{swap_text}\n"))?;
        if fixture.include_pid {
            std::fs::write(dir.join("cgroup.procs"), format!("{pid}\n"))?;
        } else {
            std::fs::write(dir.join("cgroup.procs"), "")?;
        }
        if fixture.write_memory_events {
            std::fs::write(
                dir.join("memory.events"),
                format!(
                    "low 0\nhigh 0\nmax 0\noom 0\noom_kill {}\noom_group_kill 0\n",
                    fixture.oom_kill_baseline
                ),
            )?;
        }
        std::fs::write(
            dir.join("cgroup.events"),
            format!(
                "populated {}\nfrozen 0\n",
                if fixture.populated { 1 } else { 0 }
            ),
        )?;

        let proc_file = proc_root.join(pid.to_string()).join("cgroup");
        if let Some(parent) = proc_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let line = fixture
            .post_cgroup_line
            .clone()
            .unwrap_or_else(|| format!("0::/{relative}\n"));
        std::fs::write(proc_file, line)?;
        fixture.last_scope = Some(dir);
        Ok(CommandResult { status: Some(0) })
    }

    enum FixtureEntry {
        ExecutableFile,
        RegularFile,
        Socket,
        Unreadable,
    }

    struct CapabilityFixture {
        controllers: Result<Vec<u8>, io::ErrorKind>,
        files: Vec<(PathBuf, FixtureEntry)>,
        busctl_paths: Vec<PathBuf>,
        user_bus_paths: Vec<PathBuf>,
    }

    impl CapabilityFixture {
        fn new() -> Self {
            let busctl = PathBuf::from("/usr/bin/busctl");
            let user_bus = PathBuf::from("/run/user/1000/bus");
            Self {
                controllers: Ok(b"cpu memory pids\n".to_vec()),
                files: vec![
                    (busctl.clone(), FixtureEntry::ExecutableFile),
                    (user_bus.clone(), FixtureEntry::Socket),
                ],
                busctl_paths: vec![busctl],
                user_bus_paths: vec![user_bus],
            }
        }

        fn set_file(&mut self, path: &str, entry: FixtureEntry) {
            let path = PathBuf::from(path);
            if let Some((_, existing)) = self.files.iter_mut().find(|(p, _)| p == &path) {
                *existing = entry;
            } else {
                self.files.push((path, entry));
            }
        }

        fn remove_file(&mut self, path: &str) {
            let path = PathBuf::from(path);
            self.files.retain(|(p, _)| p != &path);
        }

        fn diagnose(&self) -> Vec<String> {
            diagnostics_with(self)
        }
    }

    impl CapabilityHost for CapabilityFixture {
        fn controllers_path(&self) -> PathBuf {
            PathBuf::from("/sys/fs/cgroup/cgroup.controllers")
        }

        fn busctl_paths(&self) -> Vec<PathBuf> {
            self.busctl_paths.clone()
        }

        fn user_bus_paths(&self) -> Vec<PathBuf> {
            self.user_bus_paths.clone()
        }

        fn read(&self, path: &Path, _limit: u64) -> io::Result<Vec<u8>> {
            let controllers = self.controllers_path();
            if path == controllers.as_path() {
                match &self.controllers {
                    Ok(content) => Ok(content.clone()),
                    Err(kind) => Err(io::Error::new(*kind, "synthetic fixture")),
                }
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "synthetic fixture"))
            }
        }

        fn metadata(&self, path: &Path) -> io::Result<FileFacts> {
            let Some((_, entry)) = self
                .files
                .iter()
                .find(|(candidate, _)| candidate.as_path() == path)
            else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "synthetic fixture"));
            };
            match entry {
                FixtureEntry::ExecutableFile => Ok(FileFacts {
                    is_file: true,
                    is_executable: true,
                    is_socket: false,
                }),
                FixtureEntry::RegularFile => Ok(FileFacts {
                    is_file: true,
                    is_executable: false,
                    is_socket: false,
                }),
                FixtureEntry::Socket => Ok(FileFacts {
                    is_file: false,
                    is_executable: false,
                    is_socket: true,
                }),
                FixtureEntry::Unreadable => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "synthetic fixture",
                )),
            }
        }
    }

    fn assert_capability(lines: &[String], capability: &str, reason: &str) {
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], format!("scope_capability={capability}"));
        assert_eq!(lines[1], format!("scope_reason={reason}"));
        for line in lines {
            assert!(line.contains('='));
            assert!(!line.contains('/'));
            assert!(!line.contains('\\'));
            assert!(line.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || byte == b'_'
                || byte == b'='));
        }
    }

    #[test]
    fn diagnostics_candidate_requires_attach_readback() {
        let fixture = CapabilityFixture::new();
        let lines = fixture.diagnose();
        assert_capability(
            &lines,
            "candidate",
            "prerequisites_present_attach_readback_required",
        );
        assert!(lines.iter().all(|line| !line.contains("enforced")
            && !line.contains("applied")
            && !line.contains("success")));
    }

    #[test]
    fn diagnostics_unavailable_without_cgroup_v2_memory_controller() {
        let mut fixture = CapabilityFixture::new();
        fixture.controllers = Ok(b"cpu pids\n".to_vec());
        assert_capability(
            &fixture.diagnose(),
            "unavailable",
            "cgroup_v2_memory_controller_unavailable",
        );

        let mut fixture = CapabilityFixture::new();
        fixture.controllers = Err(io::ErrorKind::NotFound);
        assert_capability(
            &fixture.diagnose(),
            "unavailable",
            "cgroup_v2_memory_controller_unavailable",
        );
    }

    #[test]
    fn diagnostics_unknown_when_cgroup_v2_controllers_unreadable() {
        let mut fixture = CapabilityFixture::new();
        fixture.controllers = Err(io::ErrorKind::PermissionDenied);
        assert_capability(
            &fixture.diagnose(),
            "unknown",
            "cgroup_v2_controllers_unreadable",
        );

        let mut fixture = CapabilityFixture::new();
        fixture.controllers = Ok(vec![0xff, 0xfe]);
        assert_capability(
            &fixture.diagnose(),
            "unknown",
            "cgroup_v2_controllers_unreadable",
        );
    }

    #[test]
    fn diagnostics_requires_executable_busctl() {
        let mut fixture = CapabilityFixture::new();
        fixture.remove_file("/usr/bin/busctl");
        assert_capability(&fixture.diagnose(), "unavailable", "busctl_unavailable");

        let mut fixture = CapabilityFixture::new();
        fixture.set_file("/usr/bin/busctl", FixtureEntry::RegularFile);
        assert_capability(&fixture.diagnose(), "unavailable", "busctl_not_executable");

        let mut fixture = CapabilityFixture::new();
        fixture.set_file("/usr/bin/busctl", FixtureEntry::Unreadable);
        assert_capability(
            &fixture.diagnose(),
            "unknown",
            "busctl_availability_unknown",
        );

        let mut fixture = CapabilityFixture::new();
        fixture.remove_file("/usr/bin/busctl");
        fixture.busctl_paths = vec![
            PathBuf::from("/usr/bin/busctl"),
            PathBuf::from("/bin/busctl"),
        ];
        fixture.set_file("/bin/busctl", FixtureEntry::ExecutableFile);
        assert_capability(
            &fixture.diagnose(),
            "candidate",
            "prerequisites_present_attach_readback_required",
        );
    }

    #[test]
    fn diagnostics_checks_user_bus_hints() {
        let mut fixture = CapabilityFixture::new();
        fixture.remove_file("/run/user/1000/bus");
        assert_capability(
            &fixture.diagnose(),
            "unavailable",
            "systemd_user_bus_unavailable",
        );

        let mut fixture = CapabilityFixture::new();
        fixture.set_file("/run/user/1000/bus", FixtureEntry::RegularFile);
        assert_capability(
            &fixture.diagnose(),
            "unavailable",
            "systemd_user_bus_unavailable",
        );

        let mut fixture = CapabilityFixture::new();
        fixture.set_file("/run/user/1000/bus", FixtureEntry::Unreadable);
        assert_capability(
            &fixture.diagnose(),
            "unknown",
            "systemd_user_bus_status_unknown",
        );

        let mut fixture = CapabilityFixture::new();
        fixture.user_bus_paths = vec![
            PathBuf::from("/run/user/1000/bus"),
            PathBuf::from("/run/user/1000/alternate-bus"),
        ];
        fixture.set_file("/run/user/1000/alternate-bus", FixtureEntry::Socket);
        assert_capability(
            &fixture.diagnose(),
            "candidate",
            "prerequisites_present_attach_readback_required",
        );
    }

    #[test]
    fn diagnostics_reports_first_missing_prerequisite_in_attach_order() {
        let mut fixture = CapabilityFixture::new();
        fixture.controllers = Ok(b"cpu\n".to_vec());
        fixture.remove_file("/usr/bin/busctl");
        fixture.remove_file("/run/user/1000/bus");
        assert_capability(
            &fixture.diagnose(),
            "unavailable",
            "cgroup_v2_memory_controller_unavailable",
        );

        let mut fixture = CapabilityFixture::new();
        fixture.remove_file("/usr/bin/busctl");
        fixture.remove_file("/run/user/1000/bus");
        assert_capability(&fixture.diagnose(), "unavailable", "busctl_unavailable");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn diagnostics_are_advisory_off_linux() {
        let lines = diagnostics();
        assert_capability(
            &lines,
            "unavailable",
            "macos_limits_advisory_no_linux_systemd_scope",
        );
    }

    #[test]
    fn attach_uses_expected_busctl_arguments_and_verifies_readback() {
        let fixture = Fixture::new();
        let scope = fixture.attach().unwrap();
        assert!(format!("{scope:?}").starts_with("Scope"));

        let state = fixture.state.borrow();
        assert_eq!(state.commands.len(), 1);
        let command = &state.commands[0];
        assert_eq!(command.program, "/usr/bin/busctl");
        let unit = command.args[7].clone();
        assert!(unit.starts_with("puffkip-4242-"));
        assert!(unit.ends_with(".scope"));
        assert!(unit.len() <= 255);
        assert!(unit.bytes().all(|byte| byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || byte == b'-'
            || byte == b'.'));
        let expected: Vec<String> = [
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &unit,
            "fail",
            "4",
            "PIDs",
            "au",
            "1",
            "4242",
            "MemoryHigh",
            "t",
            "67108864",
            "MemoryMax",
            "t",
            "67108864",
            "MemorySwapMax",
            "t",
            "67108864",
            "0",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(command.args, expected);
        drop(state);

        assert!(!scope.oom_killed().unwrap());
        assert!(scope.populated().unwrap());
    }

    #[test]
    fn unit_names_are_unique_across_attachments() {
        let fixture = Fixture::new();
        let first = fixture.attach().unwrap();
        let second = fixture.attach().unwrap();
        let state = fixture.state.borrow();
        assert_eq!(state.commands.len(), 2);
        assert_ne!(state.commands[0].args[7], state.commands[1].args[7]);
        drop(state);
        let _ = (first, second);
    }

    #[test]
    fn oom_killed_tracks_delta_from_attachment_baseline() {
        let fixture = Fixture::new();
        fixture.state.borrow_mut().oom_kill_baseline = 5;
        let scope = fixture.attach().unwrap();
        let dir = fixture.state.borrow().last_scope.clone().unwrap();
        assert!(!scope.oom_killed().unwrap());

        std::fs::write(
            dir.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 1\noom_kill 6\noom_group_kill 0\n",
        )
        .unwrap();
        assert!(scope.oom_killed().unwrap());
        assert!(scope.oom_killed().unwrap());

        std::fs::write(
            dir.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 1\noom_kill 5\noom_group_kill 0\n",
        )
        .unwrap();
        assert!(!scope.oom_killed().unwrap());

        std::fs::write(
            dir.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 9\noom_kill 4\noom_group_kill 0\n",
        )
        .unwrap();
        assert!(scope.oom_killed().is_err());

        std::fs::write(dir.join("memory.events"), "low 0\n").unwrap();
        assert!(scope.oom_killed().is_err());

        std::fs::remove_file(dir.join("memory.events")).unwrap();
        assert!(scope.oom_killed().is_err());
    }

    #[test]
    fn populated_reads_cgroup_events_and_reports_unknown_when_missing() {
        let fixture = Fixture::new();
        fixture.state.borrow_mut().populated = false;
        let scope = fixture.attach().unwrap();
        let dir = fixture.state.borrow().last_scope.clone().unwrap();
        assert!(!scope.populated().unwrap());

        std::fs::write(dir.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        assert!(scope.populated().unwrap());

        std::fs::write(dir.join("cgroup.events"), "populated 2\nfrozen 0\n").unwrap();
        assert!(scope.populated().is_err());

        std::fs::remove_file(dir.join("cgroup.events")).unwrap();
        assert!(scope.populated().is_err());
    }

    #[test]
    fn scope_state_distinguishes_removed_scope_from_missing_events_and_hierarchy() {
        let make = || {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("cgroup");
            let relative = PathBuf::from("user.slice/user@1000.service/app.slice/fixture.scope");
            let scope = Scope {
                root: root.clone(),
                relative: relative.clone(),
                oom_kill_baseline: 0,
            };
            std::fs::create_dir_all(root.join(&relative)).unwrap();
            std::fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
            std::fs::write(
                root.join(&relative).join("cgroup.events"),
                "populated 1\nfrozen 0\n",
            )
            .unwrap();
            (temp, root, relative, scope)
        };

        let (_temp, root, relative, scope) = make();
        assert_eq!(scope.state().unwrap(), ScopeState::Populated);
        assert!(scope.populated().unwrap());
        std::fs::write(
            root.join(&relative).join("cgroup.events"),
            "populated 0\nfrozen 0\n",
        )
        .unwrap();
        assert_eq!(scope.state().unwrap(), ScopeState::Empty);
        assert!(!scope.populated().unwrap());

        // A present scope with missing events is not a removed scope.
        std::fs::remove_file(root.join(&relative).join("cgroup.events")).unwrap();
        assert_eq!(scope.state().unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(
            scope.populated().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        // Removing the previously verified directory under a mounted hierarchy
        // is verified removal.
        std::fs::remove_dir(root.join(&relative)).unwrap();
        assert_eq!(scope.state().unwrap(), ScopeState::Removed);
        assert!(!scope.populated().unwrap());

        // Without cgroup.controllers evidence the hierarchy is not proven mounted.
        std::fs::remove_file(root.join("cgroup.controllers")).unwrap();
        assert!(scope.state().is_err());

        // A hierarchy without the memory controller cannot have hosted the scope.
        std::fs::write(root.join("cgroup.controllers"), "cpu pids\n").unwrap();
        assert_eq!(
            scope.state().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );

        // Corrupt controllers or a vanished root stay fail-closed.
        std::fs::write(root.join("cgroup.controllers"), [0xff, 0xfe]).unwrap();
        assert!(scope.state().is_err());
        std::fs::remove_dir_all(&root).unwrap();
        assert!(scope.state().is_err());
    }

    #[test]
    fn scope_state_does_not_treat_non_directories_or_escapes_as_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cgroup");
        std::fs::create_dir_all(root.join("user.slice")).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();

        let file_scope = Scope {
            root: root.clone(),
            relative: PathBuf::from("user.slice/not-a-directory.scope"),
            oom_kill_baseline: 0,
        };
        std::fs::write(root.join("user.slice/not-a-directory.scope"), "x").unwrap();
        assert_eq!(
            file_scope.state().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("user.slice/escaped.scope")).unwrap();
        let escaped_scope = Scope {
            root: root.clone(),
            relative: PathBuf::from("user.slice/escaped.scope"),
            oom_kill_baseline: 0,
        };
        assert_eq!(
            escaped_scope.state().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        std::os::unix::fs::symlink(
            root.join("user.slice/missing-target"),
            root.join("user.slice/dangling.scope"),
        )
        .unwrap();
        let dangling_scope = Scope {
            root: root.clone(),
            relative: PathBuf::from("user.slice/dangling.scope"),
            oom_kill_baseline: 0,
        };
        assert_eq!(
            dangling_scope.state().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let traversal_scope = Scope {
            root,
            relative: PathBuf::from("../outside"),
            oom_kill_baseline: 0,
        };
        assert_eq!(
            traversal_scope.state().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn scope_state_propagates_permission_errors_instead_of_treating_removed() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cgroup");
        let relative = PathBuf::from("user.slice/fixture.scope");
        std::fs::create_dir_all(root.join(&relative)).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        std::fs::write(
            root.join(&relative).join("cgroup.events"),
            "populated 0\nfrozen 0\n",
        )
        .unwrap();
        let scope = Scope {
            root: root.clone(),
            relative,
            oom_kill_baseline: 0,
        };
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(
                root.join("user.slice"),
                std::fs::Permissions::from_mode(0o000),
            )
            .unwrap();
            let error = scope.state().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            std::fs::set_permissions(
                root.join("user.slice"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
    }

    #[test]
    fn attach_fails_closed_without_memory_controller() {
        let fixture = Fixture::new();
        let root = fixture.state.borrow().root();
        std::fs::write(root.join("cgroup.controllers"), "cpu pids\n").unwrap();
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(fixture.state.borrow().commands.is_empty());

        std::fs::remove_file(root.join("cgroup.controllers")).unwrap();
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(fixture.state.borrow().commands.is_empty());
    }

    #[test]
    fn attach_fails_closed_without_unified_proc_cgroup() {
        let fixture = Fixture::new();
        let proc_file = fixture
            .state
            .borrow()
            .proc_root()
            .join(fixture.pid.to_string())
            .join("cgroup");
        std::fs::write(&proc_file, "1:memory:/legacy\n").unwrap();
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(fixture.state.borrow().commands.is_empty());

        std::fs::write(&proc_file, "0::/../outside\n").unwrap();
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(fixture.state.borrow().commands.is_empty());
    }

    #[test]
    fn attach_rejects_invalid_pid_and_bounds_before_invocation() {
        let fixture = Fixture::new();
        for (pid, bytes) in [
            (0, fixture.bytes),
            (fixture.pid, 0),
            (fixture.pid, u64::MAX),
        ] {
            let error = attach_with(&fixture.host, pid, bytes).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(fixture.state.borrow().commands.is_empty());
    }

    #[test]
    fn attach_fails_when_busctl_fails() {
        let fixture = Fixture::new();
        fixture.state.borrow_mut().fail_start = true;
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(fixture.state.borrow().commands.len(), 1);
    }

    #[test]
    fn attach_verifies_each_memory_limit_readback() {
        let fixture = Fixture::new();
        let correct = fixture.bytes.to_string();
        for index in 0..3 {
            let fixture = Fixture::new();
            let mut values = [correct.clone(), correct.clone(), correct.clone()];
            values[index] = "max".to_string();
            fixture.state.borrow_mut().readback =
                Some((values[0].clone(), values[1].clone(), values[2].clone()));
            let error = fixture.attach().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(fixture.state.borrow().commands.len(), 1);
        }
    }

    #[test]
    fn attach_verifies_pid_membership_and_events_baseline() {
        let fixture = Fixture::new();
        fixture.state.borrow_mut().include_pid = false;
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let fixture = Fixture::new();
        fixture.state.borrow_mut().write_memory_events = false;
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn attach_rejects_cgroup_path_escape_after_start() {
        let fixture = Fixture::new();
        fixture.state.borrow_mut().post_cgroup_line =
            Some("0::/user.slice/../../outside\n".to_string());
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fixture.state.borrow().commands.len(), 1);
    }

    #[test]
    fn attach_rejects_wrong_scope_cgroup_name() {
        let fixture = Fixture::new();
        fixture.state.borrow_mut().post_cgroup_line = Some(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/other.scope\n".to_string(),
        );
        let error = fixture.attach().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn relative_path_validation_rejects_traversal() {
        assert!(validate_relative_path(Path::new("user.slice/user@1000.service/a.scope")).is_ok());
        assert!(validate_relative_path(Path::new("")).is_err());
        assert!(validate_relative_path(Path::new("../escape")).is_err());
        assert!(validate_relative_path(Path::new("a/../b")).is_err());
        assert!(validate_relative_path(Path::new("/absolute")).is_err());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn attach_is_unsupported_off_linux() {
        let error = super::attach(4242, 1024).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
}
