//! Bounded, local wait forecasts from the private job timeline.
//!
//! The forecast is advisory. It never grants admission and never emits project,
//! work or ticket identifiers from the database.
use crate::policy::{Decision, Outcome, Reason};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const WINDOW_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const SAMPLE_LIMIT: i64 = 32;
const MAX_JOBS: usize = 64;
const MIN_SAMPLES: usize = 3;
const HIGH_SAMPLES: usize = 5;
const MAX_SLOTS: usize = 64;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Forecast {
    pub wait_ms: Option<u64>,
    /// Unix UTC milliseconds at the estimated start.
    pub start_ms: Option<u64>,
    pub confidence: String,
    pub basis: String,
    pub deficit_bytes: Option<u64>,
    pub samples: usize,
}

fn unknown(basis: &str, deficit_bytes: Option<u64>) -> Forecast {
    Forecast {
        wait_ms: None,
        start_ms: None,
        confidence: "none".into(),
        basis: basis.into(),
        deficit_bytes,
        samples: 0,
    }
}

fn known(wait_ms: u64, now_ms: u64, basis: &str, samples: usize, deficit: Option<u64>) -> Forecast {
    let confidence = match samples {
        0 => "high",
        n if n >= HIGH_SAMPLES => "high",
        _ => "medium",
    };
    Forecast {
        wait_ms: Some(wait_ms),
        start_ms: Some(now_ms.saturating_add(wait_ms)),
        confidence: confidence.into(),
        basis: basis.into(),
        deficit_bytes: deficit,
        samples,
    }
}

/// Only a fresh decision with a real request has a trustworthy effective budget.
fn deficit(d: &Decision) -> Option<u64> {
    let e = d.evidence.as_ref()?;
    if e.requested == 0 || e.available.is_none() {
        return None;
    }
    if d.reasons
        .iter()
        .any(|r| matches!(r, Reason::MissingSample | Reason::StaleSample))
    {
        return None;
    }
    Some(e.requested.saturating_sub(d.budget))
}

fn blocker(ticket: u64, d: &Decision, e: &crate::policy::Evidence) -> Option<&'static str> {
    if d.reasons.contains(&Reason::Draining) {
        Some("draining")
    } else if d.reasons.contains(&Reason::MissingSample) {
        Some("missing_sample")
    } else if d.reasons.contains(&Reason::StaleSample) {
        Some("stale_sample")
    } else if d.reasons.contains(&Reason::Pressure) {
        Some("pressure")
    } else if d.reasons.contains(&Reason::Impossible) {
        Some("impossible")
    } else if e.uncertain {
        Some("uncertain")
    } else if e.backfill
        || match &e.fairness {
            Some(f) => ticket != e.head || !f.protected || f.selected.is_some_and(|s| s != ticket),
            None => e.bypasses > 0,
        }
    {
        Some("fair_reordering")
    } else if e.prevention.is_some() {
        Some("prevention")
    } else if e.cooldown_ms.is_some() {
        Some("cooldown")
    } else if e.cpu_blocked {
        Some("cpu_blocked")
    } else {
        None
    }
}

fn table_exists(c: &Connection, name: &str) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .is_ok_and(|v| v == 1)
}

fn p75(values: &mut [u64]) -> u64 {
    values.sort_unstable();
    let n = values.len();
    let rank = (n * 3).div_ceil(4).max(1);
    values[rank.min(n) - 1]
}

#[derive(Clone)]
struct JobRow {
    ticket: u64,
    bytes: u64,
    project: String,
    work: String,
    started_ms: Option<u64>,
}

#[derive(Clone, Copy)]
enum PredictError {
    Schema,
    Evidence,
}

type Cache = BTreeMap<(String, String), Result<(u64, usize), PredictError>>;

