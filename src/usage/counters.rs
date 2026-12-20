//! Cumulative per-process I/O counters for an already verified member.

pub(super) type Reading = std::collections::BTreeMap<(u32, u64), (u64, u64)>;

#[cfg(any(test, target_os = "macos"))]
pub(super) fn single(value: (u64, u64)) -> Reading {
    Reading::from([((0, 0), value)])
}

pub(super) struct Diff {
    pub read: u64,
    pub written: u64,
    pub partial: bool,
}

#[cfg(test)]
pub(super) fn difference(old: &Reading, new: &Reading) -> Option<(u64, u64)> {
    difference_detail(old, new).map(|diff| (diff.read, diff.written))
}

pub(super) fn difference_detail(old: &Reading, new: &Reading) -> Option<Diff> {
    if old.is_empty() || new.is_empty() {
        return None;
    }
    let mut read = 0u64;
    let mut written = 0u64;
    let mut matched = 0usize;
    for (key, (a, b)) in new {
        let Some((x, y)) = old.get(key) else {
            continue;
        };
        read = read.checked_add(a.checked_sub(*x)?)?;
        written = written.checked_add(b.checked_sub(*y)?)?;
        matched += 1;
    }
    if matched == 0 {
        return None;
    }
    Some(Diff {
        read,
        written,
        partial: matched != old.len() || matched != new.len(),
    })
}

#[cfg(target_os = "linux")]
pub(super) fn read(pid: u32) -> Option<Reading> {
    linux::read(&std::path::PathBuf::from(format!("/proc/{pid}/task")))
}

#[cfg(target_os = "macos")]
pub(super) fn read(pid: u32) -> Option<Reading> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // Darwin writes the full structure at this address, not at a pointer slot.
    let buffer = std::ptr::from_mut(&mut info).cast::<libc::rusage_info_t>();
    // SAFETY: `buffer` points to writable storage sized for RUSAGE_INFO_V2 and
    // `pid` is a nonnegative process identifier after conversion.
    let status = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, buffer) };
    convert_rusage(
        status,
        info.ri_diskio_bytesread,
        info.ri_diskio_byteswritten,
    )
    .map(single)
}

#[cfg(any(test, target_os = "macos"))]
fn convert_rusage(status: libc::c_int, read: u64, write: u64) -> Option<(u64, u64)> {
    (status == 0).then_some((read, write))
}

#[cfg(any(test, target_os = "linux"))]
mod linux {
    pub(super) const MAX_IO_BYTES: usize = 65_536;

