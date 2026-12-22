//! Native process identity and process-group containment checks.
//!
//! An [`Identity`] combines a per-boot identifier with a per-process start
//! token so a recycled PID is never confused with the process that originally
//! held it. Linux reads `/proc/<pid>/stat` and the kernel boot id; macOS uses
//! libproc `proc_pidinfo(PROC_PIDTBSDINFO)` and the `kern.bootsessionuuid` sysctl. No
//! shell commands are executed.

use std::collections::BTreeSet;
use std::io;

use serde::{Deserialize, Serialize};

/// Stable identity of one process attempt on one boot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub pid: u32,
    /// Per-boot identifier: Linux boot id or macOS boot session UUID.
    pub boot: String,
    /// Process start token: Linux start ticks or macOS start microseconds.
    pub started: u64,
    /// Process group identifier.
    pub group: u32,
    /// Parent process identifier.
    pub parent: u32,
}

/// Boot value used when a macOS sandbox hides the boot session.
///
/// It is equal only to itself, so one confined process can follow its own
/// children. It never proves anything about identities recorded elsewhere.
const HIDDEN_BOOT: &str = "macos-hidden";

/// Maximum number of parent links followed while verifying membership.
const MAX_ANCESTRY_DEPTH: usize = 64;

/// Return true only when both identities describe the same process attempt.
pub fn same_process(a: &Identity, b: &Identity) -> bool {
    a.boot == b.boot && a.pid == b.pid && a.started == b.started
}

/// Inspect a live process.
///
/// Returns `Ok(None)` only when the operating system confirms that no process
/// with `pid` exists. Processes of other users are readable on macOS and Linux
/// for identity only. Permission errors, malformed kernel data or any other
/// uncertainty are returned as `Err`.
pub fn inspect(pid: u32) -> io::Result<Option<Identity>> {
    inspect_with(&SystemProbe, pid)
}

/// Resolve the gated child a verified wrapper `peer` just prepared.
///
/// The child must be the leader of its own process group and a direct child of
/// `peer`. A wrapper inside a Linux PID namespace, such as an agent sandbox,
/// reports `pid` as it sees it. In that case the claim is matched against the
/// namespaced PIDs of the wrapper's own children only, so a forged number can
/// never name an unrelated process.
pub(crate) fn gated_child(peer: u32, pid: u32) -> io::Result<Option<Identity>> {
    let owned = |found: &Identity| found.group == found.pid && found.parent == peer;
    #[cfg(target_os = "linux")]
    if let Some(pid) = linux::namespaced_child(std::path::Path::new("/proc"), peer, pid)? {
        return Ok(inspect(pid)?.filter(owned));
    }
    Ok(inspect(pid)?.filter(owned))
}

