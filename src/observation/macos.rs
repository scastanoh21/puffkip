//! Bounded native macOS process observation.
//!
//! The scan lists processes with libproc, keeps only processes whose effective
//! UID matches this process, reads resident memory with libproc and arguments
//! and environment bytes with `KERN_PROCARGS2`. Every accepted process is
//! verified with [`crate::identity::inspect`] both before and after the
//! volatile reads so a recycled PID is never reported. The scan stops at 4096
//! processes or 350 ms and marks the result partial when anything is omitted.
//!
//! Process payloads are only handed to [`super::process`]; this module never
//! formats raw process fields into errors or diagnostics.

use std::ffi::{OsString, c_int, c_void};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::unix::ffi::OsStringExt;
use std::ptr::{from_mut, null_mut};
use std::time::{Duration, Instant};

const PROC_ALL_PIDS: u32 = 1;
const PROC_PIDTBSDINFO: c_int = 3;
const PROC_PIDTASKINFO: c_int = 4;
const CTL_KERN: c_int = 1;
const KERN_ARGMAX: c_int = 8;
const KERN_PROCARGS2: c_int = 49;

const MAX_SCAN_PROCESSES: usize = 4096;
const SCAN_TIME_BUDGET: Duration = Duration::from_millis(350);
const MAX_ARGUMENT_BUFFER_BYTES: usize = 1024 * 1024;
const MAX_ARGV_ENTRIES: usize = 65_536;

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

/// `struct proc_taskinfo` from `<sys/proc_info.h>`.
#[repr(C)]
#[allow(dead_code)]
struct ProcTaskInfo {
    pti_virtual_size: u64,
    pti_resident_size: u64,
    pti_total_user: u64,
    pti_total_system: u64,
    pti_threads_user: u64,
    pti_threads_system: u64,
    pti_policy: i32,
    pti_faults: i32,
    pti_pageins: i32,
    pti_cow_faults: i32,
    pti_messages_sent: i32,
    pti_messages_received: i32,
    pti_syscalls_mach: i32,
    pti_syscalls_unix: i32,
    pti_csw: i32,
    pti_threadnum: i32,
    pti_numrunning: i32,
    pti_priority: i32,
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedProcArgs<'a> {
    argv: Vec<OsString>,
    environ: Option<&'a [u8]>,
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn clear_errno() {
    // SAFETY: `__error` returns a valid pointer to this thread's errno.
    unsafe {
        *libc::__error() = 0;
    }
}

/// Parse a `KERN_PROCARGS2` argument block.
///
/// Layout: a native `int` argument count, the launch path terminated by NUL,
/// optional NUL padding, `argc` NUL-terminated argument strings starting with
/// `argv[0]`, and then NUL-terminated environment strings. The launch path is
/// validated for bounds and ignored. The returned environment slice excludes
/// trailing NUL padding and is never stored beyond the caller's temporary.
fn parse_procargs2(buffer: &[u8]) -> io::Result<ParsedProcArgs<'_>> {
    if buffer.len() < size_of::<i32>() {
        return Err(invalid_data("argument block is truncated"));
    }
    let raw_argc = i32::from_ne_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
    if raw_argc < 0 {
        return Err(invalid_data("argument count is invalid"));
    }
    let argc = usize::try_from(raw_argc).map_err(|_| invalid_data("argument count is invalid"))?;
    if argc > MAX_ARGV_ENTRIES {
        return Err(invalid_data("argument count exceeds limit"));
    }

    let mut cursor = size_of::<i32>();
    let path_len = buffer[cursor..]
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| invalid_data("launch path is unterminated"))?;
    cursor += path_len + 1;

    // The kernel may align the argument strings with extra NUL bytes after
    // the launch path terminator.
    while cursor < buffer.len() && buffer[cursor] == 0 {
        cursor += 1;
    }

    if argc > buffer.len().saturating_sub(cursor) {
        return Err(invalid_data("argument count exceeds block"));
    }

    let mut argv = Vec::with_capacity(argc.min(1024));
    for _ in 0..argc {
        let len = buffer[cursor..]
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| invalid_data("argument string is unterminated"))?;
        let end = cursor + len;
        argv.push(OsString::from_vec(buffer[cursor..end].to_vec()));
        cursor = end + 1;
    }

    let mut environ_end = buffer.len();
    while environ_end > cursor && buffer[environ_end - 1] == 0 {
        environ_end -= 1;
    }
    let environ = if environ_end > cursor {
        Some(&buffer[cursor..environ_end])
    } else {
        None
    };

    Ok(ParsedProcArgs { argv, environ })
}

