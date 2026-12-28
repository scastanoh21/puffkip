//! One daemon owns queue transactions and imports JSON under the runtime lock.
use crate::database::{self as db, err};
use rusqlite::{Connection, params};
// A failed commit stops the loop so a partially acknowledged grant cannot be reused.
use crate::protocol::{Job, Phase};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;

#[derive(Serialize, Deserialize)]
pub struct Launch {
    pub leader: crate::identity::Identity,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_groups: Vec<crate::identity::Identity>,
    pub external: bool,
    pub scoped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_until_ms: Option<u64>,
    #[serde(skip)]
    pub identity_verified: bool,
    pub main_exit: Option<i32>,
    pub oom: Option<bool>,
}

const QUARANTINE_MS: u64 = 90_000;

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Launch {
    fn groups_stopped(&self) -> io::Result<bool> {
        // Check every group even if an earlier group is live. A later identity
        // contradiction still has to close admission.
        let mut stopped = true;
        for leader in std::iter::once(&self.leader).chain(&self.child_groups) {
            if leader.boot != self.leader.boot
                || leader.boot.is_empty()
                || leader.pid == 0
                || leader.group != leader.pid
            {
                return Err(io::Error::other("inconsistent launch identity"));
            }
            stopped &= !crate::identity::group_alive(leader)?;
        }
        Ok(stopped)
    }

    pub fn stopped(&self) -> bool {
        self.groups_stopped().unwrap_or(false)
    }

    fn resolved(&mut self, now: u64, healthy: bool) -> bool {
        self.check(now, healthy, crate::scope::state)
    }

    fn check(
        &mut self,
        now: u64,
        healthy: bool,
        state: impl FnOnce(&Path) -> io::Result<crate::scope::ScopeState>,
    ) -> bool {
        let stopped = self.groups_stopped();
        self.identity_verified = stopped.is_ok();
        if self.scoped {
            let state = self.scope_path.as_deref().map(state);
            self.identity_verified &= matches!(state, Some(Ok(_)));
            if !matches!(state, Some(Ok(scope)) if scope.cleared()) {
                return false;
            }
        }
        matches!(stopped, Ok(true))
            && (!self.external
                || (healthy && self.quarantine_until_ms.is_some_and(|until| now >= until)))
    }
}
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
pub struct Event {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub seq: u64,
    pub ticket: u64,
    pub phase: Phase,
}

#[derive(Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub history: crate::calibration::History,
    #[serde(default)]
    pub attributions: BTreeMap<u64, crate::integration::Attribution>,
    #[serde(default)]
    pub launches: BTreeMap<u64, Launch>,
    #[serde(default)]
    pub recovered: Vec<u64>,
    #[serde(default)]
    pub nested: BTreeMap<String, u64>,
    version: u8,
    pub host: String,
    pub draining: bool,
    pub jobs: Vec<Job>,
    pub events: Vec<Event>,
    #[serde(skip)]
    dir: PathBuf,
    #[serde(skip)]
    db: Option<Connection>,
    #[serde(skip)]
    blockers: BTreeMap<u64, &'static str>,
}

// Timeline writes are advisory. A failed savepoint rollback means the enclosing
// transaction itself is compromised and must still fail closed.
fn telemetry(c: &Connection, write: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    c.execute_batch("SAVEPOINT telemetry").map_err(err)?;
    if let Err(e) = write() {
        c.execute_batch("ROLLBACK TO telemetry").map_err(err)?;
        let _ = writeln!(std::io::stderr(), "puffkip: timeline unavailable: {e}");
    }
    c.execute_batch("RELEASE telemetry").map_err(err)
}

