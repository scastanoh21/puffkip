//! Read-only reports over the private operational database.
//!
//! Reports expose a deliberately small, path-free view: the recorded host
//! value, job phases and sizes, timestamps and incident labels. Project paths,
//! arbitrary labels and other internal values are never selected for output.
//! Legacy rows without a timestamp are counted separately from the requested
//! time window. Measured peaks are additive: output without them is unchanged.

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const PHASES: [&str; 7] = [
    "queued",
    "running",
    "finished",
    "failed",
    "uncertain",
    "cancelled",
    "rejected",
];

/// Flattened report subcommands.
#[derive(clap::Args, Debug, Clone)]
pub struct Args {
    #[command(subcommand)]
    pub command: Command,
}

impl From<Command> for Args {
    fn from(command: Command) -> Self {
        Self { command }
    }
}

/// Read-only report commands.
#[derive(clap::Subcommand, Debug, Clone)]
pub enum Command {
    /// List recent jobs in the requested time window.
    History {
        #[command(flatten)]
        filters: crate::views::Filters,
        /// Relative time window such as 30m, 12h, 7d or 2w.
        #[arg(
            long,
            default_value = "7d",
            value_name = "DURATION",
            value_parser = parse_since_arg
        )]
        since: String,
        /// Maximum number of jobs to print (1 to 200).
        #[arg(long, default_value_t = 50, value_parser = parse_limit)]
        limit: u32,
    },
    /// Summarize job counts and bytes in the requested time window.
    Stats {
        /// Relative time window such as 30m, 12h, 7d or 2w.
        #[arg(
            long,
            default_value = "7d",
            value_name = "DURATION",
            value_parser = parse_since_arg
        )]
        since: String,
        /// Count only jobs belonging to this project path.
        #[arg(long, value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// List recent incidents in the requested time window.
    Incidents {
        /// Relative time window such as 30m, 12h, 7d or 2w.
        #[arg(
            long,
            default_value = "7d",
            value_name = "DURATION",
            value_parser = parse_since_arg
        )]
        since: String,
        /// Maximum number of incidents to print (1 to 200).
        #[arg(long, default_value_t = 50, value_parser = parse_limit)]
        limit: u32,
    },
}

/// Execute a read-only report against the local database.
pub fn execute(cmd: Command, json: bool) -> io::Result<i32> {
    let conn = crate::database::reader()?;
    let now = unix_now();
    let mut out = io::stdout().lock();
    execute_with(&conn, cmd, json, now, &mut out)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct JobRow {
    ticket: i64,
    phase: String,
    bytes: u64,
    created: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_rss_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reserved_vs_peak_ratio: Option<f64>,
}

#[derive(Debug)]
struct HistoryReport {
    host: String,
    since: String,
    unknown_time: u64,
    jobs: Vec<JobRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct IncidentRow {
    seq: i64,
    ticket: i64,
    kind: String,
    created: i64,
}

#[derive(Debug)]
struct IncidentsReport {
    host: String,
    since: String,
    unknown_time: u64,
    incidents: Vec<IncidentRow>,
}

#[derive(Debug)]
struct StatsReport {
    host: String,
    since: String,
    unknown_time: u64,
    workloads: std::collections::BTreeMap<String, u64>,
    total_jobs: u64,
    total_bytes: u64,
    counts: [u64; 7],
    bytes: [u64; 7],
    peaks: Peaks,
}

/// Jobs in the window with a measured peak resident set.
#[derive(Debug, Default)]
struct Peaks {
    jobs: u64,
    reserved_bytes: u64,
    peak_bytes: u64,
    max_peak_bytes: u64,
}

impl Peaks {
    fn add(&mut self, reserved: u64, peak: Option<u64>) {
        let Some(peak) = peak.filter(|&p| p > 0) else {
            return;
        };
        self.jobs = self.jobs.saturating_add(1);
        self.reserved_bytes = self.reserved_bytes.saturating_add(reserved);
        self.peak_bytes = self.peak_bytes.saturating_add(peak);
        self.max_peak_bytes = self.max_peak_bytes.max(peak);
    }

    /// Reserved bytes per peak byte across measured jobs, weighted by size.
    fn ratio(&self) -> Option<f64> {
        crate::timeline::reserved_vs_peak_ratio(self.reserved_bytes, Some(self.peak_bytes))
    }
}

/// The peak column, or NULL on a database the daemon has not migrated yet.
fn peak_select(conn: &Connection) -> io::Result<&'static str> {
    let has_timeline: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='timeline')",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let present = has_timeline && crate::timeline::has_peak_column(conn)?;
    Ok(if present {
        "(SELECT t.peak_rss_bytes FROM timeline t WHERE t.ticket = jobs.ticket)"
    } else {
        "NULL"
    })
}

