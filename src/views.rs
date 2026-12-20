//! One local read model for status, history, dashboard and read-only MCP.
use crate::{
    database as db,
    integration::Query,
    origin::{self, Origin},
    protocol::{Phase, Reply, Request, Response},
};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};

fn agent_filter(value: &str) -> Result<String, String> {
    if origin::safe_agent(value) {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "expected {} or another plain agent name",
            origin::AGENTS.join(", ")
        ))
    }
}

#[derive(clap::Args, Default, Debug, Clone, PartialEq, Eq)]
pub struct Filters {
    #[arg(long,value_parser=["agent","session","project","worktree"])]
    group_by: Option<String>,
    /// Only this local session. Missing or conflicting evidence matches nothing.
    #[arg(long, conflicts_with = "session")]
    mine: bool,
    /// A known agent such as claude or omp, or any other launched agent name.
    #[arg(long, value_parser = agent_filter)]
    agent: Option<String>,
    /// Exact host-local session digest, not a display alias.
    #[arg(long)]
    session: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    worktree: Option<String>,
    /// Exclusive ticket cursor in ascending order.
    #[arg(long)]
    after: Option<u64>,
}

#[derive(Default, Clone)]
pub(crate) struct View {
    pub groups: Vec<Group>,
    pub jobs: Vec<Item>,
    pub observed: Observed,
    pub notice: Option<String>,
}
#[derive(Default, Clone, Serialize)]
pub(crate) struct Group {
    pub io: Option<crate::usage::Io>,
    pub key: String,
    pub label: String,
    pub queued: usize,
    pub running: usize,
    pub uncertain: usize,
    pub reserved_bytes: u64,
    pub rss_bytes: Option<u64>,
}
#[derive(Default, Clone, Serialize)]
pub(crate) struct Item {
    pub io: Option<crate::usage::Io>,
    #[serde(skip)]
    pub group_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<u64>,
    pub ticket: u64,
    pub work: String,
    pub phase: String,
    pub bytes: u64,
    pub agent: String,
    pub launcher: String,
    pub session: String,
    pub terminal: String,
    pub project: String,
    pub worktree: String,
    pub branch: String,
    #[serde(skip)]
    pub current_branch: Option<String>,
    pub evidence: Vec<String>,
    pub reason: String,
    pub rss_bytes: Option<u64>,
    pub age_ms: Option<u64>,
}
#[derive(Default, Clone, Serialize)]
pub(crate) struct Observed {
    pub coverage: String,
    pub count: Option<usize>,
    pub rss_bytes: Option<u64>,
    pub age_ms: Option<u64>,
    pub uncertain: Option<usize>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Metric {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io: Option<crate::usage::Io>,
    #[serde(default)]
    pub duplicate_of: Option<u64>,
    pub ticket: u64,
    pub phase: Phase,
    pub rss_bytes: Option<u64>,
    pub age_ms: Option<u64>,
    pub reason: String,
}

pub(crate) fn reason(d: &crate::policy::Decision) -> String {
    use crate::policy::Reason::*;
    if d.reasons.contains(&Draining) {
        return "Queue draining".into();
    }
    if let Some(e) = &d.evidence {
        if e.uncertain {
            return "Unresolved job ownership".into();
        }
        if let Some(ms) = e.cooldown_ms {
            return format!("Retry cooldown {ms} ms");
        }
        if e.prevention.is_some() {
            return "Prevention guard active".into();
        }
        if e.cpu_blocked {
            return "Waiting for CPU recovery".into();
        }
    }
    match d.reasons.first() {
        Some(InsufficientMemory) => {
            format!("Waiting for memory · {} MiB after margin", d.budget >> 20)
        }
        Some(Pressure) => "Waiting for pressure recovery".into(),
        Some(BehindHead) if d.evidence.as_ref().is_some_and(|e| e.fairness.is_some()) => {
            "Waiting for session turn".into()
        }
        Some(BehindHead) => "Behind an earlier ticket".into(),
        Some(AtCapacity) => "Concurrency limit reached".into(),
        Some(Impossible) => "Request exceeds capacity".into(),
        Some(_) => "Waiting for fresh measurements".into(),
        None => "Awaiting admission".into(),
    }
}
fn request(host: &str, request: Request) -> io::Result<Reply> {
    let mut s = std::os::unix::net::UnixStream::connect(
        crate::runtime::existing_directory()?.join("socket"),
    )?;
    crate::ipc::authenticate(&s)?;
    let limit = Some(Duration::from_secs(3));
    s.set_read_timeout(limit)?;
    s.set_write_timeout(limit)?;
    crate::ipc::send(&mut s, &request)?;
    let r: Response = crate::ipc::receive(&mut s)?;
    if r.host != host {
        return Err(io::Error::other("Host changed"));
    }
    Ok(r.result)
}

fn observed(lines: &[String], start: Instant) -> Observed {
    let value = |prefix: &str| lines.iter().find_map(|s| s.strip_prefix(prefix));
    let coverage = match value("process_scan=") {
        Some("complete") => "complete",
        Some("partial") => "partial",
        _ => "unknown",
    };
    let count = value("external_builds=").and_then(|v| v.parse().ok());
    let mut n = 0;
    let rss = lines
        .iter()
        .filter(|s| s.starts_with("external="))
        .try_fold(0u64, |sum, s| {
            n += 1;
            sum.checked_add(
                s.split_whitespace()
                    .find_map(|s| s.strip_prefix("rss_bytes=")?.parse().ok())?,
            )
        });
    Observed {
        coverage: coverage.into(),
        count,
        rss_bytes: rss.filter(|_| count == Some(n)),
        uncertain: value("uncertain_candidates=").and_then(|s| s.parse().ok()),
        age_ms: (coverage != "unknown").then(|| start.elapsed().as_millis() as u64),
    }
}
struct Record {
    item: Item,
    origin: Origin,
}
impl Record {
    fn key(&self, by: &str) -> &str {
        match by {
            "agent" => &self.origin.agent,
            "project" => &self.origin.project,
            "worktree" => &self.origin.worktree,
            _ => &self.origin.session,
        }
        .text()
    }
    fn matches(&self, f: &Filters) -> bool {
        [
            ("session", &f.session),
            ("agent", &f.agent),
            ("project", &f.project),
            ("worktree", &f.worktree),
        ]
        .into_iter()
        .all(|(by, v)| v.as_ref().is_none_or(|v| v == self.key(by)))
    }
}
#[derive(Default)]
struct Snapshot {
    host: String,
    rows: Vec<Record>,
    observed: Observed,
    notice: Option<String>,
}
impl Snapshot {
    fn load(pin: Option<&str>, since: Option<i64>, mut f: Filters) -> io::Result<Self> {
        if [&f.project, &f.worktree, &f.session]
            .into_iter()
            .flatten()
            .any(|id| !origin::valid_id(id))
        {
            return Err(io::Error::other("Use a full 64-digit host-local digest"));
        }
        let mut c = db::reader()?;
        let tx = c.transaction().map_err(db::err)?;
        let host: String = tx
            .query_row("SELECT value FROM meta WHERE key='host'", [], |r| r.get(0))
            .map_err(db::err)?;
        if pin.is_some_and(|p| p != host)
            || host.len() != 32
            || !host.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(io::Error::other("Host mismatch"));
        }
        let mut s = Self {
            host,
            observed: Observed {
                coverage: "unknown".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        if f.mine {
            let Ok(id) = origin::mine() else {
                s.notice = Some("Session unknown or conflicting. No matches.".into());
                return Ok(s);
            };
            f.session = Some(id)
        }
        let mut origins = origin::retained(&tx)?;
        let mut done = 0;
        {
            let mut stmt=tx.prepare("SELECT ticket,phase,bytes,work FROM jobs WHERE (?1 IS NULL OR created>=?1) ORDER BY ticket DESC LIMIT 4352").map_err(db::err)?;
            let mut rows = stmt.query([since]).map_err(db::err)?;
            while let Some(row) = rows.next().map_err(db::err)? {
                let ticket = row.get(0).map_err(db::err)?;
                let phase =
                    crate::reports::validate_phase(&row.get::<_, String>(1).map_err(db::err)?)?;
                if since.is_none() && !matches!(phase.as_str(), "queued" | "running" | "uncertain")
                {
                    done += 1;
                    if done > 32 {
                        continue;
                    }
                }
                let bytes = row
                    .get::<_, Option<String>>(2)
                    .map_err(db::err)?
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| io::Error::other("Invalid job bytes"))?;
                let work = row
                    .get::<_, Option<String>>(3)
                    .map_err(db::err)?
                    .filter(|s| crate::learning::Work::from_str(s, false).is_ok())
                    .unwrap_or_else(|| "unknown".into());
                let origin = *origins.remove(&ticket).unwrap_or_default();
                let item = Item {
                    ticket,
                    phase,
                    bytes,
                    work,
                    ..Default::default()
                };
                let r = Record { item, origin };
                if r.matches(&f) {
                    s.rows.push(r)
                }
            }
        }
        tx.commit().map_err(db::err)?;
        s.rows.reverse();
        if since.is_none() {
            s.live()?
        }
        Ok(s)
    }
    fn live(&mut self) -> io::Result<()> {
        let start = Instant::now();
        self.observed = observed(
            &crate::observation::report(|| {
                match request(&self.host, Request::ProcessRoots).ok()? {
                    Reply::ProcessRoots(v) => Some(v),
                    _ => None,
                }
            }),
            start,
        );
        let mut after = 0;
        for _ in 0..34 {
            let at = Instant::now();
            let Reply::Read(value) = request(&self.host, Request::GroupMetrics { after })? else {
                return Err(io::Error::other("Metrics unavailable"));
            };
            let metrics: Vec<Metric> = serde_json::from_value(value)?;
            let full = metrics.len() == 128;
            for m in metrics {
                after = m.ticket;
                if let Ok(i) = self.rows.binary_search_by_key(&m.ticket, |r| r.item.ticket) {
                    let j = &mut self.rows[i].item;
                    if !matches!(
                        (&m.phase, j.phase.as_str()),
                        (Phase::Queued, "queued")
                            | (Phase::Running, "running")
                            | (Phase::Uncertain, "uncertain")
                    ) {
                        continue;
                    }
                    j.duplicate_of = m.duplicate_of;
                    j.reason = m.reason;
                    j.io = m.io;
                    j.age_ms = m
                        .age_ms
                        .map(|a| a.saturating_add(at.elapsed().as_millis() as u64));
                    j.rss_bytes = m.rss_bytes.filter(|_| j.age_ms.is_some_and(|a| a <= 1500));
                }
            }
            if !full {
                break;
            }
        }
        Ok(())
    }

