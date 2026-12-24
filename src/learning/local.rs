//! Small per-project series. Only digests and closed workload names reach SQL.
use super::{
    Sample, Work,
    reduction::{CONVERGED_STREAK, is_measured_failure, is_rebound, is_trusted, trailing_streak},
};
use crate::database::{err, hex};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io;

// Match reduction.rs: once a project has three trusted local samples the
// reduction evaluator applies its p90 floor, so persistence must retain that
// floor before later churn can evict those rows.
const MIN_TRUSTED_P90: usize = 3;
// The eviction query keeps 128 keys: each measured project may add its
// repository, so at least the 64 latest projects always remain.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProjectProfile {
    #[serde(default)]
    pub samples: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_peak: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_water: Option<u64>,
}

impl ProjectProfile {
    fn floor(&self) -> u64 {
        let retained = self.max_peak.map_or(0, with_quarter_margin);
        self.high_water.unwrap_or(0).max(retained)
    }
}

fn label(work: Work) -> io::Result<String> {
    serde_json::from_value(serde_json::to_value(work)?).map_err(Into::into)
}

fn with_half_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(2))
}

fn with_quarter_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(4))
}

fn nearest_rank(values: &mut [u64], percentile: usize) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let rank = (values.len() * percentile).div_ceil(100).max(1);
    let index = rank.min(values.len()).saturating_sub(1);
    Some(values[index])
}

pub(super) fn rows(c: &Connection, id: [u8; 32], work: Work) -> io::Result<Vec<Sample>> {
    let mut q = c
        .prepare("SELECT data FROM samples WHERE project=? AND work=? ORDER BY slot DESC LIMIT 33")
        .map_err(err)?;
    let mut series = Vec::new();
    for row in q
        .query_map(params![hex(id), label(work)?], |r| r.get::<_, String>(0))
        .map_err(err)?
    {
        series.push(serde_json::from_str(&row.map_err(err)?)?);
    }
    if series.len() > 32 {
        return Err(io::Error::other("invalid project sample count"));
    }
    series.reverse();
    Ok(series)
}

pub(super) fn profile(c: &Connection, id: [u8; 32], work: Work) -> io::Result<ProjectProfile> {
    let raw: Option<String> = c
        .query_row(
            "SELECT data FROM profiles WHERE project=? AND work=?",
            params![hex(id), label(work)?],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)?;
    match raw {
        Some(text) => Ok(serde_json::from_str(&text)?),
        None => Ok(ProjectProfile::default()),
    }
}

/// Rows that size one request, with the high-water floor that goes with them.
#[derive(Default)]
pub(super) struct Evidence {
    pub rows: Vec<Sample>,
    pub high_water: u64,
    /// The rows come from every worktree of the repository.
    pub shared: bool,
}

/// Evidence of this project, or of its repository until the project converges.
///
/// The longer clean streak wins, so a new worktree starts where its siblings
/// are and never climbs back while it collects runs of its own. Both high-water
/// floors apply while the shared rows are in use. A project that retains a
/// killed or partially measured failure relies on its own rows only.
pub(super) fn evidence(
    c: &Connection,
    id: [u8; 32],
    family: Option<[u8; 32]>,
    work: Work,
) -> io::Result<Evidence> {
    let own = rows(c, id, work)?;
    let own_floor = profile(c, id, work)?.floor();
    let streak = trailing_streak(&own);
    let alone = streak >= CONVERGED_STREAK || own.iter().any(is_rebound);
    if let Some(family) = family.filter(|_| !alone) {
        let shared = rows(c, family, work)?;
        // Without a clean run of its own, a killed sibling also counts.
        if trailing_streak(&shared) > streak || (streak == 0 && shared.iter().any(is_rebound)) {
            return Ok(Evidence {
                rows: shared,
                high_water: own_floor.max(profile(c, family, work)?.floor()),
                shared: true,
            });
        }
    }
    Ok(Evidence {
        rows: own,
        high_water: own_floor,
        shared: false,
    })
}