impl State {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let file = dir.join("puffkip.db");
        let pending = dir.join("migration.next");
        let marker = dir.join("state.json");
        let fenced = match marker.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                meta.len() == db::FENCE.len() as u64 && fs::read(&marker)? == db::FENCE
            }
            Ok(_) => return Err(io::Error::other("unsafe queue snapshot")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        if !file.try_exists()? && fenced {
            // The fence is durable before publishing the new database.
            let source = if pending.try_exists()? {
                pending.clone()
            } else {
                dir.join("export.next")
            };
            db::private(&source)?;
            fs::rename(source, &file)?;
            File::open(dir)?.sync_all()?;
        }
        if !fenced {
            if file.symlink_metadata().is_ok() {
                return Err(io::Error::other("database and legacy state disagree"));
            }
            let legacy: Self = match File::open(dir.join("state.json")) {
                Ok(file) => serde_json::from_reader(file)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let mut key = [0u8; 16];
                    File::open("/dev/urandom")?.read_exact(&mut key)?;
                    Self {
                        history: Default::default(),
                        attributions: BTreeMap::new(),
                        launches: BTreeMap::new(),
                        recovered: vec![],
                        nested: BTreeMap::new(),
                        version: 1,
                        host: format!("{:032x}", u128::from_be_bytes(key)),
                        draining: false,
                        jobs: vec![],
                        events: vec![],
                        dir: PathBuf::new(),
                        db: None,
                        blockers: BTreeMap::new(),
                    }
                }
                Err(e) => return Err(e),
            };
            legacy.validate(true)?;
            // An unpublished build can be discarded only while JSON is authoritative.
            if pending.symlink_metadata().is_ok() {
                fs::remove_file(&pending)?;
            }
            let mut c = db::create(&pending)?;
            let tx = c.transaction().map_err(err)?;
            tx.execute_batch(db::SCHEMA).map_err(err)?;
            legacy.persist(&tx, true, None)?;
            crate::learning::Book::migrate(dir, &tx)?;
            crate::learning::Book::legacy(&tx)?;
            tx.commit().map_err(err)?;
            drop(c);
            File::open(dir)?.sync_all()?;
            db::replace(dir, "state.json", db::FENCE)?;
            fs::rename(pending, file)?;
            File::open(dir)?.sync_all()?;
        }
        // Open writable first so SQLite can recover a hot rollback journal.
        let db = db::open(dir, true)?;
        db::check(&db)?;
        // SQLite derives WAL and shared memory permissions from the private main file.
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
            .map_err(err)?;
        let mut state = Self::snapshot(dir)?;
        db.execute("INSERT OR IGNORE INTO meta(key,value) VALUES ('project_salt',lower(hex(randomblob(16))))",[]).map_err(err)?;
        crate::origin::migrate(&db)?;
        crate::timeline::migrate(&db)?;
        state.db = Some(db);
        for name in ["learning.json", "export.next"] {
            match fs::remove_file(dir.join(name)) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        state.dir = dir.into();
        let now = unix_ms();
        for index in 0..state.jobs.len() {
            let ticket = state.jobs[index].ticket;
            match state.jobs[index].phase {
                Phase::Queued => state.record(index, Phase::Cancelled, Some("restart")),
                Phase::Running if !state.launches.contains_key(&ticket) => {
                    state.record(index, Phase::Cancelled, Some("never_started"));
                }
                Phase::Running | Phase::Uncertain => {
                    if !state.reconcile_one(index, now, false)
                        && (state.jobs[index].phase == Phase::Running
                            || state
                                .launches
                                .get(&ticket)
                                .is_some_and(|l| l.external && l.quarantine_until_ms.is_none()))
                    {
                        // Start a hold once for interrupted or legacy external launches.
                        state.record(index, Phase::Uncertain, None);
                    }
                }
                _ => {}
            }
        }
        state.save()?;
        state.trim_batch(usize::MAX)?;
        Ok(state)
    }

    pub(crate) fn admission_guard(&self) -> io::Result<File> {
        let guard = File::open(&self.dir)?;
        guard.try_lock_shared().map_err(io::Error::from)?;
        Ok(guard)
    }

    fn validate(&self, legacy: bool) -> io::Result<()> {
        let mut ids = std::collections::BTreeSet::new();
        if self.attributions.values().any(|a| !a.valid())
            || self.version != 1
            || self.host.len() != 32
            || !self.host.bytes().all(|b| b.is_ascii_hexdigit())
            || self.jobs.iter().enumerate().any(|(i, j)| {
                j.ticket == 0
                    || j.ticket >= i64::MAX as u64
                    || !ids.insert(&j.id)
                    || (legacy && j.ticket != i as u64 + 1)
                    || (i > 0 && self.jobs[i - 1].ticket >= j.ticket)
            })
            || self.events.iter().enumerate().any(|(i, e)| {
                e.seq == 0
                    || e.seq >= i64::MAX as u64
                    || (legacy && e.seq != i as u64 + 1)
                    || (i > 0 && self.events[i - 1].seq + 1 != e.seq)
            })
        {
            return Err(io::Error::other("invalid scheduler state"));
        }
        Ok(())
    }
    /// Reattach to the exact durable queue during a same-process exec.
    /// Never run crash recovery or schema migrations on this path.
    pub(crate) fn resume(dir: &Path) -> io::Result<Self> {
        let mut state = Self::snapshot(dir)?;
        let conn = db::open(dir, true)?;
        conn.execute_batch("PRAGMA synchronous=FULL;")
            .map_err(err)?;
        state.db = Some(conn);
        Ok(state)
    }
    pub fn snapshot(dir: &Path) -> io::Result<Self> {
        let c = db::open(dir, false)?;
        c.execute_batch("BEGIN").map_err(err)?;
        let get = |key: &str| {
            c.query_row("SELECT value FROM meta WHERE key=?", [key], |r| {
                r.get::<_, String>(0)
            })
            .map_err(err)
        };
        let mut s = State {
            version: 1,
            host: get("host")?,
            draining: serde_json::from_str(&get("draining")?)?,
            history: serde_json::from_str(&get("history")?)?,
            jobs: vec![],
            events: vec![],
            launches: BTreeMap::new(),
            attributions: BTreeMap::new(),
            nested: BTreeMap::new(),
            recovered: vec![],
            dir: dir.into(),
            db: None,
            blockers: BTreeMap::new(),
        };
        let mut stmt=c.prepare("SELECT ticket,data,launch,attribution,recovered,phase,bytes FROM jobs ORDER BY ticket").map_err(err)?;
        let mut rows = stmt.query([]).map_err(err)?;
        while let Some(r) = rows.next().map_err(err)? {
            let ticket: u64 = r.get(0).map_err(err)?;
            let j: Job = serde_json::from_str(&r.get::<_, String>(1).map_err(err)?)?;
            if j.ticket != ticket
                || phase(&j.phase) != r.get::<_, String>(5).map_err(err)?
                || j.bytes.to_string() != r.get::<_, String>(6).map_err(err)?
            {
                return Err(io::Error::other("inconsistent job"));
            }
            s.jobs.push(j);
            if let Some(l) = r.get::<_, Option<String>>(2).map_err(err)? {
                s.launches.insert(ticket, serde_json::from_str(&l)?);
            }
            if let Some(a) = r.get::<_, Option<String>>(3).map_err(err)? {
                s.attributions.insert(ticket, serde_json::from_str(&a)?);
            }
            if r.get::<_, bool>(4).map_err(err)? {
                s.recovered.push(ticket);
            }
        }
        for item in c
            .prepare("SELECT seq,data FROM events ORDER BY seq")
            .map_err(err)?
            .query_map([], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)))
            .map_err(err)?
        {
            let (seq, data) = item.map_err(err)?;
            let event: Event = serde_json::from_str(&data)?;
            if event.seq != seq {
                return Err(io::Error::other("inconsistent event"));
            }
            s.events.push(event);
        }
        s.nested = c
            .prepare("SELECT id,ticket FROM nested")
            .map_err(err)?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)?;
        if s.next_ticket().to_string() != get("next_ticket")?
            || s.next_seq().to_string() != get("next_seq")?
            || s.jobs.len().to_string() != get("count")?
        {
            return Err(io::Error::other("incomplete scheduler state"));
        }
        s.validate(false)?;
        Ok(s)
    }
    pub fn next_ticket(&self) -> u64 {
        self.jobs.last().map_or(1, |j| j.ticket.saturating_add(1))
    }
    fn next_seq(&self) -> u64 {
        self.events.last().map_or(1, |e| e.seq.saturating_add(1))
    }
    pub(crate) fn forecast(
        &self,
        d: &crate::policy::Decision,
        ticket: u64,
    ) -> Option<crate::forecast::Forecast> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis()
            .try_into()
            .ok()?;
        Some(crate::forecast::estimate(self.conn().ok()?, d, ticket, now))
    }
    fn conn(&self) -> io::Result<&Connection> {
        self.db
            .as_ref()
            .ok_or_else(|| io::Error::other("read-only state"))
    }
    pub(crate) fn record_external(&self, build: &crate::observation::Outside) {
        if let Ok(c) = self.conn()
            && (if build.small {
                crate::external::record_small(c, build.agent)
            } else {
                crate::external::record(c, build.agent, &build.profile, build.rss)
            })
            .is_err()
        {
            eprintln!("puffkip: external history unavailable");
        }
    }
    /// Mark a change of version or policy for later comparison.
    pub(crate) fn record_epoch(&self, policy: &serde_json::Value) {
        if let Ok(c) = self.conn()
            && crate::trend::mark(c, crate::brand::VERSION, policy).is_err()
        {
            eprintln!("puffkip: policy history unavailable");
        }
    }
    pub fn save(&self) -> io::Result<()> {
        self.save_work(None, None)
    }
    fn save_work(
        &self,
        work: Option<crate::learning::Hint>,
        requested: Option<u64>,
    ) -> io::Result<()> {
        let tx = self.conn()?.unchecked_transaction().map_err(err)?;
        self.persist(&tx, false, work)?;
        if let Some(raw) = requested {
            tx.execute(
                "INSERT INTO meta VALUES(?,?)",
                params![
                    format!("requested_{}", self.next_ticket() - 1),
                    raw.to_string()
                ],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)
    }
    fn persist(
        &self,
        c: &Connection,
        legacy: bool,
        work: Option<crate::learning::Hint>,
    ) -> io::Result<()> {
        for (k, v) in [
            ("host", self.host.clone()),
            ("draining", self.draining.to_string()),
            ("history", serde_json::to_string(&self.history)?),
            ("next_ticket", self.next_ticket().to_string()),
            ("next_seq", self.next_seq().to_string()),
            ("count", self.jobs.len().to_string()),
        ] {
            c.execute("INSERT INTO meta VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE value<>excluded.value",params![k,v]).map_err(err)?;
        }
        let last: u64 = c
            .query_row("SELECT coalesce(max(seq),0) FROM events", [], |r| r.get(0))
            .map_err(err)?;
        let mut changed = std::collections::BTreeSet::new();
        for e in &self.events[self.events.partition_point(|e| e.seq <= last)..] {
            changed.insert(e.ticket);
            if !legacy {
                // Keep the legacy timeline vocabulary. Event JSON retains the exact cause.
                let cancel = match e.reason.as_deref() {
                    Some(
                        "never_started" | "bind_expired" | "quarantine_expired" | "reconciled_dead",
                    ) => Some("unknown"),
                    _ if e.phase == Phase::Cancelled => e.reason.as_deref(),
                    _ => None,
                };
                telemetry(c, || crate::timeline::event(c, e.ticket, &e.phase, cancel))?;
            }
            c.execute(
                "INSERT INTO events VALUES(?,?,?)",
                params![e.seq, e.ticket, serde_json::to_string(e)?],
            )
            .map_err(err)?;
            let kind = match e.phase {
                Phase::Finished(_)
                    if self
                        .launches
                        .get(&e.ticket)
                        .is_some_and(|l| l.scoped && l.oom == Some(true)) =>
                {
                    Some("scope_oom")
                }
                Phase::Finished(code) if code != 0 => Some("failed"),
                Phase::Uncertain => Some("uncertain"),
                Phase::Rejected => Some("rejected"),
                _ => None,
            };
            if let Some(kind) = kind {
                c.execute("INSERT INTO incidents VALUES(?,?,?,CASE WHEN ? THEN NULL ELSE unixepoch() END)",params![e.seq,e.ticket,kind,legacy]).map_err(err)?;
            }
        }
        for j in &self.jobs {
            let t = j.ticket;
            if !legacy && !changed.contains(&t) && j.phase != Phase::Running {
                continue;
            }
            let hint = work.filter(|_| t + 1 == self.next_ticket());
            let label = hint
                .filter(|h| !h.unclassified)
                .map(|h| serde_json::to_value(h.work).unwrap_or_default());
            c.execute("INSERT INTO jobs(ticket,phase,bytes,created,work,data,launch,attribution,recovered,project) VALUES(?,?,?,CASE WHEN ? THEN NULL ELSE unixepoch() END,?,?,?,?,?,?) ON CONFLICT(ticket) DO UPDATE SET phase=excluded.phase,data=excluded.data,launch=excluded.launch,recovered=excluded.recovered WHERE data<>excluded.data OR launch IS NOT excluded.launch OR recovered<>excluded.recovered",params![t,phase(&j.phase),j.bytes.to_string(),legacy,label.as_ref().and_then(|v|v.as_str()),serde_json::to_string(j)?,self.launches.get(&t).map(serde_json::to_string).transpose()?,self.attributions.get(&t).map(serde_json::to_string).transpose()?,self.recovered.contains(&t),hint.and_then(|h|h.root.or(h.project)).map(db::hex)]).map_err(err)?;
        }
        if legacy {
            for (id, t) in &self.nested {
                c.execute("INSERT INTO nested VALUES(?,?)", params![id, t])
                    .map_err(err)?;
            }
        }
        if self.next_seq() > last + 1 {
            c.execute("DELETE FROM incidents WHERE seq <= (SELECT seq FROM incidents ORDER BY seq DESC LIMIT 1 OFFSET 2048)",[]).map_err(err)?;
        }
        Ok(())
    }
    pub fn export(&self, dir: &Path) -> io::Result<()> {
        self.validate(true)?;
        if self
            .jobs
            .iter()
            .any(|j| matches!(j.phase, Phase::Running | Phase::Queued | Phase::Uncertain))
        {
            return Err(io::Error::other("resolve outstanding reservations first"));
        }
        let c = db::open(dir, false)?;
        if c.query_row("SELECT EXISTS(SELECT 1 FROM retired)", [], |r| {
            r.get::<_, bool>(0)
        })
        .map_err(err)?
        {
            return Err(io::Error::other(
                "legacy cannot preserve retired identities",
            ));
        }
        let bytes = crate::learning::Book::legacy(&c)?;
        drop(c);
        db::replace(dir, "learning.json", &bytes)?;
        let old = dir.join("export.next");
        fs::rename(dir.join("puffkip.db"), &old)?;
        File::open(dir)?.sync_all()?;
        db::replace(dir, "state.json", &serde_json::to_vec(self)?)?;
        fs::remove_file(old)
    }
    pub fn consume_nested(&mut self, id: String, ticket: u64) -> io::Result<()> {
        self.conn()?
            .execute("INSERT INTO nested VALUES(?,?)", params![id, ticket])
            .map_err(err)?;
        self.nested.insert(id, ticket);
        Ok(())
    }
    pub fn retired(&self, id: &str) -> io::Result<bool> {
        for bit in bits(id) {
            if !self
                .conn()?
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM retired WHERE bit=?)",
                    [bit],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(err)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub fn needs_trim(&self) -> bool {
        self.jobs.len() > 4096 || self.events.len() > 16384 || self.nested.len() > 4096
    }
    pub fn trim(&mut self) -> io::Result<bool> {
        self.trim_batch(64)
    }
    fn trim_batch(&mut self, limit: usize) -> io::Result<bool> {
        if !self.needs_trim() {
            return Ok(false);
        }
        let mut remove = self.jobs.len().saturating_sub(3584).min(limit);
        let newest = self.next_ticket() - 1;
        let mut retired = vec![];
        self.jobs.retain(|j| {
            if j.ticket == newest
                || remove == 0
                || matches!(j.phase, Phase::Uncertain | Phase::Queued | Phase::Running)
            {
                return true;
            }
            remove -= 1;
            retired.push((j.id.clone(), j.ticket));
            false
        });
        let expired = self
            .events
            .len()
            .saturating_sub(14336)
            .min(limit.saturating_mul(8));
        self.events.drain(..expired);
        let c = self
            .db
            .as_ref()
            .unwrap()
            .unchecked_transaction()
            .map_err(err)?;
        let mut added = 0;
        for (id, t) in retired {
            for bit in bits(&id) {
                added += c
                    .execute("INSERT OR IGNORE INTO retired VALUES(?)", [bit])
                    .map_err(err)?;
            }
            c.execute("DELETE FROM jobs WHERE ticket=?", [t])
                .map_err(err)?;
            c.execute("DELETE FROM meta WHERE key=?", [format!("requested_{t}")])
                .map_err(err)?;
            self.launches.remove(&t);
            self.attributions.remove(&t);
            self.recovered.retain(|x| *x != t);
        }
        let mut nested: Vec<_> = self.nested.iter().map(|(id, t)| (*t, id.clone())).collect();
        nested.sort();
        for (_, id) in nested
            .into_iter()
            .take(self.nested.len().saturating_sub(3584).min(limit))
        {
            for bit in bits(&id) {
                added += c
                    .execute("INSERT OR IGNORE INTO retired VALUES(?)", [bit])
                    .map_err(err)?;
            }
            c.execute("DELETE FROM nested WHERE id=?", [&id])
                .map_err(err)?;
            self.nested.remove(&id);
        }
        if let Some(e) = self.events.first() {
            c.execute("DELETE FROM events WHERE seq<?", [e.seq])
                .map_err(err)?;
        }
        for (k, v) in [
            ("count", self.jobs.len().to_string()),
            ("next_ticket", self.next_ticket().to_string()),
        ] {
            c.execute("UPDATE meta SET value=? WHERE key=?", params![v, k])
                .map_err(err)?;
        }
        // Never rotate away consumed IDs. The legacy hash space bounds row count.
        if added > 0 {
            let occupied: u32 = c
                .query_row(
                    "INSERT INTO meta(key,value) VALUES('retired_bits',
                    CASE WHEN EXISTS(SELECT 1 FROM meta WHERE key='retired_bits')
                    THEN ?1 ELSE (SELECT count(*) FROM retired) END)
                 ON CONFLICT(key) DO UPDATE SET value=value+?1
                 RETURNING CAST(value AS INTEGER)",
                    [added],
                    |r| r.get(0),
                )
                .map_err(err)?;
            if occupied >= RETIRED_BITS / 2 {
                let _ = writeln!(
                    std::io::stderr(),
                    "puffkip: retired ID filter {occupied}/{RETIRED_BITS} bits occupied, false positives possible"
                );
            }
        }
        telemetry(&c, || crate::timeline::trim(&c))?;
        c.commit().map_err(err)?;
        Ok(true)
    }
    fn reconcile_one(&mut self, index: usize, now: u64, healthy: bool) -> bool {
        let Some(launch) = self.launches.get_mut(&self.jobs[index].ticket) else {
            return false;
        };
        if !launch.resolved(now, healthy) {
            return false;
        }
        let phase = launch.main_exit.map_or(Phase::Cancelled, Phase::Finished);
        let reason = if launch.external {
            "quarantine_expired"
        } else {
            "reconciled_dead"
        };
        self.record(index, phase, Some(reason));
        true
    }

    pub(crate) fn reconcile(&mut self, now: u64, healthy: bool) -> io::Result<()> {
        let mut changed = false;
        for index in 0..self.jobs.len() {
            if self.jobs[index].phase == Phase::Uncertain {
                changed |= self.reconcile_one(index, now, healthy);
            }
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    fn record(&mut self, index: usize, phase: Phase, mut reason: Option<&str>) {
        let seq = self.next_seq();
        let job = &mut self.jobs[index];
        if phase == Phase::Uncertain
            && let Some(l) = self.launches.get_mut(&job.ticket)
        {
            if l.external {
                l.quarantine_until_ms
                    .get_or_insert_with(|| unix_ms().saturating_add(QUARANTINE_MS));
                reason = Some("external_quarantine");
            }
            l.resolved(unix_ms(), false);
        }
        job.phase = phase.clone();
        self.events.push(Event {
            reason: reason.map(str::to_owned),
            seq,
            ticket: job.ticket,
            phase,
        });
    }

    pub fn cancel(&mut self, index: usize, code: &'static str) -> io::Result<()> {
        self.blockers.remove(&self.jobs[index].ticket);
        self.record(index, Phase::Cancelled, Some(code));
        self.save()
    }
    pub fn blocked(&mut self, mut updates: Vec<(u64, &'static str)>) {
        updates.retain(|(t, code)| self.blockers.get(t) != Some(code));
        if updates.is_empty() {
            return;
        }
        let result = (|| -> io::Result<()> {
            let tx = self.conn()?.unchecked_transaction().map_err(err)?;
            for &(t, code) in &updates {
                crate::timeline::blocked(&tx, t, code)?;
            }
            tx.commit().map_err(err)
        })();
        if let Err(e) = result {
            let _ = writeln!(
                std::io::stderr(),
                "puffkip: blocker history unavailable: {e}"
            );
        } else {
            self.blockers.extend(updates)
        }
    }
    pub fn record_peak(&mut self, ticket: u64, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let result = (|| -> io::Result<()> {
            let tx = self.conn()?.unchecked_transaction().map_err(err)?;
            crate::timeline::peak(&tx, ticket, bytes)?;
            tx.commit().map_err(err)
        })();
        if let Err(e) = result {
            let _ = writeln!(
                std::io::stderr(),
                "puffkip: peak RSS history unavailable: {e}"
            );
        }
    }
    pub fn transition(&mut self, index: usize, phase: Phase) -> io::Result<()> {
        self.blockers.remove(&self.jobs[index].ticket);
        self.record(index, phase, None);
        self.save()
    }

    #[cfg(test)]
    pub fn enqueue(&mut self, id: String, bytes: u64) -> io::Result<usize> {
        self.enqueue_work(id, bytes, None)
    }
    #[cfg(test)]
    pub fn enqueue_work(
        &mut self,
        id: String,
        bytes: u64,
        work: Option<crate::learning::Hint>,
    ) -> io::Result<usize> {
        self.enqueue_request(id, bytes, work, bytes)
    }
    pub fn requested(&self, job: &Job) -> io::Result<u64> {
        use rusqlite::OptionalExtension;
        let value: Option<String> = self
            .conn()?
            .query_row(
                "SELECT value FROM meta WHERE key=?",
                [format!("requested_{}", job.ticket)],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)?;
        value.map_or(Ok(job.bytes), |s| s.parse().map_err(io::Error::other))
    }
    pub fn enqueue_request(
        &mut self,
        id: String,
        bytes: u64,
        work: Option<crate::learning::Hint>,
        raw: u64,
    ) -> io::Result<usize> {
        let index = self.jobs.len();
        self.jobs.push(Job {
            duplicate_of: None,
            id,
            ticket: self.next_ticket(),
            bytes,
            phase: Phase::Queued,
        });
        self.record(index, Phase::Queued, None);
        self.save_work(work, (bytes != raw).then_some(raw))?;
        Ok(index)
    }
}

const RETIRED_BITS: u32 = 1 << 23;
fn bits(id: &str) -> impl Iterator<Item = u32> {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(id.as_bytes());
    (0..5).map(move |i| u32::from_le_bytes(d[4 * i..4 * i + 4].try_into().unwrap()) % RETIRED_BITS)
}
fn phase(p: &Phase) -> &'static str {
    match p {
        Phase::Running => "running",
        Phase::Queued => "queued",
        Phase::Rejected => "rejected",
        Phase::Uncertain => "uncertain",
        Phase::Cancelled => "cancelled",
        Phase::Finished(0) => "finished",
        Phase::Finished(_) => "failed",
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_scope_and_identity_errors_fail_closed_until_verified() {
        use crate::scope::ScopeState;
        let mut launch: Launch = serde_json::from_value(serde_json::json!({
            "leader":{"boot":"prior-boot","pid":77,"group":77,"parent":1,"started":5},
            "scoped":true,"external":false,"oom":null,"main_exit":null
        }))
        .unwrap();
        assert!(!launch.resolved(0, false));
        assert!(!launch.identity_verified);
        launch.scope_path = Some("fixture.scope".into());
        assert!(!launch.check(0, false, |_| Ok(ScopeState::Populated)));
        assert!(launch.identity_verified);
        assert!(!launch.check(0, false, |_| Err(io::Error::other("missing"))));
        assert!(!launch.identity_verified);
        assert!(launch.check(0, false, |_| Ok(ScopeState::Empty)));
        assert!(launch.check(0, false, |_| Ok(ScopeState::Removed)));
        launch.leader.group += 1;
        assert!(!launch.check(0, false, |_| Ok(ScopeState::Removed)));
        assert!(!launch.identity_verified);
    }

    #[test]
    fn scoped_launch_reconciles_after_stopped_and_scope_removed_only_with_evidence() {
        use crate::scope::ScopeState;
        let mut launch: Launch = serde_json::from_value(serde_json::json!({
            "leader":{"boot":"prior-boot","pid":77,"group":77,"parent":1,"started":5},
            "scoped":true,"external":false,"oom":null,"main_exit":null
        }))
        .unwrap();
        assert!(!launch.check(0, false, |_| Ok(ScopeState::Removed)));
        assert!(!launch.identity_verified);

        launch.scope_path = Some("user.slice/user@1000.service/app.slice/fixture.scope".into());
        assert!(!launch.check(0, false, |path| {
            assert_eq!(
                path,
                Path::new("user.slice/user@1000.service/app.slice/fixture.scope")
            );
            Ok(ScopeState::Populated)
        }));
        assert!(launch.identity_verified);

        for state in [ScopeState::Empty, ScopeState::Removed] {
            assert!(launch.check(0, false, |_| Ok(state)));
            assert!(launch.identity_verified);
        }

        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Other,
        ] {
            assert!(!launch.check(0, false, |_| Err(io::Error::new(kind, "unverified"))));
            assert!(!launch.identity_verified);
        }

        launch.scope_path = None;
        let mut called = false;
        assert!(!launch.check(0, false, |_| {
            called = true;
            Ok(ScopeState::Removed)
        }));
        assert!(!called);
        assert!(!launch.identity_verified);
    }

    #[test]
    fn prior_boot_retires_local_uncertainty_without_an_exit() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut state = State::open(tmp.path())?;
        let i = state.enqueue("prior".into(), 10)?;
        state.launches.insert(
            1,
            serde_json::from_value(serde_json::json!({
                "leader":{"boot":"prior-boot","pid":77,"group":77,"parent":1,"started":5},
                "scoped":false,"external":false,"oom":null,"main_exit":null
            }))?,
        );
        state.transition(i, Phase::Uncertain)?;
        drop(state);
        let next = State::open(tmp.path())?;
        assert_eq!(next.jobs[i].phase, Phase::Cancelled);
        assert_eq!(
            next.events.last().unwrap().reason.as_deref(),
            Some("reconciled_dead")
        );
        Ok(())
    }

    #[test]
    fn restart_fences_grants_and_cancels_waiters() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut state = State::open(tmp.path())?;
        let i = state.enqueue("first".into(), 10)?;
        state.transition(i, Phase::Running)?;
        state.enqueue("second".into(), 20)?;
        let next = State::open(tmp.path())?;
        assert_eq!(next.host, state.host);
        assert_eq!(next.jobs[0].phase, Phase::Cancelled);
        assert_eq!(next.jobs[1].phase, Phase::Cancelled);
        assert_eq!(next.events.len(), 5);
        assert_eq!(State::open(tmp.path())?.events.len(), 5);
        Ok(())
    }
}