/// Verify that `candidate` belongs to the leader's dedicated process group and
/// is either the live leader or a live descendant within a bounded ancestry
/// chain. A reused leader PID is excluded.
pub fn member(leader: &Identity, candidate: u32) -> io::Result<bool> {
    member_with(&SystemProbe, leader, candidate)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Descendant {
    Yes,
    No,
    Inconclusive,
}

/// Verify that `candidate` is a live strict descendant of the live leader.
/// Ancestry is followed through parent links across session and process-group
/// boundaries within a bounded chain. Every inspected process must share the
/// leader's boot identity, preserve start-token order, and still describe the
/// same live identity with the same parent when the chain is reinspected.
pub fn descendant(leader: &Identity, candidate: u32) -> io::Result<bool> {
    Ok(ancestry(leader, candidate)? == Descendant::Yes)
}

pub(crate) fn ancestry(leader: &Identity, candidate: u32) -> io::Result<Descendant> {
    descendant_with(&SystemProbe, leader, candidate)
}

/// Live members of a process group.
pub(crate) fn group_members(group: u32) -> io::Result<Vec<u32>> {
    SystemProbe.pids(group)
}

/// Report whether any process in the leader's dedicated process group is
/// still alive. A different boot identity means the group is gone. A reused
/// leader identity or an impossible group member start time is reported as
/// uncertainty.
pub fn group_alive(leader: &Identity) -> io::Result<bool> {
    group_alive_with(&SystemProbe, leader)
}

trait Probe {
    fn boot_id(&self) -> io::Result<String>;
    fn inspect(&self, pid: u32) -> io::Result<Option<Identity>>;
    fn pids(&self, group: u32) -> io::Result<Vec<u32>>;
}

struct SystemProbe;

impl Probe for SystemProbe {
    fn boot_id(&self) -> io::Result<String> {
        platform::boot_id()
    }

    fn inspect(&self, pid: u32) -> io::Result<Option<Identity>> {
        platform::inspect(pid)
    }

    fn pids(&self, group: u32) -> io::Result<Vec<u32>> {
        let pgid = i32::try_from(group)
            .ok()
            .filter(|g| *g > 1)
            .ok_or_else(|| invalid_input("invalid process group"))?;
        // SAFETY: signal zero tests existence without delivering a signal.
        // Avoid inspecting unrelated processes when the group has exited.
        if unsafe { libc::killpg(pgid, 0) } != 0 {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(libc::ESRCH) {
                Ok(vec![])
            } else {
                Err(err)
            };
        }
        platform::pids(group)
    }
}

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use self::unsupported as platform;

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn uncertainty(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn inspect_with<P: Probe>(probe: &P, pid: u32) -> io::Result<Option<Identity>> {
    if pid == 0 {
        return Err(invalid_input("process id 0 cannot be a user process"));
    }
    match probe.inspect(pid)? {
        Some(identity) if identity.pid != pid => Err(invalid_data(format!(
            "inspected identity pid {} does not match requested pid {pid}",
            identity.pid
        ))),
        other => Ok(other),
    }
}

fn member_with<P: Probe>(probe: &P, leader: &Identity, candidate: u32) -> io::Result<bool> {
    if candidate == 0 {
        return Ok(false);
    }

    let Some(live_leader) = inspect_with(probe, leader.pid)? else {
        return Ok(false);
    };
    if !same_process(&live_leader, leader) {
        // Either the stored leader is gone or its PID was reused.
        return Ok(false);
    }
    if candidate == leader.pid {
        return Ok(live_leader.group == leader.group);
    }

    let Some(mut current) = inspect_with(probe, candidate)? else {
        return Ok(false);
    };
    if current.boot != leader.boot || current.group != leader.group {
        return Ok(false);
    }

    let mut steps = 0usize;
    loop {
        if current.pid == leader.pid {
            return Ok(same_process(&current, leader));
        }
        if steps >= MAX_ANCESTRY_DEPTH {
            return Ok(false);
        }
        let parent = current.parent;
        if parent == 0 || parent == current.pid {
            return Ok(false);
        }
        let Some(next) = inspect_with(probe, parent)? else {
            return Ok(false);
        };
        if next.boot != leader.boot {
            return Ok(false);
        }
        current = next;
        steps += 1;
    }
}

fn descendant_with<P: Probe>(
    probe: &P,
    leader: &Identity,
    candidate: u32,
) -> io::Result<Descendant> {
    if candidate == 0 {
        return Ok(Descendant::No);
    }

    let Some(live_leader) = inspect_with(probe, leader.pid)? else {
        return Ok(Descendant::No);
    };
    if !same_process(&live_leader, leader) || candidate == leader.pid {
        return Ok(Descendant::No);
    }

    let Some(start) = inspect_with(probe, candidate)? else {
        return Ok(Descendant::No);
    };
    if start.boot != leader.boot || start.started < leader.started {
        return Ok(Descendant::No);
    }

    let mut chain = vec![start];
    let mut visited = BTreeSet::new();
    visited.insert(candidate);
    let mut steps = 0usize;
    loop {
        let current = chain.last().expect("descendant chain is non-empty");
        if current.pid == leader.pid {
            if !same_process(current, leader) {
                return Ok(Descendant::No);
            }
            break;
        }
        if steps >= MAX_ANCESTRY_DEPTH {
            return Ok(Descendant::Inconclusive);
        }
        let parent = current.parent;
        if parent == 0 || parent == current.pid || !visited.insert(parent) {
            return Ok(Descendant::No);
        }
        let Some(next) = inspect_with(probe, parent)? else {
            return Ok(Descendant::No);
        };
        // An older ancestor rules out this branch. Avoid walking unrelated
        // submissions into system processes we may not be allowed to read.
        if next.boot != leader.boot
            || next.started > current.started
            || next.started < leader.started
        {
            return Ok(Descendant::No);
        }
        chain.push(next);
        steps += 1;
    }

    // Reinspect every link after the walk so a process that exited and was
    // replaced, reparented, or became unreadable during traversal cannot
    // produce a stale true result.
    for recorded in &chain {
        let Some(again) = inspect_with(probe, recorded.pid)? else {
            return Ok(Descendant::Inconclusive);
        };
        if recorded != &again {
            return Ok(Descendant::Inconclusive);
        }
    }
    Ok(Descendant::Yes)
}

fn group_alive_with<P: Probe>(probe: &P, leader: &Identity) -> io::Result<bool> {
    let current_boot = probe.boot_id()?;
    if current_boot != leader.boot {
        // Old macOS snapshots used a wall clock timestamp. A change of
        // representation alone cannot prove that the process group is gone.
        // The same holds when either side could not see the boot session.
        if leader.boot.starts_with("macos:")
            || leader.boot == HIDDEN_BOOT
            || current_boot == HIDDEN_BOOT
        {
            if probe.inspect(leader.pid)?.is_some() || !probe.pids(leader.group)?.is_empty() {
                return Err(uncertainty("macOS process group may still exist"));
            }
            return Ok(false);
        }
        // A reboot clears every process and process group from the old boot.
        return Ok(false);
    }

    match inspect_with(probe, leader.pid)? {
        Some(live_leader) if same_process(&live_leader, leader) => {
            if live_leader.group == leader.group {
                return Ok(true);
            }
        }
        Some(_) => {
            return Err(uncertainty(format!(
                "leader pid {} was reused; group liveness is uncertain",
                leader.pid
            )));
        }
        None => {}
    }

    let pids = probe.pids(leader.group)?;
    let mut found = false;
    for pid in pids {
        if pid == 0 || pid == leader.pid {
            continue;
        }
        let Some(candidate) = inspect_with(probe, pid)? else {
            continue;
        };
        if candidate.boot != leader.boot {
            return Err(uncertainty(format!(
                "process {pid} reported another boot identity during group scan"
            )));
        }
        if candidate.pid == leader.group
            && candidate.pid != leader.pid
            && candidate.started > leader.started
        {
            return Err(uncertainty(format!(
                "group id {} appears to have a reused leader; group liveness is uncertain",
                leader.group
            )));
        }
        if candidate.group == leader.group {
            if candidate.started < leader.started {
                return Err(uncertainty(format!(
                    "process {pid} predates the leader in group {}; group identity is uncertain",
                    leader.group
                )));
            }
            found = true;
        }
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// Pure macOS value conversion (shared with tests on all platforms)
// ---------------------------------------------------------------------------

#[cfg(any(test, target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MacProcess {
    pid: u32,
    parent: u32,
    group: u32,
    start_sec: u64,
    start_usec: u64,
}

#[cfg(any(test, target_os = "macos"))]
fn mac_identity_from_bsd(boot: String, process: MacProcess) -> io::Result<Identity> {
    if process.start_usec >= 1_000_000 {
        return Err(invalid_data("invalid macOS process start microseconds"));
    }
    let started = process
        .start_sec
        .checked_mul(1_000_000)
        .and_then(|seconds| seconds.checked_add(process.start_usec))
        .ok_or_else(|| invalid_data("macOS process start time overflow"))?;
    Ok(Identity {
        pid: process.pid,
        boot,
        started,
        group: process.group,
        parent: process.parent,
    })
}

#[cfg(any(test, target_os = "macos"))]
fn macos_boot_identity(bytes: &[u8]) -> io::Result<String> {
    let uuid = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if uuid.len() != 36
        || !uuid.iter().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err(invalid_data("invalid kern.bootsessionuuid"));
    }
    Ok(format!(
        "macos-uuid:{}",
        String::from_utf8_lossy(uuid).to_ascii_lowercase()
    ))
}

// ---------------------------------------------------------------------------
// Linux (/proc)
// ---------------------------------------------------------------------------

#[cfg(any(test, target_os = "linux"))]
pub(crate) mod linux {
    use std::fs;
    use std::io::{self, ErrorKind};
    use std::path::Path;

    use super::{Identity, invalid_data};

    #[cfg(target_os = "linux")]
    const PROC_ROOT: &str = "/proc";
    const BOOT_ID_REL: &str = "sys/kernel/random/boot_id";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct ProcStat {
        parent: u32,
        group: u32,
        started: u64,
    }

    #[cfg(target_os = "linux")]
    pub(super) fn boot_id() -> io::Result<String> {
        read_boot_id(Path::new(PROC_ROOT))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn inspect(pid: u32) -> io::Result<Option<Identity>> {
        inspect_in(Path::new(PROC_ROOT), pid)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn pids(group: u32) -> io::Result<Vec<u32>> {
        let mut members = Vec::new();
        for pid in list_pids_in(Path::new(PROC_ROOT))? {
            // SAFETY: getpgid only reads kernel metadata.
            let pgid = unsafe { libc::getpgid(pid as i32) };
            if pgid < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::ESRCH) {
                    return Err(e);
                }
            } else if pgid as u32 == group {
                members.push(pid);
            }
        }
        Ok(members)
    }

    fn read_boot_id(root: &Path) -> io::Result<String> {
        let raw = fs::read_to_string(root.join(BOOT_ID_REL))?;
        let boot = raw.trim();
        if boot.is_empty() || boot.chars().any(char::is_whitespace) {
            return Err(invalid_data("malformed Linux boot_id"));
        }
        Ok(boot.to_string())
    }

    pub(crate) fn inspect_in(root: &Path, pid: u32) -> io::Result<Option<Identity>> {
        let stat_path = root.join(pid.to_string()).join("stat");
        let raw = match fs::read_to_string(&stat_path) {
            Ok(raw) => raw,
            // The process can be reaped between open and read, which is ESRCH.
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let stat = parse_stat(pid, &raw)?;
        let boot = read_boot_id(root)?;
        Ok(Some(Identity {
            pid,
            boot,
            started: stat.started,
            group: stat.group,
            parent: stat.parent,
        }))
    }

    fn parse_stat(expected_pid: u32, raw: &str) -> io::Result<ProcStat> {
        let open = raw
            .find('(')
            .ok_or_else(|| invalid_data("malformed /proc stat: missing command delimiter"))?;
        let close = raw
            .rfind(')')
            .filter(|close| *close > open)
            .ok_or_else(|| invalid_data("malformed /proc stat: missing command terminator"))?;
        let leading_pid = raw[..open].trim();
        if leading_pid.parse::<u32>().ok() != Some(expected_pid) {
            return Err(invalid_data(format!(
                "/proc stat pid does not match requested pid {expected_pid}"
            )));
        }
        let fields: Vec<&str> = raw[close + 1..].split_whitespace().collect();
        if fields.len() < 20 {
            return Err(invalid_data(format!(
                "malformed /proc stat for pid {expected_pid}: too few fields"
            )));
        }
        let parent = fields[1].parse::<u32>().map_err(|_| {
            invalid_data(format!("malformed /proc stat ppid for pid {expected_pid}"))
        })?;
        let group = fields[2].parse::<u32>().map_err(|_| {
            invalid_data(format!("malformed /proc stat pgrp for pid {expected_pid}"))
        })?;
        let started = fields[19].parse::<u64>().map_err(|_| {
            invalid_data(format!(
                "malformed /proc stat starttime for pid {expected_pid}"
            ))
        })?;
        Ok(ProcStat {
            parent,
            group,
            started,
        })
    }

    /// PIDs of one process from the outermost visible namespace inwards.
    fn namespace_pids(root: &Path, pid: u32) -> Option<Vec<u32>> {
        let status = fs::read_to_string(root.join(pid.to_string()).join("status")).ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))?
            .split_whitespace()
            .map(|value| value.parse().ok())
            .collect()
    }

    /// Translate a PID claimed by a wrapper in a nested PID namespace.
    /// `None` means the wrapper shares our namespace and the claim is literal.
    pub(crate) fn namespaced_child(
        root: &Path,
        peer: u32,
        claimed: u32,
    ) -> io::Result<Option<u32>> {
        let depth = match namespace_pids(root, peer) {
            Some(pids) if pids.len() > 1 => pids.len(),
            _ => return Ok(None),
        };
        let mut found = None;
        for pid in list_pids_in(root)? {
            let Ok(raw) = fs::read_to_string(root.join(pid.to_string()).join("stat")) else {
                continue;
            };
            if parse_stat(pid, &raw).is_ok_and(|stat| stat.parent == peer)
                && namespace_pids(root, pid)
                    .is_some_and(|pids| pids.len() == depth && pids.last() == Some(&claimed))
                && found.replace(pid).is_some()
            {
                return Err(invalid_data("ambiguous namespaced child"));
            }
        }
        found
            .map(Some)
            .ok_or_else(|| invalid_data("namespaced child is not owned by its wrapper"))
    }

    pub(crate) fn list_pids_in(root: &Path) -> io::Result<Vec<u32>> {
        let mut pids = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            if pid != 0 {
                pids.push(pid);
            }
        }
        pids.sort_unstable();
        pids.dedup();
        Ok(pids)
    }
}