fn execute_with(
    conn: &Connection,
    cmd: Command,
    json: bool,
    now: i64,
    out: &mut dyn Write,
) -> io::Result<i32> {
    match cmd {
        Command::History {
            since,
            limit,
            filters,
        } => {
            if filters != Default::default() {
                return crate::views::cli(
                    filters,
                    Some((cutoff(now, parse_since(&since)?), limit)),
                    json,
                );
            }
            let report = load_history(conn, &since, limit, now)?;
            if json {
                let value = serde_json::json!({
                    "host": report.host,
                    "since": report.since,
                    "unknown_time": report.unknown_time,
                    "jobs": report.jobs,
                });
                write_json(out, &value)?;
            } else {
                write_history(out, &report)?;
            }
        }
        Command::Stats { since, project } => {
            let project = match project {
                Some(path) => Some(crate::database::project(path.as_path())?),
                None => None,
            };
            let report = load_stats(conn, &since, project.as_deref(), now)?;
            if json {
                let mut phases = serde_json::Map::new();
                let mut bytes_by_phase = serde_json::Map::new();
                for (index, phase) in PHASES.iter().enumerate() {
                    phases.insert(
                        (*phase).to_owned(),
                        serde_json::Value::from(report.counts[index]),
                    );
                    bytes_by_phase.insert(
                        (*phase).to_owned(),
                        serde_json::Value::from(report.bytes[index]),
                    );
                }
                let mut value = serde_json::json!({
                    "host": report.host,
                    "since": report.since,
                    "unknown_time": report.unknown_time,
                    "total_jobs": report.total_jobs,
                    "total_bytes": report.total_bytes,
                    "workloads":report.workloads,
                    "phases": phases,
                    "bytes_by_phase": bytes_by_phase,
                });
                if report.peaks.jobs > 0 {
                    value["measured_jobs"] = report.peaks.jobs.into();
                    value["peak_rss_bytes"] = report.peaks.max_peak_bytes.into();
                    value["reserved_vs_peak_ratio"] = report.peaks.ratio().into();
                }
                write_json(out, &value)?;
            } else {
                write_stats(out, &report)?;
            }
        }
        Command::Incidents { since, limit } => {
            let report = load_incidents(conn, &since, limit, now)?;
            if json {
                let value = serde_json::json!({
                    "host": report.host,
                    "since": report.since,
                    "unknown_time": report.unknown_time,
                    "incidents": report.incidents,
                });
                write_json(out, &value)?;
            } else {
                write_incidents(out, &report)?;
            }
        }
    }
    Ok(0)
}

fn load_history(
    conn: &Connection,
    since_raw: &str,
    limit: u32,
    now: i64,
) -> io::Result<HistoryReport> {
    let host = load_host(conn)?;
    let seconds = parse_since(since_raw)?;
    let cutoff = cutoff(now, seconds);
    let limit = effective_limit(limit);
    let unknown_time = count_rows(
        conn,
        "SELECT COUNT(*) FROM jobs WHERE created IS NULL",
        rusqlite::params![],
    )?;
    let mut statement = conn
        .prepare(&format!(
            "SELECT ticket, phase, bytes, created, {} FROM jobs \
             WHERE created IS NOT NULL AND created >= ?1 \
             ORDER BY created DESC, ticket DESC LIMIT ?2",
            peak_select(conn)?
        ))
        .map_err(sql_error)?;
    let rows = statement
        .query_map(rusqlite::params![cutoff, limit], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<u64>>(4)?,
            ))
        })
        .map_err(sql_error)?;
    let mut jobs = Vec::new();
    for row in rows {
        let (ticket, phase, bytes, created, peak) = row.map_err(sql_error)?;
        let bytes = parse_bytes(bytes.as_deref());
        let peak_rss_bytes = peak.filter(|&p| p > 0);
        jobs.push(JobRow {
            ticket,
            phase: validate_phase(&phase)?,
            bytes,
            created,
            peak_rss_bytes,
            reserved_vs_peak_ratio: crate::timeline::reserved_vs_peak_ratio(bytes, peak_rss_bytes),
        });
    }
    Ok(HistoryReport {
        host,
        since: since_raw.to_owned(),
        unknown_time,
        jobs,
    })
}