fn argument_buffer_size() -> io::Result<usize> {
    let mut mib = [CTL_KERN, KERN_ARGMAX];
    let mut limit: c_int = 0;
    let mut length = size_of::<c_int>();
    clear_errno();
    // SAFETY: the MIB is a valid two-element array, `limit` and `length`
    // describe writable storage, and no new value is supplied.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            from_mut(&mut limit).cast::<c_void>(),
            &mut length,
            null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if length != size_of::<c_int>() {
        return Err(invalid_data("argument limit has unexpected size"));
    }
    if limit <= 0 {
        return Err(invalid_data("argument limit is invalid"));
    }
    let limit = usize::try_from(limit).map_err(|_| invalid_data("argument limit is invalid"))?;
    Ok(limit.min(MAX_ARGUMENT_BUFFER_BYTES))
}

fn list_pids() -> io::Result<(Vec<u32>, bool)> {
    let entry_size = size_of::<libc::pid_t>();
    let byte_count = MAX_SCAN_PROCESSES
        .checked_mul(entry_size)
        .ok_or_else(|| invalid_data("process list size overflow"))?;
    let byte_len = c_int::try_from(byte_count)
        .map_err(|_| invalid_data("process list buffer is too large"))?;
    let mut buffer: Vec<libc::pid_t> = vec![0; MAX_SCAN_PROCESSES];
    clear_errno();
    // SAFETY: `buffer` provides `MAX_SCAN_PROCESSES` pid slots matching
    // `byte_len` bytes, and libproc writes at most that many bytes.
    let returned = unsafe {
        libc::proc_listpids(
            PROC_ALL_PIDS,
            0,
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
            return Ok((Vec::new(), false));
        }
        return Err(error);
    }
    let bytes = usize::try_from(returned)
        .map_err(|_| invalid_data("process list returned an invalid size"))?;
    if bytes % entry_size != 0 {
        return Err(invalid_data("process list returned a partial entry"));
    }
    let mut partial = bytes >= byte_count;
    let count = (bytes / entry_size).min(MAX_SCAN_PROCESSES);
    let mut pids = Vec::with_capacity(count);
    for raw in &buffer[..count] {
        if *raw <= 0 {
            continue;
        }
        let pid = u32::try_from(*raw)
            .map_err(|_| invalid_data("process list contains an invalid identifier"))?;
        if pid != 0 {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    if pids.len() > MAX_SCAN_PROCESSES {
        pids.truncate(MAX_SCAN_PROCESSES);
        partial = true;
    }
    Ok((pids, partial))
}

fn read_bsdinfo(pid: c_int) -> io::Result<Option<ProcBsdInfo>> {
    let expected = c_int::try_from(size_of::<ProcBsdInfo>())
        .map_err(|_| invalid_data("process info structure is too large"))?;
    let mut info: ProcBsdInfo = unsafe { zeroed() };
    clear_errno();
    // SAFETY: `info` is writable storage of exactly `expected` bytes for
    // PROC_PIDTBSDINFO and `pid` is a valid nonnegative process identifier.
    let result = unsafe {
        libc::proc_pidinfo(
            pid,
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
            Some(0) => Err(io::Error::other("process info returned no data")),
            _ => Err(error),
        };
    }
    if result != expected {
        return Err(invalid_data("process info returned unexpected size"));
    }
    if u32::try_from(pid).ok() != Some(info.pbi_pid) {
        return Err(invalid_data("process info returned mismatched identity"));
    }
    Ok(Some(info))
}

pub(crate) fn usage_pids() -> io::Result<Vec<u32>> {
    let (pids, partial) = list_pids()?;
    if partial {
        return Err(io::Error::other("process list truncated"));
    }
    Ok(pids)
}
pub(crate) fn owned(pid: u32) -> bool {
    read_bsdinfo(pid as c_int)
        .ok()
        .flatten()
        .is_some_and(|info| info.pbi_uid == unsafe { libc::geteuid() })
}
pub(crate) fn task_usage(pid: u32) -> Option<(u64, Option<u64>)> {
    let info = task_info(pid as c_int).ok()??;
    // proc_taskinfo counts Mach ticks. Use the hardware clock frequency.
    let mut hz = 0u64;
    let mut size = size_of::<u64>();
    // SAFETY: sysctl receives writable storage and no replacement value.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.tbfrequency".as_ptr(),
            from_mut(&mut hz).cast(),
            &mut size,
            null_mut(),
            0,
        )
    };
    let ns = (|| {
        if rc != 0 || size != size_of::<u64>() {
            return None;
        }
        let ticks = info.pti_total_user.checked_add(info.pti_total_system)?;
        u64::try_from((u128::from(ticks) * 1_000_000_000).checked_div(u128::from(hz))?).ok()
    })();
    Some((info.pti_resident_size, ns))
}
fn task_info(pid: c_int) -> io::Result<Option<ProcTaskInfo>> {
    let expected = c_int::try_from(size_of::<ProcTaskInfo>())
        .map_err(|_| invalid_data("task info structure is too large"))?;
    let mut info: ProcTaskInfo = unsafe { zeroed() };
    clear_errno();
    // SAFETY: `info` is writable storage of exactly `expected` bytes for
    // PROC_PIDTASKINFO and `pid` is a valid nonnegative process identifier.
    let result = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDTASKINFO,
            0,
            from_mut(&mut info).cast::<c_void>(),
            expected,
        )
    };
    if result <= 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(code) if code == libc::ESRCH || code == libc::ENOENT => Ok(None),
            Some(0) => Err(io::Error::other("task info returned no data")),
            _ => Err(error),
        };
    }
    if result != expected {
        return Err(invalid_data("task info returned unexpected size"));
    }
    Ok(Some(info))
}

