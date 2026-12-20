//! Bounded per-ticket timing, cancellation and wait-reason history.
//!
//! All timestamps are Unix UTC milliseconds. Legacy rows keep unknown times as
//! NULL and events never invent a start time that was not observed. The caller
//! owns the surrounding transaction; this module performs only DML and schema
//! creation without foreign keys so legacy and running jobs stay compatible.
//! Columns are only ever added, nullable, so older rows read as unknown.
use crate::protocol::Phase;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io;

const CANCEL_CODES: [&str; 7] = [
    "requested",
    "disconnected",
    "offer_failed",
    "recheck",
    "restart",
    "recovered",
    "unknown",
];
const BLOCKER_CODES: [&str; 10] = [
    "memory", "pressure", "capacity", "queue", "draining", "sample", "cpu", "external", "cooldown",
    "unknown",
];
const WAIT_LOG_LIMIT: i64 = 16;

/// One ticket's history as `timeline --json` prints it.
///
/// Fields added after the first release default when absent, so JSON written
/// by older builds still parses.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Timeline {
    pub ticket: u64,
    pub queued_ms: Option<u64>,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub wait_ms: Option<u64>,
    pub run_ms: Option<u64>,
    pub cancel: Option<String>,
    pub blocker: Option<String>,
    #[serde(default)]
    pub changes: Vec<Change>,
    /// Memory reserved for the ticket.
    #[serde(default)]
    pub reserved_bytes: Option<u64>,
    /// Largest measured resident set of the ticket's process tree.
    #[serde(default)]
    pub peak_rss_bytes: Option<u64>,
    /// See [`reserved_vs_peak_ratio`].
    #[serde(default)]
    pub reserved_vs_peak_ratio: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub at_ms: u64,
    pub reason: String,
}

/// How many times the reservation covers the measured peak, rounded to three
/// decimals: above 1.0 the ticket reserved more than it used. `None` when no
/// positive peak was measured.
pub fn reserved_vs_peak_ratio(reserved: u64, peak: Option<u64>) -> Option<f64> {
    let peak = peak.filter(|&p| p > 0)?;
    Some((reserved as f64 / peak as f64 * 1000.0).round() / 1000.0)
}

fn db(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn ticket_id(ticket: u64) -> io::Result<i64> {
    i64::try_from(ticket).map_err(|_| invalid_input("ticket out of range"))
}

fn now_ms() -> io::Result<i64> {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| io::Error::other("clock before Unix epoch"))?
        .as_millis();
    Ok(i64::try_from(ms).unwrap_or(i64::MAX))
}

fn ensure(c: &Connection, ticket: i64) -> io::Result<()> {
    c.execute(
        "INSERT INTO timeline(ticket) VALUES(?1) ON CONFLICT(ticket) DO NOTHING",
        params![ticket],
    )
    .map_err(db)?;
    Ok(())
}

pub(crate) fn migrate(c: &Connection) -> io::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS timeline(
             ticket INTEGER PRIMARY KEY,
             queued_ms INTEGER,
             started_ms INTEGER,
             ended_ms INTEGER,
             cancel TEXT,
             blocker TEXT
         );
         CREATE TABLE IF NOT EXISTS wait_log(
             ticket INTEGER,
             at_ms INTEGER,
             reason TEXT
         );
         CREATE INDEX IF NOT EXISTS wait_log_ticket_at ON wait_log(ticket, at_ms);
         CREATE INDEX IF NOT EXISTS wait_log_at ON wait_log(at_ms);",
    )
    .map_err(db)?;
    if !has_peak_column(c)? {
        c.execute_batch("ALTER TABLE timeline ADD COLUMN peak_rss_bytes INTEGER")
            .map_err(db)?;
    }
    let has_jobs: bool = c
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='jobs')",
            [],
            |r| r.get(0),
        )
        .map_err(db)?;
    if has_jobs {
        // Existing jobs predate timeline history: rows exist with unknown times.
        c.execute(
            "INSERT OR IGNORE INTO timeline(ticket) SELECT ticket FROM jobs",
            [],
        )
        .map_err(db)?;
    }
    Ok(())
}

