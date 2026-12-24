//! In-memory attribution. Each process contributes to at most one reservation.
use crate::identity::{Identity, same_process};
use std::{collections::BTreeMap, thread::JoinHandle, time::Instant};

#[derive(Default, Debug)]
pub(crate) struct Usage {
    root_cpu: Option<u64>,
    root_rss: Option<u64>,
    cpu: Option<u64>,
    rss: Option<u64>,
    private: Option<u64>,
}

mod counters;
mod interval;
mod native;
mod report;
pub(crate) use report::Io;
type Scan = std::io::Result<(Vec<Row>, u64)>;
struct Row {
    id: Identity,
    rss: Option<u64>,
    private: Option<u64>,
    cpu_ns: Option<u64>,
    io: Option<counters::Reading>,
    vanished: bool,
}
type Rows = BTreeMap<u32, Row>;
const MAX_USAGE_AGE_MS: u128 = 1_500;
const MAX_SYNC_SKEW_MS: u64 = 1_000;

#[derive(Default)]
pub(crate) struct Tracker {
    prev: Rows,
    at: Option<Instant>,
    values: BTreeMap<u64, Usage>,
    // Timeline telemetry only. Never feed these maxima into admission or learning.
    pub(crate) peaks: BTreeMap<u64, u64>,
    prev_private: BTreeMap<u64, u64>,
    worker: Option<JoinHandle<Scan>>,
    prev_roots: Vec<(u64, Identity)>,
    io: BTreeMap<u64, Io>,
    scan_us: u64,
    missed: u64,
    sample: u64,
    began: Option<Instant>,
}

fn owner<'a>(mut row: &'a Row, rows: &'a Rows, roots: &[(u64, Identity)]) -> Option<u64> {
    for _ in 0..64 {
        if let Some((ticket, _)) = roots.iter().find(|(_, id)| same_process(id, &row.id)) {
            return Some(*ticket);
        }
        if row.id.parent <= 1 {
            return None;
        }
        let parent = rows.get(&row.id.parent)?;
        if parent.id.boot != row.id.boot || parent.id.started > row.id.started {
            return None;
        }
        row = parent;
    }
    None
}

fn show(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".into(), |n| n.to_string())
}
impl Tracker {
    fn ingest(&mut self, now: Instant, roots: &[(u64, Identity)], rows: Vec<Row>) {
        let mut rows: Rows = rows.into_iter().map(|r| (r.id.pid, r)).collect();
        let delta = self
            .at
            .and_then(|at| now.checked_duration_since(at))
            .map(|d| d.as_nanos())
            .filter(|n| *n > 0 && *n <= 2_000_000_000);
        let interval_ms = delta
            .and_then(|ns| u64::try_from(ns / 1_000_000).ok())
            .filter(|n| *n > 0);
        if self.at.is_some() && interval_ms.is_none() {
            self.missed = self.missed.saturating_add(1);
        }
        self.sample = self.sample.saturating_add(1);
        let counters = interval::compute(&self.prev, &rows, &self.prev_roots, roots);
        self.io = roots
            .iter()
            .map(|(ticket, _)| {
                (
                    *ticket,
                    Io::from_delta(
                        counters.get(ticket).unwrap_or(&interval::Delta::default()),
                        interval_ms,
                        self.sample,
                        self.scan_us,
                        self.missed,
                    ),
                )
            })
            .collect();
        self.prev_roots = roots.to_vec();
        self.prev_private = if interval_ms.is_some() {
            self.values
                .iter()
                .filter_map(|(&ticket, usage)| usage.private.map(|private| (ticket, private)))
                .collect()
        } else {
            BTreeMap::new()
        };
        self.values.clear();
        #[derive(Default)]
        struct Accum {
            usage: Usage,
            cpu_overflow: bool,
            rss_overflow: bool,
            private_unknown: bool,
            has_rss: bool,
        }
        let mut accums: BTreeMap<u64, Accum> = BTreeMap::new();
        for row in rows.values() {
            if row.vanished {
                continue;
            }
            let Some(ticket) = owner(row, &rows, roots) else {
                continue;
            };
            let cpu = (|| {
                let old = self.prev.get(&row.id.pid)?;
                if !same_process(&old.id, &row.id) {
                    return None;
                }
                let ns = row.cpu_ns?.checked_sub(old.cpu_ns?)?;
                u64::try_from(u128::from(ns) * 10000 / delta?).ok()
            })();
            let acc = accums.entry(ticket).or_default();
            if roots
                .iter()
                .any(|(t, id)| *t == ticket && same_process(id, &row.id))
            {
                acc.usage.root_cpu = cpu;
                acc.usage.root_rss = row.rss;
            }
            if let Some(member_cpu) = cpu
                && !acc.cpu_overflow
            {
                match acc.usage.cpu.unwrap_or(0).checked_add(member_cpu) {
                    Some(sum) => acc.usage.cpu = Some(sum),
                    None => {
                        acc.cpu_overflow = true;
                        acc.usage.cpu = None;
                    }
                }
            }
            if let Some(member_rss) = row.rss {
                acc.has_rss = true;
                if !acc.rss_overflow {
                    match acc.usage.rss.unwrap_or(0).checked_add(member_rss) {
                        Some(sum) => acc.usage.rss = Some(sum),
                        None => {
                            acc.rss_overflow = true;
                            acc.usage.rss = None;
                        }
                    }
                }
                if !acc.private_unknown {
                    match row
                        .private
                        .map(|p| p.min(member_rss))
                        .and_then(|p| acc.usage.private.unwrap_or(0).checked_add(p))
                    {
                        Some(sum) => acc.usage.private = Some(sum),
                        None => {
                            acc.private_unknown = true;
                            acc.usage.private = None;
                        }
                    }
                }
            }
        }
        self.peaks
            .retain(|ticket, _| roots.iter().any(|(t, _)| t == ticket));
        for (ticket, mut acc) in accums {
            if let Some(bytes) = acc.usage.rss.filter(|n| *n > 0 && *n <= i64::MAX as u64) {
                let peak = self.peaks.entry(ticket).or_default();
                *peak = (*peak).max(bytes);
            }
            if !acc.has_rss {
                acc.usage.private = None;
            }
            self.values.insert(ticket, acc.usage);
        }
        rows.retain(|_, row| !row.vanished);
        self.prev = rows;
        self.at = Some(now);
    }