#[cfg(test)]
mod durability {
    use super::*;
    #[test]
    fn blocker_batch_rolls_back_and_retries_without_losing_grants() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut state = State::open(home.path())?;
        let first = state.enqueue_request("first".into(), 20, None, 10)?;
        state.enqueue("second".into(), 1)?;
        assert_eq!(state.requested(&state.jobs[first])?, 10);
        state.conn()?.execute_batch("CREATE TEMP TRIGGER fail_history BEFORE UPDATE OF blocker ON timeline WHEN new.ticket=2 BEGIN SELECT RAISE(ABORT,'fault'); END;").map_err(err)?;
        let changes = vec![(1, "capacity"), (2, "queue")];
        state.blocked(changes.clone());
        assert!(state.blockers.is_empty());
        assert_eq!(
            state
                .conn()?
                .query_row("SELECT count(blocker) FROM timeline", [], |r| r
                    .get::<_, usize>(0))
                .map_err(err)?,
            0
        );
        state
            .conn()?
            .execute_batch("DROP TRIGGER fail_history")
            .map_err(err)?;
        state.blocked(changes);
        assert_eq!(state.blockers.len(), 2);
        state.conn()?.execute_batch("CREATE TEMP TRIGGER fail_timing BEFORE UPDATE OF started_ms ON timeline BEGIN SELECT RAISE(ABORT,'timing fault'); END;").map_err(err)?;
        state.transition(first, Phase::Running)?;
        assert_eq!(
            State::snapshot(home.path())?.jobs[first].phase,
            Phase::Running
        );
        Ok(())
    }
    #[test]
    fn unrelated_rows_are_not_rewritten_and_failed_commit_rolls_back() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut s = State::open(home.path())?;
        let first = s.enqueue("one".into(), 1)?;
        s.transition(first, Phase::Finished(0))?;
        s.conn()?
            .execute_batch(
                "
           CREATE TEMP TRIGGER immutable BEFORE UPDATE ON jobs WHEN old.ticket=1
           BEGIN SELECT RAISE(ABORT,'rewrote terminal job'); END;
           CREATE TEMP TRIGGER fail_grant BEFORE UPDATE ON jobs WHEN new.phase='running'
           BEGIN SELECT RAISE(ABORT,'fault'); END;",
            )
            .map_err(err)?;
        let second = s.enqueue("two".into(), 2)?;
        assert!(s.transition(second, Phase::Running).is_err());
        let snapshot = State::snapshot(home.path())?;
        assert_eq!(snapshot.jobs[second].phase, Phase::Queued);
        assert_eq!(snapshot.events.len(), 3);
        Ok(())
    }
    #[test]
    fn missing_database_or_symlink_never_reinitializes_the_host() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        drop(State::open(home.path())?);
        let path = home.path().join("puffkip.db");
        let other = home.path().join("preserved");
        fs::rename(&path, &other)?;
        assert!(State::open(home.path()).is_err());
        std::os::unix::fs::symlink(&other, &path)?;
        assert!(State::open(home.path()).is_err());
        assert!(other.is_file());
        Ok(())
    }
}