    fn view(&self, by: &str, interactive: bool) -> View {
        let dir = interactive
            .then(crate::runtime::existing_directory)
            .and_then(Result::ok);
        let git = dir
            .as_ref()
            .and_then(|_| {
                Some(crate::origin_git::detect(
                    &std::env::current_dir().ok()?,
                    &db::salt().ok()?,
                ))
            })
            .unwrap_or_default();
        let mut peers: BTreeMap<char, Vec<&str>> = BTreeMap::new();
        for r in &self.rows {
            for (k, v) in r.origin.identifiers() {
                if origin::valid_id(v.text()) {
                    peers.entry(k).or_default().push(v.text())
                }
            }
        }
        if let Some(b) = git.branch.as_deref() {
            peers.entry('B').or_default().push(b)
        }
        for p in peers.values_mut() {
            p.sort_unstable();
            p.dedup()
        }
        // Only the two sorted neighbours can share a longer prefix.
        let alias = |k: char, v: &str| {
            if !origin::valid_id(v) {
                return v.to_owned();
            }
            let p = &peers[&k];
            let i = p.partition_point(|s| *s < v);
            crate::aliases::short(k, v, &p[i.saturating_sub(1)..(i + 2).min(p.len())])
        };
        let mut groups = BTreeMap::new();
        let mut jobs = vec![];
        let names = dir.as_deref().map(crate::checkout_names::labels);
        for r in &self.rows {
            let o = &r.origin;
            let mut j = r.item.clone();
            j.group_key = r.key(by).to_owned();
            if j.age_ms.is_none_or(|age| age > 1500) {
                j.rss_bytes = None;
                j.io = j.io.map(|io| crate::usage::Io {
                    missed_intervals: io.missed_intervals,
                    ..crate::usage::Io::unknown()
                });
            }
            j.agent = if interactive {
                origin::agent_name(o.agent.text())
            } else {
                o.agent.text()
            }
            .to_owned();
            j.launcher = o.launcher.text().to_owned();
            j.session = alias('S', o.session.text());
            j.project = alias('P', o.project.text());
            j.terminal = alias('T', o.terminal.text());
            j.worktree = if interactive {
                names
                    .as_ref()
                    .and_then(|m| m.get(&format!("W-{}", o.worktree.text())))
                    .cloned()
            } else {
                None
            }
            .unwrap_or_else(|| alias('W', o.worktree.text()));
            j.branch = alias('B', o.branch.text());
            if git.worktree.is_some() && git.worktree == o.worktree.value {
                j.current_branch = git
                    .branch
                    .as_ref()
                    .map(|b| alias('B', b))
                    .or_else(|| git.detached.then(|| "detached".into()))
            }
            if j.reason.is_empty() {
                j.reason = match j.phase.as_str() {
                    "queued" => "Waiting · reason unavailable",
                    "uncertain" => "Unresolved ownership",
                    "running" => "Running",
                    _ => "Terminal ticket",
                }
                .into()
            }
            if interactive {
                if let Some(t) = j.duplicate_of {
                    j.evidence.push(format!(
                        "Possible duplicate of #{t} · files or environment may differ"
                    ))
                }
                for (a, x, b, y) in [
                    ("Agent", &o.agent, "Launcher", &o.launcher),
                    ("Session", &o.session, "Terminal", &o.terminal),
                    ("Project", &o.project, "Worktree", &o.worktree),
                    ("Branch", &o.branch, "Parent", &o.parent),
                ] {
                    j.evidence.push(format!(
                        "{a} {:?} / {:?}   {b} {:?} / {:?}",
                        x.source, x.confidence, y.source, y.confidence
                    ))
                }
                if let Some(names) = &names {
                    for (k, v) in o.identifiers() {
                        if origin::valid_id(v.text()) {
                            let name = names.get(&format!("{k}-{}", v.text()));
                            if let Some(label) = name {
                                j.evidence
                                    .push(format!("Local {} · {label}", alias(k, v.text())))
                            }
                        }
                    }
                }
            }
            let g = groups.entry(j.group_key.clone()).or_insert_with(|| Group {
                key: j.group_key.clone(),
                label: match by {
                    "agent" => &j.agent,
                    "worktree" => &j.worktree,
                    "project" => &j.project,
                    _ => &j.session,
                }
                .clone(),
                ..Default::default()
            });
            if j.phase == "queued" {
                g.queued += 1
            }
            if matches!(j.phase.as_str(), "running" | "uncertain") {
                let io = j.io.get_or_insert_with(crate::usage::Io::unknown);
                if let Some(total) = &mut g.io {
                    total.merge(io);
                } else {
                    g.io = Some(io.clone());
                }
                g.reserved_bytes = g.reserved_bytes.saturating_add(j.bytes);
                g.rss_bytes = if g.running + g.uncertain == 0 {
                    j.rss_bytes
                } else {
                    g.rss_bytes.and_then(|v| v.checked_add(j.rss_bytes?))
                };
                if j.phase == "running" {
                    g.running += 1
                } else {
                    g.uncertain += 1
                }
            }
            jobs.push(j)
        }
        View {
            groups: groups.into_values().collect(),
            jobs,
            observed: self.observed.clone(),
            notice: self.notice.clone(),
        }
    }

