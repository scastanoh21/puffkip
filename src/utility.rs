//! Windowed utility report for jobs started in the requested time range.
//!
//! The report is deliberately aggregate-only. It selects no raw arguments,
//! paths, host values, ticket identifiers or arbitrary attribution text. Only
//! allowlisted agent labels, short salted project codes, numeric aggregates and
//! allowlisted incident kinds leave this module. Missing, legacy or malformed
//! rows are handled explicitly and never fail the snapshot.

use crate::{aliases, integration::Attribution, origin};
use rusqlite::{Connection, types::Value as SqlValue};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};

const MAX_GROUPS: usize = 6;
const MAX_LINES: usize = 16;
const MAX_CHARS: usize = 75;

const JOB_PHASES: [&str; 7] = [
    "queued",
    "running",
    "finished",
    "failed",
    "uncertain",
    "cancelled",
    "rejected",
];

const BLOCKER_CODES: [&str; 10] = [
    "memory", "pressure", "capacity", "queue", "draining", "sample", "cpu", "external", "cooldown",
    "unknown",
];

const INCIDENT_KINDS: [&str; 4] = ["failed", "rejected", "scope_oom", "uncertain"];

#[derive(Default, Clone, Copy)]
struct GroupAgg {
    count: u64,
    wait_ms: u64,
    peak_rss_bytes: u64,
}

impl GroupAgg {
    fn add(&mut self, wait_ms: u64, peak: Option<u64>) {
        self.count = self.count.saturating_add(1);
        self.wait_ms = self.wait_ms.saturating_add(wait_ms);
        if let Some(peak) = peak {
            self.peak_rss_bytes = self.peak_rss_bytes.max(peak);
        }
    }
}

#[derive(Default)]
struct Stats {
    started: u64,
    successful: u64,
    cumulative_wait_ms: u64,
    measured_peaks: u64,
    over_reserved: u64,
    under_reserved: u64,
    absolute_error_sum: u128,
    peak_rss_bytes: u64,
    by_agent: BTreeMap<String, GroupAgg>,
    by_project: BTreeMap<String, GroupAgg>,
    incidents: [u64; 4],
    pressure_wait_count: u64,
    malformed_rows: u64,
}

fn table_exists(c: &Connection, name: &str) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .is_ok_and(|v| v == 1)
}

fn columns(c: &Connection, table: &str) -> BTreeSet<String> {
    let Ok(mut stmt) = c.prepare(&format!("SELECT name FROM pragma_table_info('{table}')")) else {
        return BTreeSet::new();
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
        return BTreeSet::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn as_int(value: &SqlValue) -> Option<i64> {
    match value {
        SqlValue::Integer(v) => Some(*v),
        _ => None,
    }
}

fn parse_reserved(value: &SqlValue) -> Option<u64> {
    match value {
        SqlValue::Text(raw) => raw.trim().parse::<u64>().ok(),
        SqlValue::Integer(v) if *v >= 0 => Some(*v as u64),
        _ => None,
    }
}

fn parse_attribution(raw: &str) -> Result<(Option<String>, Option<String>), ()> {
    let attr: Attribution = serde_json::from_str(raw).map_err(|_| ())?;
    if !attr.valid() {
        return Err(());
    }
    let Some(origin) = attr.origin.as_deref() else {
        return Ok((None, None));
    };
    let agent = origin
        .agent
        .value
        .as_deref()
        .filter(|name| origin::safe_agent(name))
        .map(str::to_owned);
    let project = origin
        .project
        .value
        .as_deref()
        .filter(|id| origin::valid_id(id))
        .map(str::to_owned);
    Ok((agent, project))
}

fn valid_project_code(code: &str) -> bool {
    let Some(suffix) = code.strip_prefix("P-") else {
        return false;
    };
    (6..=63).contains(&suffix.len())
        && suffix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn incident_bounds(from_ms: i64, now_ms: i64) -> Option<(i64, i64)> {
    if from_ms > now_ms || now_ms < 0 {
        return None;
    }
    // `incidents.created` is stored as Unix seconds, so compare its whole
    // second interval against the requested inclusive millisecond window.
    let low = from_ms.div_euclid(1_000);
    let high = now_ms.div_euclid(1_000);
    (low <= high).then_some((low, high))
}

fn load_incidents(c: &Connection, from_ms: i64, now_ms: i64, stats: &mut Stats) {
    let Some((low, high)) = incident_bounds(from_ms, now_ms) else {
        return;
    };
    let Ok(mut stmt) = c.prepare("SELECT kind, created FROM incidents") else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, SqlValue>(0)?, row.get::<_, SqlValue>(1)?))
    }) else {
        return;
    };
    for row in rows.flatten() {
        let (kind, created) = row;
        let Some(created) = as_int(&created) else {
            if !matches!(created, SqlValue::Null) {
                stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            }
            continue;
        };
        if created < low || created > high {
            continue;
        }
        let SqlValue::Text(kind) = kind else {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        };
        if let Some(index) = INCIDENT_KINDS.iter().position(|known| *known == kind) {
            stats.incidents[index] = stats.incidents[index].saturating_add(1);
        }
    }
}