    use std::path::Path;
    fn bounded(path: &Path) -> Option<Vec<u8>> {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_IO_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= MAX_IO_BYTES).then_some(bytes)
    }
    fn start(dir: &Path) -> Option<u64> {
        let stat = bounded(&dir.join("stat"))?;
        let n = stat.rsplitn(2, |b| *b == b')').next()?;
        std::str::from_utf8(n)
            .ok()?
            .split_ascii_whitespace()
            .nth(19)?
            .parse()
            .ok()
    }
    // Process-wide /proc/PID/io includes reaped children. Task files
    // isolate individual threads and avoid counting a child again at exit.
    // Skip individual threads that disappear mid-scan rather than discarding
    // the entire process reading.
    pub(super) fn read(dir: &Path) -> Option<super::Reading> {
        let mut result = super::Reading::new();
        for entry in std::fs::read_dir(dir).ok()?.take(257) {
            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            let Some(tid) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            let Some(at) = start(&path) else {
                continue;
            };
            let Some(raw) = bounded(&path.join("io")) else {
                continue;
            };
            let Some(io) = parse_io(&raw) else {
                continue;
            };
            if start(&path) != Some(at) {
                continue;
            }
            if result.insert((tid, at), io).is_some() || result.len() > 256 {
                return None;
            }
        }
        (!result.is_empty()).then_some(result)
    }

    pub(super) fn parse_io(raw: &[u8]) -> Option<(u64, u64)> {
        if raw.len() > MAX_IO_BYTES {
            return None;
        }
        let body = raw.strip_suffix(b"\n").unwrap_or(raw);
        if body.is_empty() {
            return None;
        }
        let mut seen: Vec<&[u8]> = Vec::new();
        let mut rchar = None;
        let mut wchar = None;
        for line in body.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                return None;
            }
            let colon = line.iter().position(|byte| *byte == b':')?;
            let key = &line[..colon];
            if key.is_empty()
                || !key
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            {
                return None;
            }
            if seen.contains(&key) {
                return None;
            }
            seen.push(key);
            let value = std::str::from_utf8(&line[colon + 1..]).ok()?.trim_ascii();
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let number = value.parse::<u64>().ok()?;
            match key {
                b"rchar" => rchar = Some(number),
                b"wchar" => wchar = Some(number),
                _ => {}
            }
        }
        Some((rchar?, wchar?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_sum_uses_stable_thread_intersection_and_monotonic_counters() {
        let d = tempfile::tempdir().unwrap();
        let write = |tid: u32, at: u64, n: u64| {
            let p = d.path().join(tid.to_string());
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("stat"),
                format!("{tid} (x) S {}{at}", "0 ".repeat(18)),
            )
            .unwrap();
            std::fs::write(p.join("io"), format!("rchar: {n}\nwchar: 0\n")).unwrap();
        };
        write(1, 1, 7);
        write(2, 2, 9);
        let old = linux::read(d.path()).unwrap();
        let delta = || difference(&old, &linux::read(d.path()).unwrap());
        let detail = || difference_detail(&old, &linux::read(d.path()).unwrap());
        write(1, 1, 11);
        write(2, 2, 13);
        assert_eq!(delta(), Some((8, 0)));
        assert!(!detail().unwrap().partial);
        // Non-monotonic counter on a stable thread still invalidates the delta.
        write(2, 2, 8);
        assert_eq!(delta(), None);
        // Reused tid with a new start_time is excluded; stable thread (1, 1) still contributes.
        write(2, 3, 14);
        assert_eq!(delta(), Some((4, 0)));
        assert!(detail().unwrap().partial);
        // A newly spawned thread does not discard the existing stable thread delta.
        write(3, 5, 50);
        assert_eq!(delta(), Some((4, 0)));
        assert!(detail().unwrap().partial);
        // Removing thread 2 leaves stable thread (1, 1) intact.
        std::fs::remove_dir_all(d.path().join("2")).unwrap();
        assert_eq!(delta(), Some((4, 0)));
        assert!(detail().unwrap().partial);
        // When no stable (tid, start_time) pairs overlap at all, return None.
        write(1, 9, 20);
        assert_eq!(delta(), None);
    }
    #[test]
    fn parses_linux_logical_bytes_and_ignores_physical_counters() {
        let raw = concat!(
            "rchar: 1048576\n",
            "wchar: 2048\n",
            "syscr: 7\n",
            "syscw: 3\n",
            "read_bytes: 4096\n",
            "write_bytes: 8192\n",
            "cancelled_write_bytes: 0\n",
        );
        assert_eq!(linux::parse_io(raw.as_bytes()), Some((1_048_576, 2_048)));
    }

    #[test]
    fn linux_parser_handles_zero_and_rejects_unknown_inputs() {
        assert_eq!(linux::parse_io(b"rchar: 0\nwchar: 0\n"), Some((0, 0)));
        assert_eq!(linux::parse_io(b"rchar: 0\nwchar: 9\n"), Some((0, 9)));
        assert_eq!(linux::parse_io(b"rchar: 9\nwchar: 0\n"), Some((9, 0)));
        assert_eq!(linux::parse_io(b"rchar: 10\n"), None);
        assert_eq!(linux::parse_io(b"wchar: 10\n"), None);
        assert_eq!(linux::parse_io(b""), None);
        assert_eq!(linux::parse_io(b"\n"), None);
        assert_eq!(linux::parse_io(b"rchar: nope\nwchar: 1\n"), None);
        assert_eq!(linux::parse_io(b"rchar 1\nwchar: 2\n"), None);
        assert_eq!(linux::parse_io(b"rchar: -1\nwchar: 2\n"), None);
        assert_eq!(
            linux::parse_io(b"rchar: 18446744073709551616\nwchar: 2\n"),
            None
        );
        assert_eq!(linux::parse_io(b"rchar: 1 extra\nwchar: 2\n"), None);
        assert_eq!(linux::parse_io(b"rchar: 1\n\nwchar: 2\n"), None);
        assert_eq!(linux::parse_io(b"rchar: 1\nrchar: 2\nwchar: 3\n"), None);
        assert_eq!(linux::parse_io(b"rchar: 1\nwchar: 2\nwchar: 3\n"), None);
        assert_eq!(
            linux::parse_io(b"rchar: 1\nsyscr: 2\nsyscr: 3\nwchar: 4\n"),
            None
        );
        let oversize = vec![b'0'; linux::MAX_IO_BYTES + 1];
        assert_eq!(linux::parse_io(&oversize), None);
    }

    #[test]
    fn converts_apple_rusage_status_and_bytes() {
        assert_eq!(convert_rusage(0, 0, 0), Some((0, 0)));
        assert_eq!(convert_rusage(0, 4096, 0), Some((4096, 0)));
        assert_eq!(convert_rusage(0, 0, 8192), Some((0, 8192)));
        assert_eq!(convert_rusage(0, u64::MAX, 7), Some((u64::MAX, 7)));
        assert_eq!(convert_rusage(-1, 4096, 8192), None);
        assert_eq!(convert_rusage(1, 0, 0), None);
    }
}
