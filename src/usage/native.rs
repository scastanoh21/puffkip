//! Metadata only. Collect expensive counters exclusively for known descendants.
use super::{Identity, Row, Rows, owner, same_process};
use std::{
    io,
    time::{Duration, Instant},
};

pub(super) fn scan(roots: &[(u64, Identity)]) -> io::Result<Vec<Row>> {
    let start = Instant::now();
    let mut rows = Rows::new();
    #[cfg(target_os = "linux")]
    let pids = crate::identity::linux::list_pids_in(std::path::Path::new("/proc"))?;
    #[cfg(target_os = "macos")]
    let pids = crate::observation::macos::usage_pids()?;
    if pids.len() > 8192 {
        return Err(io::Error::other("process list truncated"));
    }
    for pid in pids {
        if start.elapsed() > Duration::from_millis(350) {
            return Err(io::Error::other("process scan timeout"));
        }
        if !owned(pid) {
            continue;
        }
        if let Ok(Some(id)) = crate::identity::inspect(pid) {
            rows.insert(
                pid,
                Row {
                    id,
                    rss: None,
                    io: None,
                    cpu_ns: None,
                    private: None,
                    vanished: false,
                },
            );
        }
    }
    let members: Vec<_> = rows
        .values()
        .filter(|row| owner(row, &rows, roots).is_some())
        .map(|r| r.id.pid)
        .collect();
    for pid in members {
        if start.elapsed() > Duration::from_millis(400) {
            if let Some(row) = rows.get_mut(&pid) {
                row.rss = None;
                row.private = None;
                row.cpu_ns = None;
                row.io = None;
                row.vanished = true;
            }
            continue;
        }
        let row = rows.get_mut(&pid).expect("identified member");
        read(row);
        row.io = super::counters::read(pid);
        let stable = matches!(
            crate::identity::inspect(pid),
            Ok(Some(id)) if same_process(&id, &row.id)
        );
        if !stable {
            row.rss = None;
            row.private = None;
            row.cpu_ns = None;
            row.io = None;
            row.vanished = true;
        }
    }
    Ok(rows.into_values().collect())
}

#[cfg(target_os = "macos")]
fn owned(pid: u32) -> bool {
    crate::observation::macos::owned(pid)
}
#[cfg(target_os = "macos")]
fn phys_footprint(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    if pid <= 0 {
        return None;
    }
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // Darwin writes the full structure at this address, not at a pointer slot.
    let buffer = std::ptr::from_mut(&mut info).cast::<libc::rusage_info_t>();
    // SAFETY: `buffer` points to writable storage sized for RUSAGE_INFO_V2 and
    // `pid` is a positive process identifier after conversion.
    let status = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, buffer) };
    convert_phys_footprint(status, info.ri_phys_footprint)
}
#[cfg(any(test, target_os = "macos"))]
fn convert_phys_footprint(status: libc::c_int, footprint: u64) -> Option<u64> {
    (status == 0).then_some(footprint)
}
#[cfg(target_os = "macos")]
fn read(row: &mut Row) {
    if let Some((rss, ns)) = crate::observation::macos::task_usage(row.id.pid) {
        row.rss = Some(rss);
        row.cpu_ns = ns;
    }
    row.private = phys_footprint(row.id.pid);
}

#[cfg(target_os = "linux")]
fn owned(pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == unsafe { libc::geteuid() })
}
#[cfg(target_os = "linux")]
fn read(row: &mut Row) {
    use std::io::Read;
    let dir = std::path::PathBuf::from(format!("/proc/{}", row.id.pid));
    let record = |file: &str| -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        std::fs::File::open(dir.join(file))
            .ok()?
            .take(65537)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= 65536).then_some(bytes)
    };
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    row.cpu_ns = record("stat")
        .and_then(|s| linux::parse_stat_cpu_ticks(row.id.pid, &s))
        .and_then(|n| linux::ticks_to_ns(n, ticks.try_into().ok()?));
    row.rss = record("status").and_then(|s| linux::parse_status_rss(&s));
    row.private = record("smaps_rollup").and_then(|s| linux::parse_private_dirty(&s));
}