fn load_jobs(
    c: &Connection,
    timeline_columns: &BTreeSet<String>,
    job_columns: &BTreeSet<String>,
    wait_columns: &BTreeSet<String>,
    from_ms: i64,
    now_ms: i64,
    stats: &mut Stats,
) -> bool {
    let queued = if timeline_columns.contains("queued_ms") {
        "t.queued_ms"
    } else {
        "NULL"
    };
    let blocker = if timeline_columns.contains("blocker") {
        "t.blocker"
    } else {
        "NULL"
    };
    let peak = if timeline_columns.contains("peak_rss_bytes") {
        "t.peak_rss_bytes"
    } else {
        "NULL"
    };
    let attribution = if job_columns.contains("attribution") {
        "j.attribution"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT t.ticket, t.started_ms, {queued}, {blocker}, {peak}, \
                j.ticket, j.phase, j.bytes, {attribution} \
         FROM timeline t LEFT JOIN jobs j ON j.ticket = t.ticket \
         WHERE t.started_ms IS NOT NULL"
    );
    let Ok(mut stmt) = c.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, SqlValue>(0)?,
            row.get::<_, SqlValue>(1)?,
            row.get::<_, SqlValue>(2)?,
            row.get::<_, SqlValue>(3)?,
            row.get::<_, SqlValue>(4)?,
            row.get::<_, SqlValue>(5)?,
            row.get::<_, SqlValue>(6)?,
            row.get::<_, SqlValue>(7)?,
            row.get::<_, SqlValue>(8)?,
        ))
    }) else {
        return false;
    };

    let mut started_tickets = HashSet::new();
    let mut pressure_blockers = HashSet::new();
    let mut pressure_waits = HashSet::new();

    for row in rows {
        let Ok((
            ticket_value,
            started_value,
            queued_value,
            blocker_value,
            peak_value,
            job_ticket_value,
            phase_value,
            bytes_value,
            attribution_value,
        )) = row
        else {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        };
        let Some(started) = as_int(&started_value) else {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        };
        if started < 0 {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        }
        if started < from_ms || started > now_ms {
            continue;
        }
        let Some(ticket) = as_int(&ticket_value) else {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        };
        let Some(job_ticket) = as_int(&job_ticket_value) else {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        };
        if ticket != job_ticket {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        }
        let SqlValue::Text(phase) = phase_value else {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        };
        if !JOB_PHASES.contains(&phase.as_str()) {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        }
        let Some(reserved) = parse_reserved(&bytes_value) else {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
            continue;
        };

        let mut row_malformed = false;
        let queued = match queued_value {
            SqlValue::Null => None,
            SqlValue::Integer(q) if q >= 0 && q <= started => Some(q),
            _ => {
                row_malformed = true;
                None
            }
        };
        let wait_ms = queued
            .map(|q| u64::try_from(started - q).unwrap_or(0))
            .unwrap_or(0);
        let blocker = match blocker_value {
            SqlValue::Null => None,
            SqlValue::Text(ref code) if BLOCKER_CODES.contains(&code.as_str()) => {
                Some(code.as_str())
            }
            _ => {
                row_malformed = true;
                None
            }
        };
        let measured_peak = match peak_value {
            SqlValue::Null => None,
            SqlValue::Integer(p) if p > 0 => Some(p as u64),
            SqlValue::Integer(0) => None,
            _ => {
                row_malformed = true;
                None
            }
        };
        let (agent, project) = match attribution_value {
            SqlValue::Null => (None, None),
            SqlValue::Text(ref raw) => match parse_attribution(raw) {
                Ok(labels) => labels,
                Err(()) => {
                    row_malformed = true;
                    (None, None)
                }
            },
            _ => {
                row_malformed = true;
                (None, None)
            }
        };
        if row_malformed {
            stats.malformed_rows = stats.malformed_rows.saturating_add(1);
        }

        stats.started = stats.started.saturating_add(1);
        if phase == "finished" {
            stats.successful = stats.successful.saturating_add(1);
        }
        stats.cumulative_wait_ms = stats.cumulative_wait_ms.saturating_add(wait_ms);
        if let Some(measured_peak) = measured_peak {
            stats.measured_peaks = stats.measured_peaks.saturating_add(1);
            stats.peak_rss_bytes = stats.peak_rss_bytes.max(measured_peak);
            stats.absolute_error_sum = stats
                .absolute_error_sum
                .saturating_add(u128::from(reserved.abs_diff(measured_peak)));
            if reserved > measured_peak {
                stats.over_reserved = stats.over_reserved.saturating_add(1);
            } else if reserved < measured_peak {
                stats.under_reserved = stats.under_reserved.saturating_add(1);
            }
        }
        if let Some(agent) = agent {
            stats
                .by_agent
                .entry(agent)
                .or_default()
                .add(wait_ms, measured_peak);
        }
        if let Some(project) = project {
            stats
                .by_project
                .entry(project)
                .or_default()
                .add(wait_ms, measured_peak);
        }
        started_tickets.insert(ticket);
        if blocker == Some("pressure") {
            pressure_blockers.insert(ticket);
        }
    }

    if wait_columns.contains("ticket")
        && wait_columns.contains("reason")
        && !started_tickets.is_empty()
        && let Ok(mut stmt) = c.prepare("SELECT ticket, reason FROM wait_log")
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, SqlValue>(0)?, row.get::<_, SqlValue>(1)?))
        })
    {
        for (ticket, reason) in rows.flatten() {
            if let (SqlValue::Integer(ticket), SqlValue::Text(reason)) = (ticket, reason)
                && reason == "pressure"
                && started_tickets.contains(&ticket)
            {
                pressure_waits.insert(ticket);
            }
        }
    }
    stats.pressure_wait_count = u64::try_from(
        started_tickets
            .iter()
            .filter(|ticket| pressure_blockers.contains(ticket) || pressure_waits.contains(ticket))
            .count(),
    )
    .unwrap_or(0);
    true
}

