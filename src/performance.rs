//! Aggregate performance report over the private operational timeline.
//!
//! The report is deliberately aggregate-only. Timeline rows are reduced to
//! counts, wait percentiles, overlap/concurrency figures and allowlisted
//! cancellation/blocker codes. Tickets, paths, host values and raw database
//! text never leave this module. Jobs that predate the timeline table (or
//! have no matching timeline row) are counted separately as legacy rows.

use rusqlite::Connection;
use serde_json::{Value, json};
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

const MILLIS_PER_HOUR: i64 = 3_600_000;
const MAX_HOURS: u32 = 720;
const MAX_LINES: usize = 16;
const MAX_CHARS: usize = 75;
const TOP_BLOCKERS: usize = 5;

/// Allowlisted cancellation codes. `unknown` must stay last because unknown
/// or non-allowlisted values are collapsed onto the last entry.
const CANCEL_CODES: [&str; 7] = [
    "requested",
    "disconnected",
    "offer_failed",
    "recheck",
    "restart",
    "recovered",
    "unknown",
];

/// Allowlisted blocker codes. `unknown` must stay last.
const BLOCKER_CODES: [&str; 10] = [
    "memory", "pressure", "capacity", "queue", "draining", "sample", "cpu", "external", "cooldown",
    "unknown",
];

#[derive(Debug, Clone)]
struct TimelineRow {
    queued_ms: Option<i64>,
    started_ms: Option<i64>,
    ended_ms: Option<i64>,
    cancel: Option<String>,
    blocker: Option<String>,
}

/// Build the performance report for the last `hours` hours (1 to 720).
pub fn report(hours: u32) -> io::Result<Value> {
    if !(1..=MAX_HOURS).contains(&hours) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hours must be between 1 and 720",
        ));
    }
    let mut conn = crate::database::reader()?;
    let transaction = conn.transaction().map_err(crate::database::err)?;
    let now_ms = unix_ms();
    let value = load_snapshot(&transaction, hours, now_ms)?;
    // Explicitly end the read transaction; the snapshot is read-only.
    transaction.rollback().map_err(crate::database::err)?;
    Ok(value)
}