/// Whether `timeline` has the additive peak column. Readers check before
/// selecting it because a database is migrated only when the daemon opens it.
pub(crate) fn has_peak_column(c: &Connection) -> io::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('timeline') WHERE name='peak_rss_bytes')",
        [],
        |r| r.get(0),
    )
    .map_err(db)
}

/// Record a measured peak resident set for a ticket, keeping the largest.
/// A zero peak is no measurement and leaves the row unchanged.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the store records peaks at main exit once Wave 2 integration wires it"
    )
)]
pub(crate) fn peak(c: &Connection, ticket: u64, bytes: u64) -> io::Result<()> {
    let ticket = ticket_id(ticket)?;
    let bytes = i64::try_from(bytes).map_err(|_| invalid_input("peak out of range"))?;
    if bytes == 0 {
        return Ok(());
    }
    ensure(c, ticket)?;
    c.execute(
        "UPDATE timeline SET peak_rss_bytes = MAX(COALESCE(peak_rss_bytes, 0), ?2)
         WHERE ticket = ?1",
        params![ticket, bytes],
    )
    .map_err(db)?;
    Ok(())
}

pub(crate) fn event(
    c: &Connection,
    ticket: u64,
    phase: &Phase,
    cancel: Option<&str>,
) -> io::Result<()> {
    let ticket = ticket_id(ticket)?;
    if cancel.is_some_and(|code| !CANCEL_CODES.contains(&code)) {
        return Err(invalid_input("invalid cancel code"));
    }
    let now = now_ms()?;
    match phase {
        Phase::Queued => {
            c.execute(
                "INSERT INTO timeline(ticket, queued_ms) VALUES(?1, ?2)
                 ON CONFLICT(ticket) DO NOTHING",
                params![ticket, now],
            )
            .map_err(db)?;
            // A blocker may be recorded before the enqueue callback.
            c.execute(
                "UPDATE timeline SET queued_ms = ?2
                 WHERE ticket = ?1 AND queued_ms IS NULL AND blocker IS NOT NULL",
                params![ticket, now],
            )
            .map_err(db)?;
        }
        Phase::Running => {
            ensure(c, ticket)?;
            // A legacy or unqueued row never receives a synthesized start time.
            c.execute(
                "UPDATE timeline SET started_ms = ?2
                 WHERE ticket = ?1 AND started_ms IS NULL AND ended_ms IS NULL
                   AND queued_ms IS NOT NULL",
                params![ticket, now],
            )
            .map_err(db)?;
        }
        Phase::Uncertain => ensure(c, ticket)?,
        Phase::Rejected | Phase::Finished(_) => {
            ensure(c, ticket)?;
            c.execute(
                "UPDATE timeline SET ended_ms = COALESCE(ended_ms, ?2) WHERE ticket = ?1",
                params![ticket, now],
            )
            .map_err(db)?;
        }
        Phase::Cancelled => {
            ensure(c, ticket)?;
            let code = cancel.unwrap_or("unknown");
            c.execute(
                "UPDATE timeline SET ended_ms = COALESCE(ended_ms, ?2),
                     cancel = CASE WHEN cancel IS NULL OR cancel = 'unknown'
                                   THEN ?3 ELSE cancel END
                 WHERE ticket = ?1",
                params![ticket, now, code],
            )
            .map_err(db)?;
        }
    }
    Ok(())
}