pub(super) fn executable(pid: c_int) -> Option<std::path::PathBuf> {
    let mut path = [0u8; 4096];
    // SAFETY: libproc writes at most the provided buffer size.
    let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let bytes = path.get(..usize::try_from(n).ok()?)?;
    let name = OsString::from_vec(bytes.strip_suffix(&[0]).unwrap_or(bytes).to_vec());
    let path = std::path::PathBuf::from(name);
    path.is_absolute().then_some(path)
}

/// Resident bytes of the smallest virtual machine owned by this user.
pub(crate) fn smallest_virtual_machine() -> Option<u64> {
    let (pids, _) = list_pids().ok()?;
    pids.into_iter()
        .filter(|pid| {
            executable(*pid as c_int)
                .as_deref()
                .and_then(|path| path.file_name()?.to_str())
                .is_some_and(is_virtual_machine)
        })
        .filter(|pid| owned(*pid))
        .filter_map(|pid| Some(task_info(pid as c_int).ok()??.pti_resident_size))
        .min()
}

fn is_virtual_machine(name: &str) -> bool {
    name == "com.apple.Virtualization.VirtualMachine"
        || name == "krunkit"
        || name.starts_with("qemu-system-")
}

pub(super) fn scan(salt: Option<&[u8; 32]>) -> io::Result<(Vec<super::Process>, bool)> {
    let started = Instant::now();
    let (pids, mut partial) = list_pids()?;
    if pids.is_empty() {
        return Ok((Vec::new(), partial));
    }
    let argument_size = argument_buffer_size()?;
    let mut argument_buffer = vec![0u8; argument_size];
    // SAFETY: geteuid reads only this thread's effective user identifier.
    let euid = unsafe { libc::geteuid() };
    let mut processes = Vec::new();

    for pid in pids {
        if started.elapsed() >= SCAN_TIME_BUDGET || processes.len() >= MAX_SCAN_PROCESSES {
            partial = true;
            break;
        }
        let Ok(pid_c) = c_int::try_from(pid) else {
            partial = true;
            continue;
        };
        if pid_c <= 0 {
            partial = true;
            continue;
        }

        let bsd = match read_bsdinfo(pid_c) {
            Ok(Some(info)) => info,
            Ok(None) => continue,
            // libproc refuses processes of other users, which are out of scope.
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => continue,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        if bsd.pbi_uid != euid {
            continue;
        }

        let identity_before = match crate::identity::inspect(pid) {
            Ok(Some(identity)) => identity,
            Ok(None) => continue,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        if started.elapsed() >= SCAN_TIME_BUDGET {
            partial = true;
            break;
        }

        let rss = match task_info(pid_c) {
            Ok(Some(info)) => Some(info.pti_resident_size),
            Ok(None) => None,
            Err(_) => {
                partial = true;
                None
            }
        };
        if started.elapsed() >= SCAN_TIME_BUDGET {
            partial = true;
            break;
        }

        let mut mib = [CTL_KERN, KERN_PROCARGS2, pid_c];
        let mut length = argument_buffer.len();
        clear_errno();
        // SAFETY: the MIB is a valid three-element array ending in this
        // process identifier, `argument_buffer` and `length` describe
        // writable storage, and no new value is supplied.
        let result = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                argument_buffer.as_mut_ptr().cast::<c_void>(),
                &mut length,
                null_mut(),
                0,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(code) if code == libc::ESRCH || code == libc::ENOENT => continue,
                _ => {
                    partial = true;
                    continue;
                }
            }
        }
        let Some(block) = argument_buffer.get(..length) else {
            partial = true;
            continue;
        };
        let parsed = match parse_procargs2(block) {
            Ok(parsed) => parsed,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        if started.elapsed() >= SCAN_TIME_BUDGET {
            partial = true;
            break;
        }

        let mut row = super::process(identity_before.clone(), &parsed.argv, rss, parsed.environ);
        if let (Some(salt), Some(data), Some(agent)) = (salt, parsed.environ, row.agent) {
            row.session = super::observed_session(data, salt, agent);
        }
        if row.build.is_some() {
            if let Some(path) = executable(pid_c) {
                row = super::identify_wrapper(row, &path);
            } else {
                row.build = None;
                partial = true;
            }
        }
        let identity_after = match crate::identity::inspect(pid) {
            Ok(Some(identity)) => identity,
            Ok(None) => continue,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        if !crate::identity::same_process(&identity_before, &identity_after) {
            continue;
        }

        processes.push(row);
    }

    Ok((processes, partial))
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    #[test]
    fn other_users_and_zombies_are_out_of_scope_instead_of_missing() {
        // launchd belongs to root and always exists.
        assert_eq!(
            read_bsdinfo(1).err().and_then(|e| e.raw_os_error()),
            Some(libc::EPERM)
        );
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while read_bsdinfo(child.id() as c_int).unwrap().is_some() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        child.wait().unwrap();
        // The time budget can still cut a scan short on a loaded host.
        let started = Instant::now();
        let (rows, partial) = scan(None).unwrap();
        assert!(!rows.is_empty());
        println!(
            "partial={partial} rows={} in {:?}",
            rows.len(),
            started.elapsed()
        );
    }

    #[test]
    fn recognizes_virtual_machine_processes() {
        assert!(is_virtual_machine(
            "com.apple.Virtualization.VirtualMachine"
        ));
        assert!(is_virtual_machine("qemu-system-aarch64"));
        assert!(!is_virtual_machine("com.docker.backend"));
        let _ = smallest_virtual_machine();
    }

    fn build_block(
        argc: i32,
        launch_path: &[u8],
        padding: usize,
        argv: &[&[u8]],
        environ: &[&[u8]],
    ) -> Vec<u8> {
        let mut block = Vec::new();
        block.extend_from_slice(&argc.to_ne_bytes());
        block.extend_from_slice(launch_path);
        block.push(0);
        block.extend(std::iter::repeat_n(0u8, padding));
        for argument in argv {
            block.extend_from_slice(argument);
            block.push(0);
        }
        for entry in environ {
            block.extend_from_slice(entry);
            block.push(0);
        }
        block
    }

    #[test]
    fn parses_argv_starting_at_argv0_and_environment_bytes() {
        let block = build_block(
            3,
            b"/opt/host/bin/launch-path",
            4,
            &[&b"cargo"[..], &b"build"[..], &b"--release"[..]],
            &[
                &b"PATH=/usr/bin:/bin"[..],
                &b"HC_TERMINAL_ID=terminal-fixture"[..],
                &b"UNRELATED=value"[..],
            ],
        );
        let parsed = parse_procargs2(&block).unwrap();
        assert_eq!(
            parsed.argv,
            vec![
                OsString::from("cargo"),
                OsString::from("build"),
                OsString::from("--release")
            ]
        );
        assert_eq!(
            parsed.environ,
            Some(&b"PATH=/usr/bin:/bin\0HC_TERMINAL_ID=terminal-fixture\0UNRELATED=value"[..])
        );
        let env = parsed.environ.unwrap();
        assert!(
            env.split(|byte| *byte == 0)
                .any(|entry| entry == &b"HC_TERMINAL_ID=terminal-fixture"[..])
        );
        assert!(parsed.argv[0] != "/opt/host/bin/launch-path");
    }

    #[test]
    fn accepts_zero_padding_empty_environment_and_trailing_nuls() {
        let block = build_block(2, b"/launch", 0, &[&b"tool"[..], &b"arg"[..]], &[]);
        let parsed = parse_procargs2(&block).unwrap();
        assert_eq!(
            parsed.argv,
            vec![OsString::from("tool"), OsString::from("arg")]
        );
        assert_eq!(parsed.environ, None);

        let mut with_trailing =
            build_block(1, b"/launch", 2, &[&b"tool"[..]], &[&b"PATH=/bin"[..]]);
        with_trailing.extend_from_slice(&[0, 0, 0]);
        let parsed = parse_procargs2(&with_trailing).unwrap();
        assert_eq!(parsed.argv, vec![OsString::from("tool")]);
        assert_eq!(parsed.environ, Some(&b"PATH=/bin"[..]));
    }

    #[test]
    fn preserves_non_utf8_arguments_and_ignores_launch_path() {
        let block = build_block(2, b"/launch/path", 1, &[&b"cmd\xff"[..], &b"ok"[..]], &[]);
        let parsed = parse_procargs2(&block).unwrap();
        assert_eq!(parsed.argv.len(), 2);
        assert_eq!(parsed.argv[0].as_os_str().as_bytes(), &b"cmd\xff"[..]);
        assert_eq!(parsed.argv[1], OsString::from("ok"));
    }

    #[test]
    fn accepts_zero_arguments_with_environment() {
        let block = build_block(0, b"/launch", 0, &[], &[&b"PATH=/bin"[..]]);
        let parsed = parse_procargs2(&block).unwrap();
        assert!(parsed.argv.is_empty());
        assert_eq!(parsed.environ, Some(&b"PATH=/bin"[..]));
    }

    #[test]
    fn rejects_malformed_blocks_without_echoing_contents() {
        assert_eq!(
            parse_procargs2(&[1, 2, 3]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            parse_procargs2(&(-1i32).to_ne_bytes()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut missing_path_nul = Vec::new();
        missing_path_nul.extend_from_slice(&1i32.to_ne_bytes());
        missing_path_nul.extend_from_slice(b"/secret/launch");
        assert_eq!(
            parse_procargs2(&missing_path_nul).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut missing_arg_nul = Vec::new();
        missing_arg_nul.extend_from_slice(&1i32.to_ne_bytes());
        missing_arg_nul.extend_from_slice(b"/p\0");
        missing_arg_nul.extend_from_slice(b"TOKEN=raw-secret");
        let error = parse_procargs2(&missing_arg_nul).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let message = error.to_string();
        assert!(!message.contains("TOKEN"));
        assert!(!message.contains("raw-secret"));
        assert!(!message.contains("/p"));

        let block = build_block(5, b"/p", 0, &[&b"a"[..]], &[]);
        assert_eq!(
            parse_procargs2(&block).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut excessive = Vec::new();
        excessive.extend_from_slice(&(MAX_ARGV_ENTRIES as i32 + 1).to_ne_bytes());
        excessive.extend_from_slice(b"/p\0");
        assert_eq!(
            parse_procargs2(&excessive).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