fn load_incidents(
    conn: &Connection,
    since_raw: &str,
    limit: u32,
    now: i64,
) -> io::Result<IncidentsReport> {
    let host = load_host(conn)?;
    let seconds = parse_since(since_raw)?;
    let cutoff = cutoff(now, seconds);
    let limit = effective_limit(limit);
    let unknown_time = count_rows(
        conn,
        "SELECT COUNT(*) FROM incidents WHERE created IS NULL",
        rusqlite::params![],
    )?;
    let mut statement = conn
        .prepare(
            "SELECT seq, ticket, kind, created FROM incidents \
             WHERE created IS NOT NULL AND created >= ?1 \
             ORDER BY created DESC, seq DESC LIMIT ?2",
        )
        .map_err(sql_error)?;
    let rows = statement
        .query_map(rusqlite::params![cutoff, limit], |row| {
            Ok(IncidentRow {
                seq: row.get(0)?,
                ticket: row.get(1)?,
                kind: row.get(2)?,
                created: row.get(3)?,
            })
        })
        .map_err(sql_error)?;
    let mut incidents = Vec::new();
    for row in rows {
        incidents.push(row.map_err(sql_error)?);
    }
    Ok(IncidentsReport {
        host,
        since: since_raw.to_owned(),
        unknown_time,
        incidents,
    })
}

fn load_stats(
    conn: &Connection,
    since_raw: &str,
    project: Option<&str>,
    now: i64,
) -> io::Result<StatsReport> {
    let host = load_host(conn)?;
    let seconds = parse_since(since_raw)?;
    let cutoff = cutoff(now, seconds);
    let unknown_time = count_rows(
        conn,
        "SELECT COUNT(*) FROM jobs WHERE created IS NULL AND (?1 IS NULL OR project = ?1)",
        rusqlite::params![project],
    )?;
    let mut statement = conn
        .prepare(&format!(
            "SELECT phase, bytes, work, {} FROM jobs \
             WHERE created IS NOT NULL AND created >= ?2 AND (?1 IS NULL OR project = ?1)",
            peak_select(conn)?
        ))
        .map_err(sql_error)?;
    let rows = statement
        .query_map(rusqlite::params![project, cutoff], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<u64>>(3)?,
            ))
        })
        .map_err(sql_error)?;
    let mut report = StatsReport {
        host,
        since: since_raw.to_owned(),
        unknown_time,
        workloads: Default::default(),
        total_jobs: 0,
        total_bytes: 0,
        counts: [0; 7],
        bytes: [0; 7],
        peaks: Peaks::default(),
    };
    for row in rows {
        let (phase, bytes, work, peak) = row.map_err(sql_error)?;
        use clap::ValueEnum;
        let label = work
            .filter(|s| crate::learning::Work::from_str(s, false).is_ok())
            .unwrap_or_else(|| "unknown".into());
        *report.workloads.entry(label).or_default() += 1;
        let phase = validate_phase(&phase)?;
        let index = phase_index(&phase)?;
        let bytes = parse_bytes(bytes.as_deref());
        report.total_jobs = report.total_jobs.saturating_add(1);
        report.total_bytes = report.total_bytes.saturating_add(bytes);
        report.counts[index] = report.counts[index].saturating_add(1);
        report.bytes[index] = report.bytes[index].saturating_add(bytes);
        report.peaks.add(bytes, peak);
    }
    Ok(report)
}

fn load_host(conn: &Connection) -> io::Result<String> {
    conn.query_row("SELECT value FROM meta WHERE key = 'host'", [], |row| {
        row.get::<_, String>(0)
    })
    .optional()
    .map_err(sql_error)?
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "host value is not recorded"))
}