#[cfg(any(test, target_os = "linux"))]
mod linux {
    pub(super) fn ticks_to_ns(ticks: u64, hz: u64) -> Option<u64> {
        if hz == 0 {
            return None;
        }
        let ns = u128::from(ticks).checked_mul(1_000_000_000u128)? / u128::from(hz);
        u64::try_from(ns).ok()
    }

    pub(super) fn parse_u64(field: &[u8]) -> Option<u64> {
        std::str::from_utf8(field).ok()?.parse::<u64>().ok()
    }

    pub(super) fn parse_kib(rest: &[u8]) -> Option<u64> {
        let mut fields = rest
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        let value = parse_u64(fields.next()?)?;
        if fields.next()? != b"kB" || fields.next().is_some() {
            return None;
        }
        value.checked_mul(1024)
    }

    pub(super) fn parse_stat_cpu_ticks(expected_pid: u32, raw: &[u8]) -> Option<u64> {
        let open = raw.iter().position(|byte| *byte == b'(')?;
        let close = raw.iter().rposition(|byte| *byte == b')')?;
        if close <= open {
            return None;
        }
        let leading = std::str::from_utf8(&raw[..open]).ok()?.trim();
        if leading.parse::<u32>().ok() != Some(expected_pid) {
            return None;
        }
        let mut utime = None;
        let mut stime = None;
        let fields = raw[close + 1..]
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        for (index, field) in fields.enumerate() {
            if index == 11 {
                utime = Some(parse_u64(field)?);
            } else if index == 12 {
                stime = Some(parse_u64(field)?);
                break;
            }
        }
        utime?.checked_add(stime?)
    }

    pub(super) fn parse_status_rss(raw: &[u8]) -> Option<u64> {
        let mut found = None;
        for line in raw.split(|byte| *byte == b'\n') {
            let Some(rest) = line.strip_prefix(b"VmRSS:") else {
                continue;
            };
            if found.is_some() {
                return None;
            }
            found = Some(parse_kib(rest)?);
        }
        found
    }

    pub(super) fn parse_private_dirty(raw: &[u8]) -> Option<u64> {
        let mut found = None;
        for line in raw.split(|byte| *byte == b'\n') {
            let Some(rest) = line.strip_prefix(b"Private_Dirty:") else {
                continue;
            };
            if found.is_some() {
                return None;
            }
            found = Some(parse_kib(rest)?);
        }
        found
    }

