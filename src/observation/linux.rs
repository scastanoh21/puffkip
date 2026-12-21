use super::{Process, agent_name, process};
use std::{
    ffi::OsString,
    fs,
    io::{self, Read},
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::Path,
    time::{Duration, Instant},
};

fn bounded(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(131073).read_to_end(&mut bytes)?;
    if bytes.len() > 131072 {
        return Err(io::Error::other("process record truncated"));
    }
    Ok(bytes)
}

fn resident(status: &[u8]) -> Option<u64> {
    let line = status
        .split(|b| *b == b'\n')
        .find_map(|s| s.strip_prefix(b"VmRSS:"))?;
    let mut fields = std::str::from_utf8(line).ok()?.split_ascii_whitespace();
    let kib = fields.next()?.parse::<u64>().ok()?;
    if fields.next()? != "kB" || fields.next().is_some() {
        return None;
    }
    kib.checked_mul(1024)
}

fn read(root: &Path, pid: u32, salt: Option<&[u8; 32]>) -> io::Result<Option<Process>> {
    use crate::identity::linux::inspect_in;
    let dir = root.join(pid.to_string());
    // SAFETY: geteuid has no preconditions.
    if fs::metadata(&dir)?.uid() != unsafe { libc::geteuid() } {
        return Ok(None);
    }
    let Some(id) = inspect_in(root, pid)? else {
        return Ok(None);
    };
    let bytes = bounded(&dir.join("cmdline"))?;
    let argv: Vec<_> = bytes
        .strip_suffix(&[0])
        .unwrap_or(&bytes)
        .split(|b| *b == 0)
        .map(|s| OsString::from_vec(s.to_vec()))
        .collect();
    let env = if agent_name(&argv).is_some() || super::build_profile(&argv).is_some() {
        bounded(&dir.join("environ")).ok()
    } else {
        None
    };
    let rss = bounded(&dir.join("status")).ok().and_then(|b| resident(&b));
    let mut row = process(id.clone(), &argv, rss, env.as_deref());
    if let (Some(salt), Some(data), Some(agent)) = (salt, env.as_deref(), row.agent) {
        row.session = super::observed_session(data, salt, agent);
    }
    let image = dir.join("exe");
    if row.build.is_some() {
        // Do not guess whether this is a managed shim when procfs hides exe.
        fs::metadata(&image)?;
    }
    let row = super::identify_wrapper(row, &image);
    if inspect_in(root, pid)?.as_ref() != Some(&id) {
        return Err(io::Error::other("process changed"));
    }
    Ok(Some(row))
}