pub(super) fn record(c: &Connection, id: [u8; 32], work: Work, sample: Sample) -> io::Result<()> {
    let project = hex(id);
    let work_name = label(work)?;
    let mut prof = profile(c, id, work)?;
    let before = rows(c, id, work)?;
    // Preserve any existing retained peaks before insertion/eviction.
    for existing in &before {
        if let Some(peak) = existing.peak_bytes.filter(|p| *p > 0) {
            prof.max_peak = Some(prof.max_peak.map_or(peak, |known| known.max(peak)));
        }
    }

    c.execute(
        "INSERT OR REPLACE INTO projects VALUES(?,(SELECT coalesce(max(updated),0)+1 FROM projects))",
        [&project],
    )
    .map_err(err)?;
    c.execute(
        "INSERT INTO samples SELECT ?1,?2,coalesce(max(slot),0)+1,?3 FROM samples WHERE project=?1 AND work=?2",
        params![project, work_name, serde_json::to_string(&sample)?],
    )
    .map_err(err)?;

    // Keep at most 32 rows per (project, work). When evicting, drop insufficient
    // successful (fast/partial no-op) and red rows first, so that repeating
    // them cannot flush trusted history or a killed run out of the window.
    let count: i64 = c
        .query_row(
            "SELECT count(*) FROM samples WHERE project=?1 AND work=?2",
            params![project, work_name],
            |r| r.get(0),
        )
        .map_err(err)?;
    if count > 32 {
        let mut q = c
            .prepare(
                "SELECT slot, data FROM samples WHERE project=?1 AND work=?2 ORDER BY slot ASC",
            )
            .map_err(err)?;
        let entries: Vec<(i64, Sample)> = q
            .query_map(params![project, work_name], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(err)?
            .map(|res| {
                let (slot, raw) = res.map_err(err)?;
                Ok((slot, serde_json::from_str::<Sample>(&raw)?))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let excess = entries.len().saturating_sub(32);
        let mut candidates: Vec<(u8, i64)> = entries
            .iter()
            .map(|(slot, s)| {
                let neutral = is_measured_failure(s) || (s.success && !is_trusted(s));
                let tier = u8::from(!neutral);
                (tier, *slot)
            })
            .collect();
        candidates.sort_unstable();
        for (_, slot) in candidates.into_iter().take(excess) {
            c.execute(
                "DELETE FROM samples WHERE project=?1 AND work=?2 AND slot=?3",
                params![project, work_name, slot],
            )
            .map_err(err)?;
        }
    }

    let retained = rows(c, id, work)?;
    prof.max_peak = retained
        .iter()
        .filter_map(|s| s.peak_bytes.filter(|p| *p > 0))
        .max();
    let mut trusted_peaks: Vec<u64> = retained
        .iter()
        .filter(|s| is_trusted(s))
        .filter_map(|s| s.peak_bytes.filter(|p| *p > 0))
        .collect();
    let max_floor = prof.max_peak.map(with_quarter_margin).unwrap_or(0);
    let p90_floor = if trusted_peaks.len() >= MIN_TRUSTED_P90 {
        nearest_rank(&mut trusted_peaks, 90)
            .map(with_half_margin)
            .unwrap_or(0)
    } else {
        0
    };
    let previous = prof.high_water.unwrap_or(0);
    let evidence = max_floor.max(p90_floor);
    let next_hw = if is_trusted(&sample) {
        super::model::fade(previous, evidence)
    } else {
        // A full window may have dropped this very row. Its peak still counts.
        let own = sample.peak_bytes.map_or(0, with_quarter_margin);
        previous.max(evidence).max(own)
    };
    prof.high_water = (next_hw > 0).then_some(next_hw);
    prof.samples = retained.len();

    c.execute(
        "INSERT OR REPLACE INTO profiles(project, work, data) VALUES (?1, ?2, ?3)",
        params![project, work_name, serde_json::to_string(&prof)?],
    )
    .map_err(err)?;
    if c.execute(
        "DELETE FROM projects WHERE project IN (SELECT project FROM projects ORDER BY updated DESC LIMIT -1 OFFSET 128)",
        [],
    )
    .map_err(err)?
        != 0
    {
        c.execute_batch(
            "DELETE FROM samples WHERE project<>'' AND project NOT IN (SELECT project FROM projects);
             DELETE FROM profiles WHERE project<>'' AND project NOT IN (SELECT project FROM projects);",
        )
        .map_err(err)?;
    }
    Ok(())
}

pub(super) fn clear(c: &Connection) -> io::Result<()> {
    c.execute_batch(
        "DELETE FROM projects; DELETE FROM samples WHERE project<>''; DELETE FROM profiles WHERE project<>'';
    UPDATE jobs SET project=NULL,work=NULL WHERE project IS NOT NULL OR work IS NOT NULL;",
    )
    .map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn database() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE projects(project TEXT PRIMARY KEY, updated INTEGER NOT NULL);
             CREATE TABLE profiles(project TEXT, work TEXT, data TEXT NOT NULL, PRIMARY KEY(project, work));
             CREATE TABLE samples(project TEXT, work TEXT, slot INTEGER, data TEXT NOT NULL, PRIMARY KEY(project, work, slot));",
        )
        .unwrap();
        c
    }

    fn trusted(peak: u64) -> Sample {
        Sample {
            peak_bytes: Some(peak),
            duration_ms: 1_500,
            readings: 3,
            complete: true,
            success: true,
            exited: false,
        }
    }

    #[test]
    fn p90_floor_persists_with_three_or_four_trusted_samples_and_survives_eviction() {
        for count in [3usize, 4] {
            let c = database();
            let id = [7u8; 32];
            let work = Work::Typecheck;

            for _ in 0..count {
                record(&c, id, work, trusted(1_000)).unwrap();
            }
            let prof = profile(&c, id, work).unwrap();
            // p90 1_000 + 50% margin = 1_500, above max 1_000 + 25% = 1_250.
            assert_eq!(prof.high_water, Some(1_500), "count={count}");
            assert_eq!(prof.max_peak, Some(1_000), "count={count}");

            // Light churn evicts the original heavy rows. Their mark then fades.
            for _ in 0..35 {
                record(&c, id, work, trusted(100)).unwrap();
            }
            let retained = rows(&c, id, work).unwrap();
            assert_eq!(retained.len(), 32);
            assert!(retained.iter().all(|s| s.peak_bytes == Some(100)));
            let prof = profile(&c, id, work).unwrap();
            assert_eq!(prof.samples, 32);
            assert_eq!(prof.max_peak, Some(100), "count={count}");
            let mark = prof.high_water.unwrap();
            assert!((1_000..1_500).contains(&mark), "count={count} mark={mark}");
        }
    }
}
