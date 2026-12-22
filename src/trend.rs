//! Queue health per day, or per version and policy, over retained history.
//!
//! The daemon marks every change of version or policy in `epochs`. Together
//! with the timeline that every job already writes, normal use shows whether
//! a change helped and no separate measuring period is needed. The report is
//! aggregate-only: no ticket, path, project or raw database text leaves it.

use crate::database::err;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_EPOCHS: i64 = 512;
const DAY_MS: i64 = 86_400_000;
const EPOCHS: &str = "CREATE TABLE IF NOT EXISTS epochs(\
    seq INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, version TEXT NOT NULL, policy TEXT NOT NULL)";
/// Jobs a period needs before it supports a finding.
const MIN_JOBS: u64 = 20;

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// One row per local calendar day.
    Day,
    /// One row per daemon version and policy.
    Policy,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|age| i64::try_from(age.as_millis()).ok())
        .unwrap_or(0)
}

/// Remember the version and policy in force. Repeated values are ignored.
pub(crate) fn mark(c: &Connection, version: &str, policy: &Value) -> io::Result<()> {
    mark_at(c, now_ms(), version, policy)
}

fn mark_at(c: &Connection, at_ms: i64, version: &str, policy: &Value) -> io::Result<()> {
    let policy = policy.to_string();
    c.execute_batch(EPOCHS).map_err(err)?;
    c.execute(
        "INSERT INTO epochs(at_ms,version,policy) SELECT ?1,?2,?3 WHERE NOT EXISTS(\
         SELECT 1 FROM (SELECT version,policy FROM epochs ORDER BY seq DESC LIMIT 1) \
         WHERE version=?2 AND policy=?3)",
        params![at_ms, version, policy],
    )
    .map_err(err)?;
    c.execute(
        "DELETE FROM epochs WHERE seq NOT IN (SELECT seq FROM epochs ORDER BY seq DESC LIMIT ?1)",
        [MAX_EPOCHS],
    )
    .map_err(err)?;
    Ok(())
}

/// Build the report for the last `days` days.
pub fn report(days: u32, by: By) -> io::Result<Value> {
    let mut c = crate::database::reader()?;
    let snapshot = c.transaction().map_err(err)?;
    let value = load(&snapshot, days, by, now_ms())?;
    snapshot.rollback().map_err(err)?;
    Ok(value)
}

struct Ticket {
    queued: i64,
    started: Option<i64>,
    /// End of the wait: start, cancellation or the time of the report.
    waited_until: i64,
    /// End of the run, or the time of the report while it runs.
    ran_until: Option<i64>,
    reserved: Option<u64>,
    peak: Option<u64>,
    /// Times when memory became, or stopped being, the reason to wait.
    memory: Vec<(i64, bool)>,
}

#[derive(Default)]
struct Period {
    label: String,
    policy: Option<Value>,
    from: i64,
    to: i64,
    jobs: u64,
    started: u64,
    waits: Vec<i64>,
    ratios: Vec<i64>,
    under: u64,
    external: u64,
    uncertain: u64,
    run_ms: i64,
    busy_ms: i64,
    parallel_ms: i64,
    idle_ms: i64,
    idle_memory_ms: i64,
}

fn table(c: &Connection, name: &str) -> io::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )
    .map_err(err)
}

fn load(c: &Connection, days: u32, by: By, now: i64) -> io::Result<Value> {
    let since = day_start(now.saturating_sub(i64::from(days.saturating_sub(1)) * DAY_MS));
    let tickets = if table(c, "timeline")? {
        tickets(c, since, now)?
    } else {
        Vec::new()
    };
    let mut periods = match by {
        By::Day => by_day(since, now),
        By::Policy => by_policy(c, since, now)?,
    };
    for ticket in &tickets {
        count(&mut periods, ticket);
    }
    sweep(&mut periods, &tickets);
    seconds(c, "SELECT created FROM external_incidents", |at| {
        if let Some(p) = find(&mut periods, at) {
            p.external += 1
        }
    });
    seconds(
        c,
        "SELECT created FROM incidents WHERE kind='uncertain' AND created IS NOT NULL",
        |at| {
            if let Some(p) = find(&mut periods, at) {
                p.uncertain += 1
            }
        },
    );
    periods.retain(|p| p.jobs > 0 || p.external > 0 || p.run_ms > 0);
    let findings = periods
        .iter()
        .rev()
        .find(|p| p.jobs >= MIN_JOBS)
        .map(findings)
        .unwrap_or_default();
    Ok(json!({
        "days": days,
        "by": match by { By::Day => "day", By::Policy => "policy" },
        "periods": periods.into_iter().map(Period::json).collect::<Vec<_>>(),
        "findings": findings,
    }))
}