pub(crate) fn blocked(c: &Connection, ticket: u64, reason: &str) -> io::Result<()> {
    if !BLOCKER_CODES.contains(&reason) {
        return Err(invalid_input("invalid blocker reason"));
    }
    let ticket = ticket_id(ticket)?;
    let previous: Option<Option<String>> = c
        .query_row(
            "SELECT blocker FROM timeline WHERE ticket = ?1",
            params![ticket],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?;
    if previous.flatten().as_deref() == Some(reason) {
        return Ok(());
    }
    let now = now_ms()?;
    c.execute(
        "INSERT INTO timeline(ticket, blocker) VALUES(?1, ?2)
         ON CONFLICT(ticket) DO UPDATE SET blocker = excluded.blocker",
        params![ticket, reason],
    )
    .map_err(db)?;
    c.execute(
        "INSERT INTO wait_log(ticket, at_ms, reason) VALUES(?1, ?2, ?3)",
        params![ticket, now, reason],
    )
    .map_err(db)?;
    c.execute(
        "DELETE FROM wait_log
         WHERE ticket = ?1 AND rowid NOT IN (
             SELECT rowid FROM wait_log WHERE ticket = ?1 ORDER BY rowid DESC LIMIT ?2
         )",
        params![ticket, WAIT_LOG_LIMIT],
    )
    .map_err(db)?;
    Ok(())
}

pub(crate) fn trim(c: &Connection) -> io::Result<()> {
    c.execute_batch(
        "DELETE FROM wait_log WHERE NOT EXISTS (
             SELECT 1 FROM jobs WHERE jobs.ticket = wait_log.ticket
         );
         DELETE FROM timeline WHERE NOT EXISTS (
             SELECT 1 FROM jobs WHERE jobs.ticket = timeline.ticket
         );",
    )
    .map_err(db)
}

pub fn show(ticket: u64, json: bool) -> io::Result<i32> {
    let mut c = crate::database::reader()?;
    let tx = c.transaction().map_err(db)?;
    let timeline = load(&tx, ticket, u64::try_from(now_ms()?).ok())?;
    if json {
        println!("{}", serde_json::to_value(&timeline)?);
        return Ok(0);
    }
    let duration = |d: Option<u64>| d.map_or_else(|| "unknown".to_owned(), |v| format!("{v} ms"));
    let peak = match (timeline.peak_rss_bytes, timeline.reserved_vs_peak_ratio) {
        (Some(p), Some(r)) => format!("   peak RSS {p} B   reserved/peak {r:.2}×"),
        (Some(p), None) => format!("   peak RSS {p} B"),
        _ => String::new(),
    };
    println!(
        "#{ticket}   wait {}   run {}   cancellation {}   last blocker {}{peak}",
        duration(timeline.wait_ms),
        duration(timeline.run_ms),
        timeline.cancel.as_deref().unwrap_or("-"),
        timeline.blocker.as_deref().unwrap_or("-")
    );
    for change in timeline.changes {
        println!("{}  {}", change.at_ms, change.reason);
    }
    Ok(0)
}