    fn page(&self, by: &str, after: u64, limit: usize) -> Value {
        let view = self.view(by, false);
        let mut it = view
            .jobs
            .iter()
            .zip(&self.rows)
            .filter(|(j, _)| j.ticket > after);
        let mut keys = std::collections::BTreeSet::new();
        let mut last = None;
        let jobs: Vec<_> = it
            .by_ref()
            .take(limit)
            .map(|(j, r)| {
                keys.insert(&j.group_key);
                last = Some(j.ticket);
                let mut v = json!(j);
                v["origin"] = json!(r.origin);
                v
            })
            .collect();
        let groups: Vec<_> = view
            .groups
            .iter()
            .filter(|g| keys.contains(&g.key))
            .collect();
        let next = if it.next().is_some() { last } else { None };
        json!({"host":self.host,"groups":groups,"jobs":jobs,"observed":view.observed,"notice":self.notice,"next":next,"total":self.rows.len()})
    }
}
pub fn mcp(host: &str, query: Query) -> io::Result<Value> {
    let Query::Grouped {
        group_by,
        agent,
        session,
        project,
        worktree,
        after,
        limit,
    } = query
    else {
        return Err(io::Error::other("Expected grouped status"));
    };
    let s = Snapshot::load(
        Some(host),
        None,
        Filters {
            agent,
            session,
            project,
            worktree,
            ..Default::default()
        },
    )?;
    Ok(s.page(&group_by, after, usize::from(limit.clamp(1, 12))))
}
pub(crate) fn cli(f: Filters, history: Option<(i64, u32)>, json: bool) -> io::Result<i32> {
    let by = f.group_by.as_deref().unwrap_or("session");
    let s = Snapshot::load(None, history.map(|v| v.0), f.clone())?;
    let p = s.page(
        by,
        f.after.unwrap_or_default(),
        history.map_or(100, |v| v.1 as usize),
    );
    if json {
        println!("{p}");
        return Ok(0);
    }
    if let Some(msg) = s.notice {
        println!("{msg}");
        return Ok(0);
    }
    let number = |v: &Value| {
        v.as_u64()
            .map_or_else(|| "unknown".into(), |n| n.to_string())
    };
    println!("Managed · {} matches by {by}", p["total"]);
    for g in p["groups"].as_array().unwrap() {
        println!(
            "{}   queued {}  running {}  uncertain {}  reserved {} B  tree RSS {} B",
            g["label"].as_str().unwrap(),
            g["queued"],
            g["running"],
            g["uncertain"],
            g["reserved_bytes"],
            number(&g["rss_bytes"])
        );
        if let Ok(io) = serde_json::from_value::<crate::usage::Io>(g["io"].clone()) {
            println!(
                "  {} · members {} missed {} · scan {} µs · missed intervals {}",
                io.line(),
                io.members,
                io.missed_members,
                io.scan_us,
                io.missed_intervals
            );
        }
    }
    for j in p["jobs"].as_array().unwrap() {
        let text = |k: &str| j[k].as_str().unwrap_or("unknown");
        println!(
            "#{}  {}  {}  {} → {}  {}  {}  {}  {}  {}  {}",
            j["ticket"],
            text("work"),
            text("phase"),
            text("agent"),
            text("launcher"),
            text("session"),
            text("terminal"),
            text("project"),
            text("worktree"),
            text("branch"),
            text("reason")
        )
    }
    let o = &p["observed"];
    println!(
        "Observed · {} · external {}  RSS {} B  uncertain candidates {}  age {} ms",
        o["coverage"].as_str().unwrap(),
        number(&o["count"]),
        number(&o["rss_bytes"]),
        number(&o["uncertain"]),
        number(&o["age_ms"])
    );
    if let Some(n) = p["next"].as_u64() {
        println!("Continue with --after {n}")
    }
    Ok(0)
}

pub(crate) fn interactive(host: Option<&str>, by: &str, demo: bool) -> View {
    if demo {
        let mut s = Snapshot {
            notice: Some("DEMO · synthetic data".into()),
            observed: Observed {
                coverage: "partial".into(),
                count: Some(1),
                uncertain: Some(1),
                rss_bytes: Some(512 << 20),
                age_ms: Some(300),
            },
            ..Default::default()
        };
        for i in 0..3 {
            let mut o = Origin::default();
            o.agent.value = Some(if i < 2 { "claude" } else { "codex" }.into());
            o.launcher.value = Some("Herdr Core".into());
            o.session.value = Some(if i < 2 { "a" } else { "b" }.repeat(64));
            o.terminal.value = Some("c".repeat(64));
            o.worktree.value = Some("d".repeat(64));
            o.project.value = Some("e".repeat(64));
            o.branch.value = Some("f".repeat(64));
            s.rows.push(Record {
                origin: o,
                item: Item {
                    ticket: 42 + i,
                    phase: if i == 1 { "running" } else { "queued" }.into(),
                    work: "typecheck".into(),
                    bytes: 5 << 30,
                    reason: if i == 1 {
                        "Running"
                    } else {
                        "Waiting for memory · 3 GiB after margin"
                    }
                    .into(),
                    age_ms: (i == 1).then_some(500),
                    io: (i == 1).then(crate::usage::Io::demo),
                    rss_bytes: (i == 1).then_some(1 << 30),
                    ..Default::default()
                },
            })
        }
        let mut view = s.view(by, false);
        for j in &mut view.jobs {
            if j.agent == "claude" {
                j.agent = "Claude Code".into()
            }
            j.current_branch = Some("B-123456".into());
            j.evidence.push(
                "Agent declared · medium confidence   Launcher verified · high confidence".into(),
            )
        }
        return view;
    }
    match host.and_then(|h| Snapshot::load(Some(h), None, Filters::default()).ok()) {
        Some(s) => s.view(by, true),
        None => View {
            notice: Some("Grouped status unavailable · check daemon version and host".into()),
            observed: Observed {
                coverage: "unknown".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_keys_define_membership_not_short_labels_or_page_size() {
        let mut s = Snapshot {
            observed: observed(
                &[
                    "process_scan=partial".into(),
                    "external_builds=1".into(),
                    "external=tsc rss_bytes=100".into(),
                    "uncertain_candidates=1".into(),
                ],
                Instant::now(),
            ),
            ..Default::default()
        };
        for ticket in 1..=3 {
            let mut o = Origin::default();
            o.session.value = Some(format!("abcdef{:058x}", ticket % 2));
            s.rows.push(Record {
                origin: o,
                item: Item {
                    ticket,
                    bytes: 1024,
                    rss_bytes: Some(600),
                    age_ms: Some(if ticket == 2 { 1501 } else { 1500 }),
                    phase: if ticket == 3 { "queued" } else { "running" }.into(),
                    ..Default::default()
                },
            });
        }
        let v = s.view("session", false);
        assert_eq!(v.jobs.len(), 3);
        assert_eq!(v.observed.count, Some(1));
        assert_eq!(v.observed.rss_bytes, Some(100));
        assert_eq!(v.observed.uncertain, Some(1));
        assert_eq!(v.groups.len(), 2);
        assert_eq!(v.groups[0].rss_bytes, None);
        assert_eq!(v.groups[1].rss_bytes, Some(600));
        assert_eq!(v.groups[1].reserved_bytes, 1024);
        assert_eq!(v.groups[1].queued, 1);
        let page = s.page("session", 2, 2);
        assert_eq!(page["total"], 3);
        assert_eq!(page["groups"][0]["running"], 1);
        assert_eq!(page["jobs"][0]["ticket"], 3);
        assert_eq!(page["next"], Value::Null);
    }
}