/// Feed each Unix time in seconds of a query as milliseconds. A missing table
/// means that nothing was recorded.
fn seconds(c: &Connection, query: &str, mut each: impl FnMut(i64)) {
    let Ok(mut statement) = c.prepare(query) else {
        return;
    };
    let Ok(rows) = statement.query_map([], |r| r.get::<_, i64>(0)) else {
        return;
    };
    for at in rows.flatten() {
        each(at.saturating_mul(1000));
    }
}

fn tickets(c: &Connection, since: i64, now: i64) -> io::Result<Vec<Ticket>> {
    let mut memory: BTreeMap<i64, Vec<(i64, bool)>> = BTreeMap::new();
    if table(c, "wait_log")? {
        let mut statement = c
            .prepare(
                "SELECT ticket,at_ms,reason='memory' FROM wait_log \
                 WHERE at_ms IS NOT NULL AND reason IS NOT NULL ORDER BY ticket,rowid",
            )
            .map_err(err)?;
        let rows = statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(err)?;
        for row in rows {
            let (ticket, at, blocked): (i64, i64, bool) = row.map_err(err)?;
            memory.entry(ticket).or_default().push((at, blocked));
        }
    }
    let peak = if crate::timeline::has_peak_column(c)? {
        "timeline.peak_rss_bytes"
    } else {
        "NULL"
    };
    let mut statement = c
        .prepare(&format!(
            "SELECT timeline.ticket,queued_ms,started_ms,ended_ms,phase,\
             CAST(bytes AS INTEGER),{peak} FROM timeline JOIN jobs USING(ticket) \
             WHERE queued_ms IS NOT NULL AND (queued_ms>=?1 OR ended_ms IS NULL OR ended_ms>?1)"
        ))
        .map_err(err)?;
    let mut rows = statement.query([since]).map_err(err)?;
    let mut list = Vec::new();
    while let Some(row) = rows.next().map_err(err)? {
        let id: i64 = row.get(0).map_err(err)?;
        let queued: i64 = row.get(1).map_err(err)?;
        let started: Option<i64> = row.get(2).map_err(err)?;
        let ended: Option<i64> = row.get(3).map_err(err)?;
        let phase: String = row.get(4).map_err(err)?;
        // A job that is neither live nor closed has no known end.
        let live = matches!(phase.as_str(), "queued" | "running" | "uncertain");
        let Some(end) = ended.or_else(|| live.then_some(now)) else {
            continue;
        };
        let end = end.max(queued);
        let bytes = |index| -> io::Result<Option<u64>> {
            let value: Option<i64> = row.get(index).map_err(err)?;
            Ok(value.and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0))
        };
        list.push(Ticket {
            queued,
            started,
            waited_until: started.unwrap_or(end).max(queued),
            ran_until: started.map(|at| end.max(at)),
            reserved: bytes(5)?,
            peak: bytes(6)?,
            memory: memory.remove(&id).unwrap_or_default(),
        });
    }
    Ok(list)
}

fn local(ms: i64) -> libc::tm {
    let seconds = ms.div_euclid(1000) as libc::time_t;
    // SAFETY: localtime_r fills the zeroed writable value it is given.
    unsafe {
        let mut out: libc::tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut out);
        out
    }
}

/// Local midnight, `offset` days after the day that contains `ms`.
fn midnight(ms: i64, offset: i32) -> i64 {
    let mut day = local(ms);
    day.tm_hour = 0;
    day.tm_min = 0;
    day.tm_sec = 0;
    day.tm_mday += offset;
    day.tm_isdst = -1;
    // SAFETY: mktime normalizes the initialized value it is given.
    let seconds = unsafe { libc::mktime(&mut day) };
    seconds as i64 * 1000
}

fn day_start(ms: i64) -> i64 {
    midnight(ms, 0)
}

fn stamp(ms: i64) -> String {
    let t = local(ms);
    format!(
        "{:04}-{:02}-{:02}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday
    )
}