fn ranked_groups(
    map: &BTreeMap<String, GroupAgg>,
    label: impl Fn(&str) -> Option<String>,
    key: &str,
) -> Vec<Value> {
    let mut groups: Vec<(String, GroupAgg)> = map
        .iter()
        .filter_map(|(id, agg)| label(id).map(|label| (label, *agg)))
        .collect();
    groups.sort_by(|(left_label, left), (right_label, right)| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| right.wait_ms.cmp(&left.wait_ms))
            .then_with(|| right.peak_rss_bytes.cmp(&left.peak_rss_bytes))
            .then_with(|| left_label.cmp(right_label))
    });
    groups
        .into_iter()
        .take(MAX_GROUPS)
        .map(|(label, agg)| {
            let mut entry = serde_json::Map::new();
            entry.insert(key.to_owned(), Value::String(label));
            entry.insert("count".to_owned(), Value::from(agg.count));
            entry.insert("wait_ms".to_owned(), Value::from(agg.wait_ms));
            entry.insert("peak_rss_bytes".to_owned(), Value::from(agg.peak_rss_bytes));
            Value::Object(entry)
        })
        .collect()
}

/// Build the aggregate utility snapshot for jobs started in `[from_ms, now_ms]`.
pub(crate) fn report(c: &Connection, from_ms: i64, now_ms: i64) -> Value {
    let jobs_table = table_exists(c, "jobs");
    let timeline_table = table_exists(c, "timeline");
    let incident_table = table_exists(c, "incidents");
    let wait_table = table_exists(c, "wait_log");
    let job_columns = columns(c, "jobs");
    let timeline_columns = columns(c, "timeline");
    let incident_columns = columns(c, "incidents");
    let wait_columns = columns(c, "wait_log");

    let core_ok = jobs_table
        && timeline_table
        && timeline_columns.contains("ticket")
        && timeline_columns.contains("started_ms")
        && job_columns.contains("ticket")
        && job_columns.contains("phase")
        && job_columns.contains("bytes");
    let mut schema = if core_ok { "ok" } else { "unavailable" };
    if core_ok
        && (!timeline_columns.contains("peak_rss_bytes")
            || !timeline_columns.contains("queued_ms")
            || !timeline_columns.contains("blocker")
            || !job_columns.contains("attribution")
            || !wait_table
            || !incident_table)
    {
        schema = "legacy";
    }

    let mut stats = Stats::default();
    if core_ok
        && from_ms <= now_ms
        && now_ms >= 0
        && !load_jobs(
            c,
            &timeline_columns,
            &job_columns,
            &wait_columns,
            from_ms,
            now_ms,
            &mut stats,
        )
    {
        schema = "unavailable";
    }
    if incident_table && incident_columns.contains("kind") && incident_columns.contains("created") {
        load_incidents(c, from_ms, now_ms, &mut stats);
    }

    let by_agent = ranked_groups(
        &stats.by_agent,
        |agent| {
            if origin::safe_agent(agent) {
                Some(agent.to_owned())
            } else {
                None
            }
        },
        "agent",
    );
    let project_peers: Vec<&str> = stats.by_project.keys().map(String::as_str).collect();
    let by_project = ranked_groups(
        &stats.by_project,
        |id| {
            let code = aliases::short('P', id, &project_peers);
            valid_project_code(&code).then_some(code)
        },
        "project",
    );

    let mean_absolute_error_bytes = if stats.measured_peaks == 0 {
        0.0
    } else {
        stats.absolute_error_sum as f64 / stats.measured_peaks as f64
    };
    let mut incident_counts = serde_json::Map::new();
    for (kind, count) in INCIDENT_KINDS.iter().zip(stats.incidents) {
        incident_counts.insert((*kind).to_owned(), Value::from(count));
    }

    json!({
        "schema": schema,
        "started": stats.started,
        "successful": stats.successful,
        "cumulative_wait_ms": stats.cumulative_wait_ms,
        "measured_peaks": stats.measured_peaks,
        "over_reserved": stats.over_reserved,
        "under_reserved": stats.under_reserved,
        "mean_absolute_error_bytes": (stats.measured_peaks>0).then_some(mean_absolute_error_bytes),
        "peak_rss_bytes": (stats.measured_peaks>0).then_some(stats.peak_rss_bytes),
        "by_agent": by_agent,
        "by_project": by_project,
        "incidents": Value::Object(incident_counts),
        "pressure_wait_count": stats.pressure_wait_count,
        "malformed_rows": stats.malformed_rows,
    })
}

