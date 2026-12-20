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
#[derive(Default)]
pub(crate) struct Tracker {
    prev: Rows,
    at: Option<Instant>,
    values: BTreeMap<u64, Usage>,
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
        for (ticket, mut acc) in accums {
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
        self.prev.clear();
        self.values.clear();
        self.at = None;
        self.io.clear();
        self.prev_roots.clear();
    }
    pub fn io(&self, ticket: u64) -> Io {
        if self.at.is_some_and(|at| at.elapsed().as_millis() <= 1500)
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
        self.at.filter(|at| at.elapsed().as_millis() <= 1500)?;
        self.values.get(&ticket)
    }
    pub fn tree(&self, ticket: u64) -> Option<(Instant, Option<u64>)> {
        Some((self.at?, self.get(ticket)?.rss))
    }
    pub fn credit(&self, ticket: u64) -> u64 {
        self.get(ticket).and_then(|u| u.private).unwrap_or(0)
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
        assert_eq!(t.credit(1), 1024);
        assert_eq!(t.credit(2), 512);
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