fn by_day(since: i64, now: i64) -> Vec<Period> {
    let mut periods = Vec::new();
    let mut from = since;
    while from <= now && periods.len() < 400 {
        let next = midnight(from, 1);
        if next <= from {
            break;
        }
        periods.push(Period {
            label: stamp(from),
            from,
            to: next.min(now + 1),
            ..Default::default()
        });
        from = next;
    }
    periods
}

fn by_policy(c: &Connection, since: i64, now: i64) -> io::Result<Vec<Period>> {
    let mut periods = vec![Period {
        label: "before records".into(),
        from: since,
        to: now + 1,
        ..Default::default()
    }];
    if !table(c, "epochs")? {
        return Ok(periods);
    }
    let mut statement = c
        .prepare("SELECT at_ms,version,policy FROM epochs WHERE at_ms<=?1 ORDER BY seq")
        .map_err(err)?;
    let mut rows = statement.query([now]).map_err(err)?;
    while let Some(row) = rows.next().map_err(err)? {
        let at: i64 = row.get(0).map_err(err)?;
        let version: String = row.get(1).map_err(err)?;
        let policy: String = row.get(2).map_err(err)?;
        let from = at.max(periods.last().map_or(since, |p| p.from));
        if let Some(last) = periods.last_mut() {
            last.to = from;
        }
        periods.push(Period {
            label: format!("{} {}", stamp(at), safe(&version)),
            policy: serde_json::from_str(&policy).ok(),
            from,
            to: now + 1,
            ..Default::default()
        });
    }
    periods.retain(|p| p.to > p.from);
    Ok(periods)
}

fn safe(version: &str) -> String {
    version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        .take(24)
        .collect()
}

fn find(periods: &mut [Period], at: i64) -> Option<&mut Period> {
    periods.iter_mut().find(|p| p.from <= at && at < p.to)
}

fn count(periods: &mut [Period], ticket: &Ticket) {
    let Some(p) = find(periods, ticket.queued) else {
        return;
    };
    p.jobs += 1;
    p.started += u64::from(ticket.started.is_some());
    p.waits.push(ticket.waited_until - ticket.queued);
    if let (Some(reserved), Some(peak)) = (ticket.reserved, ticket.peak) {
        p.under += u64::from(peak > reserved);
        p.ratios
            .push((u128::from(reserved) * 100 / u128::from(peak)).min(1 << 40) as i64);
    }
}

/// Walk all changes in time order and add each stretch to its period.
fn sweep(periods: &mut [Period], tickets: &[Ticket]) {
    // Changes to the number of running, waiting and memory-blocked jobs.
    let mut changes: Vec<(i64, [i64; 3])> = Vec::new();
    for p in periods.iter() {
        changes.push((p.from, [0; 3]));
        changes.push((p.to, [0; 3]));
    }
    for t in tickets {
        changes.push((t.queued, [0, 1, 0]));
        changes.push((t.waited_until, [0, -1, 0]));
        if let (Some(from), Some(to)) = (t.started, t.ran_until) {
            changes.push((from, [1, 0, 0]));
            changes.push((to, [-1, 0, 0]));
        }
        let mut blocked = false;
        for &(at, memory) in &t.memory {
            if memory != blocked {
                let at = at.clamp(t.queued, t.waited_until);
                changes.push((at, [0, 0, if memory { 1 } else { -1 }]));
                blocked = memory;
            }
        }
        if blocked {
            changes.push((t.waited_until, [0, 0, -1]));
        }
    }
    changes.sort_unstable_by_key(|(at, _)| *at);
    let mut now = [0i64; 3];
    let mut index = 0;
    for pair in 0..changes.len() {
        let (at, change) = changes[pair];
        for (value, delta) in now.iter_mut().zip(change) {
            *value += delta;
        }
        let Some((next, _)) = changes.get(pair + 1) else {
            break;
        };
        let span = next - at;
        while index < periods.len() && periods[index].to <= at {
            index += 1;
        }
        let Some(p) = periods.get_mut(index) else {
            break;
        };
        if span == 0 || at < p.from {
            continue;
        }
        let [running, waiting, memory] = now;
        p.run_ms += running * span;
        if running > 0 {
            p.busy_ms += span;
        }
        if running > 1 {
            p.parallel_ms += span;
        }
        if running == 0 && waiting > 0 {
            p.idle_ms += span;
            if memory > 0 {
                p.idle_memory_ms += span;
            }
        }
    }
}