fn count_rows<P: rusqlite::Params>(conn: &Connection, sql: &str, params: P) -> io::Result<u64> {
    let count: i64 = conn
        .query_row(sql, params, |row| row.get(0))
        .map_err(sql_error)?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn cutoff(now: i64, seconds: u64) -> i64 {
    let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
    now.saturating_sub(seconds)
}

fn effective_limit(limit: u32) -> i64 {
    i64::from(limit.clamp(1, 200))
}

fn parse_bytes(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

pub(crate) fn validate_phase(raw: &str) -> io::Result<String> {
    let index = phase_index(raw)?;
    Ok(PHASES[index].to_owned())
}

fn phase_index(raw: &str) -> io::Result<usize> {
    PHASES
        .iter()
        .position(|phase| *phase == raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unrecognized job phase"))
}

fn parse_limit(value: &str) -> Result<u32, String> {
    let parsed = value
        .parse::<u32>()
        .map_err(|_| "limit must be an integer from 1 to 200".to_owned())?;
    if (1..=200).contains(&parsed) {
        Ok(parsed)
    } else {
        Err("limit must be between 1 and 200".to_owned())
    }
}

fn parse_since_arg(value: &str) -> Result<String, String> {
    parse_since(value)
        .map(|_| value.to_owned())
        .map_err(|error| error.to_string())
}

fn parse_since(input: &str) -> io::Result<u64> {
    let text = input.trim();
    if text.is_empty() {
        return Err(invalid_input("since must be a duration such as 7d"));
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut total = 0u64;
    let mut parts = 0usize;
    while index < bytes.len() {
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if start == index {
            return Err(invalid_input("since must be a duration such as 7d"));
        }
        let number = text[start..index]
            .parse::<u64>()
            .map_err(|_| invalid_input("since is too large"))?;
        if index >= bytes.len() {
            return Err(invalid_input("since needs a unit: s, m, h, d or w"));
        }
        let unit = bytes[index].to_ascii_lowercase();
        index += 1;
        let multiplier = match unit {
            b's' => 1u64,
            b'm' => 60,
            b'h' => 3_600,
            b'd' => 86_400,
            b'w' => 604_800,
            _ => return Err(invalid_input("since needs a unit: s, m, h, d or w")),
        };
        let seconds = number
            .checked_mul(multiplier)
            .ok_or_else(|| invalid_input("since is too large"))?;
        total = total
            .checked_add(seconds)
            .ok_or_else(|| invalid_input("since is too large"))?;
        parts += 1;
    }
    if parts == 0 {
        return Err(invalid_input("since must be a duration such as 7d"));
    }
    Ok(total)
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn sql_error(error: rusqlite::Error) -> io::Error {
    io::Error::other(format!("report query failed: {error}"))
}

fn unix_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

fn safe_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            output.extend(ch.escape_default());
        } else {
            output.push(ch);
        }
    }
    output
}

fn write_json(out: &mut dyn Write, value: &serde_json::Value) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(io::Error::other)?;
    out.write_all(b"\n")
}

fn write_history(out: &mut dyn Write, report: &HistoryReport) -> io::Result<()> {
    writeln!(out, "host: {}", safe_text(&report.host))?;
    writeln!(out, "since: {}", safe_text(&report.since))?;
    writeln!(out, "unknown_time: {}", report.unknown_time)?;
    if report.jobs.is_empty() {
        writeln!(out, "jobs: none")?;
    } else {
        let measured = report.jobs.iter().any(|job| job.peak_rss_bytes.is_some());
        if measured {
            writeln!(
                out,
                "ticket\tphase\tbytes\tcreated\tpeak_rss_bytes\treserved_vs_peak"
            )?;
        } else {
            writeln!(out, "ticket\tphase\tbytes\tcreated")?;
        }
        for job in &report.jobs {
            write!(
                out,
                "{}\t{}\t{}\t{}",
                job.ticket, job.phase, job.bytes, job.created
            )?;
            if measured {
                let unknown = || "unknown".to_owned();
                write!(
                    out,
                    "\t{}\t{}",
                    job.peak_rss_bytes.map_or_else(unknown, |p| p.to_string()),
                    job.reserved_vs_peak_ratio
                        .map_or_else(unknown, |r| format!("{r:.2}"))
                )?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

fn write_incidents(out: &mut dyn Write, report: &IncidentsReport) -> io::Result<()> {
    writeln!(out, "host: {}", safe_text(&report.host))?;
    writeln!(out, "since: {}", safe_text(&report.since))?;
    writeln!(out, "unknown_time: {}", report.unknown_time)?;
    if report.incidents.is_empty() {
        writeln!(out, "incidents: none")?;
    } else {
        writeln!(out, "seq\tticket\tkind\tcreated")?;
        for incident in &report.incidents {
            writeln!(
                out,
                "{}\t{}\t{}\t{}",
                incident.seq,
                incident.ticket,
                safe_text(&incident.kind),
                incident.created
            )?;
        }
    }
    Ok(())
}

fn write_stats(out: &mut dyn Write, report: &StatsReport) -> io::Result<()> {
    writeln!(out, "host: {}", safe_text(&report.host))?;
    writeln!(out, "since: {}", safe_text(&report.since))?;
    writeln!(out, "unknown_time: {}", report.unknown_time)?;
    writeln!(out, "total_jobs: {}", report.total_jobs)?;
    writeln!(out, "total_bytes: {}", report.total_bytes)?;
    for (name, count) in &report.workloads {
        writeln!(out, "workload {name} jobs={count}")?;
    }
    for (index, phase) in PHASES.iter().enumerate() {
        writeln!(
            out,
            "phase {phase} jobs={} bytes={}",
            report.counts[index], report.bytes[index]
        )?;
    }
    if let Some(ratio) = report.peaks.ratio() {
        writeln!(
            out,
            "peak measured_jobs={} peak_rss_bytes={} reserved_vs_peak_ratio={ratio:.2}",
            report.peaks.jobs, report.peaks.max_peak_bytes
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_database() -> Connection {
        let conn = Connection::open_in_memory().expect("open memory database");
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE jobs(
                 ticket INTEGER PRIMARY KEY,
                 phase TEXT,
                 bytes TEXT,
                 created INTEGER,
                 project TEXT,
                 work TEXT
             );
             CREATE TABLE incidents(
                 seq INTEGER PRIMARY KEY,
                 ticket INTEGER,
                 kind TEXT,
                 created INTEGER
             );",
        )
        .expect("create schema");
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('host', ?1)",
            ["host-raw-123"],
        )
        .expect("record host");
        conn
    }

    fn add_job(
        conn: &Connection,
        ticket: i64,
        phase: &str,
        bytes: &str,
        created: Option<i64>,
        project: Option<&str>,
        work: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO jobs(ticket, phase, bytes, created, project, work) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![ticket, phase, bytes, created, project, work],
        )
        .expect("insert job");
    }

    fn add_incident(conn: &Connection, seq: i64, ticket: i64, kind: &str, created: Option<i64>) {
        conn.execute(
            "INSERT INTO incidents(seq, ticket, kind, created) VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![seq, ticket, kind, created],
        )
        .expect("insert incident");
    }

    fn render(conn: &Connection, cmd: Command, json: bool, now: i64) -> Vec<u8> {
        let mut output = Vec::new();
        execute_with(conn, cmd, json, now, &mut output).expect("execute report");
        output
    }

    fn json_output(conn: &Connection, cmd: Command, now: i64) -> serde_json::Value {
        let output = render(conn, cmd, true, now);
        serde_json::from_slice(&output).expect("valid json")
    }

    fn keys(value: &serde_json::Value) -> Vec<&str> {
        let mut names: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn parses_since_durations() {
        assert_eq!(parse_since("30s").unwrap(), 30);
        assert_eq!(parse_since("15m").unwrap(), 900);
        assert_eq!(parse_since("12h").unwrap(), 43_200);
        assert_eq!(parse_since("7d").unwrap(), 604_800);
        assert_eq!(parse_since("2w").unwrap(), 1_209_600);
        assert_eq!(parse_since("1d12h").unwrap(), 129_600);
        assert_eq!(parse_since(" 7D ").unwrap(), 604_800);
        for invalid in ["", "7", "d", "-7d", "7x", "1d-2h"] {
            let error = parse_since(invalid).expect_err("invalid duration");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn limits_are_bounded() {
        assert_eq!(parse_limit("1").unwrap(), 1);
        assert_eq!(parse_limit("50").unwrap(), 50);
        assert_eq!(parse_limit("200").unwrap(), 200);
        assert!(parse_limit("0").is_err());
        assert!(parse_limit("201").is_err());
        assert!(parse_limit("many").is_err());
        assert_eq!(effective_limit(0), 1);
        assert_eq!(effective_limit(500), 200);
    }

    #[test]
    fn history_filters_orders_limits_and_hides_paths() {
        let conn = memory_database();
        add_job(
            &conn,
            1,
            "finished",
            "1024",
            Some(9000),
            Some("/private/project-alpha"),
            Some("cargo build /private/work-alpha"),
        );
        add_job(
            &conn,
            2,
            "failed",
            "2048",
            Some(9000),
            Some("/private/project-alpha"),
            Some("cargo test /private/work-beta"),
        );
        add_job(
            &conn,
            3,
            "queued",
            "512",
            Some(5000),
            Some("/private/project-gamma"),
            Some("make /private/work-gamma"),
        );
        add_job(
            &conn,
            4,
            "uncertain",
            "not-a-number",
            None,
            Some("/private/project-legacy"),
            Some("legacy /private/work-legacy"),
        );

        let report = load_history(&conn, "1h", 2, 10_000).expect("history");
        assert_eq!(report.host, "host-raw-123");
        assert_eq!(report.unknown_time, 1);
        assert_eq!(
            report.jobs.iter().map(|job| job.ticket).collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!(report.jobs[0].bytes, 2048);

        let value = json_output(
            &conn,
            Command::History {
                filters: Default::default(),
                since: "1h".to_owned(),
                limit: 2,
            },
            10_000,
        );
        assert_eq!(value["host"], "host-raw-123");
        assert_eq!(value["since"], "1h");
        assert_eq!(value["unknown_time"], 1);
        let jobs = value["jobs"].as_array().expect("jobs array");
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0]["ticket"], 2);
        assert_eq!(jobs[0]["phase"], "failed");
        assert_eq!(jobs[0]["bytes"], 2048);
        assert_eq!(jobs[0]["created"], 9000);
        assert_eq!(keys(&jobs[0]), vec!["bytes", "created", "phase", "ticket"]);

        let human = String::from_utf8(render(
            &conn,
            Command::History {
                filters: Default::default(),
                since: "1h".to_owned(),
                limit: 50,
            },
            false,
            10_000,
        ))
        .expect("utf8");
        assert!(human.contains("host: host-raw-123"));
        assert!(human.contains("unknown_time: 1"));
        assert!(human.contains("2\tfailed\t2048\t9000"));
        assert!(!human.contains("/private"));
        assert!(!human.contains("cargo"));
        assert!(!human.contains("legacy /private"));
    }

    #[test]
    fn stats_aggregates_window_phases_bytes_and_project_filter() {
        let conn = memory_database();
        add_job(
            &conn,
            1,
            "finished",
            "1000",
            Some(9000),
            Some("resolved-alpha"),
            Some("work-a"),
        );
        add_job(
            &conn,
            2,
            "finished",
            "2000",
            Some(9500),
            Some("resolved-alpha"),
            Some("work-b"),
        );
        add_job(
            &conn,
            3,
            "failed",
            "4000",
            Some(8000),
            Some("resolved-beta"),
            Some("work-c"),
        );
        add_job(
            &conn,
            4,
            "queued",
            "500",
            Some(1000),
            Some("resolved-alpha"),
            Some("work-d"),
        );
        add_job(
            &conn,
            5,
            "cancelled",
            "700",
            None,
            Some("resolved-alpha"),
            Some("work-e"),
        );
        add_job(
            &conn,
            6,
            "rejected",
            "300",
            None,
            Some("resolved-beta"),
            Some("work-f"),
        );

        let filtered = load_stats(&conn, "1h", Some("resolved-alpha"), 10_000).expect("stats");
        assert_eq!(filtered.unknown_time, 1);
        assert_eq!(filtered.total_jobs, 2);
        assert_eq!(filtered.total_bytes, 3000);
        assert_eq!(filtered.counts[2], 2);
        assert_eq!(filtered.bytes[2], 3000);
        assert_eq!(filtered.counts.iter().sum::<u64>(), 2);

        let all = json_output(
            &conn,
            Command::Stats {
                since: "1h".to_owned(),
                project: None,
            },
            10_000,
        );
        assert_eq!(all["host"], "host-raw-123");
        assert_eq!(all["since"], "1h");
        assert_eq!(all["unknown_time"], 2);
        assert_eq!(all["total_jobs"], 3);
        assert_eq!(all["total_bytes"], 7000);
        assert_eq!(all["phases"]["finished"], 2);
        assert_eq!(all["phases"]["failed"], 1);
        assert_eq!(all["phases"]["queued"], 0);
        assert_eq!(all["bytes_by_phase"]["failed"], 4000);
        assert_eq!(all["bytes_by_phase"]["finished"], 3000);
        for phase in PHASES {
            assert!(all["phases"].get(phase).is_some());
            assert!(all["bytes_by_phase"].get(phase).is_some());
        }
        let serialized = serde_json::to_string(&all).expect("serialize");
        assert!(!serialized.contains("resolved-"));
        assert!(!serialized.contains("work-"));

        let human = String::from_utf8(render(
            &conn,
            Command::Stats {
                since: "1h".to_owned(),
                project: None,
            },
            false,
            10_000,
        ))
        .expect("utf8");
        assert!(human.contains("host: host-raw-123"));
        assert!(human.contains("phase finished jobs=2 bytes=3000"));
        assert!(human.contains("phase failed jobs=1 bytes=4000"));
        assert!(human.contains("unknown_time: 2"));
        assert!(!human.contains("resolved-"));
        assert!(!human.contains("work-"));
    }

    #[test]
    fn peaks_are_additive_in_history_and_stats() {
        let conn = memory_database();
        add_job(&conn, 1, "finished", "3000", Some(9000), None, None);
        add_job(&conn, 2, "finished", "1000", Some(9100), None, None);
        add_job(&conn, 3, "running", "500", Some(9200), None, None);
        let history = Command::History {
            filters: Default::default(),
            since: "1h".to_owned(),
            limit: 50,
        };
        let stats = Command::Stats {
            since: "1h".to_owned(),
            project: None,
        };
        // Without a migrated timeline the output keeps its original shape.
        let before = json_output(&conn, history.clone(), 10_000);
        assert_eq!(
            keys(&before["jobs"][0]),
            vec!["bytes", "created", "phase", "ticket"]
        );
        let plain = json_output(&conn, stats.clone(), 10_000);
        assert!(plain.get("peak_rss_bytes").is_none());
        assert!(plain.get("reserved_vs_peak_ratio").is_none());

        crate::timeline::migrate(&conn).expect("migrate timeline");
        crate::timeline::peak(&conn, 1, 1000).expect("peak 1");
        crate::timeline::peak(&conn, 2, 2000).expect("peak 2");

        let after = json_output(&conn, history.clone(), 10_000);
        let jobs = after["jobs"].as_array().expect("jobs");
        assert_eq!(jobs[0]["ticket"], 3);
        assert_eq!(keys(&jobs[0]), vec!["bytes", "created", "phase", "ticket"]);
        assert_eq!(jobs[1]["peak_rss_bytes"], 2000);
        assert_eq!(jobs[1]["reserved_vs_peak_ratio"], 0.5);
        assert_eq!(jobs[2]["peak_rss_bytes"], 1000);
        assert_eq!(jobs[2]["reserved_vs_peak_ratio"], 3.0);

        let totals = json_output(&conn, stats.clone(), 10_000);
        assert_eq!(totals["total_jobs"], 3);
        assert_eq!(totals["measured_jobs"], 2);
        assert_eq!(totals["peak_rss_bytes"], 2000);
        assert_eq!(totals["reserved_vs_peak_ratio"], 1.333);

        let human = String::from_utf8(render(&conn, history, false, 10_000)).expect("utf8");
        assert!(human.contains("ticket\tphase\tbytes\tcreated\tpeak_rss_bytes"));
        assert!(human.contains("1\tfinished\t3000\t9000\t1000\t3.00"));
        assert!(human.contains("3\trunning\t500\t9200\tunknown\tunknown"));
        let human = String::from_utf8(render(&conn, stats, false, 10_000)).expect("utf8");
        assert!(
            human.contains("peak measured_jobs=2 peak_rss_bytes=2000 reserved_vs_peak_ratio=1.33")
        );
    }

    #[test]
    fn incidents_filter_order_limit_and_hide_unlisted_columns() {
        let conn = memory_database();
        add_incident(&conn, 1, 10, "pressure", Some(9000));
        add_incident(&conn, 2, 11, "oom", Some(9500));
        add_incident(&conn, 3, 12, "legacy", None);
        add_incident(&conn, 4, 13, "stale", Some(1000));

        let value = json_output(
            &conn,
            Command::Incidents {
                since: "1h".to_owned(),
                limit: 1,
            },
            10_000,
        );
        assert_eq!(value["host"], "host-raw-123");
        assert_eq!(value["since"], "1h");
        assert_eq!(value["unknown_time"], 1);
        let incidents = value["incidents"].as_array().expect("incident array");
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0]["seq"], 2);
        assert_eq!(incidents[0]["ticket"], 11);
        assert_eq!(incidents[0]["kind"], "oom");
        assert_eq!(incidents[0]["created"], 9500);
        assert_eq!(
            keys(&incidents[0]),
            vec!["created", "kind", "seq", "ticket"]
        );

        let human = String::from_utf8(render(
            &conn,
            Command::Incidents {
                since: "1h".to_owned(),
                limit: 50,
            },
            false,
            10_000,
        ))
        .expect("utf8");
        assert!(human.contains("host: host-raw-123"));
        assert!(human.contains("unknown_time: 1"));
        assert!(human.contains("2\t11\toom\t9500"));
        assert!(!human.contains("stale"));
        assert!(!human.contains("legacy\t"));
    }

    #[test]
    fn human_output_escapes_control_characters_while_json_keeps_host_raw() {
        let conn = memory_database();
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'host'",
            ["line\nforged\u{1b}[31m"],
        )
        .expect("update host");
        add_incident(&conn, 1, 7, "bad\nkind", Some(9000));

        let history = String::from_utf8(render(
            &conn,
            Command::History {
                filters: Default::default(),
                since: "1h".to_owned(),
                limit: 50,
            },
            false,
            10_000,
        ))
        .expect("utf8");
        assert!(history.contains("host: line\\nforged\\u{1b}[31m"));
        assert!(!history.contains("line\nforged"));
        assert_eq!(history.lines().count(), 4);

        let incidents = String::from_utf8(render(
            &conn,
            Command::Incidents {
                since: "1h".to_owned(),
                limit: 50,
            },
            false,
            10_000,
        ))
        .expect("utf8");
        assert!(incidents.contains("1\t7\tbad\\nkind\t9000"));
        assert!(!incidents.contains("bad\nkind"));

        let value = json_output(
            &conn,
            Command::History {
                filters: Default::default(),
                since: "1h".to_owned(),
                limit: 50,
            },
            10_000,
        );
        assert_eq!(value["host"], "line\nforged\u{1b}[31m");
    }

    #[test]
    fn rejects_unrecognized_phase_without_echoing_it() {
        let conn = memory_database();
        add_job(
            &conn,
            1,
            "/private/phase-note",
            "10",
            Some(9000),
            None,
            None,
        );
        let error = execute_with(
            &conn,
            Command::History {
                filters: Default::default(),
                since: "1h".to_owned(),
                limit: 50,
            },
            false,
            10_000,
            &mut Vec::new(),
        )
        .expect_err("invalid phase");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("/private"));
    }

    #[test]
    fn missing_host_is_reported_without_inventing_one() {
        let conn = Connection::open_in_memory().expect("open memory database");
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE jobs(
                 ticket INTEGER PRIMARY KEY,
                 phase TEXT,
                 bytes TEXT,
                 created INTEGER,
                 project TEXT,
                 work TEXT
             );
             CREATE TABLE incidents(
                 seq INTEGER PRIMARY KEY,
                 ticket INTEGER,
                 kind TEXT,
                 created INTEGER
             );",
        )
        .expect("create schema");
        let error = load_history(&conn, "7d", 50, 10_000).expect_err("missing host");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