fn row_from_sql(
    ticket: i64,
    bytes: String,
    project: Option<String>,
    work: Option<String>,
    started: Option<i64>,
) -> Result<JobRow, PredictError> {
    let ticket = u64::try_from(ticket).map_err(|_| PredictError::Evidence)?;
    let bytes = bytes.parse::<u64>().map_err(|_| PredictError::Evidence)?;
    let project = project
        .filter(|s| !s.is_empty())
        .ok_or(PredictError::Evidence)?;
    let work = work
        .filter(|s| !s.is_empty())
        .ok_or(PredictError::Evidence)?;
    let started_ms = match started {
        Some(ms) => Some(u64::try_from(ms).map_err(|_| PredictError::Evidence)?),
        None => None,
    };
    Ok(JobRow {
        ticket,
        bytes,
        project,
        work,
        started_ms,
    })
}

fn durations(
    c: &Connection,
    project: &str,
    work: &str,
    ticket: u64,
    now_ms: u64,
) -> Result<Vec<u64>, PredictError> {
    let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
    let start = i64::try_from(now_ms.saturating_sub(WINDOW_MS)).unwrap_or(i64::MAX);
    let exclude = i64::try_from(ticket).unwrap_or(i64::MAX);
    let mut stmt = c
        .prepare(
            "SELECT t.started_ms,t.ended_ms FROM jobs j JOIN timeline t ON t.ticket=j.ticket
             WHERE j.phase='finished' AND j.project=?1 AND j.work=?2 AND j.ticket<>?3
               AND t.cancel IS NULL AND t.started_ms IS NOT NULL AND t.ended_ms IS NOT NULL
               AND t.started_ms>=0 AND t.ended_ms>=t.started_ms
               AND t.ended_ms>?4 AND t.ended_ms<=?5
             ORDER BY t.ended_ms DESC LIMIT ?6",
        )
        .map_err(|_| PredictError::Schema)?;
    let rows = stmt
        .query_map(
            params![project, work, exclude, start, now, SAMPLE_LIMIT],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .map_err(|_| PredictError::Schema)?;
    let mut out = Vec::new();
    for row in rows {
        let (beg, end) = row.map_err(|_| PredictError::Schema)?;
        let (Ok(beg), Ok(end)) = (u64::try_from(beg), u64::try_from(end)) else {
            continue;
        };
        let Some(span) = end.checked_sub(beg).filter(|v| *v > 0) else {
            continue;
        };
        if end <= now_ms && end > now_ms.saturating_sub(WINDOW_MS) {
            out.push(span);
        }
    }
    Ok(out)
}

fn predict(
    c: &Connection,
    job: &JobRow,
    now_ms: u64,
    cache: &mut Cache,
) -> Result<(u64, usize), PredictError> {
    let key = (job.project.clone(), job.work.clone());
    if let Some(found) = cache.get(&key) {
        return *found;
    }
    let mut values = durations(c, &job.project, &job.work, job.ticket, now_ms)?;
    let found = if values.len() < MIN_SAMPLES {
        Err(PredictError::Evidence)
    } else {
        let n = values.len();
        Ok((p75(&mut values), n))
    };
    cache.insert(key, found);
    found
}

fn load_rows<P: rusqlite::Params>(
    c: &Connection,
    sql: &str,
    args: P,
) -> Result<Vec<JobRow>, PredictError> {
    let mut stmt = c.prepare(sql).map_err(|_| PredictError::Schema)?;
    let mapped = stmt
        .query_map(args, |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })
        .map_err(|_| PredictError::Schema)?;
    let mut rows = Vec::new();
    for row in mapped {
        let (ticket, bytes, project, work, started) = row.map_err(|_| PredictError::Schema)?;
        rows.push(row_from_sql(ticket, bytes, project, work, started)?);
        if rows.len() > MAX_JOBS {
            return Err(PredictError::Evidence);
        }
    }
    Ok(rows)
}

fn advance(
    busy: &mut Vec<(u64, u64)>,
    current: &mut u64,
    budget: &mut Option<u64>,
    free: &mut usize,
) -> bool {
    let Some(next) = busy.iter().map(|slot| slot.0).min() else {
        return false;
    };
    *current = (*current).max(next);
    let mut i = 0;
    while i < busy.len() {
        if busy[i].0 <= *current {
            let (_, bytes) = busy.swap_remove(i);
            if let Some(left) = budget.as_mut() {
                *left = left.saturating_add(bytes);
            }
            *free += 1;
        } else {
            i += 1;
        }
    }
    true
}