fn load(c: &Connection, ticket: u64, now: Option<u64>) -> io::Result<Timeline> {
    type Row = (
        Option<u64>,
        Option<u64>,
        Option<u64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<u64>,
    );
    let peak = if has_peak_column(c)? {
        "t.peak_rss_bytes"
    } else {
        "NULL"
    };
    let (queued, started, ended, cancel, blocker, reserved, peak): Row = c
        .query_row(
            &format!(
                "SELECT t.queued_ms,t.started_ms,t.ended_ms,t.cancel,t.blocker,j.bytes,{peak}
                 FROM jobs j LEFT JOIN timeline t USING(ticket) WHERE j.ticket=?"
            ),
            [ticket],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(db)?
        .ok_or_else(|| invalid_input("unknown ticket"))?;
    let mut stmt = c
        .prepare("SELECT at_ms,reason FROM wait_log WHERE ticket=? ORDER BY rowid")
        .map_err(db)?;
    let mut changes = Vec::new();
    for row in stmt
        .query_map([ticket], |r| {
            Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(db)?
    {
        let (at_ms, reason) = row.map_err(db)?;
        if BLOCKER_CODES.contains(&reason.as_str()) {
            changes.push(Change { at_ms, reason });
        }
    }
    let reserved_bytes = reserved.and_then(|b| b.trim().parse().ok());
    let peak_rss_bytes = peak.filter(|&p| p > 0);
    Ok(Timeline {
        ticket,
        queued_ms: queued,
        started_ms: started,
        ended_ms: ended,
        wait_ms: queued.and_then(|q| started.or(ended).or(now)?.checked_sub(q)),
        run_ms: started.and_then(|s| ended.or(now)?.checked_sub(s)),
        cancel: cancel.filter(|v| CANCEL_CODES.contains(&v.as_str())),
        blocker: blocker.filter(|v| BLOCKER_CODES.contains(&v.as_str())),
        changes,
        reserved_bytes,
        peak_rss_bytes,
        reserved_vs_peak_ratio: reserved_bytes
            .and_then(|r| reserved_vs_peak_ratio(r, peak_rss_bytes)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Row = (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
    );

    fn unix_ms() -> i64 {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        i64::try_from(ms).unwrap()
    }

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE jobs(ticket INTEGER PRIMARY KEY,phase TEXT);")
            .unwrap();
        migrate(&c).unwrap();
        c
    }

    fn row(c: &Connection, ticket: i64) -> Option<Row> {
        c.query_row(
            "SELECT queued_ms,started_ms,ended_ms,cancel,blocker
             FROM timeline WHERE ticket = ?1",
            params![ticket],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .unwrap()
    }

    fn present(c: &Connection, ticket: i64) -> Row {
        row(c, ticket).unwrap()
    }

    fn waits(c: &Connection, ticket: i64) -> Vec<(i64, String)> {
        let mut stmt = c
            .prepare("SELECT at_ms,reason FROM wait_log WHERE ticket = ?1 ORDER BY rowid")
            .unwrap();
        let rows = stmt
            .query_map(params![ticket], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    #[test]
    fn migrate_is_idempotent_and_keeps_legacy_times_unknown() -> io::Result<()> {
        let empty = Connection::open_in_memory().map_err(db)?;
        migrate(&empty)?;
        let indexes: i64 = empty
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='index' AND tbl_name='wait_log' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .map_err(db)?;
        assert!(indexes >= 2);

        let c = Connection::open_in_memory().map_err(db)?;
        c.execute_batch(
            "CREATE TABLE jobs(ticket INTEGER PRIMARY KEY,phase TEXT);
             INSERT INTO jobs VALUES(7,'running');
             INSERT INTO jobs VALUES(9,'finished');",
        )
        .map_err(db)?;
        migrate(&c)?;
        migrate(&c)?;
        assert_eq!(present(&c, 7), (None, None, None, None, None));
        assert_eq!(present(&c, 9), (None, None, None, None, None));

        event(&c, 11, &Phase::Queued, None)?;
        let queued = present(&c, 11).0;
        migrate(&c)?;
        assert_eq!(present(&c, 11).0, queued);
        Ok(())
    }

    #[test]
    fn event_records_utc_millisecond_lifecycle() -> io::Result<()> {
        let c = fixture();
        let before = unix_ms();
        event(&c, 1, &Phase::Queued, None)?;
        let after = unix_ms();
        let (queued, started, ended, cancel, blocker) = present(&c, 1);
        let queued = queued.ok_or_else(|| io::Error::other("missing queued time"))?;
        assert!(queued >= before && queued <= after);
        assert!(started.is_none() && ended.is_none());
        assert!(cancel.is_none() && blocker.is_none());

        event(&c, 1, &Phase::Running, None)?;
        let (same_queue, started, ended, _, _) = present(&c, 1);
        let started = started.ok_or_else(|| io::Error::other("missing started time"))?;
        assert_eq!(same_queue, Some(queued));
        assert!(started >= queued);
        assert!(ended.is_none());

        event(&c, 1, &Phase::Finished(0), None)?;
        let (queued_after, started_after, ended, cancel, blocker) = present(&c, 1);
        let ended = ended.ok_or_else(|| io::Error::other("missing ended time"))?;
        assert_eq!(queued_after, Some(queued));
        assert_eq!(started_after, Some(started));
        assert!(ended >= started);
        assert!(cancel.is_none() && blocker.is_none());

        event(&c, 1, &Phase::Running, None)?;
        assert_eq!(present(&c, 1).1, Some(started));
        event(&c, 1, &Phase::Finished(1), None)?;
        assert_eq!(present(&c, 1).2, Some(ended));
        Ok(())
    }

    #[test]
    fn legacy_and_unstarted_events_never_fabricate_starts() -> io::Result<()> {
        let c = fixture();
        c.execute("INSERT INTO jobs VALUES(5,'running')", [])
            .map_err(db)?;
        migrate(&c)?;
        assert_eq!(present(&c, 5), (None, None, None, None, None));

        event(&c, 5, &Phase::Running, None)?;
        assert_eq!(present(&c, 5), (None, None, None, None, None));
        event(&c, 5, &Phase::Uncertain, None)?;
        assert_eq!(present(&c, 5), (None, None, None, None, None));
        event(&c, 5, &Phase::Cancelled, Some("recovered"))?;
        let (queued, started, ended, cancel, _) = present(&c, 5);
        assert!(queued.is_none() && started.is_none());
        assert!(ended.is_some());
        assert_eq!(cancel.as_deref(), Some("recovered"));

        event(&c, 6, &Phase::Finished(0), None)?;
        let (queued, started, ended, cancel, _) = present(&c, 6);
        assert!(queued.is_none() && started.is_none());
        assert!(ended.is_some() && cancel.is_none());

        event(&c, 7, &Phase::Rejected, None)?;
        let (queued, started, ended, cancel, _) = present(&c, 7);
        assert!(queued.is_none() && started.is_none());
        assert!(ended.is_some() && cancel.is_none());
        Ok(())
    }

    #[test]
    fn cancel_codes_are_allowlisted_and_default_to_unknown() -> io::Result<()> {
        let c = fixture();
        for bad in [
            "",
            "requested ",
            "REQUESTED",
            "id-1234",
            "cancelled",
            "unknown\0",
            "queue",
        ] {
            let error = event(&c, 1, &Phase::Cancelled, Some(bad)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            if !bad.is_empty() {
                assert!(!error.to_string().contains(bad));
            }
        }
        assert!(row(&c, 1).is_none());

        for (index, code) in CANCEL_CODES.iter().enumerate() {
            let ticket = index as u64 + 1;
            event(&c, ticket, &Phase::Queued, None)?;
            event(&c, ticket, &Phase::Cancelled, Some(code))?;
            assert_eq!(present(&c, ticket as i64).3.as_deref(), Some(*code));
        }
        event(&c, 99, &Phase::Cancelled, None)?;
        assert_eq!(present(&c, 99).3.as_deref(), Some("unknown"));

        event(&c, 100, &Phase::Queued, Some("requested"))?;
        assert!(present(&c, 100).3.is_none());
        assert!(event(&c, 100, &Phase::Finished(0), Some("bogus")).is_err());
        Ok(())
    }

    #[test]
    fn blockers_persist_changed_reasons_only_and_retain_last() -> io::Result<()> {
        let c = fixture();
        event(&c, 1, &Phase::Queued, None)?;
        let before = unix_ms();
        blocked(&c, 1, "memory")?;
        let after = unix_ms();
        let entries = waits(&c, 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1, "memory");
        assert!(entries[0].0 >= before && entries[0].0 <= after);
        assert_eq!(present(&c, 1).4.as_deref(), Some("memory"));

        blocked(&c, 1, "memory")?;
        assert_eq!(waits(&c, 1).len(), 1);
        blocked(&c, 1, "pressure")?;
        blocked(&c, 1, "memory")?;
        let reasons: Vec<String> = waits(&c, 1).into_iter().map(|(_, r)| r).collect();
        assert_eq!(
            reasons,
            vec![
                "memory".to_owned(),
                "pressure".to_owned(),
                "memory".to_owned()
            ]
        );
        assert_eq!(present(&c, 1).4.as_deref(), Some("memory"));

        blocked(&c, 5, "external")?;
        assert_eq!(
            present(&c, 5),
            (None, None, None, None, Some("external".to_owned()))
        );
        for (index, code) in BLOCKER_CODES.iter().enumerate() {
            let ticket = 100 + index as u64;
            blocked(&c, ticket, code)?;
            assert_eq!(present(&c, ticket as i64).4.as_deref(), Some(*code));
        }
        Ok(())
    }

    #[test]
    fn blockers_reject_arbitrary_strings_without_writes() -> io::Result<()> {
        let c = fixture();
        for bad in [
            "",
            "MEMORY",
            "memory ",
            "memory;drop",
            "ticket=42",
            "capacity:1",
            "Pressure",
            "unknown_code",
            "queue\n",
        ] {
            let error = blocked(&c, 1, bad).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            if !bad.trim().is_empty() {
                assert!(!error.to_string().contains(bad.trim()));
            }
        }
        let timeline_rows: i64 = c
            .query_row("SELECT COUNT(*) FROM timeline", [], |r| r.get(0))
            .map_err(db)?;
        let wait_rows: i64 = c
            .query_row("SELECT COUNT(*) FROM wait_log", [], |r| r.get(0))
            .map_err(db)?;
        assert_eq!(timeline_rows, 0);
        assert_eq!(wait_rows, 0);
        Ok(())
    }

    #[test]
    fn wait_transitions_are_bounded_to_sixteen_per_ticket() -> io::Result<()> {
        let c = fixture();
        let codes = [
            "memory", "pressure", "capacity", "queue", "draining", "sample", "cpu", "external",
            "cooldown",
        ];
        let mut expected = Vec::new();
        for index in 0..24usize {
            let code = codes[index % codes.len()];
            blocked(&c, 1, code)?;
            expected.push(code);
        }
        let entries = waits(&c, 1);
        assert_eq!(entries.len(), 16);
        let actual: Vec<&str> = entries.iter().map(|(_, reason)| reason.as_str()).collect();
        assert_eq!(actual.as_slice(), &expected[expected.len() - 16..]);
        assert_eq!(present(&c, 1).4.as_deref(), Some(*expected.last().unwrap()));
        blocked(&c, 1, expected.last().unwrap())?;
        assert_eq!(waits(&c, 1).len(), 16);
        blocked(&c, 2, "queue")?;
        assert_eq!(waits(&c, 2).len(), 1);
        assert_eq!(present(&c, 2).4.as_deref(), Some("queue"));
        Ok(())
    }

    #[test]
    fn trim_removes_orphans_from_both_tables() -> io::Result<()> {
        let c = fixture();
        for ticket in [1u64, 2] {
            c.execute(
                "INSERT INTO jobs VALUES(?1,'queued')",
                params![ticket as i64],
            )
            .map_err(db)?;
            event(&c, ticket, &Phase::Queued, None)?;
            blocked(&c, ticket, "memory")?;
        }
        event(&c, 3, &Phase::Queued, None)?;
        blocked(&c, 3, "queue")?;
        c.execute("DELETE FROM jobs WHERE ticket = 1", [])
            .map_err(db)?;
        trim(&c)?;
        assert!(row(&c, 1).is_none());
        assert!(row(&c, 3).is_none());
        assert!(waits(&c, 1).is_empty());
        assert!(waits(&c, 3).is_empty());
        let kept = present(&c, 2);
        assert!(kept.0.is_some());
        assert_eq!(kept.4.as_deref(), Some("memory"));
        assert_eq!(waits(&c, 2).len(), 1);
        Ok(())
    }

    #[test]
    fn helpers_share_the_callers_transaction() -> io::Result<()> {
        let c = fixture();
        c.execute_batch("BEGIN").map_err(db)?;
        event(&c, 1, &Phase::Queued, None)?;
        blocked(&c, 1, "capacity")?;
        event(&c, 1, &Phase::Running, None)?;
        c.execute_batch("ROLLBACK").map_err(db)?;
        assert!(row(&c, 1).is_none());
        assert!(waits(&c, 1).is_empty());

        event(&c, 1, &Phase::Queued, None)?;
        blocked(&c, 1, "capacity")?;
        c.execute_batch("BEGIN").map_err(db)?;
        event(&c, 1, &Phase::Running, None)?;
        c.execute_batch("COMMIT").map_err(db)?;
        let done = present(&c, 1);
        assert!(done.0.is_some() && done.1.is_some());

        let fresh = Connection::open_in_memory().map_err(db)?;
        fresh
            .execute_batch("CREATE TABLE jobs(ticket INTEGER PRIMARY KEY,phase TEXT); BEGIN;")
            .map_err(db)?;
        migrate(&fresh)?;
        event(&fresh, 2, &Phase::Queued, None)?;
        fresh.execute_batch("COMMIT").map_err(db)?;
        assert!(present(&fresh, 2).0.is_some());
        Ok(())
    }

    #[test]
    fn peaks_are_additive_monotonic_and_reported_with_the_reservation() -> io::Result<()> {
        // A database created before the column gains it once, nullable.
        let c = Connection::open_in_memory().map_err(db)?;
        c.execute_batch(
            "CREATE TABLE jobs(ticket INTEGER PRIMARY KEY,phase TEXT,bytes TEXT);
             CREATE TABLE timeline(ticket INTEGER PRIMARY KEY, queued_ms INTEGER,
                 started_ms INTEGER, ended_ms INTEGER, cancel TEXT, blocker TEXT);
             CREATE TABLE wait_log(ticket INTEGER, at_ms INTEGER, reason TEXT);
             INSERT INTO wait_log VALUES(1,120,'memory');
             INSERT INTO jobs VALUES(1,'finished','3000');
             INSERT INTO timeline VALUES(1,100,150,400,NULL,'memory');
             INSERT INTO jobs VALUES(2,'finished','2048');",
        )
        .map_err(db)?;
        assert!(!has_peak_column(&c)?);
        let legacy = load(&c, 1, None)?;
        assert_eq!(legacy.peak_rss_bytes, None);
        assert_eq!(legacy.reserved_bytes, Some(3000));
        assert_eq!((legacy.wait_ms, legacy.run_ms), (Some(50), Some(250)));
        migrate(&c)?;
        migrate(&c)?;
        assert!(has_peak_column(&c)?);
        assert_eq!(load(&c, 1, None)?.peak_rss_bytes, None);

        peak(&c, 1, 0)?;
        assert_eq!(load(&c, 1, None)?.peak_rss_bytes, None);
        peak(&c, 1, 1000)?;
        peak(&c, 1, 600)?;
        let measured = load(&c, 1, None)?;
        assert_eq!(measured.peak_rss_bytes, Some(1000));
        assert_eq!(measured.reserved_vs_peak_ratio, Some(3.0));
        assert_eq!(measured.blocker.as_deref(), Some("memory"));
        assert_eq!(
            measured.changes,
            vec![Change {
                at_ms: 120,
                reason: "memory".into()
            }]
        );
        assert!(peak(&c, 1, u64::MAX).is_err());

        // A ticket without a timeline row still reports its reservation.
        let unseen = load(&c, 2, None)?;
        assert_eq!(
            (unseen.reserved_bytes, unseen.peak_rss_bytes),
            (Some(2048), None)
        );
        assert_eq!(
            load(&c, 9, None).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        Ok(())
    }

    #[test]
    fn timeline_json_is_additive_and_ratio_is_bounded() {
        let legacy: Timeline = serde_json::from_str(
            r#"{"ticket":4,"queued_ms":1,"started_ms":null,"ended_ms":null,
                "wait_ms":null,"run_ms":null,"cancel":null,"blocker":"queue",
                "changes":[{"at_ms":2,"reason":"queue"}]}"#,
        )
        .unwrap();
        assert_eq!(legacy.peak_rss_bytes, None);
        assert_eq!(legacy.reserved_vs_peak_ratio, None);
        assert_eq!(legacy.changes.len(), 1);
        let value = serde_json::to_value(&legacy).unwrap();
        for key in [
            "ticket",
            "queued_ms",
            "started_ms",
            "ended_ms",
            "wait_ms",
            "run_ms",
            "cancel",
            "blocker",
            "changes",
        ] {
            assert!(value.get(key).is_some(), "{key}");
        }
        assert_eq!(reserved_vs_peak_ratio(5 << 30, Some(2 << 30)), Some(2.5));
        assert_eq!(reserved_vs_peak_ratio(1, Some(3)), Some(0.333));
        assert_eq!(reserved_vs_peak_ratio(1 << 30, Some(0)), None);
        assert_eq!(reserved_vs_peak_ratio(1 << 30, None), None);
    }

    #[test]
    fn blocked_before_queued_still_records_enqueue_and_start() -> io::Result<()> {
        let c = fixture();
        blocked(&c, 4, "queue")?;
        assert!(present(&c, 4).0.is_none());
        event(&c, 4, &Phase::Queued, None)?;
        let queued = present(&c, 4);
        assert!(queued.0.is_some());
        assert_eq!(queued.4.as_deref(), Some("queue"));
        event(&c, 4, &Phase::Running, None)?;
        let running = present(&c, 4);
        assert!(running.1.is_some());
        assert_eq!(running.4.as_deref(), Some("queue"));
        Ok(())
    }
}