    /// Read `memory.current` from a verified Linux job scope cgroup directory.
    #[allow(dead_code)]
    pub(crate) fn cgroup_memory_current(scope_path: &std::path::Path) -> Option<u64> {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(scope_path.join("memory.current"))
            .ok()?
            .take(65)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > 64 {
            return None;
        }
        let text = std::str::from_utf8(&bytes).ok()?.trim();
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse::<u64>().ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        fn stat_line_with(
            pid: u32,
            comm: &str,
            parent: u32,
            group: u32,
            started: u64,
            utime: &str,
            stime: &str,
        ) -> String {
            let mut fields = vec!["S".to_string(), parent.to_string(), group.to_string()];
            fields.extend((3..11).map(|_| "0".to_string()));
            fields.push(utime.to_string());
            fields.push(stime.to_string());
            fields.extend((13..19).map(|_| "0".to_string()));
            fields.push(started.to_string());
            fields.extend((20..24).map(|_| "0".to_string()));
            format!("{pid} ({comm}) {}", fields.join(" "))
        }

        fn stat_line(
            pid: u32,
            comm: &str,
            parent: u32,
            group: u32,
            started: u64,
            utime: u64,
            stime: u64,
        ) -> String {
            stat_line_with(
                pid,
                comm,
                parent,
                group,
                started,
                &utime.to_string(),
                &stime.to_string(),
            )
        }

        #[test]
        fn ticks_convert_to_nanoseconds_with_limits() {
            assert_eq!(ticks_to_ns(0, 100), Some(0));
            assert_eq!(ticks_to_ns(100, 100), Some(1_000_000_000));
            assert_eq!(ticks_to_ns(1, 64), Some(15_625_000));
            assert_eq!(ticks_to_ns(7, 250), Some(28_000_000));
            assert_eq!(ticks_to_ns(1, 0), None);
            assert_eq!(ticks_to_ns(u64::MAX, 1), None);
        }

        #[test]
        fn parses_stat_cpu_ticks_and_rejects_malformed_records() {
            let raw = stat_line(200, "worker (build) 1)", 100, 200, 999, 12, 7);
            assert_eq!(parse_stat_cpu_ticks(200, raw.as_bytes()), Some(19));
            assert_eq!(parse_stat_cpu_ticks(201, raw.as_bytes()), None);
            assert_eq!(parse_stat_cpu_ticks(200, b"200 (x) S 1"), None);
            let malformed = stat_line_with(200, "x", 1, 200, 999, "bad", "7");
            assert_eq!(parse_stat_cpu_ticks(200, malformed.as_bytes()), None);
            let overflow = stat_line(200, "x", 1, 200, 999, u64::MAX, 1);
            assert_eq!(parse_stat_cpu_ticks(200, overflow.as_bytes()), None);
        }

        #[test]
        fn parses_rss_in_bytes_without_inventing_values() {
            assert_eq!(
                parse_status_rss(b"Name:\tx\nVmRSS:\t   2048 kB\n"),
                Some(2_048 * 1024)
            );
            assert_eq!(parse_status_rss(b"Name:\tx\n"), None);
            assert_eq!(parse_status_rss(b"VmRSS: 1 MB\n"), None);
            assert_eq!(parse_status_rss(b"VmRSS: 18446744073709551615 kB\n"), None);
            assert_eq!(parse_status_rss(b"VmRSS: 1 kB extra\n"), None);
            assert_eq!(parse_status_rss(b"VmRSS: 0 kB\n"), Some(0));
            assert_eq!(parse_status_rss(b"VmRSS: 1 kB\nVmRSS: 2 kB\n"), None);
        }

        #[test]
        fn parses_private_dirty_without_shared_credit() {
            let rollup = concat!(
                "Rss:\t            512 kB\n",
                "Shared_Clean:\t   256 kB\n",
                "Shared_Dirty:\t   128 kB\n",
                "Private_Clean:\t    64 kB\n",
                "Private_Dirty:\t    12 kB\n",
                "Swap:\t             0 kB\n",
            );
            assert_eq!(parse_private_dirty(rollup.as_bytes()), Some(12 * 1024));
            assert_eq!(
                parse_private_dirty(b"Rss: 64 kB\nShared_Clean: 32 kB\n"),
                None
            );
            assert_eq!(parse_private_dirty(b"Private_Dirty: 1 MB\n"), None);
            assert_eq!(
                parse_private_dirty(b"Private_Dirty: 1 kB\nPrivate_Dirty: 2 kB\n"),
                None
            );
        }

        #[test]
        fn reads_scope_cgroup_memory_current_safely() {
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(cgroup_memory_current(dir.path()), None);
            std::fs::write(dir.path().join("memory.current"), "1048576\n").unwrap();
            assert_eq!(cgroup_memory_current(dir.path()), Some(1_048_576));
            std::fs::write(dir.path().join("memory.current"), "0\n").unwrap();
            assert_eq!(cgroup_memory_current(dir.path()), Some(0));
            std::fs::write(dir.path().join("memory.current"), "max\n").unwrap();
            assert_eq!(cgroup_memory_current(dir.path()), None);
            std::fs::write(dir.path().join("memory.current"), "-1\n").unwrap();
            assert_eq!(cgroup_memory_current(dir.path()), None);
            std::fs::write(dir.path().join("memory.current"), "1".repeat(65)).unwrap();
            assert_eq!(cgroup_memory_current(dir.path()), None);
        }
    }
}

#[cfg(test)]
mod macos_tests {
    use super::*;

    #[test]
    fn converts_phys_footprint_status_and_handles_invalid_pids() {
        assert_eq!(convert_phys_footprint(0, 0), Some(0));
        assert_eq!(
            convert_phys_footprint(0, 64 * 1024 * 1024),
            Some(64 * 1024 * 1024)
        );
        assert_eq!(convert_phys_footprint(-1, 4096), None);
        assert_eq!(convert_phys_footprint(1, 4096), None);

        #[cfg(target_os = "macos")]
        {
            assert!(phys_footprint(std::process::id()).is_some_and(|bytes| bytes > 0));
            assert_eq!(phys_footprint(0), None);
            assert_eq!(phys_footprint(u32::MAX), None);
        }
    }
}
