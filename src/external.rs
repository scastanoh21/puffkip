//! Bounded ledger of observed external builds. Only allowlisted attribution
//! and optional bytes are stored; process identities and raw text never are.
use rusqlite::{Connection, params, types::ValueRef};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, io};

const TABLE: &str = "CREATE TABLE IF NOT EXISTS external_incidents(\
    seq INTEGER PRIMARY KEY, created INTEGER NOT NULL, agent TEXT NOT NULL,\
    profile TEXT NOT NULL, rss_bytes INTEGER)";
const MAX_ROWS: usize = 4096;
const MAX_LATEST: usize = 8;
const PROFILES: [&str; 7] = ["cargo", "rustc", "docker", "tsc", "vite", "vitest", "build"];
const UNAVAILABLE: &str = "External incident history is unavailable; inspect current external builds with puffkip doctor.";

fn err(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}
fn agent(v: &str) -> &'static str {
    crate::origin::known_agent(v).unwrap_or("unknown")
}
fn profile(v: &str) -> &'static str {
    PROFILES
        .iter()
        .copied()
        .find(|k| *k == v)
        .unwrap_or("unknown")
}
fn text<'a>(v: ValueRef<'a>) -> &'a str {
    match v {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).unwrap_or(""),
        _ => "",
    }
}
fn rss_bytes(v: Option<u64>) -> Option<i64> {
    v.and_then(|b| i64::try_from(b).ok()).filter(|b| *b > 0)
}
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|e| i64::try_from(e.as_secs()).ok())
        .unwrap_or(0)
}

// Keep the original incident ledger readable by previous binaries. Small
// observations never consume its retention budget or inflate trend's EXT.
pub(crate) fn record_small(c: &Connection, name: &str) -> io::Result<()> {
    c.execute_batch(TABLE).map_err(err)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS small_vitest(
        seq INTEGER PRIMARY KEY, created INTEGER NOT NULL, agent TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS trim_small_vitest AFTER INSERT ON small_vitest
        BEGIN DELETE FROM small_vitest WHERE seq <= NEW.seq - 4096; END;",
    )
    .map_err(err)?;
    c.execute(
        "INSERT INTO small_vitest(created,agent) VALUES(?1,?2)",
        params![unix_now(), agent(name)],
    )
    .map_err(err)?;
    Ok(())
}

#[derive(Default)]
struct Counts {
    started: u64,
    external: u64,
    small: u64,
}
type Groups = BTreeMap<(&'static str, &'static str), Counts>;

fn coverage(c: &Connection, since: i64, mut groups: Groups) -> Value {
    // Aggregate first. Neither argv nor attribution metadata belongs in the report.
    let started = (|| -> rusqlite::Result<()> {
        let mut stmt = c.prepare(
            "SELECT CASE WHEN json_valid(j.attribution) THEN
            json_extract(j.attribution,'$.origin.agent.value') END AS owner,
            j.work, count(*) FROM jobs j JOIN timeline t USING(ticket)
            WHERE t.started_ms>=?1 GROUP BY owner,j.work",
        )?;
        let mut rows = stmt.query([since.saturating_mul(1000)])?;
        while let Some(row) = rows.next()? {
            let owner = agent(text(row.get_ref(0)?));
            let tool = match text(row.get_ref(1)?) {
                "typecheck" => "tsc",
                "cargo-cold" | "cargo-incremental" => "cargo",
                "test" => "test",
                "lint" => "lint",
                v => profile(v),
            };
            groups.entry((owner, tool)).or_default().started += row.get::<_, u64>(2)?;
        }
        Ok(())
    })();
    let small = (|| -> rusqlite::Result<()> {
        if !c.table_exists(None, "small_vitest")? {
            return Ok(());
        }
        let mut stmt =
            c.prepare("SELECT agent,count(*) FROM small_vitest WHERE created>=?1 GROUP BY agent")?;
        let mut rows = stmt.query([since])?;
        while let Some(row) = rows.next()? {
            let owner = agent(text(row.get_ref(0)?));
            groups.entry((owner, "vitest")).or_default().small += row.get::<_, u64>(1)?;
        }
        Ok(())
    })();
    let mut rows = Vec::new();
    for ((owner, tool), g) in groups {
        let total = g.started + g.external;
        let pct = (started.is_ok() && total > 0).then(|| (g.started * 100 + total / 2) / total);
        rows.push(
            json!({"agent":owner,"tool":tool,"started":started.is_ok().then_some(g.started),
            "external":g.external,"small":small.is_ok().then_some(g.small),"observed_percent":pct}),
        );
    }
    json!(rows)
}