// ---------------------------------------------------------------------------
// macOS (libproc and kern.bootsessionuuid)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_int, c_void};
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::ptr::{from_mut, null_mut};

    use super::{
        HIDDEN_BOOT, Identity, MacProcess, invalid_data, mac_identity_from_bsd,
        macos_boot_identity, uncertainty,
    };

    const PROC_PIDTBSDINFO: c_int = 3;
    const PROC_PGRP_ONLY: u32 = 2;
    const MAX_LIST_ATTEMPTS: usize = 8;
    const MAX_LIST_CAPACITY: usize = 1_048_576;

    /// `struct proc_bsdinfo` from `<sys/proc_info.h>`.
    #[repr(C)]
    #[allow(dead_code)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        rfu_1: u32,
        pbi_comm: [u8; 16],
        pbi_name: [u8; 32],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    #[link(name = "System")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
        fn proc_listpids(kind: u32, typeinfo: u32, buffer: *mut c_void, buffersize: c_int)
        -> c_int;
    }

    pub(super) fn boot_id() -> io::Result<String> {
        let mut value = [0u8; 64];
        let mut length = value.len();
        // SAFETY: name is NUL terminated, length describes writable value, no input.
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                value.as_mut_ptr().cast(),
                &mut length,
                null_mut(),
                0,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::EPERM) {
                Ok(HIDDEN_BOOT.to_owned())
            } else {
                Err(error)
            };
        }
        macos_boot_identity(
            value
                .get(..length)
                .ok_or_else(|| invalid_data("invalid UUID length"))?,
        )
    }

    fn clear_errno() {
        // SAFETY: `__error` returns a valid pointer to this thread's errno.
        unsafe {
            *libc::__error() = 0;
        }
    }

    pub(super) fn inspect(pid: u32) -> io::Result<Option<Identity>> {
        // A value beyond `pid_t::MAX` cannot name any macOS process.
        let Ok(pid_c) = c_int::try_from(pid) else {
            return Ok(None);
        };
        let expected = c_int::try_from(size_of::<ProcBsdInfo>())
            .map_err(|_| invalid_data("proc_bsdinfo size does not fit in c_int"))?;
        let mut info: ProcBsdInfo = unsafe { zeroed() };
        clear_errno();
        // SAFETY: `info` is a writable zeroed buffer of the exact size given
        // for PROC_PIDTBSDINFO, and `pid_c` is a valid conversion of the pid.
        let result = unsafe {
            proc_pidinfo(
                pid_c,
                PROC_PIDTBSDINFO,
                0,
                from_mut(&mut info).cast::<c_void>(),
                expected,
            )
        };
        if result <= 0 {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(code) if code == libc::ESRCH || code == libc::ENOENT => Ok(None),
                Some(0) => Err(uncertainty(format!(
                    "proc_pidinfo returned no data for pid {pid}"
                ))),
                // libproc hides processes of other users. A new Terminal tab
                // descends from a root-owned login, so read the same public
                // fields that ps uses before calling the ancestry unknown.
                Some(libc::EPERM) => match foreign(pid_c) {
                    Ok(Some(process)) => mac_identity_from_bsd(boot_id()?, process).map(Some),
                    Ok(None) => Ok(None),
                    Err(_) => Err(error),
                },
                _ => Err(error),
            };
        }
        if result != expected {
            return Err(invalid_data(format!(
                "proc_pidinfo returned {result} bytes for pid {pid}, expected {expected}"
            )));
        }
        if info.pbi_pid != pid {
            return Err(invalid_data(format!(
                "proc_pidinfo returned pid {} for requested pid {pid}",
                info.pbi_pid
            )));
        }
        let boot = boot_id()?;
        mac_identity_from_bsd(
            boot,
            MacProcess {
                pid,
                parent: info.pbi_ppid,
                group: info.pbi_pgid,
                start_sec: info.pbi_start_tvsec,
                start_usec: info.pbi_start_tvusec,
            },
        )
        .map(Some)
    }

    /// Size of `struct kinfo_proc` and the offsets used from it, 64-bit macOS.
    const KINFO_SIZE: usize = 648;
    const KINFO_PID: usize = 40;
    const KINFO_PARENT: usize = 560;
    const KINFO_GROUP: usize = 564;

    fn parse_kinfo(raw: &[u8; KINFO_SIZE], pid: c_int) -> io::Result<MacProcess> {
        let int = |at: usize| i32::from_ne_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
        let unsigned = |at: usize| {
            u32::try_from(int(at)).map_err(|_| invalid_data("negative kinfo_proc field"))
        };
        let mut seconds = [0u8; 8];
        seconds.copy_from_slice(&raw[..8]);
        if int(KINFO_PID) != pid {
            return Err(invalid_data("kinfo_proc describes another process"));
        }
        Ok(MacProcess {
            pid: unsigned(KINFO_PID)?,
            parent: unsigned(KINFO_PARENT)?,
            group: unsigned(KINFO_GROUP)?,
            start_sec: u64::try_from(i64::from_ne_bytes(seconds))
                .map_err(|_| invalid_data("negative process start"))?,
            start_usec: u64::from(unsigned(8)?),
        })
    }

    /// Read identity fields through `KERN_PROC_PID`, which permits processes
    /// of other users. It exposes no arguments, environment or memory data.
    fn foreign(pid: c_int) -> io::Result<Option<MacProcess>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
        let mut raw = [0u8; KINFO_SIZE];
        let mut length = raw.len();
        // SAFETY: mib has four entries and raw is writable for length bytes.
        let result = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                raw.as_mut_ptr().cast(),
                &mut length,
                null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        match length {
            0 => Ok(None),
            KINFO_SIZE => parse_kinfo(&raw, pid).map(Some),
            _ => Err(invalid_data("unexpected kinfo_proc size")),
        }
    }

    pub(super) fn pids(group: u32) -> io::Result<Vec<u32>> {
        let entry_size = size_of::<libc::pid_t>();
        let mut capacity = 1024usize;
        for _ in 0..MAX_LIST_ATTEMPTS {
            let byte_count = capacity
                .checked_mul(entry_size)
                .ok_or_else(|| invalid_data("process list buffer size overflow"))?;
            let byte_len = c_int::try_from(byte_count)
                .map_err(|_| invalid_data("process list buffer is too large"))?;
            let mut buffer: Vec<libc::pid_t> = vec![0; capacity];
            clear_errno();
            // SAFETY: `buffer` has `capacity` pid_t slots, matching
            // `byte_count` bytes, and libproc writes at most that many bytes.
            let returned = unsafe {
                proc_listpids(
                    PROC_PGRP_ONLY,
                    group,
                    buffer.as_mut_ptr().cast::<c_void>(),
                    byte_len,
                )
            };
            if returned < 0 {
                return Err(io::Error::last_os_error());
            }
            if returned == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(0) {
                    return Ok(Vec::new());
                }
                return Err(error);
            }
            let bytes = usize::try_from(returned)
                .map_err(|_| uncertainty("proc_listpids returned a negative size"))?;
            if bytes % entry_size != 0 {
                return Err(invalid_data(
                    "proc_listpids returned a partial process identifier",
                ));
            }
            if bytes >= byte_count {
                capacity = capacity
                    .checked_mul(2)
                    .ok_or_else(|| invalid_data("process list capacity overflow"))?;
                if capacity > MAX_LIST_CAPACITY {
                    return Err(uncertainty("process list did not stabilize"));
                }
                continue;
            }
            let count = bytes / entry_size;
            let mut pids = Vec::with_capacity(count);
            for raw in &buffer[..count] {
                if *raw <= 0 {
                    continue;
                }
                let pid = u32::try_from(*raw)
                    .map_err(|_| invalid_data("negative pid in process list"))?;
                pids.push(pid);
            }
            pids.sort_unstable();
            pids.dedup();
            return Ok(pids);
        }
        Err(uncertainty("process list did not stabilize"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn foreign_view_matches_libproc_for_our_own_process() {
            let pid = std::process::id();
            let expected = inspect(pid).unwrap().unwrap();
            let seen = foreign(pid as c_int).unwrap().unwrap();
            assert_eq!(
                mac_identity_from_bsd(boot_id().unwrap(), seen).unwrap(),
                expected
            );
        }

        #[test]
        fn processes_of_other_users_have_a_readable_identity() {
            // launchd belongs to root, so libproc alone returns EPERM.
            let launchd = inspect(1).unwrap().unwrap();
            assert_eq!((launchd.pid, launchd.parent), (1, 0));
            assert!(launchd.started > 0);
            assert!(foreign(c_int::MAX).unwrap().is_none());
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported {
    use std::io;

    use super::Identity;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "process identity is only supported on Linux and macOS",
        )
    }

    pub(super) fn boot_id() -> io::Result<String> {
        Err(unsupported())
    }

    pub(super) fn inspect(_pid: u32) -> io::Result<Option<Identity>> {
        Err(unsupported())
    }

    pub(super) fn pids(_: u32) -> io::Result<Vec<u32>> {
        Err(unsupported())
    }
}

// ---------------------------------------------------------------------------
// Synthetic unit tests (no live inspection or external processes)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;

    use tempfile::TempDir;

    use super::*;

    const BOOT: &str = "test-boot";

    fn identity(pid: u32, started: u64, group: u32, parent: u32) -> Identity {
        Identity {
            pid,
            boot: BOOT.to_string(),
            started,
            group,
            parent,
        }
    }

    #[derive(Default)]
    struct FixtureProbe {
        boot: String,
        processes: BTreeMap<u32, Identity>,
        listed_pids: Option<Vec<u32>>,
        boot_error: Option<io::ErrorKind>,
        pids_error: Option<io::ErrorKind>,
        inspect_errors: BTreeMap<u32, io::ErrorKind>,
    }

    impl FixtureProbe {
        fn new(boot: &str) -> Self {
            Self {
                boot: boot.to_string(),
                ..Self::default()
            }
        }

        fn insert(&mut self, identity: Identity) {
            self.processes.insert(identity.pid, identity);
        }
    }

    impl Probe for FixtureProbe {
        fn boot_id(&self) -> io::Result<String> {
            match self.boot_error {
                Some(kind) => Err(io::Error::from(kind)),
                None => Ok(self.boot.clone()),
            }
        }

        fn inspect(&self, pid: u32) -> io::Result<Option<Identity>> {
            if let Some(kind) = self.inspect_errors.get(&pid) {
                return Err(io::Error::from(*kind));
            }
            Ok(self.processes.get(&pid).cloned())
        }

        fn pids(&self, _: u32) -> io::Result<Vec<u32>> {
            if let Some(kind) = self.pids_error {
                return Err(io::Error::from(kind));
            }
            Ok(match &self.listed_pids {
                Some(pids) => pids.clone(),
                None => self.processes.keys().copied().collect(),
            })
        }
    }

    #[test]
    fn legacy_timestamp_change_does_not_prove_a_reboot() {
        let mut leader = identity(100, 1_000, 100, 1);
        leader.boot = "macos:1700000000.000042".into();
        let mut probe = FixtureProbe::new("macos-uuid:fixture");
        assert!(!group_alive_with(&probe, &leader).unwrap());
        probe.insert(identity(101, 1_010, 100, 1));
        assert!(group_alive_with(&probe, &leader).is_err());
    }

    #[test]
    fn hidden_boot_follows_own_children_but_proves_no_reboot() {
        let mut own = identity(100, 1_000, 100, 1);
        own.boot = HIDDEN_BOOT.into();
        let mut confined = FixtureProbe::new(HIDDEN_BOOT);
        assert!(!group_alive_with(&confined, &own).unwrap());
        confined.insert(own.clone());
        assert!(group_alive_with(&confined, &own).unwrap());

        let recorded = identity(100, 1_000, 100, 1);
        assert!(group_alive_with(&confined, &recorded).is_err());
        let mut open = FixtureProbe::new(BOOT);
        open.insert(recorded);
        assert!(group_alive_with(&open, &own).is_err());
    }

    #[test]
    fn same_process_compares_boot_pid_and_start_only() {
        let base = identity(10, 100, 10, 1);
        assert!(same_process(&base, &base));

        let mut other = base.clone();
        other.boot = "linux:other-boot".to_string();
        assert!(!same_process(&base, &other));

        let mut other = base.clone();
        other.pid = 11;
        assert!(!same_process(&base, &other));

        let mut other = base.clone();
        other.started = 101;
        assert!(!same_process(&base, &other));

        let mut other = base.clone();
        other.group = 99;
        other.parent = 77;
        assert!(same_process(&base, &other));
    }

    #[test]
    fn identity_round_trips_through_json() {
        let value = identity(42, 123_456, 42, 7);
        let encoded = serde_json::to_string(&value).unwrap();
        let decoded: Identity = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, value);

        let raw: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(raw["pid"].as_u64(), Some(42));
        assert_eq!(raw["boot"].as_str(), Some(BOOT));
        assert_eq!(raw["started"].as_u64(), Some(123_456));
        assert_eq!(raw["group"].as_u64(), Some(42));
        assert_eq!(raw["parent"].as_u64(), Some(7));
    }

    #[test]
    fn inspect_validation_rejects_zero_and_mismatched_pid() {
        let mut probe = FixtureProbe::new(BOOT);
        probe.processes.insert(77, identity(78, 1_000, 78, 1));

        assert_eq!(
            inspect_with(&probe, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            inspect_with(&probe, 77).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        probe.insert(identity(77, 1_000, 77, 1));
        assert_eq!(inspect_with(&probe, 77).unwrap().unwrap().pid, 77);
        assert_eq!(inspect_with(&probe, 55).unwrap(), None);
    }

    #[test]
    fn member_requires_live_leader_group_and_bounded_ancestry() {
        let leader = identity(100, 1_000, 100, 1);
        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        probe.insert(identity(101, 1_010, 100, 100));
        probe.insert(identity(102, 1_020, 100, 101));
        probe.insert(identity(103, 1_030, 200, 100));
        probe.insert(identity(104, 1_040, 100, 1));

        assert!(member_with(&probe, &leader, 100).unwrap());
        assert!(member_with(&probe, &leader, 101).unwrap());
        assert!(member_with(&probe, &leader, 102).unwrap());
        assert!(!member_with(&probe, &leader, 103).unwrap());
        assert!(!member_with(&probe, &leader, 104).unwrap());
        assert!(!member_with(&probe, &leader, 999).unwrap());
        assert!(!member_with(&probe, &leader, 0).unwrap());
    }

    #[test]
    fn member_rejects_missing_or_reused_leader_and_propagates_errors() {
        let leader = identity(100, 1_000, 100, 1);
        let child = identity(101, 1_010, 100, 100);

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(child.clone());
        assert!(!member_with(&probe, &leader, 101).unwrap());

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(100, 2_000, 100, 1));
        probe.insert(child.clone());
        assert!(!member_with(&probe, &leader, 101).unwrap());
        assert!(!member_with(&probe, &leader, 100).unwrap());

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(Identity {
            group: 200,
            ..leader.clone()
        });
        assert!(!member_with(&probe, &leader, 100).unwrap());

        let mut probe = FixtureProbe::new("linux:other-boot");
        probe.insert(Identity {
            boot: "linux:other-boot".to_string(),
            ..leader.clone()
        });
        probe.insert(Identity {
            boot: "linux:other-boot".to_string(),
            ..child.clone()
        });
        assert!(!member_with(&probe, &leader, 101).unwrap());

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        probe.insert(child);
        probe
            .inspect_errors
            .insert(101, io::ErrorKind::PermissionDenied);
        assert_eq!(
            member_with(&probe, &leader, 101).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe
            .inspect_errors
            .insert(100, io::ErrorKind::PermissionDenied);
        assert_eq!(
            member_with(&probe, &leader, 101).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn member_bounds_ancestry_walk() {
        let leader = identity(1, 100, 1, 0);
        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        for index in 0..100u32 {
            let pid = 1_000 + index;
            let parent = if index == 99 { 1 } else { pid + 1 };
            probe.insert(identity(pid, 200 + u64::from(index), 1, parent));
        }
        assert!(!member_with(&probe, &leader, 1_000).unwrap());

        probe.insert(identity(2_000, 300, 1, 1));
        assert!(member_with(&probe, &leader, 2_000).unwrap());
    }

    #[test]
    fn descendant_accepts_live_ancestry_across_session_and_group_boundaries() {
        let leader = identity(100, 1_000, 100, 1);
        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        probe.insert(identity(101, 1_010, 500, 100));
        probe.insert(identity(102, 1_020, 600, 101));
        probe.insert(identity(103, 1_030, 100, 102));

        assert_eq!(
            descendant_with(&probe, &leader, 101).unwrap(),
            Descendant::Yes
        );
        assert_eq!(
            descendant_with(&probe, &leader, 102).unwrap(),
            Descendant::Yes
        );
        assert_eq!(
            descendant_with(&probe, &leader, 103).unwrap(),
            Descendant::Yes
        );
        assert_eq!(
            descendant_with(&probe, &leader, 100).unwrap(),
            Descendant::No
        );
        assert_eq!(descendant_with(&probe, &leader, 0).unwrap(), Descendant::No);
        assert_eq!(
            descendant_with(&probe, &leader, 999).unwrap(),
            Descendant::No
        );
    }

    #[test]
    fn descendant_rejects_unrelated_processes_and_invalid_leaders() {
        let leader = identity(100, 1_000, 100, 1);
        let child = identity(101, 1_010, 500, 100);

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        probe.insert(identity(104, 1_010, 100, 1));
        probe.insert(identity(105, 1_020, 100, 104));
        probe.insert(identity(106, 1_030, 500, 1));
        probe.insert(identity(107, 1_040, 500, 0));
        assert_eq!(
            descendant_with(&probe, &leader, 104).unwrap(),
            Descendant::No
        );
        assert_eq!(
            descendant_with(&probe, &leader, 105).unwrap(),
            Descendant::No
        );
        assert_eq!(
            descendant_with(&probe, &leader, 106).unwrap(),
            Descendant::No
        );
        assert_eq!(
            descendant_with(&probe, &leader, 107).unwrap(),
            Descendant::No
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(child.clone());
        assert_eq!(
            descendant_with(&probe, &leader, 101).unwrap(),
            Descendant::No
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(100, 2_000, 100, 1));
        probe.insert(child.clone());
        assert_eq!(
            descendant_with(&probe, &leader, 101).unwrap(),
            Descendant::No
        );

        let mut probe = FixtureProbe::new("linux:other-boot");
        probe.insert(Identity {
            boot: "linux:other-boot".to_string(),
            ..leader.clone()
        });
        probe.insert(Identity {
            boot: "linux:other-boot".to_string(),
            ..child.clone()
        });
        assert_eq!(
            descendant_with(&probe, &leader, 101).unwrap(),
            Descendant::No
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        probe.insert(Identity {
            boot: "linux:other-boot".to_string(),
            ..child
        });
        assert_eq!(
            descendant_with(&probe, &leader, 101).unwrap(),
            Descendant::No
        );
    }

    #[test]
    fn descendant_rejects_inconsistent_boot_and_start_tokens() {
        let leader = identity(100, 1_000, 100, 1);
        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        probe.insert(identity(101, 999, 500, 100));
        probe.insert(identity(102, 1_100, 500, 100));
        probe.insert(identity(103, 1_050, 600, 102));
        probe.insert(identity(104, 1_000, 500, 100));
        let mut other_boot = identity(105, 1_010, 500, 100);
        other_boot.boot = "linux:other-boot".to_string();
        probe.insert(other_boot);
        probe.insert(identity(106, 1_020, 600, 105));

        assert_eq!(
            descendant_with(&probe, &leader, 101).unwrap(),
            Descendant::No
        );
        assert_eq!(
            descendant_with(&probe, &leader, 103).unwrap(),
            Descendant::No
        );
        assert_eq!(
            descendant_with(&probe, &leader, 104).unwrap(),
            Descendant::Yes
        );
        assert_eq!(
            descendant_with(&probe, &leader, 106).unwrap(),
            Descendant::No
        );
    }

    #[test]
    fn descendant_bounds_ancestry_and_rejects_cycles() {
        let leader = identity(1, 100, 1, 0);
        let max = MAX_ANCESTRY_DEPTH as u32;
        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        for depth in 1..=max {
            let pid = 1_000 + depth;
            let parent = if depth == 1 { 1 } else { pid - 1 };
            probe.insert(identity(pid, 200 + u64::from(depth), 2_000 + depth, parent));
        }
        assert_eq!(
            descendant_with(&probe, &leader, 1_000 + max).unwrap(),
            Descendant::Yes
        );
        let deepest = 1_000 + max;
        probe.insert(identity(deepest + 1, 900, 9_000, deepest));
        assert_eq!(
            descendant_with(&probe, &leader, deepest + 1).unwrap(),
            Descendant::Inconclusive
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader);
        probe.insert(identity(201, 201, 500, 202));
        probe.insert(identity(202, 202, 600, 201));
        probe.insert(identity(203, 203, 700, 203));
        assert_eq!(
            descendant_with(&probe, &identity(1, 100, 1, 0), 201).unwrap(),
            Descendant::No
        );
        assert_eq!(
            descendant_with(&probe, &identity(1, 100, 1, 0), 203).unwrap(),
            Descendant::No
        );
    }

    #[derive(Default)]
    struct ScriptedProbe {
        processes: BTreeMap<u32, Identity>,
        calls: std::cell::RefCell<BTreeMap<u32, usize>>,
        overrides: BTreeMap<(u32, usize), Option<Identity>>,
        failures: BTreeMap<(u32, usize), io::ErrorKind>,
    }

    impl ScriptedProbe {
        fn new() -> Self {
            Self::default()
        }

        fn insert(&mut self, identity: Identity) {
            self.processes.insert(identity.pid, identity);
        }

        fn replace_on(&mut self, pid: u32, call: usize, replacement: Option<Identity>) {
            self.overrides.insert((pid, call), replacement);
        }

        fn fail_on(&mut self, pid: u32, call: usize, kind: io::ErrorKind) {
            self.failures.insert((pid, call), kind);
        }
    }

    impl Probe for ScriptedProbe {
        fn boot_id(&self) -> io::Result<String> {
            Ok(BOOT.to_string())
        }

        fn inspect(&self, pid: u32) -> io::Result<Option<Identity>> {
            let call = {
                let mut calls = self.calls.borrow_mut();
                let count = calls.entry(pid).or_insert(0);
                *count += 1;
                *count
            };
            if let Some(kind) = self.failures.get(&(pid, call)) {
                return Err(io::Error::from(*kind));
            }
            if let Some(replacement) = self.overrides.get(&(pid, call)) {
                return Ok(replacement.clone());
            }
            Ok(self.processes.get(&pid).cloned())
        }

        fn pids(&self, _: u32) -> io::Result<Vec<u32>> {
            Ok(self.processes.keys().copied().collect())
        }
    }

    fn descendant_chain_probe() -> ScriptedProbe {
        let mut probe = ScriptedProbe::new();
        probe.insert(identity(100, 1_000, 100, 1));
        probe.insert(identity(101, 1_010, 500, 100));
        probe.insert(identity(102, 1_020, 600, 101));
        probe
    }

    #[test]
    fn descendant_rejects_unstable_reinspection_for_races_and_errors() {
        let leader = identity(100, 1_000, 100, 1);

        let mut probe = descendant_chain_probe();
        probe.replace_on(102, 2, Some(identity(102, 2_000, 600, 101)));
        assert_eq!(
            descendant_with(&probe, &leader, 102).unwrap(),
            Descendant::Inconclusive
        );

        let mut probe = descendant_chain_probe();
        probe.replace_on(102, 2, Some(identity(102, 1_020, 600, 1)));
        assert_eq!(
            descendant_with(&probe, &leader, 102).unwrap(),
            Descendant::Inconclusive
        );

        let mut probe = descendant_chain_probe();
        probe.replace_on(101, 2, Some(identity(101, 1_010, 500, 1)));
        assert_eq!(
            descendant_with(&probe, &leader, 102).unwrap(),
            Descendant::Inconclusive
        );

        let mut probe = descendant_chain_probe();
        probe.replace_on(102, 2, None);
        assert_eq!(
            descendant_with(&probe, &leader, 102).unwrap(),
            Descendant::Inconclusive
        );

        let mut probe = descendant_chain_probe();
        probe.replace_on(100, 3, Some(identity(100, 2_000, 100, 1)));
        assert_eq!(
            descendant_with(&probe, &leader, 102).unwrap(),
            Descendant::Inconclusive
        );

        let mut probe = descendant_chain_probe();
        probe.fail_on(101, 2, io::ErrorKind::PermissionDenied);
        assert_eq!(
            descendant_with(&probe, &leader, 102).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        probe.insert(identity(101, 1_010, 500, 100));
        probe
            .inspect_errors
            .insert(101, io::ErrorKind::PermissionDenied);
        assert_eq!(
            descendant_with(&probe, &leader, 101).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn group_alive_handles_reboot_and_live_leader() {
        let leader = identity(100, 1_000, 100, 1);

        let mut probe = FixtureProbe::new("linux:other-boot");
        probe.insert(Identity {
            boot: "linux:other-boot".to_string(),
            ..leader.clone()
        });
        assert!(!group_alive_with(&probe, &leader).unwrap());

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(leader.clone());
        assert!(group_alive_with(&probe, &leader).unwrap());

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(Identity {
            group: 200,
            ..leader.clone()
        });
        assert!(!group_alive_with(&probe, &leader).unwrap());
    }

    #[test]
    fn group_alive_detects_descendants_after_leader_exit() {
        let leader = identity(100, 1_000, 100, 1);

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(101, 1_010, 200, 1));
        assert!(!group_alive_with(&probe, &leader).unwrap());

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(101, 1_010, 100, 1));
        assert!(group_alive_with(&probe, &leader).unwrap());
    }

    #[test]
    fn group_alive_reports_reuse_and_predating_members_as_uncertain() {
        let leader = identity(100, 1_000, 100, 1);

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(100, 2_000, 100, 1));
        assert_eq!(
            group_alive_with(&probe, &leader).unwrap_err().kind(),
            io::ErrorKind::Other
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(101, 999, 100, 1));
        assert_eq!(
            group_alive_with(&probe, &leader).unwrap_err().kind(),
            io::ErrorKind::Other
        );

        let leader_with_external_group = identity(100, 1_000, 200, 1);
        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(200, 1_001, 200, 1));
        assert_eq!(
            group_alive_with(&probe, &leader_with_external_group)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
    }

    #[test]
    fn group_alive_propagates_probe_errors() {
        let leader = identity(100, 1_000, 100, 1);

        let mut probe = FixtureProbe::new(BOOT);
        probe.boot_error = Some(io::ErrorKind::PermissionDenied);
        assert_eq!(
            group_alive_with(&probe, &leader).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.pids_error = Some(io::ErrorKind::PermissionDenied);
        assert_eq!(
            group_alive_with(&probe, &leader).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let mut probe = FixtureProbe::new(BOOT);
        probe.insert(identity(101, 1_010, 100, 1));
        probe
            .inspect_errors
            .insert(101, io::ErrorKind::PermissionDenied);
        assert_eq!(
            group_alive_with(&probe, &leader).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn macos_boot_and_process_identity_conversion() {
        let boot = macos_boot_identity(b"ABCDEF00-1234-5678-9876-123456789abc\0").unwrap();
        assert_eq!(boot, "macos-uuid:abcdef00-1234-5678-9876-123456789abc");
        assert!(macos_boot_identity(b"").is_err());
        assert!(macos_boot_identity(&[b'a'; 36]).is_err());
        let process = MacProcess {
            pid: 77,
            parent: 5,
            group: 77,
            start_sec: 1_700_000_100,
            start_usec: 999_999,
        };
        let converted = mac_identity_from_bsd(boot.clone(), process).unwrap();
        assert_eq!(converted.pid, 77);
        assert_eq!(converted.boot, boot);
        assert_eq!(converted.started, 1_700_000_100_999_999);
        assert_eq!(converted.group, 77);
        assert_eq!(converted.parent, 5);

        assert!(
            mac_identity_from_bsd(
                boot.clone(),
                MacProcess {
                    start_usec: 1_000_000,
                    ..process
                },
            )
            .is_err()
        );
        assert!(
            mac_identity_from_bsd(
                boot,
                MacProcess {
                    start_sec: u64::MAX,
                    start_usec: 0,
                    ..process
                },
            )
            .is_err()
        );
    }

    fn write_boot_id(dir: &TempDir, value: &str) {
        let path = dir.path().join("sys/kernel/random/boot_id");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
    }

    fn write_linux_fixture(dir: &TempDir, pid: u32, stat: &str) {
        let pid_dir = dir.path().join(pid.to_string());
        fs::create_dir_all(&pid_dir).unwrap();
        fs::write(pid_dir.join("stat"), stat).unwrap();
    }

    fn stat_line(pid: u32, comm: &str, parent: u32, group: u32, started: u64) -> String {
        let mut fields = vec!["S".to_string(), parent.to_string(), group.to_string()];
        for index in 3..19 {
            fields.push(index.to_string());
        }
        fields.push(started.to_string());
        fields.push("0".to_string());
        fields.push("0".to_string());
        format!("{pid} ({comm}) {}", fields.join(" "))
    }

    #[test]
    fn linux_fixture_inspect_and_pids_are_isolated() {
        let dir = tempfile::tempdir().unwrap();
        write_boot_id(&dir, "11111111-2222-3333-4444-555555555555\n");
        write_linux_fixture(
            &dir,
            200,
            &stat_line(200, "worker (build) 1)", 100, 200, 987_654_321),
        );
        write_linux_fixture(&dir, 100, &stat_line(100, "init", 1, 100, 10));
        fs::write(dir.path().join("not-a-pid"), "").unwrap();

        let inspected = linux::inspect_in(dir.path(), 200).unwrap().unwrap();
        assert_eq!(inspected.pid, 200);
        assert_eq!(inspected.boot, "11111111-2222-3333-4444-555555555555");
        assert_eq!(inspected.started, 987_654_321);
        assert_eq!(inspected.group, 200);
        assert_eq!(inspected.parent, 100);
        assert_eq!(linux::inspect_in(dir.path(), 999).unwrap(), None);
        assert_eq!(linux::list_pids_in(dir.path()).unwrap(), vec![100, 200]);
    }

    #[test]
    fn linux_fixture_errors_are_not_reported_as_absence() {
        let dir = tempfile::tempdir().unwrap();
        write_linux_fixture(&dir, 300, &stat_line(300, "worker", 1, 300, 5));
        let missing_boot = linux::inspect_in(dir.path(), 300).unwrap_err();
        assert_eq!(missing_boot.kind(), io::ErrorKind::NotFound);

        write_boot_id(&dir, "   \n");
        assert_eq!(
            linux::inspect_in(dir.path(), 300).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        write_boot_id(&dir, "boot\n");
        fs::write(dir.path().join("300/stat"), "300 (broken) S 1\n").unwrap();
        assert_eq!(
            linux::inspect_in(dir.path(), 300).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        fs::write(
            dir.path().join("300/stat"),
            stat_line(301, "wrong-pid", 1, 300, 5),
        )
        .unwrap();
        assert_eq!(
            linux::inspect_in(dir.path(), 300).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn nested_pid_namespaces_map_only_children_of_their_wrapper() {
        let dir = TempDir::new().unwrap();
        let add = |pid: u32, parent: u32, nspid: &str| {
            write_linux_fixture(&dir, pid, &stat_line(pid, "worker", parent, pid, 5));
            fs::write(
                dir.path().join(format!("{pid}/status")),
                format!("Name:\tworker\nNSpid:\t{nspid}\n"),
            )
            .unwrap();
        };
        add(500, 1, "500 2");
        add(501, 500, "501 3");
        add(900, 1, "900 3");
        add(700, 1, "700");
        let map = |peer, claimed| linux::namespaced_child(dir.path(), peer, claimed);
        assert_eq!(map(500, 3).unwrap(), Some(501));
        // A wrapper in our own namespace makes a literal claim.
        assert_eq!(map(700, 3).unwrap(), None);
        // Neither the outer PID nor another sandbox's process is accepted.
        assert!(map(500, 501).is_err());
        assert!(map(500, 900).is_err());
        add(502, 500, "502 3");
        assert!(map(500, 3).is_err());
    }
}