pub(super) fn scan(root: &Path, salt: Option<&[u8; 32]>) -> io::Result<(Vec<Process>, bool)> {
    let start = Instant::now();
    let mut partial = false;
    let mut rows = Vec::new();
    for (n, item) in fs::read_dir(root)?.enumerate() {
        if n >= 4096 || start.elapsed() >= Duration::from_millis(350) {
            partial = true;
            break;
        }
        let Ok(item) = item else {
            partial = true;
            continue;
        };
        let Some(pid) = item
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        match read(root, pid, salt) {
            Ok(Some(p)) => rows.push(p),
            Ok(None) => {}
            Err(_) => partial = true,
        }
    }
    Ok((rows, partial))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::summarize;
    fn fixture(root: &Path, pid: u32, parent: u32, args: &[&str]) {
        let d = root.join(pid.to_string());
        fs::create_dir(&d).unwrap();
        fs::write(
            d.join("stat"),
            format!("{pid} (test) S {parent} {pid} {} 123 0 0", "0 ".repeat(16)),
        )
        .unwrap();
        let image = if matches!(pid, 20 | 21) {
            std::env::current_exe().unwrap()
        } else {
            "/bin/sh".into()
        };
        std::os::unix::fs::symlink(image, d.join("exe")).unwrap();
        fs::write(d.join("cmdline"), args.join("\0")).unwrap();
        fs::write(d.join("status"), b"Name: x\nVmRSS:\t128 kB\n").unwrap();
    }
    #[test]
    fn plan_during_partial_scan_is_not_a_build() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        fs::create_dir_all(root.join("sys/kernel/random")).unwrap();
        fs::write(root.join("sys/kernel/random/boot_id"), "synthetic").unwrap();
        let daemon = std::process::id();
        fixture(root, daemon, 1, &["puffkip", "daemon"]);
        fixture(
            root,
            daemon + 1,
            1,
            &["puffkip", "plan", "--", "pnpm", "exec", "tsc", "-b"],
        );
        fixture(root, daemon + 2, 1, &["puffkip", "plan", "--mib", "32"]);
        // Simulate a transient CLI losing its procfs record mid-read.
        fs::remove_file(root.join((daemon + 2).to_string()).join("cmdline")).unwrap();
        let (rows, partial) = scan(root, None).unwrap();
        assert!(partial);
        let (seen, covered) = super::super::Scan(rows, partial).outside(&[]);
        assert!(covered && seen.is_empty());
    }
    #[test]
    fn concurrent_escapes_and_managed_subtrees() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        fs::create_dir_all(root.join("sys/kernel/random")).unwrap();
        fs::write(root.join("sys/kernel/random/boot_id"), "synthetic").unwrap();
        fixture(root, 10, 1, &["/private/claude", "secret"]);
        fs::write(
            root.join("10/environ"),
            b"HC_TERMINAL_ID=t45\0TOKEN=secret\0",
        )
        .unwrap();
        fixture(root, 20, 10, &["pnpm", "exec", "tsc", "-b"]);

        fixture(
            root,
            11,
            20,
            &["node", "/private/pnpm.cjs", "exec", "tsc", "-b"],
        );
        fixture(root, 12, 11, &["node", "/private/typescript/bin/tsc", "-b"]);
        fixture(root, 13, 1, &["opencode"]);
        fixture(root, 21, 13, &["pnpm", "typecheck"]);

        fixture(root, 14, 21, &["pnpm", "typecheck"]);
        fixture(root, 15, 13, &["pnpm", "exec", "tsc", "--watch"]);
        fixture(root, 16, 1, &["agy"]);
        let (mut lost, _) = scan(root, None).unwrap();
        for r in &mut lost {
            match r.id.pid {
                10 => r.path = "covered",
                11 => r.path = "missing",
                _ => {}
            }
        }
        assert!(
            summarize(lost, &[], false)
                .contains(&"warning=child_path_lost agent=claude".to_owned())
        );
        let (rows, partial) = scan(root, None).unwrap();
        assert!(!partial);
        let mut leader = rows.iter().find(|r| r.id.pid == 11).unwrap().id.clone();
        let second = rows.iter().find(|r| r.id.pid == 14).unwrap().id.clone();
        let both = summarize(
            scan(root, None).unwrap().0,
            &[leader.clone(), second],
            false,
        );
        assert!(both.contains(&"external_builds=0".to_owned()));
        let lines = summarize(rows, &[], partial).join("\n");
        assert!(lines.contains("external_builds=2"), "{lines}");
        assert!(lines.contains("external=tsc rss_bytes=262144 agent=claude"));
        assert!(lines.contains("rss_bytes=131072 agent=opencode"));
        assert!(lines.contains("agent=claude path=unknown herdr=yes"));
        assert!(lines.contains("agent=agy path=unknown herdr=unknown"));
        for value in ["secret", "private", "t45", "TOKEN"] {
            assert!(!lines.contains(value));
        }
        let run = |id| summarize(scan(root, None).unwrap().0, &[id], false).join("\n");
        assert!(run(leader.clone()).contains("external_builds=1"));
        leader.started -= 1;
        assert!(run(leader).contains("external_builds=2"));
        fs::write(root.join("11/cmdline"), vec![1; 131073]).unwrap();
        assert!(scan(root, None).unwrap().1);
    }
    #[test]
    fn rss_never_invents_zero() {
        for value in ["", "VmRSS: 1 MB", "VmRSS: 18446744073709551615 kB"] {
            assert_eq!(resident(value.as_bytes()), None);
        }
    }
}