fn shell() -> Value {
    let by_agent: Map<String, Value> = crate::origin::AGENTS
        .into_iter()
        .chain(["unknown"])
        .map(|name| (name.to_owned(), Value::from(0u64)))
        .collect();
    json!({"coverage": [], "count": 0, "available": false, "by_agent": by_agent, "latest": [],
        "recommendations": [UNAVAILABLE]})
}

/// Append one external build observation, keeping only the newest 4096 rows.
/// Values outside the allowlists or integer RSS range collapse to unknown.
pub(crate) fn record(
    c: &Connection,
    agent_name: &str,
    profile_name: &str,
    rss: Option<u64>,
) -> io::Result<()> {
    let (agent, profile, rss, created) = (
        agent(agent_name),
        profile(profile_name),
        rss_bytes(rss),
        unix_now(),
    );
    c.execute_batch("SAVEPOINT external_ledger").map_err(err)?;
    let write = (|| -> io::Result<()> {
        c.execute_batch(TABLE).map_err(err)?;
        c.execute(
            "INSERT INTO external_incidents(created,agent,profile,rss_bytes) VALUES(?1,?2,?3,?4)",
            params![created, agent, profile, rss],
        )
        .map_err(err)?;
        c.execute(
            "DELETE FROM external_incidents WHERE seq NOT IN \
             (SELECT seq FROM external_incidents ORDER BY seq DESC LIMIT ?1)",
            [MAX_ROWS as i64],
        )
        .map_err(err)?;
        Ok(())
    })();
    if let Err(e) = write {
        let _ = c.execute_batch("ROLLBACK TO external_ledger; RELEASE external_ledger");
        return Err(e);
    }
    c.execute_batch("RELEASE external_ledger").map_err(err)
}