fn field_u64(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{}s", ms / 1_000, ms % 1_000 / 100)
    } else if ms < 3_600_000 {
        format!("{}m{:02}s", ms / 60_000, ms % 60_000 / 1_000)
    } else {
        format!("{}h{:02}m", ms / 3_600_000, ms % 3_600_000 / 60_000)
    }
}

fn compact_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let n = bytes as f64;
    if bytes < 1024 {
        format!("{bytes}B")
    } else if n < MIB {
        format!("{:.1}KiB", n / KIB)
    } else if n < GIB {
        format!("{:.1}MiB", n / MIB)
    } else {
        format!("{:.2}GiB", n / GIB)
    }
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
        if out.len() >= MAX_LINES {
            return;
        }
        let extra = if has_item {
            separator.chars().count() + item.chars().count()
        } else {
            item.chars().count()
        };
        if has_item && current.chars().count() + extra > MAX_CHARS {
            push_line(out, std::mem::take(&mut current));
            if out.len() >= MAX_LINES {
                return;
            }
            current.push_str("  ");
            current.push_str(item);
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

fn group_items(value: &Value, key: &str, valid: impl Fn(&str) -> bool) -> Vec<String> {
    let mut items = Vec::new();
    let Some(entries) = value.get(format!("by_{key}")).and_then(Value::as_array) else {
        return items;
    };
    for entry in entries.iter().take(MAX_GROUPS) {
        let Some(label) = entry.get(key).and_then(Value::as_str) else {
            continue;
        };
        if !valid(label) {
            continue;
        }
        let count = field_u64(entry, "count");
        if count == 0 {
            continue;
        }
        let wait_ms = field_u64(entry, "wait_ms");
        let peak = field_u64(entry, "peak_rss_bytes");
        items.push(format!(
            "{label} x{count} w{} p{}",
            duration(wait_ms),
            compact_bytes(peak)
        ));
    }
    items
}

/// Render this utility object as bounded plain text for the TUI.
///
/// The result never exceeds 16 lines and no line exceeds 75 characters. Only
/// revalidated allowlisted labels, short project codes and numeric fields are
/// emitted, so crafted JSON cannot inject raw text or control characters.
pub(crate) fn lines(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    push_line(
        &mut out,
        format!(
            "Utility: {} started, {} successful",
            field_u64(value, "started"),
            field_u64(value, "successful")
        ),
    );
    let schema = match value.get("schema").and_then(Value::as_str) {
        Some("legacy") => Some("legacy"),
        Some("unavailable") => Some("unavailable"),
        Some("ok") | None => None,
        Some(_) => Some("unknown"),
    };
    if let Some(schema) = schema {
        push_line(&mut out, format!("Schema: {schema}"));
    }
    push_line(
        &mut out,
        format!(
            "Cumulative wait: {}",
            duration(field_u64(value, "cumulative_wait_ms"))
        ),
    );
    if field_u64(value, "measured_peaks") == 0 {
        push_line(
            &mut out,
            "Peak RSS and reservation error unavailable".into(),
        );
    } else {
        push_line(
            &mut out,
            format!(
                "Measured peaks: {}, peak RSS {}",
                field_u64(value, "measured_peaks"),
                compact_bytes(field_u64(value, "peak_rss_bytes"))
            ),
        );
        let mae = value
            .get("mean_absolute_error_bytes")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .unwrap_or(0.0)
            .max(0.0);
        push_line(
            &mut out,
            format!(
                "Reservations: {} over, {} under, mean abs. error {}",
                field_u64(value, "over_reserved"),
                field_u64(value, "under_reserved"),
                compact_bytes(mae.round() as u64)
            ),
        );
    }
    push_line(
        &mut out,
        format!(
            "Pressure waits: {}",
            field_u64(value, "pressure_wait_count")
        ),
    );

    let agent_items = group_items(value, "agent", origin::safe_agent);
    if agent_items.is_empty() {
        push_line(&mut out, "Top agents: none".to_owned());
    } else {
        push_wrapped(&mut out, "Top agents: ", &agent_items, ", ");
    }
    let project_items = group_items(value, "project", valid_project_code);
    if project_items.is_empty() {
        push_line(&mut out, "Top projects: none".to_owned());
    } else {
        push_wrapped(&mut out, "Top projects: ", &project_items, ", ");
    }

    let mut incident_items = Vec::new();
    if let Some(counts) = value.get("incidents").and_then(Value::as_object) {
        for kind in INCIDENT_KINDS {
            let count = counts.get(kind).and_then(Value::as_u64).unwrap_or(0);
            if count > 0 {
                incident_items.push(format!("{kind} {count}"));
            }
        }
    }
    if incident_items.is_empty() {
        push_line(&mut out, "Incidents: none".to_owned());
    } else {
        push_wrapped(&mut out, "Incidents: ", &incident_items, ", ");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        integration::Source,
        origin::{Confidence, Evidence, Field, Origin},
    };
    use rusqlite::params;

    const NOW: i64 = 10_000_000;
    const FROM: i64 = 9_000_000;

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::database::SCHEMA).unwrap();
        c.execute_batch(
            "CREATE TABLE timeline(
                 ticket INTEGER PRIMARY KEY,
                 queued_ms INTEGER,
                 started_ms INTEGER,
                 ended_ms INTEGER,
                 cancel TEXT,
                 blocker TEXT,
                 peak_rss_bytes INTEGER
             );
             CREATE TABLE wait_log(ticket INTEGER, at_ms INTEGER, reason TEXT);",
        )
        .unwrap();
        c
    }

    fn field(value: Option<&str>, source: Evidence, confidence: Confidence) -> Field {
        Field {
            value: value.map(str::to_owned),
            source,
            confidence,
        }
    }

    fn attribution(agent: &str, project_id: &str) -> String {
        let missing = || field(None, Evidence::Unknown, Confidence::Unknown);
        let origin = Origin {
            version: 1,
            agent: field(Some(agent), Evidence::Declared, Confidence::Medium),
            launcher: missing(),
            session: missing(),
            terminal: missing(),
            parent: missing(),
            project: field(Some(project_id), Evidence::Git, Confidence::High),
            worktree: missing(),
            branch: missing(),
        };
        serde_json::to_string(&Attribution {
            origin: Some(Box::new(origin)),
            source: Source::Shell,
            terminal: None,
            parent: None,
            workspace: None,
            degraded: false,
        })
        .unwrap()
    }

    fn add_job(c: &Connection, ticket: i64, phase: &str, bytes: &str, attribution: Option<&str>) {
        c.execute(
            "INSERT INTO jobs(ticket,phase,bytes,created,project,work,data,launch,attribution,recovered) \
             VALUES(?1,?2,?3,NULL,NULL,NULL,'{}',NULL,?4,0)",
            params![ticket, phase, bytes, attribution],
        )
        .unwrap();
    }

    fn add_timeline(
        c: &Connection,
        ticket: i64,
        queued: Option<i64>,
        started: Option<i64>,
        blocker: Option<&str>,
        peak: Option<i64>,
    ) {
        c.execute(
            "INSERT INTO timeline(ticket,queued_ms,started_ms,ended_ms,cancel,blocker,peak_rss_bytes) \
             VALUES(?1,?2,?3,NULL,NULL,?4,?5)",
            params![ticket, queued, started, blocker, peak],
        )
        .unwrap();
    }

    fn add_incident(c: &Connection, seq: i64, kind: &str, created: Option<i64>) {
        c.execute(
            "INSERT INTO incidents(seq,ticket,kind,created) VALUES(?1,?2,?3,?4)",
            params![seq, seq, kind, created],
        )
        .unwrap();
    }

    const PROJECT_A: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    const PROJECT_B: &str = "abcdef9999999999abcdef0123456789abcdef0123456789abcdef0123456789";

    #[test]
    fn aggregates_windowed_utility_groups_incidents_and_pressure() {
        let c = fixture();
        let claude_a = attribution("claude", PROJECT_A);
        let codex_b = attribution("codex", PROJECT_B);

        // Finished, over-reserved by 200 bytes.
        add_job(&c, 1, "finished", "1000", Some(&claude_a));
        add_timeline(
            &c,
            1,
            Some(9_050_000),
            Some(9_100_000),
            Some("memory"),
            Some(800),
        );
        // Finished, under-reserved by 200 bytes.
        add_job(&c, 2, "finished", "500", Some(&claude_a));
        add_timeline(
            &c,
            2,
            Some(9_180_000),
            Some(9_200_000),
            Some("pressure"),
            Some(700),
        );
        // Failed, equal reservation and peak.
        add_job(&c, 3, "failed", "1000", Some(&claude_a));
        add_timeline(&c, 3, Some(9_200_000), Some(9_300_000), None, Some(1000));
        // Running, no measured peak and no queue timestamp.
        add_job(&c, 4, "running", "2000", Some(&codex_b));
        add_timeline(&c, 4, None, Some(9_400_000), None, None);
        // Outside the window on both sides.
        add_job(&c, 5, "finished", "100", Some(&claude_a));
        add_timeline(&c, 5, Some(8_000_000), Some(8_999_999), None, Some(100));
        add_job(&c, 6, "finished", "100", Some(&claude_a));
        add_timeline(&c, 6, Some(10_000_000), Some(10_000_001), None, Some(100));

        // Malformed rows: still visible only as explicit counts, never raw text.
        add_timeline(&c, 7, None, Some(9_500_000), None, None);
        add_job(
            &c,
            8,
            "finished",
            "300",
            Some("not-json CANARY_ATTRIBUTION"),
        );
        add_timeline(&c, 8, Some(9_510_000), Some(9_600_000), None, Some(300));
        add_job(&c, 9, "weird-phase", "300", Some(&claude_a));
        add_timeline(&c, 9, None, Some(9_700_000), None, None);
        add_job(&c, 10, "finished", "not-bytes", Some(&claude_a));
        add_timeline(&c, 10, None, Some(9_800_000), None, None);
        add_job(&c, 11, "finished", "50", Some(&claude_a));
        add_timeline(&c, 11, Some(9_950_000), Some(9_900_000), None, Some(-5));

        c.execute_batch(
            "INSERT INTO wait_log VALUES
             (1, 9050000, 'pressure'),
             (1, 9060000, 'memory'),
             (3, 9200000, 'pressure'),
             (5, 8000000, 'pressure'),
             (99, 9000000, 'pressure');",
        )
        .unwrap();

        add_incident(&c, 1, "failed", Some(9_000));
        add_incident(&c, 2, "scope_oom", Some(10_000));
        add_incident(&c, 3, "uncertain", Some(9_200));
        add_incident(&c, 7, "uncertain", None);
        add_incident(&c, 4, "SECRET_KIND", Some(9_500));
        add_incident(&c, 5, "rejected", Some(8_999));
        add_incident(&c, 6, "rejected", Some(10_001));

        let value = report(&c, FROM, NOW);
        assert_eq!(value["schema"], "ok");
        assert_eq!(value["started"], 6); // tickets 1,2,3,4,8,11
        assert_eq!(value["successful"], 4); // 1,2,8,11
        assert_eq!(
            value["cumulative_wait_ms"],
            50_000 + 20_000 + 100_000 + 90_000
        );
        assert_eq!(value["measured_peaks"], 4); // 1,2,3,8
        assert_eq!(value["over_reserved"], 1);
        assert_eq!(value["under_reserved"], 1);
        let mae = value["mean_absolute_error_bytes"].as_f64().unwrap();
        assert!((mae - 400.0 / 4.0).abs() < 1e-9, "{mae}");
        assert_eq!(value["peak_rss_bytes"], 1000);
        assert_eq!(value["malformed_rows"], 5); // tickets 7,8,9,10,11

        let agents = value["by_agent"].as_array().unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0]["agent"], "claude");
        assert_eq!(agents[0]["count"], 4); // 1,2,3,11 (8 has malformed attribution)
        assert_eq!(agents[0]["wait_ms"], 50_000 + 20_000 + 100_000);
        assert_eq!(agents[0]["peak_rss_bytes"], 1000);
        assert_eq!(agents[1]["agent"], "codex");
        assert_eq!(agents[1]["count"], 1);
        assert_eq!(agents[1]["wait_ms"], 0);
        assert_eq!(agents[1]["peak_rss_bytes"], 0);

        let projects = value["by_project"].as_array().unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0]["project"], "P-abcdef0");
        assert_eq!(projects[0]["count"], 4);
        assert_eq!(projects[1]["project"], "P-abcdef9");
        assert_eq!(projects[1]["count"], 1);

        assert_eq!(value["incidents"]["failed"], 1);
        assert_eq!(value["incidents"]["rejected"], 0);
        assert_eq!(value["incidents"]["scope_oom"], 1);
        assert_eq!(value["incidents"]["uncertain"], 1);
        assert_eq!(value["pressure_wait_count"], 3); // tickets 1 (wait_log), 2 (blocker), 3

        let text = value.to_string();
        for secret in [
            "CANARY_ATTRIBUTION",
            "SECRET_KIND",
            PROJECT_A,
            "weird-phase",
            "not-bytes",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(text.contains("P-abcdef"));
    }

    #[test]
    fn handles_missing_and_legacy_schema_explicitly() {
        let empty = Connection::open_in_memory().unwrap();
        let missing = report(&empty, 0, 10_000);
        assert_eq!(missing["schema"], "unavailable");
        assert_eq!(missing["started"], 0);
        assert_eq!(missing["by_agent"].as_array().unwrap().len(), 0);
        assert_eq!(missing["incidents"]["failed"], 0);

        // Incidents still count even when job timing tables are absent.
        empty
            .execute_batch(
                "CREATE TABLE incidents(seq INTEGER PRIMARY KEY, ticket INTEGER, kind TEXT, created INTEGER);
                 INSERT INTO incidents VALUES(1,1,'failed',10);",
            )
            .unwrap();
        let with_incidents = report(&empty, 10_000, 12_000);
        assert_eq!(with_incidents["schema"], "unavailable");
        assert_eq!(with_incidents["incidents"]["failed"], 1);

        // Legacy shape before peak, attribution and wait_log existed.
        let legacy = Connection::open_in_memory().unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE jobs(ticket INTEGER PRIMARY KEY, phase TEXT, bytes TEXT);
                 CREATE TABLE timeline(ticket INTEGER PRIMARY KEY, queued_ms INTEGER,
                     started_ms INTEGER, ended_ms INTEGER, cancel TEXT, blocker TEXT);
                 INSERT INTO jobs VALUES(1,'finished','1000');
                 INSERT INTO timeline VALUES(1,900,1000,NULL,NULL,'pressure');",
            )
            .unwrap();
        let old = report(&legacy, 500, 2_000);
        assert_eq!(old["schema"], "legacy");
        assert_eq!(old["started"], 1);
        assert_eq!(old["successful"], 1);
        assert_eq!(old["cumulative_wait_ms"], 100);
        assert_eq!(old["measured_peaks"], 0);
        assert_eq!(old["pressure_wait_count"], 1);
        assert_eq!(old["by_agent"].as_array().unwrap().len(), 0);
        assert_eq!(old["malformed_rows"], 0);

        // Legacy attribution without salted origin contributes no groups.
        let no_attr = fixture();
        add_job(
            &no_attr,
            1,
            "finished",
            "1000",
            Some(
                r#"{"source":"Shell","terminal":null,"parent":null,"workspace":null,"degraded":true}"#,
            ),
        );
        add_timeline(&no_attr, 1, Some(100), Some(200), None, Some(500));
        let value = report(&no_attr, 0, 1_000);
        assert_eq!(value["schema"], "ok");
        assert_eq!(value["started"], 1);
        assert_eq!(value["by_agent"].as_array().unwrap().len(), 0);
        assert_eq!(value["by_project"].as_array().unwrap().len(), 0);
        assert_eq!(value["measured_peaks"], 1);
    }

    #[test]
    fn caps_groups_sorts_and_extends_colliding_project_codes() {
        let c = fixture();
        // Seven projects; the first two share the six-character prefix.
        let ids = [
            "abcdef0000000000000000000000000000000000000000000000000000000001",
            "abcdef0000000010000000000000000000000000000000000000000000000002",
            "bbbbbb0000000000000000000000000000000000000000000000000000000001",
            "cccccc0000000000000000000000000000000000000000000000000000000001",
            "dddddd0000000000000000000000000000000000000000000000000000000001",
            "eeeeee0000000000000000000000000000000000000000000000000000000001",
            "ffffff0000000000000000000000000000000000000000000000000000000001",
        ];
        let mut ticket = 0i64;
        for (index, id) in ids.iter().enumerate() {
            let count = if index < 2 { 2 } else { 1 };
            for _ in 0..count {
                ticket += 1;
                let attr = attribution(&format!("agent{index}"), id);
                add_job(&c, ticket, "finished", "100", Some(&attr));
                add_timeline(&c, ticket, Some(100), Some(200 + ticket), None, Some(100));
            }
        }
        let value = report(&c, 0, 10_000);
        assert_eq!(value["started"], 9);
        let projects = value["by_project"].as_array().unwrap();
        assert_eq!(projects.len(), MAX_GROUPS);
        let first = projects[0]["project"].as_str().unwrap();
        let second = projects[1]["project"].as_str().unwrap();
        assert_eq!(projects[0]["count"], 2);
        assert_eq!(projects[1]["count"], 2);
        assert!(valid_project_code(first) && first.starts_with("P-abcdef"));
        assert!(valid_project_code(second) && second.starts_with("P-abcdef"));
        assert_ne!(first, second, "colliding project prefixes must extend");
        assert!(first.len() > "P-abcdef".len());
        // Only the top six appear even though seven projects exist.
        assert_eq!(projects.iter().filter(|p| p["count"] == 1).count(), 4);

        let agents = value["by_agent"].as_array().unwrap();
        assert_eq!(agents.len(), 6);
        assert!(
            agents
                .iter()
                .all(|entry| entry["agent"].as_str().is_some_and(origin::safe_agent))
        );
    }

    #[test]
    fn lines_are_bounded_and_revalidate_untrusted_input() {
        let c = fixture();
        let attr = attribution("claude", PROJECT_A);
        add_job(&c, 1, "finished", "1000", Some(&attr));
        add_timeline(&c, 1, Some(100), Some(200), Some("pressure"), Some(800));
        c.execute("INSERT INTO wait_log VALUES(1,100,'pressure')", [])
            .unwrap();
        add_incident(&c, 1, "failed", Some(9_500));
        let value = report(&c, 0, NOW);
        let rendered = lines(&value);
        assert!(rendered.len() <= MAX_LINES);
        for line in &rendered {
            assert!(line.chars().count() <= MAX_CHARS, "{line}");
            assert!(!line.chars().any(char::is_control));
        }
        let text = rendered.join("\n");
        assert!(text.contains("Utility: 1 started, 1 successful"), "{text}");
        assert!(text.contains("Measured peaks: 1, peak RSS 800B"), "{text}");
        assert!(text.contains("Reservations: 1 over, 0 under"), "{text}");
        assert!(text.contains("Pressure waits: 1"), "{text}");
        assert!(text.contains("Top agents: claude x1"), "{text}");
        assert!(text.contains("Top projects: P-abcdef x1"), "{text}");
        assert!(text.contains("failed 1"), "{text}");

        let malicious = json!({
            "schema": "secret\nschema",
            "started": u64::MAX,
            "successful": u64::MAX,
            "cumulative_wait_ms": u64::MAX,
            "measured_peaks": u64::MAX,
            "over_reserved": u64::MAX,
            "under_reserved": u64::MAX,
            "mean_absolute_error_bytes": -5.0,
            "peak_rss_bytes": u64::MAX,
            "by_agent": [
                {"agent": "../secret agent", "count": 1, "wait_ms": 1, "peak_rss_bytes": 1},
                {"agent": "claude", "count": 1, "wait_ms": 1, "peak_rss_bytes": 1},
                {"agent": "unknown", "count": 1, "wait_ms": 1, "peak_rss_bytes": 1}
            ],
            "by_project": [
                {"project": "/private/path", "count": 1, "wait_ms": 1, "peak_rss_bytes": 1},
                {"project": "P-xyz", "count": 1, "wait_ms": 1, "peak_rss_bytes": 1},
                {"project": "P-abcdef", "count": 1, "wait_ms": 1, "peak_rss_bytes": 1}
            ],
            "incidents": {"secret_kind": 9, "failed": 1},
            "pressure_wait_count": u64::MAX,
            "malformed_rows": u64::MAX
        });
        let rendered = lines(&malicious);
        assert!(rendered.len() <= MAX_LINES);
        for line in &rendered {
            assert!(line.chars().count() <= MAX_CHARS, "{line}");
        }
        let text = rendered.join("\n");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("/private"), "{text}");
        assert!(!text.contains("unknown x"), "{text}");
        assert!(text.contains("claude x1"), "{text}");
        assert!(text.contains("P-abcdef x1"), "{text}");
        assert!(text.contains("failed 1"), "{text}");
        assert!(text.contains("Schema: unknown"), "{text}");

        let empty = lines(&json!({}));
        assert!(empty.len() <= MAX_LINES);
        for line in &empty {
            assert!(line.chars().count() <= MAX_CHARS, "{line}");
        }
    }

    #[test]
    fn missing_or_malformed_time_window_returns_zeros_without_panic() {
        let c = fixture();
        add_job(&c, 1, "finished", "100", None);
        add_timeline(&c, 1, Some(100), Some(200), None, Some(50));
        let reversed = report(&c, 1_000, 500);
        assert_eq!(reversed["started"], 0);
        assert_eq!(reversed["schema"], "ok");
        let negative = report(&c, -100, -1);
        assert_eq!(negative["started"], 0);

        // Corrupt primitive types in an old-style table do not crash reporting.
        let malformed = Connection::open_in_memory().unwrap();
        malformed
            .execute_batch(
                "CREATE TABLE jobs(ticket INTEGER PRIMARY KEY, phase TEXT, bytes TEXT);
                 CREATE TABLE timeline(ticket INTEGER PRIMARY KEY, started_ms, queued_ms, peak_rss_bytes);
                 INSERT INTO timeline VALUES(1,'oops',NULL,NULL);
                 INSERT INTO jobs VALUES(1,'finished','10');",
            )
            .unwrap();
        let value = report(&malformed, 0, 100);
        assert_eq!(value["schema"], "legacy");
        assert_eq!(value["started"], 0);
        assert_eq!(value["malformed_rows"], 1);
    }
}