fn percentile(sorted: &[i64], rank: usize) -> Option<i64> {
    let index = (sorted.len() * rank).div_ceil(100).checked_sub(1)?;
    sorted.get(index).copied()
}

impl Period {
    fn ratio(&self) -> Option<f64> {
        let mut ratios = self.ratios.clone();
        ratios.sort_unstable();
        Some(percentile(&ratios, 50)? as f64 / 100.0)
    }
    fn json(mut self) -> Value {
        self.waits.sort_unstable();
        json!({
            "label": self.label,
            "policy": self.policy,
            "from_ms": self.from,
            "to_ms": self.to,
            "jobs": self.jobs,
            "never_started": self.jobs - self.started,
            "wait_ms": {
                "total": self.waits.iter().sum::<i64>(),
                "p50": percentile(&self.waits, 50),
                "p95": percentile(&self.waits, 95),
            },
            "run_ms": self.run_ms,
            "busy_ms": self.busy_ms,
            "parallel_ms": self.parallel_ms,
            "idle_while_waiting_ms": self.idle_ms,
            "idle_behind_memory_ms": self.idle_memory_ms,
            "reserved_to_peak_median": self.ratio(),
            "measured_peaks": self.ratios.len(),
            "under_reserved": self.under,
            "external_builds": self.external,
            "uncertain": self.uncertain,
        })
    }
}

/// Actionable observations for one period with enough jobs.
fn findings(p: &Period) -> Vec<String> {
    let mut list = Vec::new();
    let hours = |ms: i64| ms as f64 / 3_600_000.0;
    let span_days = ((p.to - p.from) as f64 / DAY_MS as f64).max(1.0);
    if p.idle_memory_ms as f64 / span_days > 1_800_000.0 {
        list.push(format!(
            "{}: the host was idle for {:.1} h while jobs waited for memory. Check what else uses memory and which jobs reserve far above their peak.",
            p.label,
            hours(p.idle_memory_ms)
        ));
    }
    if p.external * 5 > p.jobs {
        list.push(format!(
            "{}: {} builds ran outside the queue next to {} queued jobs. Run puffkip doctor for the agents that miss the shims.",
            p.label, p.external, p.jobs
        ));
    }
    let measured = p.ratios.len() as u64;
    if measured >= MIN_JOBS && p.under * 20 > measured {
        list.push(format!(
            "{}: {} of {} measured jobs used more than they reserved. Keep the memory margin until learning catches up.",
            p.label, p.under, measured
        ));
    } else if measured >= MIN_JOBS && p.ratio().is_some_and(|ratio| ratio > 2.5) {
        list.push(format!(
            "{}: half of the jobs reserved over {:.1} times their peak. Check puffkip learning explain.",
            p.label,
            p.ratio().unwrap_or_default()
        ));
    }
    if (p.jobs - p.started) * 10 > p.jobs {
        list.push(format!(
            "{}: {} of {} jobs never started. Check puffkip performance for the cancellation reasons.",
            p.label,
            p.jobs - p.started,
            p.jobs
        ));
    }
    list
}

fn short(ms: i64) -> String {
    let seconds = ms / 1000;
    if seconds < 100 {
        format!("{seconds}s")
    } else if seconds < 6000 {
        format!("{}m", seconds / 60)
    } else {
        format!("{:.1}h", ms as f64 / 3_600_000.0)
    }
}

