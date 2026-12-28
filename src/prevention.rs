//! Opt-in local prevention. Identities live only in memory.
use crate::{
    changes::{self, Change, Node},
    cooldown::Loops,
    guard::Guard,
    identity::{self, Identity},
    observation,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    thread::JoinHandle,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Observe,
    Guard,
}
#[derive(Debug, Serialize, Deserialize, clap::Subcommand)]
pub enum Command {
    Status,
    Set {
        mode: Mode,
        #[arg(long)]
        yes: bool,
    },
}

const RECENT_WINDOW_MS: u64 = 60_000;
const MAX_RECENT: usize = 512;

pub(crate) type Key = [u8; 32];
pub(crate) fn key(argv: &[OsString], mode: Option<crate::calibration::Mode>) -> Option<Key> {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    let (tool, args) = argv.split_first()?;
    let cwd = std::env::current_dir().ok()?;
    let mut hash = Sha256::new();
    hash.update(b"puffkip.retry.v1");
    hash.update([mode.map_or(0, |m| m as u8 + 1)]);
    for part in [cwd.as_os_str(), tool.as_os_str()]
        .into_iter()
        .chain(args.iter().map(|x| x.as_os_str()))
    {
        let bytes = part.as_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    Some(hash.finalize().into())
}
struct Pending {
    start: u64,
    roots: Vec<Identity>,
    handle: JoinHandle<Option<observation::Scan>>,
}
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct Protection {
    pub(crate) mode: Mode,
    #[serde(skip)]
    pub(crate) path: PathBuf,
    guard: Guard,
    loops: Loops,
    #[serde(skip)]
    pending: Option<Pending>,
    next: u64,
    tracked: Vec<Identity>,
    // Preserve the original live handoff fields and tuple shapes in both directions.
    #[serde(flatten)]
    external: Confirmations,
    #[serde(default)]
    small: Confirmations,
    #[serde(skip)]
    evidence: Option<&'static str>,
    last_key: Option<Key>,
}
impl Protection {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join("prevention.json");
        let mode = match changes::read(&path)? {
            Node::Missing => Mode::Observe,
            Node::File(data) => serde_json::from_slice(&data)?,
            _ => return Err(io::Error::other("invalid prevention setting")),
        };
        Ok(Self {
            mode,
            path,
            ..Default::default()
        })
    }
    pub(crate) fn activate(&mut self, mode: Mode) {
        if mode != self.mode {
            *self = Self {
                mode,
                path: self.path.clone(),
                ..Default::default()
            };
        }
    }
    pub fn enabled(&self) -> bool {
        self.mode == Mode::Guard
    }
    pub fn reason(&self) -> Option<&'static str> {
        self.enabled().then(|| self.guard.reason()).flatten()
    }
    pub fn control(&mut self, cmd: Command, now: u64) -> io::Result<serde_json::Value> {
        if let Command::Set { mode, yes } = cmd {
            if !yes {
                return Err(io::Error::other("confirm with --yes"));
            }
            if self.mode != mode {
                let before = if self.mode == Mode::Observe {
                    Node::Missing
                } else {
                    Node::File(serde_json::to_vec(&self.mode)?)
                };
                let after = if mode == Mode::Observe {
                    Node::Missing
                } else {
                    Node::File(serde_json::to_vec(&mode)?)
                };
                changes::commit(&[Change {
                    path: self.path.clone(),
                    before,
                    after,
                }])?;
                *self = Self {
                    mode,
                    path: self.path.clone(),
                    ..Default::default()
                };
            }
        }
        Ok(self.status(now))
    }
    pub fn status(&self, now: u64) -> serde_json::Value {
        let last = self.last_key.and_then(|k| self.remaining(now, k));
        serde_json::json!({"mode":self.mode,"blocked":self.reason(),"external_evidence":self.evidence,
        "calm_ms":self.guard.calm_ms(),"calm_required_ms":10000,"recent_cooldown":last.map(|(why,ms)|serde_json::json!({"reason":why,"remaining_ms":ms})),
        "action":if self.reason().is_some(){"Let work finish and verify pressure. Unknown readings interrupt calm. To disable extra gates explicitly use puffkip prevention set observe --yes."}else{"Use plan for the exact command and why for a queued request."}})
    }
    pub fn remaining(&self, now: u64, k: Key) -> Option<(&'static str, u64)> {
        self.loops.remaining(now, k)
    }
    pub fn finish(&mut self, now: u64, k: Key, code: i32, oom: bool) {
        if self.enabled() {
            self.loops.finish(now, k, code, oom);
            if self.remaining(now, k).is_some() {
                self.last_key = Some(k);
            }
        }
    }
    pub fn pressure(&mut self, now: u64, cpu: Option<u64>, memory: Option<bool>) {
        if self.enabled() {
            self.guard.pressure(now, cpu, memory);
        }
    }
    fn observe(
        &mut self,
        now: u64,
        seen: Option<Identity>,
        covered: bool,
        inspect: impl Fn(u32) -> io::Result<Option<Identity>>,
    ) {
        let mut sample = None;
        self.evidence = Some("unknown");
        if let Some(id) = seen {
            if self
                .tracked
                .iter()
                .any(|old| old.pid == id.pid && old.boot != id.boot)
            {
                self.guard.external(now, None);
            }
            if !self
                .tracked
                .iter()
                .any(|old| identity::same_process(old, &id))
            {
                self.tracked
                    .retain(|old| !matches!(inspect(old.pid), Ok(None)) && old.pid != id.pid);
                if self.tracked.len() >= 64 {
                    self.guard.external(now, None);
                    return;
                }
                self.tracked.push(id.clone());
            }
            sample = Some((id.pid, id.started));
            self.evidence = Some("observed");
        } else if covered {
            // A partial scan alone never certifies departure. For every previously
            // observed root, verify absence or a different boot/start directly.
            let had_root = !self.tracked.is_empty();
            let mut unavailable = false;
            self.tracked.retain(|id| match inspect(id.pid) {
                Ok(None) => false,
                Ok(Some(other)) => identity::same_process(id, &other),
                Err(_) => {
                    unavailable = true;
                    true
                }
            });
            if self.tracked.is_empty() {
                self.evidence = Some(if had_root {
                    "verified_departure"
                } else {
                    "no_match_in_scope"
                });
                sample = Some((0, 0));
            } else {
                self.evidence = Some(if unavailable {
                    "identity_unavailable"
                } else {
                    "tracked_alive"
                });
            }
        }
        self.guard.external(now, sample);
    }

    fn confirmed(
        &mut self,
        now: u64,
        rows: &[observation::Outside],
        mut record: impl FnMut(&observation::Outside),
    ) {
        self.external.sample(now, rows, false, &mut record);
        self.small.sample(now, rows, true, record);
    }
}
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Confirmations {
    outside: Vec<(Identity, u64, bool)>,
    recent: Vec<(Identity, u64)>,
}
impl Confirmations {
    // Recently recorded identities survive brief scan gaps so intermittent
    // scans do not record one process twice. Entries are keyed by full process
    // identity, bounded in memory, and never exposed or persisted.
    fn prune_recent(&mut self, now: u64) {
        self.recent
            .retain(|(_, at)| now >= *at && now - *at <= RECENT_WINDOW_MS);
    }
    fn remember_recent(&mut self, id: &Identity, now: u64) {
        if let Some(index) = self
            .recent
            .iter()
            .position(|(known, _)| identity::same_process(known, id))
        {
            self.recent[index].1 = now;
            return;
        }
        if self.recent.len() >= MAX_RECENT {
            let mut oldest = 0;
            for index in 1..self.recent.len() {
                if self.recent[index].1 < self.recent[oldest].1 {
                    oldest = index;
                }
            }
            if !self.recent.is_empty() {
                self.recent.remove(oldest);
            }
        }
        self.recent.push((id.clone(), now));
    }
    // Per-root confirmation prevents repeated samples from inflating history.
    // Identities remain in memory. An unavailable scan never proves departure.
    fn sample(
        &mut self,
        now: u64,
        rows: &[observation::Outside],
        small: bool,
        mut record: impl FnMut(&observation::Outside),
    ) {
        self.prune_recent(now);
        let mut next = Vec::new();
        for row in rows.iter().filter(|r| r.small == small) {
            if next
                .iter()
                .any(|(seen, _, _)| identity::same_process(seen, &row.id))
            {
                continue;
            }
            let previous = self
                .outside
                .iter()
                .find(|(id, _, _)| identity::same_process(id, &row.id))
                .map(|entry| (entry.1, entry.2));
            let recent = self
                .recent
                .iter()
                .any(|(id, _)| identity::same_process(id, &row.id));
            let (start, done) = if previous.is_some_and(|(_, done)| done) || recent {
                self.remember_recent(&row.id, now);
                (now, true)
            } else {
                match previous {
                    Some((at, false)) if (1000..=4000).contains(&now.saturating_sub(at)) => {
                        record(row);
                        self.remember_recent(&row.id, now);
                        (now, true)
                    }
                    Some((at, false)) if now >= at && now - at < 1000 => (at, false),
                    _ => (now, false),
                }
            };
            next.push((row.id.clone(), start, done));
        }
        self.outside = next;
    }
}
impl Protection {
    pub fn poll(
        &mut self,
        now: u64,
        roots: Option<Vec<Identity>>,
        record: impl FnMut(&observation::Outside),
    ) {
        if let Some(p) = self.pending.take() {
            if !p.handle.is_finished() {
                self.pending = Some(p);
                return;
            }
            let scan = p.handle.join().ok().flatten();
            let failed = scan.is_none();
            if let Some(rows) = scan
                && roots.as_ref() == Some(&p.roots)
                && now.saturating_sub(p.start) <= 1500
            {
                let (builds, covered) = rows.outside(&p.roots);
                self.confirmed(now, &builds, record);
                // Classification affects reporting, not physical pressure protection.
                let seen = builds.first().map(|b| b.id.clone());
                let missing = !covered && seen.is_none();
                self.observe(now, seen, covered, identity::inspect);
                if missing {
                    self.evidence = Some("scope_unavailable");
                }
            } else {
                self.observe(now, None, false, identity::inspect);
                self.evidence = Some(if failed {
                    "scan_failed"
                } else if roots.as_ref() != Some(&p.roots) {
                    "managed_roots_changed"
                } else {
                    "scan_stale"
                });
            }
        }
        if now < self.next {
            return;
        }
        self.next = now.saturating_add(2000);
        if let Some(roots) = roots
            && let Ok(handle) = std::thread::Builder::new()
                .name("guard-scan".into())
                .spawn(observation::scan)
        {
            self.pending = Some(Pending {
                start: now,
                roots,
                handle,
            });
        } else {
            self.observe(now, None, false, identity::inspect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn root(start: u64) -> Identity {
        Identity {
            pid: 77,
            started: start,
            boot: "fake".into(),
            group: 2,
            parent: 1,
        }
    }
    fn outside_id(pid: u32, boot: &str, started: u64) -> observation::Outside {
        observation::Outside {
            small: false,
            id: Identity {
                pid,
                started,
                boot: boot.into(),
                group: 2,
                parent: 1,
            },
            profile: "cargo".into(),
            agent: "codex",
            rss: Some(1024),
        }
    }
    #[test]
    fn confirmed_dedups_recent_identity_across_scan_gaps() {
        let mut p = Protection::default();
        let row = outside_id(77, "gap-boot", 10);
        let mut recorded = 0;
        p.confirmed(0, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 0);
        p.confirmed(2_000, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);

        // The row disappears for a scan, then returns within the window.
        p.confirmed(4_000, &[], |_| recorded += 1);
        p.confirmed(6_000, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);
        p.confirmed(8_000, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);

        // Continuous observation past the window still does not duplicate.
        p.confirmed(70_000, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);
        // A gap longer than sixty seconds forgets the identity.
        p.confirmed(72_000, &[], |_| recorded += 1);
        p.confirmed(130_001, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);
        p.confirmed(132_001, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 2);
    }
    #[test]
    fn recent_confirmation_window_boundary_is_sixty_seconds() {
        let row = outside_id(77, "window-boot", 10);
        let mut within = Protection::default();
        within.confirmed(0, std::slice::from_ref(&row), |_| {});
        within.confirmed(2_000, std::slice::from_ref(&row), |_| {});
        within.confirmed(2_001, &[], |_| {});
        // Exactly sixty seconds after the record is still deduplicated.
        within.confirmed(62_000, std::slice::from_ref(&row), |_| {
            panic!("duplicate recorded at the inclusive boundary")
        });
        within.confirmed(64_000, std::slice::from_ref(&row), |_| {
            panic!("duplicate confirmed after the inclusive boundary")
        });

        let mut expired = Protection::default();
        let mut recorded = 0;
        expired.confirmed(0, std::slice::from_ref(&row), |_| recorded += 1);
        expired.confirmed(2_000, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);
        expired.confirmed(2_001, &[], |_| recorded += 1);
        // One millisecond beyond sixty seconds starts a new confirmation.
        expired.confirmed(62_001, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);
        expired.confirmed(64_001, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 2);
    }
    #[test]
    fn batch_duplicates_are_ignored_while_reused_pids_and_other_roots_are_distinct() {
        let mut p = Protection::default();
        let first = outside_id(77, "batch-boot", 10);
        let duplicate = first.clone();
        let reused = outside_id(77, "batch-boot", 11);
        let other = outside_id(78, "batch-boot", 10);
        let rows = vec![first, duplicate, reused, other];
        let mut recorded = Vec::new();
        p.confirmed(0, &rows, |row| {
            recorded.push((row.id.pid, row.id.started));
        });
        assert!(recorded.is_empty());
        assert_eq!(p.external.outside.len(), 3);
        p.confirmed(2_000, &rows, |row| {
            recorded.push((row.id.pid, row.id.started));
        });
        assert_eq!(recorded, vec![(77, 10), (77, 11), (78, 10)]);
        assert_eq!(p.external.outside.len(), 3);

        // A recycled PID on another boot is not hidden by the recent cache.
        p.confirmed(4_000, &[], |_| {});
        let recycled = outside_id(77, "other-boot", 10);
        let mut later = 0;
        p.confirmed(6_000, std::slice::from_ref(&recycled), |_| later += 1);
        assert_eq!(later, 0);
        p.confirmed(8_000, &[recycled], |_| later += 1);
        assert_eq!(later, 1);
    }
    #[test]
    fn recently_recorded_identities_are_capped_at_512() {
        let mut p = Protection::default();
        let rows: Vec<_> = (0..=MAX_RECENT)
            .map(|index| outside_id(1_000 + index as u32, "cap-boot", 10 + index as u64))
            .collect();
        let mut recorded = 0;
        p.confirmed(0, &rows, |_| recorded += 1);
        assert_eq!(recorded, 0);
        p.confirmed(2_000, &rows, |_| recorded += 1);
        assert_eq!(recorded, rows.len());
        assert_eq!(p.external.recent.len(), MAX_RECENT);

        // Clear per-scan state while retaining the bounded memory.
        p.confirmed(4_000, &[], |_| recorded += 1);
        // A newer identity remains deduplicated after the gap.
        p.confirmed(6_000, std::slice::from_ref(&rows[1]), |_| recorded += 1);
        assert_eq!(recorded, rows.len());
        // The oldest identity was evicted and must confirm again.
        p.confirmed(8_000, std::slice::from_ref(&rows[0]), |_| recorded += 1);
        assert_eq!(recorded, rows.len());
        p.confirmed(10_000, std::slice::from_ref(&rows[0]), |_| recorded += 1);
        assert_eq!(recorded, rows.len() + 1);
        p.confirmed(12_000, std::slice::from_ref(&rows[1]), |_| recorded += 1);
        assert_eq!(recorded, rows.len() + 1);
        assert_eq!(p.external.recent.len(), MAX_RECENT);
    }
    #[test]
    fn confirmation_window_boundaries_are_preserved() {
        let row = outside_id(77, "boundary-boot", 10);
        let mut p = Protection::default();
        let mut recorded = 0;
        p.confirmed(0, std::slice::from_ref(&row), |_| recorded += 1);
        p.confirmed(999, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 0);
        p.confirmed(1_000, std::slice::from_ref(&row), |_| recorded += 1);
        assert_eq!(recorded, 1);

        let mut at_max = Protection::default();
        let mut max_count = 0;
        at_max.confirmed(100, std::slice::from_ref(&row), |_| max_count += 1);
        at_max.confirmed(4_100, std::slice::from_ref(&row), |_| max_count += 1);
        assert_eq!(max_count, 1);

        let mut too_long = Protection::default();
        let mut long_count = 0;
        too_long.confirmed(100, std::slice::from_ref(&row), |_| long_count += 1);
        too_long.confirmed(4_101, std::slice::from_ref(&row), |_| long_count += 1);
        assert_eq!(long_count, 0);
        too_long.confirmed(5_101, &[row], |_| long_count += 1);
        assert_eq!(long_count, 1);
    }
    #[test]
    fn identities_stay_private_and_status_omits_them() {
        let mut p = Protection::default();
        let secret_boot = "private-boot-marker-9f3a";
        let row = outside_id(4_242, secret_boot, 987_654);
        p.confirmed(0, std::slice::from_ref(&row), |_| {});
        let mut recorded = 0;
        p.confirmed(2_000, &[row], |_| recorded += 1);
        assert_eq!(recorded, 1);
        assert_eq!(p.external.outside.len(), 1);
        assert_eq!(p.external.recent.len(), 1);
        let status = p.status(2_000).to_string();
        assert!(!status.contains(secret_boot));
        assert!(!status.contains("4242"));
        assert!(!status.contains("987654"));
    }
    #[test]
    fn observe_records_once_per_identity_without_closing_admission() {
        let mut p = Protection::default();
        let mut count = 0;
        for (now, start) in [(0, 1), (2000, 1), (4000, 1), (6000, 2), (8000, 2)] {
            let build = observation::Outside {
                small: false,
                id: root(start),
                profile: "cargo".into(),
                agent: "codex",
                rss: Some(1024),
            };
            p.confirmed(now, &[build], |_| count += 1);
            p.observe(now, Some(root(start)), true, |_| Ok(None));
            assert_eq!(p.reason(), None);
        }
        assert_eq!(count, 2);
    }
    #[test]
    fn partial_scan_needs_positive_direct_departure_and_continuous_calm() {
        let mut p = Protection {
            mode: Mode::Guard,
            ..Default::default()
        };
        for ms in [0, 2000] {
            p.observe(ms, Some(root(7)), true, |_| unreachable!());
        }
        assert_eq!(p.reason(), Some("external_build"));
        for ms in (4000..=16000).step_by(2000) {
            p.observe(ms, None, true, |_| Err(io::Error::other("denied")));
        }
        assert_eq!(p.reason(), Some("external_build"));
        assert_eq!(p.evidence, Some("identity_unavailable"));
        p.observe(18000, None, true, |_| Ok(Some(root(7))));
        assert_eq!(p.evidence, Some("tracked_alive"));
        p.observe(20000, None, true, |_| Ok(Some(root(8))));
        assert_eq!(p.evidence, Some("verified_departure"));
        p.observe(22000, None, false, |_| unreachable!());
        for ms in (24000..=32000).step_by(2000) {
            p.observe(ms, None, true, |_| unreachable!());
        }
        assert_eq!(p.reason(), Some("external_build"));
        assert_eq!(p.guard.calm_ms(), 8000);
        p.observe(34000, None, true, |_| unreachable!());
        assert_eq!(p.reason(), None);
    }
    #[test]
    fn second_build_keeps_gate_closed_and_frequent_queries_do_not_extend_calm() {
        let mut p = Protection {
            mode: Mode::Guard,
            ..Default::default()
        };
        let mut second = root(8);
        second.pid += 1;
        for tick in 0..=140 {
            let now = tick * 150;
            if tick % 14 == 0 {
                let seen = match tick {
                    0 | 14 => Some(root(7)),
                    28..=56 => Some(second.clone()),
                    _ => None,
                };
                p.observe(now, seen, true, |_| Ok(None));
            }
            let blocked = (14..140).contains(&tick);
            assert_eq!(
                p.status(now)["blocked"].as_str(),
                blocked.then_some("external_build")
            );
        }
        assert_eq!(p.evidence, Some("no_match_in_scope"));
    }
    #[test]
    fn absent_and_reused_processes_do_not_impersonate_a_confirmed_root() {
        let mut p = Protection {
            mode: Mode::Guard,
            ..Default::default()
        };
        p.observe(0, Some(root(1)), true, |_| unreachable!());
        let mut other = root(1);
        other.boot = "other".into();
        p.observe(2000, Some(other.clone()), true, |_| Ok(None));
        assert_eq!(p.reason(), None);
        p.observe(4000, Some(other), true, |_| unreachable!());
        assert_eq!(p.reason(), Some("external_build"));
        for ms in (6000..=16000).step_by(2000) {
            p.observe(ms, None, true, |_| Ok(None));
        }
        assert_eq!(p.reason(), None);
    }

    #[test]
    fn a_small_sample_cannot_suppress_a_later_external_tree() {
        let mut guard = Protection::default();
        let mut row = outside_id(31, "boot", 1);
        let mut recorded = Vec::new();
        for (t, small) in [
            (0, true),
            (2000, true),
            (4000, false),
            (6000, false),
            (8000, false),
        ] {
            row.small = small;
            guard.confirmed(t, std::slice::from_ref(&row), |b| recorded.push(b.small));
        }
        assert_eq!(recorded, [true, false]);
    }

    #[test]
    fn accepts_previous_handoff_with_live_records() {
        let mut p = Protection::default();
        let rows = [outside_id(33, "boot", 2)];
        p.confirmed(0, &rows, |_| {});
        p.confirmed(2000, &rows, |_| {});
        let mut old = serde_json::to_value(&p).unwrap();
        old.as_object_mut().unwrap().remove("small");
        assert_eq!(old["outside"][0].as_array().unwrap().len(), 3);
        assert_eq!(old["recent"][0].as_array().unwrap().len(), 2);
        let mut recovered: Protection = serde_json::from_value(old).unwrap();
        recovered.confirmed(4000, &rows, |_| panic!("duplicate after upgrade"));
    }
}