/// Report incidents from the last `hours` hours. A missing or malformed table
/// yields an unavailable report; malformed rows never leak raw values.
pub(crate) fn report(c: &Connection, hours: u64) -> Value {
    let mut value = shell();
    let span = i64::try_from(hours.saturating_mul(3600)).unwrap_or(i64::MAX);
    let since = unix_now().saturating_sub(span);
    let mut groups = Groups::new();
    let query = "SELECT created,agent,profile,rss_bytes FROM external_incidents \
                 WHERE typeof(created)='integer' AND created>=?1 \
                 ORDER BY created DESC, rowid DESC LIMIT ?2";
    let Ok(mut statement) = c.prepare(query) else {
        value["coverage"] = coverage(c, since, groups);
        return value;
    };
    let rows = statement.query_map(params![since, MAX_ROWS as i64], |row| {
        let who = agent(text(row.get_ref(1)?));
        let what = profile(text(row.get_ref(2)?));
        let rss = match row.get_ref(3)? {
            ValueRef::Integer(b) if b > 0 => Some(b as u64),
            _ => None,
        };
        Ok((row.get::<_, i64>(0)?, who, what, rss))
    });
    let Ok(rows) = rows else {
        return value;
    };
    let mut counts: BTreeMap<&'static str, u64> = crate::origin::AGENTS
        .into_iter()
        .chain(["unknown"])
        .map(|name| (name, 0u64))
        .collect();
    let (mut count, mut max_rss, mut latest) = (0u64, 0u64, Vec::new());
    for row in rows {
        let Ok((created, who, what, rss)) = row else {
            continue;
        };
        groups.entry((who, what)).or_default().external += 1;
        count += 1;
        *counts.entry(who).or_default() += 1;
        max_rss = max_rss.max(rss.unwrap_or(0));
        if latest.len() < MAX_LATEST {
            latest
                .push(json!({"created": created, "agent": who, "profile": what, "rss_bytes": rss}));
        }
    }
    let unknown = counts.get("unknown").copied().unwrap_or(0);
    let mut recommendations = Vec::new();
    if count == 0 {
        recommendations.push("No external build incidents in this window; keep agents covered with puffkip agent or puffkip herdr run.");
    } else {
        if unknown > 0 {
            recommendations.push("Some external builds have unknown agent attribution; start agents with puffkip agent or puffkip herdr run and check PATH coverage in puffkip doctor.");
        }
        if count > unknown {
            recommendations.push("Review agent PATH coverage with puffkip doctor and prefer puffkip agent or puffkip herdr run for new sessions. A command that puts another directory first in PATH, such as an nvm version, bypasses the shims even under a covered agent.");
        }
        if max_rss >= 2 * 1024 * 1024 * 1024 {
            recommendations.push("External builds used substantial memory; leave headroom and avoid concurrent builds.");
        }
    }
    value["coverage"] = coverage(c, since, groups);
    value["available"] = Value::Bool(true);
    value["count"] = Value::from(count);
    value["by_agent"] = Value::Object(
        counts
            .into_iter()
            .map(|(name, n)| (name.to_owned(), Value::from(n)))
            .collect(),
    );
    value["latest"] = Value::Array(latest);
    value["recommendations"] = json!(recommendations);
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn open() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    fn count(c: &Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn missing_or_malformed_table_is_safe_and_not_created() {
        let c = open();
        let value = report(&c, 24);
        assert_eq!(value["count"], 0);
        assert_eq!(value["available"], false);
        assert_eq!(value["by_agent"]["unknown"], 0);
        assert_eq!(value["latest"], json!([]));
        assert!(!value["recommendations"].as_array().unwrap().is_empty());
        assert_eq!(
            count(
                &c,
                "SELECT COUNT(*) FROM sqlite_master WHERE name='external_incidents'"
            ),
            0
        );
        let malformed = open();
        malformed
            .execute_batch("CREATE TABLE external_incidents(created TEXT, agent INTEGER)")
            .unwrap();
        assert_eq!(report(&malformed, 24)["available"], false);
    }

    #[test]
    fn record_allowlists_fields_and_sanitizes_values() {
        let c = open();
        record(&c, "claude", "tsc", Some(312 * MIB)).unwrap();
        record(&c, "../../bad", "custom", Some(u64::MAX)).unwrap();
        record(&c, "codex", "docker", None).unwrap();
        let columns: Vec<String> = c
            .prepare("SELECT name FROM pragma_table_info('external_incidents') ORDER BY cid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(columns, ["seq", "created", "agent", "profile", "rss_bytes"]);
        let row = |seq: i64| -> (i64, String, String, Option<i64>) {
            c.query_row(
                "SELECT created,agent,profile,rss_bytes FROM external_incidents WHERE seq=?1",
                [seq],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        let first = row(1);
        assert!(first.0 > 1_600_000_000);
        assert_eq!(
            (first.1.as_str(), first.2.as_str(), first.3),
            ("claude", "tsc", Some((312 * MIB) as i64))
        );
        let bad = row(2);
        assert_eq!(
            (bad.1.as_str(), bad.2.as_str(), bad.3),
            ("unknown", "unknown", None)
        );
        let late = row(3);
        assert_eq!(
            (late.1.as_str(), late.2.as_str(), late.3),
            ("codex", "docker", None)
        );
    }

    #[test]
    fn ledger_is_bounded_and_latest_is_capped() {
        let c = open();
        for i in 0..MAX_ROWS as u64 + 8 {
            record(
                &c,
                if i % 2 == 0 { "claude" } else { "custom" },
                "build",
                Some(i + 1),
            )
            .unwrap();
        }
        assert_eq!(
            count(&c, "SELECT COUNT(*) FROM external_incidents"),
            MAX_ROWS as i64
        );
        assert_eq!(count(&c, "SELECT MIN(seq) FROM external_incidents"), 9);
        let value = report(&c, 1);
        assert_eq!(value["available"], true);
        assert_eq!(value["count"], MAX_ROWS);
        assert_eq!(value["by_agent"]["claude"], MAX_ROWS / 2);
        assert_eq!(value["by_agent"]["unknown"], MAX_ROWS / 2);
        assert_eq!(value["by_agent"]["codex"], 0);
        let latest = value["latest"].as_array().unwrap();
        assert_eq!(latest.len(), 8);
        assert_eq!(latest[0]["agent"], "unknown");
        assert_eq!(latest[0]["rss_bytes"], MAX_ROWS + 8);
        assert_eq!(latest[1]["agent"], "claude");
        assert_eq!(latest[7]["rss_bytes"], MAX_ROWS + 1);
        assert!(latest[0].get("pid").is_none());
        assert!(!value["recommendations"].as_array().unwrap().is_empty());
    }

    #[test]
    fn report_redacts_rows_and_filters_by_hours() {
        let c = open();
        record(&c, "claude", "tsc", None).unwrap();
        let now = unix_now();
        let insert =
            "INSERT INTO external_incidents(created,agent,profile,rss_bytes) VALUES (?1,?2,?3,?4)";
        c.execute(
            insert,
            params![now, "evil<script>", "secret/path", "not-a-number"],
        )
        .unwrap();
        c.execute(insert, params![now - 7200, "codex", "docker", 10i64])
            .unwrap();
        c.execute(insert, params!["not-a-time", "claude", "vite", 20i64])
            .unwrap();
        let value = report(&c, 1);
        let text = value.to_string();
        assert!(!text.contains("evil") && !text.contains("secret"));
        assert_eq!(value["count"], 2);
        assert_eq!(value["by_agent"]["claude"], 1);
        assert_eq!(value["by_agent"]["unknown"], 1);
        assert_eq!(value["latest"][0]["profile"], "unknown");
        assert!(value["latest"][0]["rss_bytes"].is_null());
        assert_eq!(report(&c, 3)["count"], 3);
        assert_eq!(report(&c, 3)["by_agent"]["codex"], 1);
        assert_eq!(report(&c, 1)["latest"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn counts_only_starts_and_excludes_small_runs_from_coverage() {
        let c = open();
        c.execute_batch(
            r#"CREATE TABLE jobs(ticket,work,attribution);
            CREATE TABLE timeline(ticket,started_ms);
            INSERT INTO jobs VALUES(1,'vitest','{"origin":{"agent":{"value":"claude"}}}'),
               (2,'vitest','{"origin":{"agent":{"value":"claude"}}}'),(3,'secret','bad');
            INSERT INTO timeline VALUES(1,unixepoch()*1000),(2,NULL),(3,unixepoch()*1000);"#,
        )
        .unwrap();
        record_small(&c, "claude").unwrap();
        assert_eq!(report(&c, 1)["count"], 0);
        record(&c, "claude", "vitest", None).unwrap();
        let v = report(&c, 1);
        let first = &v["coverage"][0];
        assert_eq!(v["count"], 1);
        assert_eq!(first["small"], 1);
        assert_eq!(first["started"], 1);
        assert_eq!(first["external"], 1);
        assert_eq!(first["observed_percent"], 50);
        assert!(!v.to_string().contains("secret"));
    }
}