/// Plain text table for the command line.
pub fn lines(value: &Value) -> Vec<String> {
    let mut out = vec![format!(
        "Trend: last {} days by {}",
        value["days"],
        value["by"].as_str().unwrap_or("day")
    )];
    let periods = value["periods"].as_array().map_or(&[][..], Vec::as_slice);
    if periods.is_empty() {
        out.push("No jobs in this range yet.".into());
        return out;
    }
    let row = |cells: [String; 11]| {
        let mut line = format!("{:<22}", cells[0]);
        for (cell, width) in cells[1..].iter().zip([5, 5, 6, 6, 6, 6, 6, 6, 5, 5]) {
            line.push_str(&format!(" {cell:>width$}"));
        }
        line
    };
    out.push(row([
        "PERIOD", "JOBS", "LOST", "RUN", "WAIT", "P50", "P95", "2+", "IDLE", "R/P", "EXT",
    ]
    .map(String::from)));
    for p in periods {
        let time = |v: &Value| v.as_i64().map_or("-".into(), short);
        out.push(row([
            p["label"].as_str().unwrap_or("-").into(),
            p["jobs"].to_string(),
            p["never_started"].to_string(),
            time(&p["run_ms"]),
            time(&p["wait_ms"]["total"]),
            time(&p["wait_ms"]["p50"]),
            time(&p["wait_ms"]["p95"]),
            time(&p["parallel_ms"]),
            time(&p["idle_while_waiting_ms"]),
            p["reserved_to_peak_median"]
                .as_f64()
                .map_or("-".into(), |v| format!("{v:.1}")),
            p["external_builds"].to_string(),
        ]));
    }
    out.push(String::new());
    out.push(
        "LOST never started · 2+ two or more jobs at once · IDLE nothing ran while jobs waited"
            .into(),
    );
    out.push("R/P median reservation over measured peak · EXT builds outside the queue".into());
    for p in periods {
        if let Some(policy) = p["policy"].as_object() {
            out.push(format!(
                "{} · {}",
                p["label"].as_str().unwrap_or("-"),
                describe(policy)
            ));
        }
    }
    for finding in value["findings"].as_array().into_iter().flatten() {
        out.push(format!("→ {}", finding.as_str().unwrap_or_default()));
    }
    out
}