    pub fn tick(&mut self, roots: &[(u64, Identity)]) {
        if let Some(handle) = self.worker.take() {
            if !handle.is_finished() {
                self.worker = Some(handle);
                return;
            }
            if let Some(start) = self.began.take()
                && let Ok(Ok((rows, scan_us))) = handle.join()
                && start.elapsed().as_millis() <= 1100
            {
                self.scan_us = scan_us;
                self.ingest(start, roots, rows);
            } else {
                // Do not wipe prev/values/io globally on a transient scan miss;
                // existing readings expire naturally at 1500 ms and the next scan
                // either computes a valid delta or re-baselines cleanly.
                self.missed = self.missed.saturating_add(1);
            }
        }
        if roots.is_empty() {
            self.reset();
            return;
        }
        self.began = Some(Instant::now());
        let roots = roots.to_vec();
        self.worker = std::thread::Builder::new()
            .name("job-usage".into())
            .spawn(move || {
                let started = Instant::now();
                let rows = native::scan(&roots)?;
                Ok((rows, started.elapsed().as_micros() as u64))
            })
            .ok();
        if self.worker.is_none() {
            self.missed = self.missed.saturating_add(1);
        }
    }
    fn reset(&mut self) {
        self.peaks.clear();
        self.prev.clear();
        self.values.clear();
        self.prev_private.clear();
        self.at = None;
        self.io.clear();
        self.prev_roots.clear();
    }
    pub fn io(&self, ticket: u64) -> Io {
        if self
            .at
            .is_some_and(|at| at.elapsed().as_millis() <= MAX_USAGE_AGE_MS)
            && let Some(v) = self.io.get(&ticket)
        {
            return v.clone();
        }
        Io {
            missed_intervals: self.missed,
            ..Io::unknown()
        }
    }
    fn get(&self, ticket: u64) -> Option<&Usage> {
        self.at
            .filter(|at| at.elapsed().as_millis() <= MAX_USAGE_AGE_MS)?;
        self.values.get(&ticket)
    }
    pub fn take_peak(&mut self, ticket: u64) -> Option<u64> {
        self.peaks.remove(&ticket)
    }
    pub fn tree(&self, ticket: u64) -> Option<(Instant, Option<u64>)> {
        Some((self.at?, self.get(ticket)?.rss))
    }
    fn damped_credit(&self, ticket: u64, requested: u64) -> u64 {
        let complete = self
            .io
            .get(&ticket)
            .is_some_and(|io| io.coverage == report::Coverage::Complete);
        if !complete {
            return 0;
        }
        let Some(curr) = self.values.get(&ticket).and_then(|u| u.private) else {
            return 0;
        };
        let Some(&prev) = self.prev_private.get(&ticket) else {
            return 0;
        };
        curr.min(prev).min(requested) / 2
    }
    #[allow(dead_code)]
    pub fn credit(&self, ticket: u64) -> u64 {
        if self
            .at
            .is_none_or(|at| at.elapsed().as_millis() > MAX_USAGE_AGE_MS)
        {
            return 0;
        }
        self.damped_credit(ticket, u64::MAX)
    }
    pub fn credit_synced(
        &self,
        ticket: u64,
        requested: u64,
        host_sample_at: Instant,
        now: Instant,
    ) -> u64 {
        let Some(at) = self.at else {
            return 0;
        };
        let Some(age) = now.checked_duration_since(at) else {
            return 0;
        };
        if age.as_millis() > MAX_USAGE_AGE_MS {
            return 0;
        }
        let skew = if host_sample_at >= at {
            host_sample_at.duration_since(at)
        } else {
            at.duration_since(host_sample_at)
        };
        if skew > std::time::Duration::from_millis(MAX_SYNC_SKEW_MS) {
            return 0;
        }
        self.damped_credit(ticket, requested)
    }
    pub fn diagnostic(&self, ticket: u64) -> String {
        let u = self.get(ticket);
        format!(
            "usage_ticket={ticket} cpu_bp={} rss_bytes={} root_cpu_bp={} root_rss_bytes={} private_bytes={}",
            show(u.and_then(|v| v.cpu)),
            show(u.and_then(|v| v.rss)),
            show(u.and_then(|v| v.root_cpu)),
            show(u.and_then(|v| v.root_rss)),
            show(u.and_then(|v| v.private))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(pid: u32, parent: u32, ns: u64) -> Row {
        Row {
            id: Identity {
                pid,
                parent,
                group: pid,
                boot: "test".into(),
                started: pid.into(),
            },
            io: Some(counters::single((ns, ns))),
            cpu_ns: Some(ns),
            rss: Some(1024),
            private: Some(512),
            vanished: false,
        }
    }
    #[test]
    fn missed_interval_discards_delta_and_rebaselines() {
        let start = Instant::now();
        let mut t = Tracker::default();
        let roots = [(1, row(5, 1, 0).id)];
        for ms in [0, 500, 3000, 3500] {
            t.ingest(
                start + std::time::Duration::from_millis(ms),
                &roots,
                vec![row(5, 1, ms)],
            );
            let data = &t.io[&1];
            assert_eq!(
                data.interval_ms,
                if ms == 500 || ms == 3500 {
                    Some(500)
                } else {
                    None
                }
            );
            assert_eq!(data.read_bytes, data.interval_ms);
            assert_eq!(data.missed_intervals, u64::from(ms >= 3000));
        }
    }
    #[test]
    fn sampled_peak_keeps_distinct_ticket_maxima_through_gaps() {
        let mut t = Tracker::default();
        let roots = [(3, row(5, 1, 0).id), (7, row(8, 5, 0).id)];
        let now = Instant::now();
        t.ingest(now, &roots, vec![row(5, 1, 0), row(6, 5, 0), row(8, 5, 0)]);
        t.ingest(now, &roots, vec![row(5, 1, 0)]);
        t.ingest(now, &roots, vec![]);
        assert_eq!(t.take_peak(3), Some(2048));
        assert_eq!(t.take_peak(3), None);
        assert_eq!(t.take_peak(7), Some(1024));
    }
    #[test]
    fn sampled_peak_ignores_invalid_samples_and_prunes_retired_tickets() {
        let mut t = Tracker::default();
        let roots = [(8, row(5, 1, 0).id)];
        let now = Instant::now();
        for rss in [None, Some(0), Some(u64::MAX)] {
            let mut r = row(5, 1, 0);
            r.rss = rss;
            t.ingest(now, &roots, vec![r]);
            assert_eq!(t.take_peak(8), None);
        }
        t.ingest(now, &roots, vec![row(5, 1, 0)]);
        t.ingest(now, &[], vec![]);
        assert_eq!(t.take_peak(8), None);
        t.ingest(now, &roots, vec![row(5, 1, 0)]);
        t.reset();
        assert_eq!(t.take_peak(8), None);
    }
    #[test]
    fn tree_once_even_across_groups_and_unknown_on_reuse() {
        let mut t = Tracker::default();
        let roots = [(1, row(5, 1, 0).id), (2, row(8, 5, 0).id)];
        let start = Instant::now();
        t.ingest(
            start,
            &roots,
            vec![row(5, 1, 0), row(6, 5, 0), row(8, 5, 0)],
        );
        assert_eq!(t.values[&1].cpu, None);
        // First sample has no previous reading or complete interval coverage.
        assert_eq!(t.credit(1), 0);
        assert_eq!(t.credit(2), 0);
        let now = start + std::time::Duration::from_secs(1);
        t.ingest(
            now,
            &roots,
            vec![row(5, 1, 500_000_000), row(6, 5, 900_000_000), row(8, 5, 1)],
        );
        assert_eq!(t.values[&1].cpu, Some(14000));
        assert_eq!(t.values[&1].root_cpu, Some(5000));
        assert_eq!(t.values[&1].rss, Some(2048));
        assert_eq!(t.values[&2].private, Some(512));
        // Synchronized damped credit is min(curr, prev) / 2.
        assert_eq!(t.credit(1), 512);
        assert_eq!(t.credit(2), 256);
        t.at = Some(Instant::now() - std::time::Duration::from_secs(2));
        assert_eq!(t.credit(1), 0);
        t.at = Some(now);
        let mut reused = row(6, 5, 2_000_000_000);
        reused.id.started += 1;
        reused.private = None;
        t.ingest(
            now + std::time::Duration::from_secs(1),
            &roots,
            vec![row(5, 1, 600_000_000), reused],
        );
        assert_eq!(t.values[&1].cpu, Some(1000));
        assert_eq!(t.values[&1].root_cpu, Some(1000));
        assert_eq!(t.values[&1].private, None);
        assert_eq!(t.credit(1), 0);
    }

    #[test]
    fn synchronized_damped_credit_rejects_stale_partial_missing_prev_and_release_regrow() {
        use std::time::Duration;
        let mut t = Tracker::default();
        let make = |pid: u32, parent: u32, ns: u64, rss: u64, private: u64| Row {
            id: Identity {
                pid,
                parent,
                group: pid,
                boot: "test".into(),
                started: pid.into(),
            },
            io: Some(counters::single((ns, ns))),
            cpu_ns: Some(ns),
            rss: Some(rss),
            private: Some(private),
            vanished: false,
        };
        let roots = [(1, make(5, 1, 0, 4096, 4096).id)];
        let t0 = Instant::now();

        // Sample 0: no previous sample -> credit is 0.
        t.ingest(t0, &roots, vec![make(5, 1, 100, 4096, 4096)]);
        assert_eq!(t.credit_synced(1, 4096, t0, t0), 0);

        // Sample 1 (+500ms): stable 4096 -> min(4096, 4096, 4096) / 2 = 2048.
        let t1 = t0 + Duration::from_millis(500);
        t.ingest(t1, &roots, vec![make(5, 1, 200, 4096, 4096)]);
        assert_eq!(
            t.credit_synced(
                1,
                4096,
                t1 + Duration::from_millis(500),
                t1 + Duration::from_millis(500)
            ),
            2048
        );
        // Capped by requested before damping: min(4096, 4096, 2000) / 2 = 1000.
        assert_eq!(t.credit_synced(1, 2000, t1, t1), 1000);
        // Unsynchronized with host sample (>1000ms skew) -> 0.
        assert_eq!(
            t.credit_synced(
                1,
                4096,
                t1 + Duration::from_millis(1001),
                t1 + Duration::from_millis(1001)
            ),
            0
        );
        // Globally stale (>1500ms old) -> 0.
        assert_eq!(
            t.credit_synced(1, 4096, t1, t1 + Duration::from_millis(1501)),
            0
        );

        // Sample 2 (+1000ms): job releases down to 512 -> min(512, 4096, 4096) / 2 = 256.
        let t2 = t1 + Duration::from_millis(500);
        t.ingest(t2, &roots, vec![make(5, 1, 300, 512, 512)]);
        assert_eq!(t.credit_synced(1, 4096, t2, t2), 256);

        // Sample 3 (+1500ms): job regrows back to 4096 -> still bounded by prev=512 -> 256.
        let t3 = t2 + Duration::from_millis(500);
        t.ingest(t3, &roots, vec![make(5, 1, 400, 4096, 4096)]);
        assert_eq!(t.credit_synced(1, 4096, t3, t3), 256);

        // Sample 4 (+2000ms): second consecutive 4096 confirms stability -> 2048.
        let t4 = t3 + Duration::from_millis(500);
        t.ingest(t4, &roots, vec![make(5, 1, 500, 4096, 4096)]);
        assert_eq!(t.credit_synced(1, 4096, t4, t4), 2048);

        // Sample 5 (+2500ms): partial coverage (vanished child) -> 0.
        let t5 = t4 + Duration::from_millis(500);
        let mut vanished = make(6, 5, 0, 0, 0);
        vanished.rss = None;
        vanished.private = None;
        vanished.cpu_ns = None;
        vanished.io = None;
        vanished.vanished = true;
        t.ingest(t5, &roots, vec![make(5, 1, 600, 4096, 4096), vanished]);
        assert_eq!(t.io[&1].coverage, report::Coverage::Partial);
        assert_eq!(t.credit_synced(1, 4096, t5, t5), 0);

        // Sample 6 (+5500ms, missed interval >2000ms) clears prev_private -> 0.
        let t6 = t5 + Duration::from_millis(3000);
        t.ingest(t6, &roots, vec![make(5, 1, 700, 4096, 4096)]);
        assert_eq!(t.credit_synced(1, 4096, t6, t6), 0);
    }

    #[test]
    fn newly_spawned_and_vanished_children_do_not_poison_cpu_or_healthy_tickets() {
        let mut t = Tracker::default();
        let roots = [(1, row(5, 1, 0).id), (2, row(20, 1, 0).id)];
        let start = Instant::now();
        t.ingest(start, &roots, vec![row(5, 1, 0), row(20, 1, 0)]);
        assert_eq!(t.values[&1].cpu, None);
        assert_eq!(t.values[&2].cpu, None);

        // Ticket 1 spawns a brand-new child (pid 6) and also had a transient child (pid 7)
        // vanish mid-scan. Ticket 1 must keep pid 5's CPU/RSS, and ticket 2 stays complete.
        let mut vanished = row(7, 5, 0);
        vanished.rss = None;
        vanished.private = None;
        vanished.cpu_ns = None;
        vanished.io = None;
        vanished.vanished = true;
        let t1 = start + std::time::Duration::from_secs(1);
        t.ingest(
            t1,
            &roots,
            vec![
                row(5, 1, 400_000_000),
                row(6, 5, 900_000_000),
                vanished,
                row(20, 1, 250_000_000),
            ],
        );
        assert_eq!(t.values[&1].cpu, Some(4000));
        assert_eq!(t.values[&1].root_cpu, Some(4000));
        assert_eq!(t.values[&1].rss, Some(2048));
        assert_eq!(t.values[&1].private, Some(1024));
        assert_eq!(t.io[&1].coverage, report::Coverage::Partial);
        assert_eq!(t.values[&2].cpu, Some(2500));
        assert_eq!(t.values[&2].rss, Some(1024));
        assert_eq!(t.io[&2].coverage, report::Coverage::Complete);
        assert_eq!(t.missed, 0);
        // Vanished pid 7 must not persist in prev.
        assert!(!t.prev.contains_key(&7));
    }

    #[test]
    fn real_ephemeral_child_churn_does_not_reset_concurrent_stable_job() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::Duration;

        struct Guard(std::process::Child);
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe {
                    libc::killpg(self.0.id() as libc::pid_t, libc::SIGKILL);
                }
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let stable = Guard(
            Command::new("/bin/sh")
                .args(["-c", "sleep 30"])
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let bin = if std::path::Path::new("/usr/bin/true").exists() {
            "/usr/bin/true"
        } else {
            "/bin/true"
        };
        let churn = Guard(
            Command::new("/bin/sh")
                .args(["-c", &format!("while true; do {bin} & {bin} & wait; done")])
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );

        let stable_id = crate::identity::inspect(stable.0.id()).unwrap().unwrap();
        let churn_id = crate::identity::inspect(churn.0.id()).unwrap().unwrap();
        let roots = [(1, stable_id), (2, churn_id)];

        let mut tracker = Tracker::default();
        let mut stable_valid = 0u32;
        let mut churn_valid = 0u32;
        let mut last_sample = 0u64;

        for _ in 0..8 {
            tracker.tick(&roots);
            std::thread::sleep(Duration::from_millis(250));
            tracker.tick(&roots);
            if tracker.sample > last_sample {
                last_sample = tracker.sample;
                assert_eq!(tracker.missed, 0);
                if let Some((_, Some(rss))) = tracker.tree(1)
                    && rss > 0
                {
                    stable_valid += 1;
                }
                if let Some((_, Some(rss))) = tracker.tree(2)
                    && rss > 0
                {
                    churn_valid += 1;
                }
            }
            if stable_valid >= 4 && churn_valid >= 4 {
                break;
            }
        }

        assert!(stable_valid >= 4, "stable_valid={stable_valid}");
        assert!(churn_valid >= 4, "churn_valid={churn_valid}");
        assert_eq!(tracker.missed, 0);
        assert_eq!(tracker.io(1).coverage, report::Coverage::Complete);
    }
}
