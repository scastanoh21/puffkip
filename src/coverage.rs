//! Host-local coverage summary: live process PATH evidence plus verified job evidence.
//! Read-only: never emits paths, session IDs, arguments or raw database values.
use crate::{
    database as db,
    integration::Attribution,
    origin,
    protocol::{Reply, Request, Response},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Default)]
struct Counts {
    live: u64,
    covered: u64,
    missing: u64,
    unknown: u64,
}
impl Counts {
    fn add(&mut self, o: &Self) {
        self.live += o.live;
        self.covered += o.covered;
        self.missing += o.missing;
        self.unknown += o.unknown;
    }
}
#[derive(Clone)]
struct DbEvidence {
    history: &'static str,
    status: &'static str,
    sessions: BTreeMap<(String, &'static str), BTreeSet<String>>,
    jobs: BTreeMap<(String, &'static str), u64>,
    total: Option<u64>,
}
impl DbEvidence {
    fn missing() -> Self {
        Self {
            history: "unknown",
            status: "unknown",
            sessions: BTreeMap::new(),
            jobs: BTreeMap::new(),
            total: None,
        }
    }
    fn unavailable(h: &'static str) -> Self {
        Self {
            history: h,
            status: "unavailable",
            ..Self::missing()
        }
    }
}
fn agent_label(v: &str) -> String {
    if origin::safe_agent(v) {
        v.to_owned()
    } else {
        "unknown".into()
    }
}
fn launcher_label(v: &str) -> &'static str {
    match v {
        "Orca" => "Orca",
        "Herdr Core" | "Herdr TUI" => "Herdr",
        _ => "unknown",
    }
}
fn table(c: &Connection, name: &str) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        params![name],
        |r| r.get::<_, i64>(0),
    )
    .map(|v| v == 1)
    .unwrap_or(false)
}
fn evidence_from_conn(conn: &Connection) -> DbEvidence {
    if !table(conn, "jobs") {
        return DbEvidence::missing();
    }
    if !table(conn, "timeline") {
        return DbEvidence::unavailable("unavailable");
    }
    let has_started = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('timeline') WHERE name='started_ms')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|v| v == 1)
        .unwrap_or(false);
    if !has_started {
        return DbEvidence::unavailable("partial");
    }
    let Ok(mut stmt) = conn.prepare("SELECT j.attribution,t.started_ms,t.cancel FROM jobs j \
        JOIN timeline t ON t.ticket=j.ticket WHERE j.attribution IS NOT NULL AND t.started_ms IS NOT NULL
        AND (j.phase IN ('finished','failed') OR (j.phase='running' AND j.launch IS NOT NULL))" )
    else { return DbEvidence::unavailable("partial"); };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return DbEvidence::unavailable("partial");
    };
    let (mut jobs, mut total, mut partial): (BTreeMap<(String, &'static str), u64>, u64, bool) =
        (BTreeMap::new(), 0, false);
    let mut sessions = BTreeMap::new();
    for row in rows {
        let Ok((raw, _, cancel)) = row else {
            partial = true;
            continue;
        };
        if cancel.as_deref() == Some("never_started") {
            continue;
        }
        let Ok(attr) = serde_json::from_str::<Attribution>(&raw) else {
            partial = true;
            continue;
        };
        if !attr.valid() {
            partial = true;
            continue;
        }
        let (agent, launcher) = match attr.origin.as_deref() {
            Some(o) => (
                agent_label(o.agent.text()),
                launcher_label(o.launcher.text()),
            ),
            None => ("unknown".into(), "unknown"),
        };
        if let Some(session) = attr.origin.as_ref().and_then(|o| o.session.value.as_ref()) {
            sessions
                .entry((agent.clone(), launcher))
                .or_insert_with(BTreeSet::new)
                .insert(session.clone());
        }
        *jobs.entry((agent, launcher)).or_insert(0) += 1;
        total += 1;
    }
    let status = if partial { "partial" } else { "available" };
    DbEvidence {
        history: status,
        status,
        sessions,
        jobs,
        total: Some(total),
    }
}
fn open_local() -> (Option<String>, DbEvidence) {
    let Ok(conn) = db::reader() else {
        return (None, DbEvidence::missing());
    };
    let host = conn
        .query_row("SELECT value FROM meta WHERE key='host'", [], |r| {
            r.get::<_, String>(0)
        })
        .ok();
    (host, evidence_from_conn(&conn))
}
fn val<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace().find_map(|t| {
        let (k, v) = t.split_once('=')?;
        (k == key).then_some(v)
    })
}
fn num(line: &str, key: &str) -> u64 {
    val(line, key).and_then(|v| v.parse().ok()).unwrap_or(0)
}
fn configured(lines: &[String]) -> (Option<bool>, &'static str) {
    let (mut found, mut managed) = (0usize, 0usize);
    for tool in crate::shims::STANDARD {
        let prefix = format!("{tool} · ");
        let Some(line) = lines
            .iter()
            .map(|l| l.trim())
            .find(|l| l.starts_with(&prefix))
        else {
            continue;
        };
        found += 1;
        if line
            .split(" · ")
            .nth(1)
            .is_some_and(|s| s.trim() == "managed")
        {
            managed += 1;
        }
    }
    if found == 0 {
        (None, "unknown")
    } else if managed == crate::shims::STANDARD.len() {
        (Some(true), "verified")
    } else if managed > 0 {
        (Some(false), "partial")
    } else {
        (Some(false), "missing")
    }
}
fn percent(c: u64, live: u64) -> Option<u64> {
    (live > 0).then(|| c.saturating_mul(100) / live)
}
fn guidance(
    scan: &str,
    cfg: Option<bool>,
    status: &str,
    ext: Option<u64>,
    items: usize,
    totals: &Counts,
) -> (String, Vec<&'static str>) {
    let mut a: Vec<&'static str> = Vec::new();
    if scan == "unknown" {
        a.push("Scan unknown: run puffkip doctor on the execution host.");
    } else if scan == "partial" {
        a.push("Partial scan: rerun puffkip doctor; wrap direct builds with puffkip run.");
    }
    match (cfg, status) {
        (Some(false), "partial") => {
            a.push("Repair standard shims: puffkip shims enable standard --yes.")
        }
        (Some(false), _) => a.push("Enable standard shims: puffkip shims enable standard --yes."),
        (None, _) => a.push("Check shims: puffkip shims list (read-only)."),
        _ => {}
    }
    if ext.unwrap_or(0) > 0 || items > 0 {
        a.push("External builds seen: let them finish; check child PATH.");
        a.push("Start new agents with puffkip agent or puffkip herdr run.");
    }
    if totals.missing > 0 || totals.unknown > 0 {
        a.push("Start new agents with puffkip agent or puffkip herdr run.");
    }
    if !a.iter().any(|x| x.contains("herdr check")) {
        a.push("Verify child PATH: puffkip herdr check -- AGENT.");
    }
    a.push("Wrap direct builds: puffkip run -- COMMAND.");
    a.dedup();
    (a.join(" "), a)
}
fn summarize_with(lines: &[String], ev: &DbEvidence) -> Value {
    let scan = lines
        .iter()
        .find_map(|s| s.trim().strip_prefix("process_scan="))
        .map_or("unknown", |v| match v {
            "complete" => "complete",
            "partial" => "partial",
            _ => "unknown",
        });
    let ext = lines
        .iter()
        .find_map(|s| s.trim().strip_prefix("external_builds="))
        .and_then(|v| v.parse::<u64>().ok());
    let (is_cfg, cfg_status) = configured(lines);
    type Groups = BTreeMap<(String, &'static str), Counts>;
    let mut groups = Groups::new();
    let mut fallback = Groups::new();
    let (mut externals, mut saw_live) = (Vec::new(), false);
    for raw in lines {
        let line = raw.trim();
        if line.starts_with("agent=") {
            let Some(agent_raw) = val(line, "agent") else {
                continue;
            };
            let (herdr, orca) = (
                val(line, "herdr") == Some("yes"),
                val(line, "orca") == Some("yes"),
            );
            let launcher = match (orca, herdr) {
                (true, true) => "both",
                (true, false) => "Orca",
                (false, true) => "Herdr",
                _ => "unknown",
            };
            let c = groups
                .entry((agent_label(agent_raw), launcher))
                .or_default();
            c.live += 1;
            if !origin::safe_agent(agent_raw) {
                c.unknown += 1;
                saw_live = true;
                continue;
            }
            match val(line, "path") {
                Some("covered") => c.covered += 1,
                Some("missing") | Some("broken") => c.missing += 1,
                _ => c.unknown += 1,
            }
            saw_live = true;
        } else if line.starts_with("coverage_count ") {
            let (covered, missing, broken, unknown) = (
                num(line, "covered"),
                num(line, "missing"),
                num(line, "broken"),
                num(line, "unknown"),
            );
            let live = covered + missing + broken + unknown;
            if live == 0 {
                continue;
            }
            let agent = agent_label(val(line, "agent").unwrap_or("unknown"));
            let launcher = if val(line, "herdr") == Some("yes") {
                "Herdr"
            } else {
                "unknown"
            };
            let c = fallback.entry((agent, launcher)).or_default();
            c.live += live;
            c.covered += covered;
            c.missing += missing + broken;
            c.unknown += unknown;
        } else if line.starts_with("external=") {
            let raw_profile = val(line, "external").unwrap_or("unknown");
            let profile = match raw_profile {
                "cargo" | "rustc" | "docker" | "tsc" | "vite" | "vitest" | "build" => raw_profile,
                _ => "unknown",
            };
            if externals.len() < 64 {
                externals.push(json!({ "profile": profile, "agent": agent_label(val(line, "agent").unwrap_or("unknown")),
                    "rss_bytes": val(line, "rss_bytes").and_then(|v| v.parse::<u64>().ok()) }));
            }
        }
    }
    if !saw_live {
        groups = fallback;
    }
    let mut totals = Counts::default();
    for c in groups.values() {
        totals.add(c);
    }
    let mut keys: BTreeSet<(String, &'static str)> = groups.keys().cloned().collect();
    if ev.total.is_some() {
        keys.extend(ev.jobs.keys().cloned());
    }
    let groups_json: Vec<Value> = keys
        .into_iter()
        .map(|key| {
            let c = groups.get(&key).cloned().unwrap_or_default();
            let jobs = ev.total.map(|_| ev.jobs.get(&key).copied().unwrap_or(0));
            json!({ "agent": key.0, "launcher": key.1, "live": c.live, "covered": c.covered,
            "missing": c.missing, "unknown": c.unknown, "percent": percent(c.covered, c.live),
            "sessions":ev.total.map(|_|ev.sessions.get(&key).map_or(0,BTreeSet::len)), "verified_jobs": jobs, "evidence": "job" })
        })
        .collect();
    let (action, actions) = guidance(scan, is_cfg, cfg_status, ext, externals.len(), &totals);
    json!({ "scan": scan, "configured": is_cfg, "configured_status": cfg_status,
        "external_builds": ext, "history": ev.history, "groups": groups_json,
        "live": totals.live, "covered": totals.covered, "missing": totals.missing,
        "unknown": totals.unknown, "percent": percent(totals.covered, totals.live),
        "verified_jobs": ev.total, "verified_jobs_status": ev.status, "verified_jobs_evidence": "job",
        "job_evidence": "job evidence only; no session inference", "external": externals,
        "action": action, "guidance": action, "actions": actions })
}

/// Fresh local observation through the authenticated local daemon exchange.
/// Refuses ProcessRoots replies from any host other than the local database host.
pub(crate) fn report() -> Value {
    let (expected, ev) = open_local();
    let (mut mismatch, mut seen) = (false, None::<String>);
    let lines = crate::observation::report(|| {
        let Response { host, result } = crate::protocol::local(&Request::ProcessRoots).ok()?;
        let same = expected.as_ref().is_none_or(|h| h == &host)
            && seen.as_ref().is_none_or(|h| h == &host);
        if !same {
            mismatch = true;
            return None;
        }
        seen = Some(host);
        match result {
            Reply::ProcessRoots(roots) => Some(roots),
            _ => None,
        }
    });
    let mut lines = if mismatch {
        vec![
            "process_scan=unknown".to_owned(),
            "external_builds=unknown".to_owned(),
        ]
    } else {
        lines
    };
    if let Ok(diag) = crate::integrations::diagnostics() {
        lines.extend(diag);
    }
    let mut value = summarize_with(&lines, &ev);
    if mismatch {
        value["refused"] = json!("host mismatch");
    }
    value
}
/// Parse existing doctor diagnostics with best-effort local read-only database evidence.
pub(crate) fn summarize(lines: &[String]) -> Value {
    let ev = db::reader()
        .map(|c| evidence_from_conn(&c))
        .unwrap_or_else(|_| DbEvidence::missing());
    let mut rows = lines.to_vec();
    if let Ok(diag) = crate::integrations::coverage() {
        rows.extend(diag);
    }
    summarize_with(&rows, &ev)
}
fn fit(line: &str) -> String {
    line.chars().take(73).collect()
}
pub(crate) fn render(v: &Value) -> Vec<String> {
    let text = |k: &str| v[k].as_str().unwrap_or("unknown").to_owned();
    let mut out = vec![fit("Coverage · read-only")];
    let cfg = match v["configured"].as_bool() {
        Some(true) => "verified".to_owned(),
        Some(false) => text("configured_status"),
        None => "unknown".into(),
    };
    let ext = v["external_builds"]
        .as_u64()
        .map_or_else(|| "unknown".into(), |n| n.to_string());
    out.push(fit(&format!(
        "Scan {} · shims {} · external {} · history {}",
        text("scan"),
        cfg,
        ext,
        text("history")
    )));
    out.push(fit(
        "Agent        Context  Live  OK Missing   ?    %  Jobs  Sessions",
    ));
    if let Some(groups) = v["groups"].as_array() {
        if groups.is_empty() {
            out.push(fit("No agent or job evidence observed."));
        }
        for g in groups {
            let agent: String = g["agent"]
                .as_str()
                .unwrap_or("unknown")
                .chars()
                .take(12)
                .collect();
            let launcher = g["launcher"].as_str().unwrap_or("unknown");
            let pct = g["percent"]
                .as_u64()
                .map_or_else(|| " n/a".into(), |p| format!("{p:>3}%"));
            let jobs = g["verified_jobs"]
                .as_u64()
                .map_or_else(|| "?".into(), |n| n.to_string());
            let sessions = g["sessions"]
                .as_u64()
                .map_or_else(|| "?".into(), |n| n.to_string());
            out.push(fit(&format!(
                "{agent:<12} {launcher:<8} {:>4} {:>3} {:>7} {:>3} {pct:>4} {jobs:>5} {sessions:>9}",
                g["live"].to_string(), g["covered"].to_string(), g["missing"].to_string(), g["unknown"].to_string()
            )));
        }
    }
    let pct = v["percent"]
        .as_u64()
        .map_or_else(|| "n/a".into(), |p| format!("{p}%"));
    let jobs = v["verified_jobs"]
        .as_u64()
        .map_or_else(|| "unknown".into(), |n| n.to_string());
    out.push(fit(&format!(
        "Total live {} · PATH {} · verified jobs {} (job evidence)",
        v["live"], pct, jobs
    )));
    for action in v["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str())
    {
        out.push(fit(&format!("- {action}")));
    }
    out.push(fit(
        "Verify with puffkip agents check · preview puffkip agents setup",
    ));
    out
}
/// Render the compact read-only panel from existing doctor diagnostics.
pub(crate) fn panel(lines: &[String]) -> Vec<String> {
    render(&summarize(lines))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        integration::Source,
        origin::{Confidence, Evidence, Field, Origin},
    };
    use rusqlite::Connection;
    fn standard_lines() -> Vec<String> {
        let mut lines: Vec<String> = vec![
            "process_scan=complete".into(),
            "external_builds=0".into(),
            "claude · detected · MCP managed · instructions managed".into(),
        ];
        for tool in crate::shims::STANDARD {
            lines.push(format!("{tool} · managed · on PATH"));
        }
        lines
    }
    fn evidence() -> DbEvidence {
        DbEvidence {
            history: "available",
            status: "available",
            sessions: BTreeMap::new(),
            jobs: BTreeMap::new(),
            total: Some(0),
        }
    }
    fn attr(agent: &str, launcher: &str) -> String {
        let f = |v: Option<&str>, s: Evidence, c: Confidence| Field {
            value: v.map(str::to_owned),
            source: s,
            confidence: c,
        };
        let o = Origin {
            version: 1,
            agent: f(Some(agent), Evidence::Launcher, Confidence::Medium),
            launcher: f(Some(launcher), Evidence::Herdr, Confidence::High),
            ..Origin::default()
        };
        serde_json::to_string(&Attribution {
            origin: Some(Box::new(o)),
            source: Source::HerdrCore,
            terminal: None,
            parent: None,
            workspace: None,
            degraded: false,
        })
        .unwrap()
    }
    #[test]
    fn configured_checks_standard_shims_not_mcp_and_distinguishes_partial() {
        let v = summarize_with(&standard_lines(), &evidence());
        assert_eq!(v["configured"], true);
        assert_eq!(v["configured_status"], "verified");
        assert_eq!(v["scan"], "complete");
        let mcp = vec!["claude · detected · MCP managed · instructions managed".to_owned()];
        let v = summarize_with(&mcp, &evidence());
        assert_eq!(v["configured"], Value::Null);
        assert_eq!(v["configured_status"], "unknown");
        let mut p = standard_lines();
        p.retain(|l| l != "pnpm · managed · on PATH");
        let v = summarize_with(&p, &evidence());
        assert_eq!(v["configured"], false);
        assert_eq!(v["configured_status"], "partial");
    }
    #[test]
    fn groups_use_allowlisted_launchers_and_never_infer_orca() {
        let lines: Vec<String> = [
            "process_scan=partial",
            "external_builds=1",
            "external=tsc rss_bytes=100 agent=claude",
            "agent=claude path=covered herdr=yes",
            "agent=claude path=missing herdr=no orca=yes",
            "agent=codex path=broken herdr=yes orca=yes",
            "agent=omp path=covered herdr=no",
            "agent=../bad path=covered herdr=no",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let v = summarize_with(&lines, &evidence());
        assert_eq!(v["scan"], "partial");
        assert_eq!(v["external_builds"], 1);
        assert_eq!(v["external"][0]["profile"], "tsc");
        let gs = v["groups"].as_array().unwrap();
        let g = |a: &str, l: &str| {
            gs.iter()
                .find(|x| x["agent"] == a && x["launcher"] == l)
                .unwrap()
        };
        assert_eq!(g("claude", "Herdr")["covered"], 1);
        assert_eq!(g("claude", "Orca")["missing"], 1);
        assert_eq!(g("codex", "both")["missing"], 1);
        assert_eq!(g("omp", "unknown")["covered"], 1);
        assert_eq!(v["live"], 5);
        assert_eq!(v["covered"], 2);
        assert_eq!(v["missing"], 2);
        assert_eq!(v["unknown"], 1);
        assert_eq!(v["percent"], 40);
    }
    #[test]
    fn verified_jobs_require_attribution_and_start_and_mark_partial() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE jobs(ticket INTEGER PRIMARY KEY, attribution TEXT,phase TEXT DEFAULT 'finished', launch TEXT);
            CREATE TABLE timeline(ticket INTEGER PRIMARY KEY, started_ms INTEGER, cancel TEXT);").unwrap();
        let insert = |t: i64, a: &str, s: Option<i64>, c: Option<&str>| {
            conn.execute("INSERT INTO jobs(ticket,attribution) VALUES(?1,?2)", (t, a))
                .unwrap();
            conn.execute("INSERT INTO timeline VALUES(?1,?2,?3)", (t, s, c))
                .unwrap();
        };
        insert(1, &attr("claude", "Herdr Core"), Some(10), None);
        insert(2, &attr("claude", "Herdr Core"), Some(20), None);
        insert(3, &attr("codex", "Orca"), Some(30), None);
        insert(4, &attr("pi", "Orca"), None, None);
        insert(
            5,
            &attr("omp", "Herdr Core"),
            Some(40),
            Some("never_started"),
        );
        let ev = evidence_from_conn(&conn);
        assert_eq!(ev.history, "available");
        assert_eq!(ev.total, Some(3));
        assert_eq!(ev.jobs[&("claude".to_owned(), "Herdr")], 2);
        assert_eq!(ev.jobs[&("codex".to_owned(), "Orca")], 1);
        assert!(!ev.jobs.contains_key(&("omp".to_owned(), "Herdr")));
        insert(6, "not-json", Some(50), None);
        let ev = evidence_from_conn(&conn);
        assert_eq!(ev.history, "partial");
        assert_eq!(ev.status, "partial");
        assert_eq!(ev.total, Some(3));
    }
    #[test]
    fn panel_is_bounded_read_only_and_shows_guidance_and_job_evidence() {
        let v = summarize_with(&standard_lines(), &evidence());
        let rows = render(&v);
        assert!(rows.iter().all(|l| l.chars().count() <= 73));
        let text = rows.join("\n");
        assert!(text.contains("read-only"));
        assert!(text.contains("job evidence"));
        assert!(text.contains("puffkip herdr check -- AGENT"));
        assert!(text.contains("puffkip run -- COMMAND"));
    }
    #[test]
    fn fallback_counts_do_not_infer_orca_and_missing_history_is_explicit() {
        let lines: Vec<String> = [
            "process_scan=unknown",
            "external_builds=unknown",
            "coverage_count agent=claude herdr=no covered=1 missing=1 broken=1 unknown=0",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let v = summarize_with(&lines, &DbEvidence::missing());
        assert_eq!(v["history"], "unknown");
        assert_eq!(v["verified_jobs"], Value::Null);
        assert_eq!(v["verified_jobs_status"], "unknown");
        let gs = v["groups"].as_array().unwrap();
        assert_eq!(gs.len(), 1);
        assert_eq!(gs[0]["launcher"], "unknown");
        assert_eq!(gs[0]["live"], 3);
        assert_eq!(gs[0]["missing"], 2);
        assert_eq!(gs[0]["percent"], 33);
        let rows = render(&v);
        assert!(rows.iter().all(|l| l.chars().count() <= 73));
        assert!(rows.join("\n").contains("Scan unknown"));
    }
}