fn describe(policy: &serde_json::Map<String, Value>) -> String {
    let config = &policy["policy"];
    let number = |v: &Value| v.as_u64().map_or("-".into(), |n| n.to_string());
    let mut parts = vec![
        if config["adaptive"] == true {
            format!("adaptive up to {}", number(&config["max_active"]))
        } else {
            "serial".into()
        },
        format!("backfill {} MiB", number(&config["backfill_mib"])),
        format!("passes {}", number(&config["max_bypasses"])),
    ];
    if config["fairness"].is_object() {
        parts.push(format!(
            "fair, aging {} s",
            number(&config["fairness"]["aging_seconds"])
        ));
    }
    for key in ["learning", "prevention"] {
        if let Some(mode) = policy.get(key).and_then(Value::as_str) {
            parts.push(format!("{key} {}", safe(mode)));
        }
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: i64 = 1 << 20;
    const T: i64 = 1_797_800_000_000;

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::database::SCHEMA).unwrap();
        crate::timeline::migrate(&c).unwrap();
        c
    }
    #[allow(clippy::too_many_arguments)]
    fn job(
        c: &Connection,
        ticket: i64,
        phase: &str,
        times: (i64, Option<i64>, Option<i64>),
        mib: (i64, Option<i64>),
    ) {
        c.execute(
            "INSERT INTO jobs(ticket,phase,bytes,data,recovered) VALUES(?1,?2,?3,'{}',0)",
            params![ticket, phase, (mib.0 * MIB).to_string()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO timeline(ticket,queued_ms,started_ms,ended_ms,peak_rss_bytes) VALUES(?1,?2,?3,?4,?5)",
            params![ticket, times.0, times.1, times.2, mib.1.map(|m| m * MIB)],
        )
        .unwrap();
    }
    fn wait(c: &Connection, ticket: i64, at: i64, reason: &str) {
        c.execute(
            "INSERT INTO wait_log VALUES(?1,?2,?3)",
            params![ticket, at, reason],
        )
        .unwrap();
    }

    #[test]
    fn epochs_split_history_and_measure_idle_waits() {
        let c = fixture();
        let old = json!({"policy":{"adaptive":true,"max_active":2,"backfill_mib":256,"max_bypasses":2},"learning":"apply"});
        let new = json!({"policy":{"adaptive":true,"max_active":2,"backfill_mib":2560,"max_bypasses":2,"fairness":{"max_passes":2,"aging_seconds":600}},"learning":"apply"});
        mark_at(&c, T, "0.21.0", &old).unwrap();
        mark_at(&c, T + 5, "0.21.0", &old).unwrap();
        mark_at(&c, T + 100_000, "0.22.0", &new).unwrap();
        // Waits 40 s for memory on an idle host, then runs for 20 s.
        job(
            &c,
            1,
            "finished",
            (T + 10_000, Some(T + 50_000), Some(T + 70_000)),
            (4096, Some(1024)),
        );
        wait(&c, 1, T + 10_000, "memory");
        // Overlaps ticket 1 for 10 s and used more than it reserved.
        job(
            &c,
            2,
            "finished",
            (T + 60_000, Some(T + 60_000), Some(T + 80_000)),
            (512, Some(600)),
        );
        // Second epoch: cancelled after 30 s behind pressure.
        job(
            &c,
            3,
            "cancelled",
            (T + 110_000, None, Some(T + 140_000)),
            (512, None),
        );
        wait(&c, 3, T + 110_000, "pressure");
        // Still running at the time of the report.
        job(
            &c,
            4,
            "running",
            (T + 150_000, Some(T + 151_000), None),
            (512, None),
        );
        crate::external::record(&c, "codex", "tsc", None).unwrap();
        c.execute(
            "UPDATE external_incidents SET created=?1",
            [(T + 20_000) / 1000],
        )
        .unwrap();
        let value = load(&c, 1, By::Policy, T + 160_000).unwrap();
        let periods = value["periods"].as_array().unwrap();
        assert_eq!(periods.len(), 2, "{value}");
        let (first, second) = (&periods[0], &periods[1]);
        assert!(first["label"].as_str().unwrap().ends_with("0.21.0"));
        assert_eq!(first["jobs"], 2);
        assert_eq!(first["run_ms"], 40_000);
        assert_eq!(first["busy_ms"], 30_000);
        assert_eq!(first["parallel_ms"], 10_000);
        assert_eq!(first["idle_while_waiting_ms"], 40_000);
        assert_eq!(first["idle_behind_memory_ms"], 40_000);
        assert_eq!(first["wait_ms"]["p95"], 40_000);
        assert_eq!(first["under_reserved"], 1);
        assert_eq!(first["external_builds"], 1);
        assert_eq!(second["jobs"], 2);
        assert_eq!(second["never_started"], 1);
        assert_eq!(second["run_ms"], 9_000);
        assert_eq!(second["idle_while_waiting_ms"], 31_000);
        assert_eq!(second["idle_behind_memory_ms"], 0);
        assert_eq!(second["reserved_to_peak_median"], Value::Null);
        let text = lines(&value).join("\n");
        assert!(text.contains("backfill 2560 MiB · passes 2 · fair, aging 600 s · learning apply"));
        assert!(value["findings"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_job_across_midnight_is_shared_between_days() {
        let c = fixture();
        let midnight_ms = day_start(T);
        job(
            &c,
            1,
            "finished",
            (
                midnight_ms - 5_000,
                Some(midnight_ms - 4_000),
                Some(midnight_ms + 6_000),
            ),
            (512, Some(100)),
        );
        let value = load(&c, 2, By::Day, midnight_ms + 60_000).unwrap();
        let periods = value["periods"].as_array().unwrap();
        assert_eq!(periods.len(), 2, "{value}");
        assert_eq!(periods[0]["run_ms"], 4_000);
        assert_eq!(periods[1]["run_ms"], 6_000);
        assert_eq!(
            (&periods[0]["jobs"], &periods[1]["jobs"]),
            (&json!(1), &json!(0))
        );
        assert_eq!(periods[0]["reserved_to_peak_median"], 5.12);
        // A database without history, epochs or measured peaks still reports.
        let empty = Connection::open_in_memory().unwrap();
        empty.execute_batch(crate::database::SCHEMA).unwrap();
        for by in [By::Day, By::Policy] {
            let value = load(&empty, 14, by, T).unwrap();
            assert_eq!(value["periods"], json!([]));
            assert_eq!(lines(&value).len(), 2);
        }
    }

    #[test]
    fn findings_need_enough_jobs_and_name_the_next_step() {
        let mut p = Period {
            label: "day".into(),
            to: DAY_MS,
            jobs: 40,
            started: 30,
            external: 9,
            idle_memory_ms: 3_600_000,
            ratios: vec![400; 40],
            ..Default::default()
        };
        assert_eq!(findings(&p).len(), 4);
        p.under = 3;
        assert!(findings(&p).iter().any(|f| f.contains("used more than")));
        assert!(!findings(&p).iter().any(|f| f.contains("times their peak")));
    }
}