fn simulate(
    mut budget: Option<u64>,
    mut free: usize,
    mut busy: Vec<(u64, u64)>,
    ahead: &[(u64, u64)],
    requested: u64,
) -> Option<u64> {
    let mut current = 0u64;
    for &(duration, bytes) in ahead {
        while free == 0 || budget.is_some_and(|left| left < bytes) {
            if !advance(&mut busy, &mut current, &mut budget, &mut free) {
                return None;
            }
        }
        free -= 1;
        if let Some(left) = budget.as_mut() {
            *left = left.saturating_sub(bytes);
        }
        busy.push((current.saturating_add(duration), bytes));
    }
    while free == 0 || budget.is_some_and(|left| left < requested) {
        if !advance(&mut busy, &mut current, &mut budget, &mut free) {
            return None;
        }
    }
    Some(current)
}

pub(crate) fn estimate(c: &Connection, d: &Decision, ticket: u64, now_ms: u64) -> Forecast {
    let deficit_bytes = deficit(d);
    match d.outcome {
        Outcome::Bypass => return known(0, now_ms, "bypass", 0, deficit_bytes),
        Outcome::Grant => return known(0, now_ms, "granted", 0, deficit_bytes),
        Outcome::Reject => return unknown("rejected", deficit_bytes),
        Outcome::Wait => {}
    }
    let Some(e) = d.evidence.as_ref() else {
        return unknown("missing_decision", deficit_bytes);
    };
    if let Some(basis) = blocker(ticket, d, e) {
        return unknown(basis, deficit_bytes);
    }
    if d.reasons.is_empty() {
        return unknown("unknown_blocker", deficit_bytes);
    }
    if !table_exists(c, "jobs") || !table_exists(c, "timeline") {
        return unknown("missing_schema", deficit_bytes);
    }
    let limit = e.limit;
    if !(1..=MAX_SLOTS).contains(&limit) || e.requested == 0 {
        return unknown("insufficient_evidence", deficit_bytes);
    }
    let limit_rows = (MAX_JOBS + 1) as i64;
    let running = match load_rows(
        c,
        "SELECT j.ticket,j.bytes,j.project,j.work,t.started_ms FROM jobs j
         LEFT JOIN timeline t ON t.ticket=j.ticket
         WHERE j.phase='running' ORDER BY j.ticket LIMIT ?1",
        [limit_rows],
    ) {
        Ok(rows) => rows,
        Err(PredictError::Schema) => return unknown("missing_schema", deficit_bytes),
        Err(_) => return unknown("insufficient_evidence", deficit_bytes),
    };
    let bound = i64::try_from(ticket).unwrap_or(i64::MAX);
    let queued = match load_rows(
        c,
        "SELECT j.ticket,j.bytes,j.project,j.work,NULL FROM jobs j
         WHERE j.phase='queued' AND j.ticket<?1 ORDER BY j.ticket LIMIT ?2",
        params![bound, limit_rows],
    ) {
        Ok(rows) => rows,
        Err(PredictError::Schema) => return unknown("missing_schema", deficit_bytes),
        Err(_) => return unknown("insufficient_evidence", deficit_bytes),
    };
    let memory_blocked = d.reasons.contains(&Reason::InsufficientMemory);
    if running.is_empty() && queued.is_empty() {
        let basis = if memory_blocked {
            "unresolvable_memory"
        } else {
            "insufficient_evidence"
        };
        return unknown(basis, deficit_bytes);
    }
    if running.len() > limit {
        return unknown("insufficient_evidence", deficit_bytes);
    }
    let mut cache = BTreeMap::new();
    let mut busy = Vec::new();
    let mut samples = usize::MAX;
    for job in &running {
        match predict(c, job, now_ms, &mut cache) {
            Ok((duration, n)) => {
                let Some(started) = job.started_ms else {
                    return unknown("insufficient_evidence", deficit_bytes);
                };
                let Some(elapsed) = now_ms.checked_sub(started) else {
                    return unknown("elapsed_beyond_prediction", deficit_bytes);
                };
                if elapsed >= duration {
                    return unknown("elapsed_beyond_prediction", deficit_bytes);
                }
                samples = samples.min(n);
                busy.push((duration - elapsed, job.bytes));
            }
            Err(PredictError::Schema) => return unknown("missing_schema", deficit_bytes),
            Err(_) => return unknown("insufficient_evidence", deficit_bytes),
        }
    }
    let mut ahead = Vec::new();
    for job in &queued {
        match predict(c, job, now_ms, &mut cache) {
            Ok((duration, n)) => {
                samples = samples.min(n);
                ahead.push((duration, job.bytes));
            }
            Err(PredictError::Schema) => return unknown("missing_schema", deficit_bytes),
            Err(_) => return unknown("insufficient_evidence", deficit_bytes),
        }
    }
    let free = limit - running.len();
    let budget = memory_blocked.then_some(d.budget);
    match simulate(budget, free, busy, &ahead, e.requested) {
        Some(wait) => known(wait, now_ms, "fifo", samples, deficit_bytes),
        None => {
            let basis = if memory_blocked {
                "unresolvable_memory"
            } else {
                "insufficient_evidence"
            };
            unknown(basis, deficit_bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Evidence, FairEvidence};
    use rusqlite::{Connection, params};

    const NOW: u64 = 10_000_000;

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE jobs(ticket INTEGER PRIMARY KEY,phase TEXT NOT NULL,
               bytes TEXT NOT NULL,created INTEGER,project TEXT,work TEXT,
               data TEXT NOT NULL,launch TEXT,attribution TEXT,recovered INTEGER NOT NULL);
             CREATE TABLE timeline(ticket INTEGER PRIMARY KEY,queued_ms INTEGER,
               started_ms INTEGER,ended_ms INTEGER,cancel TEXT,blocker TEXT);",
        )
        .unwrap();
        c
    }

    fn decision(outcome: Outcome, reasons: Vec<Reason>) -> Decision {
        Decision {
            outcome,
            reasons,
            pending_growth: 0,
            budget: 8_000,
            evidence: Some(Evidence {
                configured_limit: None,
                slot_reason: None,
                forecast: None,
                fairness: None,
                prevention: None,
                cooldown_ms: None,
                adaptive: false,
                cpu_blocked: false,
                uncertain: false,
                backfill: false,
                bypasses: 0,
                bypass_limit: 0,
                credited_bytes: 0,
                requested: 8_000,
                margin: 0,
                available: Some(16_000),
                ancestor_free: None,
                age_ms: Some(10),
                active: 1,
                limit: 1,
                head: 1,
                cpu_bp: None,
                pressure: None,
            }),
        }
    }

    fn finished(c: &Connection, ticket: u64, project: &str, work: &str, start: u64, end: u64) {
        c.execute(
            "INSERT INTO jobs VALUES(?1,'finished','1000',NULL,?2,?3,'{}',NULL,NULL,0)",
            params![ticket as i64, project, work],
        )
        .unwrap();
        c.execute(
            "INSERT INTO timeline VALUES(?1,?2,?3,?4,NULL,NULL)",
            params![ticket as i64, (start - 5) as i64, start as i64, end as i64],
        )
        .unwrap();
    }

    fn job(
        c: &Connection,
        ticket: u64,
        phase: &str,
        bytes: u64,
        project: &str,
        work: &str,
        started: Option<u64>,
    ) {
        c.execute(
            "INSERT INTO jobs VALUES(?1,?2,?3,NULL,?4,?5,'{}',NULL,NULL,0)",
            params![ticket as i64, phase, bytes.to_string(), project, work],
        )
        .unwrap();
        if phase == "running" {
            c.execute(
                "INSERT INTO timeline VALUES(?1,?2,?3,NULL,NULL,NULL)",
                params![
                    ticket as i64,
                    started.map(|s| s as i64),
                    started.map(|s| s as i64)
                ],
            )
            .unwrap();
        }
    }

    fn seeded() -> Connection {
        let c = fixture();
        c.execute_batch("BEGIN").unwrap();
        let spans = [1000u64, 2000, 3000];
        for (ticket, end) in [(1u64, 9_000_000u64), (2, 9_001_000), (3, 9_002_000)] {
            finished(
                &c,
                ticket,
                "proj",
                "cargo",
                end - spans[ticket as usize - 1],
                end,
            );
        }
        c.execute_batch("COMMIT").unwrap();
        c
    }

    #[test]
    fn honest_unknown_for_blockers_and_missing_schema() {
        let c = fixture();
        let wait = decision(Outcome::Wait, vec![Reason::Draining]);
        let f = estimate(&c, &wait, 1, NOW);
        assert_eq!((f.wait_ms, f.start_ms, f.samples), (None, None, 0));
        assert_eq!(f.confidence, "none");
        assert_eq!(f.basis, "draining");

        let rejected = decision(Outcome::Reject, vec![Reason::Impossible]);
        assert_eq!(estimate(&c, &rejected, 1, NOW).wait_ms, None);

        let mut stale = decision(Outcome::Wait, vec![Reason::StaleSample]);
        stale.evidence.as_mut().unwrap().available = None;
        let f = estimate(&c, &stale, 1, NOW);
        assert_eq!(f.wait_ms, None);
        assert_eq!(f.deficit_bytes, None);

        let mut uncertain = decision(Outcome::Wait, vec![Reason::AtCapacity]);
        uncertain.evidence.as_mut().unwrap().uncertain = true;
        assert_eq!(estimate(&c, &uncertain, 1, NOW).basis, "uncertain");

        let mut fair = decision(Outcome::Wait, vec![Reason::BehindHead]);
        fair.evidence.as_mut().unwrap().fairness = Some(FairEvidence {
            passes: 1,
            max_passes: 2,
            wait_ms: 50,
            aging_ms: 1000,
            protected: false,
            selected: Some(2),
        });
        assert_eq!(estimate(&c, &fair, 1, NOW).basis, "fair_reordering");

        let e = fair.evidence.as_mut().unwrap();
        let f = e.fairness.as_mut().unwrap();
        f.protected = true;
        f.selected = None;
        assert_ne!(estimate(&c, &fair, 1, NOW).basis, "fair_reordering");
        let empty = Connection::open_in_memory().unwrap();
        let missing = estimate(
            &empty,
            &decision(Outcome::Wait, vec![Reason::BehindHead]),
            2,
            NOW,
        );
        assert_eq!(missing.wait_ms, None);
        assert_eq!(missing.basis, "missing_schema");
    }

    #[test]
    fn grant_is_zero_and_deficit_requires_trusted_budget() {
        let c = fixture();
        let grant = decision(Outcome::Grant, vec![]);
        let f = estimate(&c, &grant, 1, NOW);
        assert_eq!(f.wait_ms, Some(0));
        assert_eq!(f.start_ms, Some(NOW));
        assert_eq!(f.samples, 0);
        assert_eq!(f.confidence, "high");
        assert_eq!(f.deficit_bytes, Some(0));

        let mut short = decision(Outcome::Wait, vec![Reason::InsufficientMemory]);
        short.budget = 3_000;
        let f = estimate(&c, &short, 1, NOW);
        assert_eq!(f.deficit_bytes, Some(5_000));
        assert_eq!(f.wait_ms, None);
        assert_eq!(f.basis, "unresolvable_memory");

        short.reasons.push(Reason::StaleSample);
        assert_eq!(estimate(&c, &short, 1, NOW).deficit_bytes, None);

        let mut no_sample = decision(Outcome::Wait, vec![Reason::InsufficientMemory]);
        no_sample.evidence.as_mut().unwrap().available = None;
        assert_eq!(estimate(&c, &no_sample, 1, NOW).deficit_bytes, None);
    }

    #[test]
    fn fifo_queue_subtracts_elapsed_running_and_uses_p75() {
        let c = seeded();
        // p75 of 1000,2000,3000 ms is 3000 ms. Running started 500 ms ago.
        job(&c, 10, "running", 4000, "proj", "cargo", Some(NOW - 500));
        job(&c, 11, "queued", 2000, "proj", "cargo", None);
        let d = decision(Outcome::Wait, vec![Reason::BehindHead]);
        let f = estimate(&c, &d, 12, NOW);
        assert_eq!(f.wait_ms, Some(5500));
        assert_eq!(f.start_ms, Some(NOW + 5500));
        assert_eq!(f.samples, 3);
        assert_eq!(f.confidence, "medium");
        assert_eq!(f.basis, "fifo");
    }

    #[test]
    fn multiple_slots_use_earliest_free_slot() {
        let c = seeded();
        job(&c, 10, "running", 4000, "proj", "cargo", Some(NOW - 500));
        job(&c, 11, "running", 4000, "proj", "cargo", Some(NOW - 500));
        job(&c, 12, "queued", 2000, "proj", "cargo", None);
        let mut d = decision(Outcome::Wait, vec![Reason::BehindHead, Reason::AtCapacity]);
        d.evidence.as_mut().unwrap().limit = 2;
        d.evidence.as_mut().unwrap().active = 2;
        let f = estimate(&c, &d, 13, NOW);
        // Both running finish at 2500; queued starts then and ends at 5500;
        // the second slot frees at 2500 for the target.
        assert_eq!(f.wait_ms, Some(2500));
        assert_eq!(f.start_ms, Some(NOW + 2500));
    }

    #[test]
    fn elapsed_beyond_prediction_is_unknown() {
        let c = seeded();
        job(&c, 10, "running", 4000, "proj", "cargo", Some(NOW - 3001));
        let d = decision(Outcome::Wait, vec![Reason::AtCapacity]);
        let f = estimate(&c, &d, 11, NOW);
        assert_eq!(f.wait_ms, None);
        assert_eq!(f.start_ms, None);
        assert_eq!(f.basis, "elapsed_beyond_prediction");
    }

    #[test]
    fn unresolvable_memory_and_bounded_evidence_are_unknown() {
        let c = fixture();
        let mut d = decision(Outcome::Wait, vec![Reason::InsufficientMemory]);
        d.budget = 1000;
        d.evidence.as_mut().unwrap().requested = 5000;
        let f = estimate(&c, &d, 1, NOW);
        assert_eq!(f.wait_ms, None);
        assert_eq!(f.basis, "unresolvable_memory");

        // Two clean samples are not enough for a duration match.
        let c = seeded();
        c.execute("DELETE FROM jobs WHERE ticket=3", []).unwrap();
        c.execute("DELETE FROM timeline WHERE ticket=3", [])
            .unwrap();
        job(&c, 10, "running", 4000, "proj", "cargo", Some(NOW - 10));
        let d = decision(Outcome::Wait, vec![Reason::AtCapacity]);
        assert_eq!(estimate(&c, &d, 11, NOW).basis, "insufficient_evidence");
    }

    #[test]
    fn forecast_does_not_emit_private_database_strings() {
        let c = fixture();
        c.execute_batch("BEGIN").unwrap();
        for (ticket, end) in [(1u64, 9_000_000u64), (2, 9_001_000), (3, 9_002_000)] {
            finished(
                &c,
                ticket,
                "secret-project-canary",
                "secret-work-canary",
                end - 1000,
                end,
            );
        }
        c.execute_batch("COMMIT").unwrap();
        job(
            &c,
            10,
            "running",
            4000,
            "secret-project-canary",
            "secret-work-canary",
            Some(NOW - 100),
        );
        let d = decision(Outcome::Wait, vec![Reason::AtCapacity]);
        let f = estimate(&c, &d, 11, NOW);
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("secret"));
        assert_eq!(f.basis, "fifo");
        assert_eq!(serde_json::from_str::<Forecast>(&json).unwrap(), f);
    }
}