/// Render a report as bounded plain text for the CLI and TUI.
///
/// The returned vector never exceeds 16 lines and no line exceeds 75
/// characters. Only allowlisted codes and numeric fields from the report are
/// emitted.
pub fn lines(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let hours = field_u64(value, "hours");
    let observed = field_u64(value, "observed_jobs");
    let legacy = field_u64(value, "legacy_jobs");

    push_line(&mut out, format!("Performance: last {hours}h"));
    push_line(
        &mut out,
        format!("Jobs: {observed} observed, {legacy} legacy (no timeline)"),
    );

    let wait = value.get("wait_ms");
    let wait_count = wait
        .and_then(|entry| entry.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if wait_count == 0 {
        push_line(&mut out, "Wait: no started jobs in window".to_owned());
    } else {
        let p50 = wait
            .and_then(|entry| entry.get("p50"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let p95 = wait
            .and_then(|entry| entry.get("p95"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let p99 = wait
            .and_then(|entry| entry.get("p99"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let max = wait
            .and_then(|entry| entry.get("max"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let items = [
            format!("p50 {p50}"),
            format!("p95 {p95}"),
            format!("p99 {p99}"),
        ];
        push_wrapped(
            &mut out,
            &format!("Wait ms (n={wait_count}): "),
            &items,
            ", ",
        );
        push_line(&mut out, format!("Wait max: {max} ms"));
    }

    let peak = field_u64(value, "peak_jobs");
    push_line(&mut out, format!("Peak simultaneous jobs: {peak}"));
    let concurrency = value
        .get("actual_concurrency")
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
        .max(0.0);
    push_line(
        &mut out,
        format!("Actual concurrency: {concurrency:.2} avg"),
    );

    let cancellations = value.get("cancellations");
    let cancel_total = cancellations
        .and_then(|entry| entry.get("total"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    push_line(&mut out, format!("Cancellations: {cancel_total}"));
    if cancel_total > 0 {
        let mut items = Vec::new();
        if let Some(by_reason) = cancellations
            .and_then(|entry| entry.get("by_reason"))
            .and_then(Value::as_object)
        {
            for code in CANCEL_CODES {
                let count = by_reason.get(code).and_then(Value::as_u64).unwrap_or(0);
                if count > 0 {
                    items.push(format!("{code} {count}"));
                }
            }
        }
        if !items.is_empty() {
            push_wrapped(&mut out, "  ", &items, ", ");
        }
    }

    let blocker_total = field_u64(value, "blocker_total");
    let mut blocker_items = Vec::new();
    if let Some(entries) = value.get("top_blockers").and_then(Value::as_array) {
        for entry in entries.iter().take(TOP_BLOCKERS) {
            let raw = entry
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let reason = BLOCKER_CODES[code_index(raw, &BLOCKER_CODES)];
            let count = entry.get("count").and_then(Value::as_u64).unwrap_or(0);
            if count > 0 {
                blocker_items.push(format!("{reason} {count}"));
            }
        }
    }
    if blocker_items.is_empty() {
        push_line(&mut out, "Blockers: none".to_owned());
    } else {
        push_wrapped(
            &mut out,
            &format!("Top blockers (total {blocker_total}): "),
            &blocker_items,
            ", ",
        );
    }
    out
}

fn load_snapshot(conn: &Connection, hours: u32, now_ms: i64) -> io::Result<Value> {
    let window_ms = i64::from(hours) * MILLIS_PER_HOUR;
    let window_start = now_ms.saturating_sub(window_ms);
    let has_timeline = table_exists(conn, "timeline")?;

    let legacy_jobs = if has_timeline {
        // Migration adds placeholder timeline rows with every field NULL for
        // jobs that predate timing history. Count those as legacy too, along
        // with any job row that has no timeline row at all.
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM jobs \
                 LEFT JOIN timeline ON timeline.ticket = jobs.ticket \
                 WHERE timeline.ticket IS NULL \
                    OR (timeline.queued_ms IS NULL AND timeline.started_ms IS NULL \
                        AND timeline.ended_ms IS NULL AND timeline.cancel IS NULL \
                        AND timeline.blocker IS NULL)",
                [],
                |row| row.get(0),
            )
            .map_err(crate::database::err)?;
        u64::try_from(count).unwrap_or(0)
    } else {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .map_err(crate::database::err)?;
        u64::try_from(count).unwrap_or(0)
    };

    let mut rows = Vec::new();
    if has_timeline {
        let mut statement = conn
            .prepare(
                "SELECT queued_ms, started_ms, ended_ms, cancel, blocker FROM timeline \
                 WHERE (queued_ms IS NOT NULL AND queued_ms >= ?1 AND queued_ms <= ?2) \
                    OR (started_ms IS NOT NULL AND started_ms <= ?2 \
                        AND (ended_ms IS NULL OR ended_ms > ?1))",
            )
            .map_err(crate::database::err)?;
        let mapped = statement
            .query_map(rusqlite::params![window_start, now_ms], |row| {
                Ok(TimelineRow {
                    queued_ms: row.get(0)?,
                    started_ms: row.get(1)?,
                    ended_ms: row.get(2)?,
                    cancel: row.get(3)?,
                    blocker: row.get(4)?,
                })
            })
            .map_err(crate::database::err)?;
        for row in mapped {
            rows.push(row.map_err(crate::database::err)?);
        }
    }
    Ok(build_report(&rows, legacy_jobs, hours, now_ms))
}

fn table_exists(conn: &Connection, name: &str) -> io::Result<bool> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            rusqlite::params![name],
            |row| row.get(0),
        )
        .map_err(crate::database::err)?;
    Ok(count > 0)
}

fn build_report(rows: &[TimelineRow], legacy_jobs: u64, hours: u32, now_ms: i64) -> Value {
    let window_ms = i64::from(hours) * MILLIS_PER_HOUR;
    let window_start = now_ms.saturating_sub(window_ms);

    let mut observed_jobs = 0u64;
    let mut waits = Vec::new();
    let mut cancel_counts = [0u64; CANCEL_CODES.len()];
    let mut cancel_total = 0u64;
    let mut blocker_counts = [0u64; BLOCKER_CODES.len()];
    let mut blocker_total = 0u64;

    for row in rows {
        let observed = row
            .queued_ms
            .is_some_and(|queued| queued >= window_start && queued <= now_ms);
        if !observed {
            continue;
        }
        observed_jobs = observed_jobs.saturating_add(1);
        if let (Some(queued), Some(started)) = (row.queued_ms, row.started_ms) {
            let wait = if started > queued {
                let delta = i128::from(started) - i128::from(queued);
                u64::try_from(delta).unwrap_or(u64::MAX)
            } else {
                0
            };
            waits.push(wait);
        }
        if let Some(raw) = nonempty(row.cancel.as_deref()) {
            let index = code_index(raw, &CANCEL_CODES);
            cancel_counts[index] = cancel_counts[index].saturating_add(1);
            cancel_total = cancel_total.saturating_add(1);
        }
        if let Some(raw) = nonempty(row.blocker.as_deref()) {
            let index = code_index(raw, &BLOCKER_CODES);
            blocker_counts[index] = blocker_counts[index].saturating_add(1);
            blocker_total = blocker_total.saturating_add(1);
        }
    }

    // Time-weighted concurrency and peak overlap use every execution interval
    // clipped to the requested window, including jobs queued before it.
    let mut intervals = Vec::new();
    for row in rows {
        let Some(started) = row.started_ms else {
            continue;
        };
        let start = started.max(window_start);
        let end = row.ended_ms.unwrap_or(now_ms).min(now_ms);
        if start < end {
            intervals.push((start, end));
        }
    }
    let busy_ms: i128 = intervals
        .iter()
        .map(|(start, end)| i128::from(*end - *start))
        .sum();
    let actual_concurrency = busy_ms as f64 / window_ms as f64;

    let mut events = Vec::with_capacity(intervals.len().saturating_mul(2));
    for (start, end) in &intervals {
        events.push((*start, 1i64));
        events.push((*end, -1i64));
    }
    // At equal timestamps ends sort before starts because -1 < 1.
    events.sort_unstable();
    let mut current = 0i64;
    let mut peak = 0i64;
    for (_, delta) in events {
        current += delta;
        peak = peak.max(current);
    }
    let peak_jobs = u64::try_from(peak).unwrap_or(0);

    waits.sort_unstable();
    let p50 = percentile(&waits, 50);
    let p95 = percentile(&waits, 95);
    let p99 = percentile(&waits, 99);
    let max_wait = waits.last().copied().unwrap_or(0);

    let mut by_reason = serde_json::Map::new();
    for (code, count) in CANCEL_CODES.iter().zip(cancel_counts) {
        by_reason.insert((*code).to_owned(), Value::from(count));
    }

    let mut ranked: Vec<(usize, u64)> = blocker_counts
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, count)| *count > 0)
        .collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let top_blockers: Vec<Value> = ranked
        .into_iter()
        .take(TOP_BLOCKERS)
        .map(|(index, count)| json!({"reason": BLOCKER_CODES[index], "count": count}))
        .collect();

    json!({
        "hours": hours,
        "window_ms": window_ms,
        "observed_jobs": observed_jobs,
        "legacy_jobs": legacy_jobs,
        "wait_ms": {
            "count": waits.len(),
            "p50": p50,
            "p95": p95,
            "p99": p99,
            "max": max_wait,
        },
        "peak_jobs": peak_jobs,
        "actual_concurrency": actual_concurrency,
        "cancellations": {
            "total": cancel_total,
            "by_reason": by_reason,
        },
        "blocker_total": blocker_total,
        "top_blockers": top_blockers,
    })
}

fn nonempty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|text| !text.is_empty())
}

fn code_index(raw: &str, allowed: &[&str]) -> usize {
    let trimmed = raw.trim();
    allowed
        .iter()
        .position(|code| *code == trimmed)
        .unwrap_or(allowed.len().saturating_sub(1))
}

/// Nearest-rank percentile over an ascending slice. Empty input yields zero.
fn percentile(sorted: &[u64], percent: u64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let length = u64::try_from(sorted.len()).unwrap_or(u64::MAX);
    let rank = (u128::from(percent) * u128::from(length)).div_ceil(100);
    let rank = usize::try_from(rank.max(1)).unwrap_or(usize::MAX);
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

fn field_u64(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn push_line(out: &mut Vec<String>, line: String) {
    if out.len() >= MAX_LINES {
        return;
    }
    let mut clean = String::new();
    for ch in line.chars().take(MAX_CHARS) {
        clean.push(if ch.is_control() { ' ' } else { ch });
    }
    out.push(clean.trim_end().to_owned());
}

fn push_wrapped(out: &mut Vec<String>, prefix: &str, items: &[String], separator: &str) {
    if items.is_empty() {
        return;
    }
    let mut current = String::from(prefix);
    let mut has_item = false;
    for item in items {
        let extra = if has_item {
            separator.chars().count() + item.chars().count()
        } else {
            item.chars().count()
        };
        if has_item && current.chars().count() + extra > MAX_CHARS {
            push_line(out, current);
            if out.len() >= MAX_LINES {
                return;
            }
            current = format!("  {item}");
            continue;
        }
        if has_item {
            current.push_str(separator);
        }
        current.push_str(item);
        has_item = true;
    }
    if has_item {
        push_line(out, current);
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    fn row(
        queued_ms: Option<i64>,
        started_ms: Option<i64>,
        ended_ms: Option<i64>,
        cancel: Option<&str>,
        blocker: Option<&str>,
    ) -> TimelineRow {
        TimelineRow {
            queued_ms,
            started_ms,
            ended_ms,
            cancel: cancel.map(str::to_owned),
            blocker: blocker.map(str::to_owned),
        }
    }

    fn sample() -> Value {
        let now_ms = 10_000_000;
        let rows = vec![
            row(
                Some(6_500_000),
                Some(6_510_000),
                Some(6_630_000),
                None,
                Some("memory"),
            ),
            row(
                Some(6_600_000),
                Some(6_620_000),
                Some(6_700_000),
                None,
                Some("pressure"),
            ),
            row(
                Some(6_700_000),
                None,
                None,
                Some("disconnected"),
                Some("queue"),
            ),
            row(
                Some(6_800_000),
                Some(6_810_000),
                Some(6_820_000),
                Some("weird/private"),
                Some("secret/path"),
            ),
            // Queued before the window; its clipped execution still overlaps it.
            row(
                Some(6_000_000),
                Some(6_300_000),
                Some(6_450_000),
                None,
                Some("memory"),
            ),
            // Still running when the snapshot is taken.
            row(Some(9_980_000), Some(9_990_000), None, None, None),
            // Future row is outside the window.
            row(
                Some(10_100_000),
                Some(10_100_000),
                Some(10_200_000),
                Some("requested"),
                Some("cpu"),
            ),
        ];
        build_report(&rows, 3, 1, now_ms)
    }

    #[test]
    fn invalid_hours_are_rejected_before_reading_state() {
        assert_eq!(report(0).unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(report(721).unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn computes_wait_percentiles_peak_concurrency_and_codes() {
        let value = sample();
        assert_eq!(value["hours"], 1);
        assert_eq!(value["window_ms"], 3_600_000);
        assert_eq!(value["observed_jobs"], 5);
        assert_eq!(value["legacy_jobs"], 3);
        assert_eq!(value["wait_ms"]["count"], 4);
        assert_eq!(value["wait_ms"]["p50"], 10_000);
        assert_eq!(value["wait_ms"]["p95"], 20_000);
        assert_eq!(value["wait_ms"]["p99"], 20_000);
        assert_eq!(value["wait_ms"]["max"], 20_000);
        assert_eq!(value["peak_jobs"], 2);
        let concurrency = value["actual_concurrency"].as_f64().unwrap();
        assert!((concurrency - 0.075).abs() < 1e-12);
        assert_eq!(value["cancellations"]["total"], 2);
        assert_eq!(value["cancellations"]["by_reason"]["disconnected"], 1);
        assert_eq!(value["cancellations"]["by_reason"]["unknown"], 1);
        assert_eq!(value["cancellations"]["by_reason"]["requested"], 0);
        assert_eq!(value["blocker_total"], 4);
        let blockers = value["top_blockers"].as_array().unwrap();
        let reasons: Vec<&str> = blockers
            .iter()
            .map(|entry| entry["reason"].as_str().unwrap())
            .collect();
        assert_eq!(reasons, ["memory", "pressure", "queue", "unknown"]);

        let serialized = value.to_string();
        assert!(!serialized.contains("weird"));
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("ticket"));
    }

    #[test]
    fn nearest_rank_percentiles_and_empty_wait_set() {
        let values = [10u64, 20, 30, 40, 50, 60, 70, 80, 90, 100];
        assert_eq!(percentile(&values, 50), 50);
        assert_eq!(percentile(&values, 95), 100);
        assert_eq!(percentile(&values, 99), 100);
        assert_eq!(percentile(&[42], 50), 42);
        assert_eq!(percentile(&[], 95), 0);

        let empty = build_report(&[], 2, 24, 1_000_000);
        assert_eq!(empty["observed_jobs"], 0);
        assert_eq!(empty["legacy_jobs"], 2);
        assert_eq!(empty["wait_ms"]["count"], 0);
        assert_eq!(empty["wait_ms"]["p50"], 0);
        assert_eq!(empty["peak_jobs"], 0);
        assert_eq!(empty["actual_concurrency"].as_f64(), Some(0.0));
        assert_eq!(empty["cancellations"]["total"], 0);
        assert_eq!(empty["blocker_total"], 0);
        assert_eq!(empty["top_blockers"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn blocker_ranking_is_counted_ordered_and_capped() {
        let mut rows = Vec::new();
        for blocker in BLOCKER_CODES {
            rows.push(row(Some(100), Some(100), Some(200), None, Some(blocker)));
        }
        // Give `cpu` and `memory` higher counts.
        for _ in 0..2 {
            rows.push(row(Some(100), Some(100), Some(200), None, Some("memory")));
            rows.push(row(Some(100), Some(100), Some(200), None, Some("cpu")));
        }
        let value = build_report(&rows, 0, 1, 1_000_000);
        let blockers = value["top_blockers"].as_array().unwrap();
        assert_eq!(blockers.len(), TOP_BLOCKERS);
        assert_eq!(blockers[0]["reason"], "memory");
        assert_eq!(blockers[0]["count"], 3);
        assert_eq!(blockers[1]["reason"], "cpu");
        assert_eq!(blockers[1]["count"], 3);
        assert_eq!(blockers[2]["reason"], "pressure");
        assert_eq!(value["blocker_total"], 14);
    }

    #[test]
    fn empty_and_unrecognized_codes_are_handled_with_allowlists() {
        let rows = vec![
            row(Some(100), Some(100), Some(200), Some("  "), Some("")),
            row(
                Some(100),
                Some(100),
                Some(200),
                Some("REQUESTED"),
                Some("Memory"),
            ),
            row(
                Some(100),
                Some(100),
                Some(200),
                Some("requested"),
                Some("memory"),
            ),
        ];
        let value = build_report(&rows, 0, 1, 1_000_000);
        assert_eq!(value["cancellations"]["total"], 2);
        assert_eq!(value["cancellations"]["by_reason"]["requested"], 1);
        assert_eq!(value["cancellations"]["by_reason"]["unknown"], 1);
        assert_eq!(value["blocker_total"], 2);
        assert_eq!(value["top_blockers"][0]["reason"], "memory");
        assert_eq!(value["top_blockers"][0]["count"], 1);
        assert_eq!(value["top_blockers"][1]["reason"], "unknown");
    }

    fn insert_job(conn: &Connection, ticket: i64) {
        conn.execute(
            "INSERT INTO jobs(ticket, phase, bytes, data, recovered) \
             VALUES (?1, 'finished', '{}', '{}', 0)",
            rusqlite::params![ticket],
        )
        .unwrap();
    }

    #[test]
    fn snapshot_counts_legacy_jobs_and_reads_timeline() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::database::SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE TABLE timeline( \
                 ticket INTEGER PRIMARY KEY, queued_ms INTEGER, started_ms INTEGER, \
                 ended_ms INTEGER, cancel TEXT, blocker TEXT);",
        )
        .unwrap();
        insert_job(&conn, 1);
        insert_job(&conn, 2);
        insert_job(&conn, 3);
        insert_job(&conn, 4);
        conn.execute(
            "INSERT INTO timeline VALUES \
             (1, 9900000, 9910000, 9920000, NULL, 'memory'), \
             (2, 6000000, 6100000, 6400100, NULL, NULL), \
             (3, NULL, NULL, NULL, NULL, NULL)",
            [],
        )
        .unwrap();

        let value = load_snapshot(&conn, 1, 10_000_000).unwrap();
        assert_eq!(value["observed_jobs"], 1);
        assert_eq!(value["legacy_jobs"], 2);
        assert_eq!(value["peak_jobs"], 1);
        assert_eq!(value["blocker_total"], 1);
        assert_eq!(value["top_blockers"][0]["reason"], "memory");
        let concurrency = value["actual_concurrency"].as_f64().unwrap();
        let expected = 10_100.0 / 3_600_000.0;
        assert!((concurrency - expected).abs() < 1e-9);
    }

    #[test]
    fn snapshot_without_timeline_counts_every_job_as_legacy() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::database::SCHEMA).unwrap();
        insert_job(&conn, 1);
        insert_job(&conn, 2);
        let value = load_snapshot(&conn, 24, 10_000_000).unwrap();
        assert_eq!(value["observed_jobs"], 0);
        assert_eq!(value["legacy_jobs"], 2);
        assert_eq!(value["peak_jobs"], 0);
    }

    #[test]
    fn lines_are_bounded_and_redact_untrusted_codes() {
        let value = sample();
        let rendered = lines(&value);
        assert!(rendered.len() <= MAX_LINES);
        for line in &rendered {
            assert!(line.chars().count() <= MAX_CHARS, "{line}");
        }
        let text = rendered.join("\n");
        assert!(text.contains("Performance: last 1h"));
        assert!(text.contains("Jobs: 5 observed, 3 legacy"));
        assert!(text.contains("p50 10000"));
        assert!(text.contains("Peak simultaneous jobs: 2"));
        assert!(text.contains("Actual concurrency:"));
        assert!(text.contains("Cancellations: 2"));
        assert!(text.contains("disconnected 1"));
        assert!(text.contains("memory 1"));
        assert!(!text.contains("weird"));
        assert!(!text.contains("secret"));

        let weird = json!({
            "hours": 720,
            "observed_jobs": u64::MAX,
            "legacy_jobs": u64::MAX,
            "wait_ms": {
                "count": u64::MAX,
                "p50": u64::MAX,
                "p95": u64::MAX,
                "p99": u64::MAX,
                "max": u64::MAX,
            },
            "peak_jobs": u64::MAX,
            "actual_concurrency": -4.0,
            "cancellations": {
                "total": 1,
                "by_reason": {"private_key": 1, "requested": 1},
            },
            "blocker_total": 1,
            "top_blockers": [
                {"reason": "private\tname", "count": 1},
                {"reason": "memory", "count": 1}
            ]
        });
        let rendered = lines(&weird);
        assert!(rendered.len() <= MAX_LINES);
        for line in &rendered {
            assert!(line.chars().count() <= MAX_CHARS, "{line}");
        }
        let text = rendered.join("\n");
        assert!(!text.contains("private"));
        assert!(text.contains("unknown 1"));
        assert!(text.contains("memory 1"));
        assert!(text.contains("Actual concurrency: 0.00 avg"));

        let empty = lines(&json!({}));
        assert!(empty.len() <= MAX_LINES);
        for line in &empty {
            assert!(line.chars().count() <= MAX_CHARS, "{line}");
        }
    }
}
