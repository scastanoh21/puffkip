//! Private per-host sampled tree history. No argv, identifiers or filesystem names.
use crate::{
    calibration::{Mode, Profile},
    changes::{self, Node},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, path::Path, time::Instant};

mod bootstrap;
mod hardware;
mod local;
mod model;
mod reduction;
mod sql;
use model::{History, Sample};

/// Minimum automatic reservation permitted by `Reduce` for a work class.
pub(crate) fn minimum_automatic_bytes(work: Work, fixed: u64) -> u64 {
    if work == Work::Docker {
        return fixed;
    }
    reduction::class_floor(work).min(fixed)
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Work {
    Typecheck,
    Lint,
    Test,
    CargoCold,
    CargoIncremental,
    Cargo,
    Rustc,
    Build,
    Vite,
    Vitest,
    Docker,
}
impl Work {
    /// Local key of one Vitest command. A light selection must not size the
    /// whole suite of its own worktree. Runs without a standard name stay
    /// under the plain key, together with the rows recorded before the split.
    pub(crate) fn command_key(self, id: [u8; 32], command: Option<&str>) -> [u8; 32] {
        match command {
            Some(name) if self == Work::Vitest => derived_key(name.as_bytes(), id),
            _ => id,
        }
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Hint {
    pub work: Work,
    pub explicit: bool,
    #[serde(default)]
    pub project: Option<[u8; 32]>,
    /// Stable project for /stats. Learning uses the dependency-specific key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<[u8; 32]>,
    #[serde(default)]
    pub unclassified: bool,
    /// Evidence shared by every worktree of one repository package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<[u8; 32]>,
    /// Vitest limited to named files and one worker. Its keys are separate, so
    /// light runs never size a whole suite.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bounded: bool,
}
impl Hint {
    pub fn classify(
        profile: Profile,
        mode: Option<Mode>,
        script: Option<&str>,
        explicit: bool,
    ) -> Self {
        let work = match (profile, mode, script) {
            (Profile::Cargo, Some(Mode::Cold), _) => Work::CargoCold,
            (Profile::Cargo, Some(Mode::Incremental), _) => Work::CargoIncremental,
            (Profile::Cargo, ..) => Work::Cargo,
            (Profile::Rustc, ..) => Work::Rustc,
            (Profile::Docker, ..) => Work::Docker,
            (Profile::Tsc, ..) => Work::Typecheck,
            (Profile::Vite, ..) => Work::Vite,
            (_, _, Some("lint")) => Work::Lint,
            (_, _, Some("test")) => Work::Test,
            (Profile::Vitest, ..) => Work::Vitest,
            (Profile::Build, ..) => Work::Build,
        };
        Self {
            work,
            explicit,
            project: None,
            root: None,
            unclassified: false,
            family: None,
            bounded: false,
        }
    }
    /// Attach the evidence keys. Each standard Vitest command gets its own
    /// series, and so does bounded Vitest.
    pub(crate) fn keyed(
        mut self,
        project: Option<[u8; 32]>,
        family: Option<[u8; 32]>,
        command: Option<&str>,
        bounded: bool,
    ) -> Self {
        self.bounded = bounded && self.work == Work::Vitest;
        if self.bounded {
            self.project = project.map(bounded_key);
            self.family = family.map(bounded_key);
        } else {
            self.project = project.map(|id| self.work.command_key(id, command));
            self.family = family;
        }
        self
    }
}
fn derived_key(name: &[u8], id: [u8; 32]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"puffkip.command.v1\0");
    hasher.update(id);
    hasher.update(name);
    hasher.finalize().into()
}
fn bounded_key(id: [u8; 32]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"puffkip.bounded.v1\0");
    hasher.update(id);
    hasher.finalize().into()
}
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Setting {
    Off,
    #[default]
    Observe,
    Apply,
    /// Allow hardware-aware initial sizing and evidence-based project reductions.
    Reduce,
}

#[derive(Debug, Serialize, Deserialize, clap::Subcommand)]
pub enum Command {
    Status,
    /// Explain automatic sizing for the current project.
    Explain {
        profile: Work,
        #[arg(skip)]
        #[serde(default)]
        project: Option<[u8; 32]>,
        #[arg(skip)]
        #[serde(default)]
        family: Option<[u8; 32]>,
    },
    Show {
        profile: Work,
    },
    Set {
        mode: Setting,
        #[arg(long)]
        yes: bool,
    },
    Clear {
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Default, Serialize, Deserialize, Clone)]
struct Data {
    mode: Setting,
    history: History,
    #[serde(default)]
    qualified: std::collections::BTreeSet<Work>,
}
#[derive(Default)]
pub(crate) struct Book {
    capacity: Option<(u64, u64, usize)>,
    data: Data,
    db: Option<rusqlite::Connection>,
    failed: bool,
}
impl Book {
    pub(crate) fn migrate(dir: &Path, c: &rusqlite::Connection) -> io::Result<()> {
        let data = match changes::read(&dir.join("learning.json"))? {
            Node::Missing => Data::default(),
            Node::File(bytes) if bytes.len() <= 131072 => serde_json::from_slice(&bytes)?,
            _ => return Err(io::Error::other("invalid learning file")),
        };
        sql::write(c, &data)
    }
    pub(crate) fn legacy(c: &rusqlite::Connection) -> io::Result<Vec<u8>> {
        let mut data = sql::read(c)?;
        if data.mode == Setting::Reduce {
            data.mode = Setting::Observe;
        }
        Ok(serde_json::to_vec(&data)?)
    }
    pub fn open(dir: &Path) -> io::Result<Self> {
        let c = crate::database::open(dir, true)?;
        Ok(Self {
            capacity: None,
            data: sql::read(&c)?,
            db: Some(c),
            failed: false,
        })
    }
    fn save(
        &mut self,
        candidate: Data,
        measurement: Option<(&[[u8; 32]], Work, Sample)>,
        clear: bool,
    ) -> io::Result<()> {
        let tx = self
            .db
            .as_mut()
            .ok_or_else(|| io::Error::other("no learning storage"))?
            .transaction()
            .map_err(crate::database::err)?;
        sql::write(&tx, &candidate)?;
        if clear {
            local::clear(&tx)?;
        }
        if let Some((ids, work, sample)) = measurement {
            for id in ids {
                local::record(&tx, *id, work, sample)?;
            }
        }
        tx.commit().map_err(crate::database::err)?;
        self.data = candidate;
        self.failed = false;
        Ok(())
    }
    pub(crate) fn mode(&self) -> Setting {
        self.data.mode
    }
    pub fn enabled(&self) -> bool {
        self.data.mode != Setting::Off
    }
    pub fn capacity(&mut self, total: Option<u64>, margin: u64, slots: usize) {
        self.capacity = total.map(|total| (total, margin, slots));
    }

    fn host_high_water(&self, work: Work) -> u64 {
        let stored = self.data.history.high_water(work);
        let max_peak = self
            .data
            .history
            .max_peak(work)
            .map(reduction::with_quarter_margin)
            .unwrap_or(0);
        stored.max(max_peak)
    }

    fn project_advice(
        &self,
        work: Work,
        fixed: u64,
        rows: &[Sample],
        project_high_water: u64,
        bounded: bool,
    ) -> (reduction::Advice, u64) {
        let mut initial = self.capacity.map_or(fixed, |(total, margin, slots)| {
            hardware::initial(work, fixed, total, margin, slots)
        });
        if bounded {
            initial = hardware::bounded_initial(initial, fixed);
        }
        let advice = reduction::evaluate_with(
            rows,
            self.data.history.rows(work),
            reduction::Context {
                work,
                fixed,
                initial,
                project_high_water,
                host_high_water: self.host_high_water(work),
            },
        );
        (advice, initial)
    }

    pub fn bytes(&self, bytes: u64, hint: Option<Hint>) -> u64 {
        let Some(Hint {
            work,
            explicit: false,
            project,
            unclassified: false,
            family,
            bounded,
            ..
        }) = hint
        else {
            return bytes;
        };
        if self.failed || work == Work::Docker || bytes == 0 {
            return bytes;
        }
        if self.data.mode == Setting::Reduce
            && let Some(id) = project
            && let Some(c) = &self.db
        {
            return local::evidence(c, id, family, work)
                .map(|e| {
                    self.project_advice(work, bytes, &e.rows, e.high_water, bounded)
                        .0
                        .bytes
                })
                .unwrap_or(bytes);
        }
        if !matches!(self.data.mode, Setting::Apply | Setting::Reduce) {
            return bytes;
        }
        let report = self.data.history.recommend(work, bytes);
        if report.eligible || self.data.qualified.contains(&work) {
            // Light runs elsewhere lower the shared mark. They must not hide a
            // peak that this project still retains.
            let own = project
                .zip(self.db.as_ref())
                .and_then(|(id, c)| local::profile(c, id, work).ok()?.max_peak)
                .map_or(0, model::with_max_margin);
            bytes.max(report.recommended_bytes).max(own)
        } else {
            bytes
        }
    }
    /// What a request would reserve before this project or its siblings had any
    /// evidence. A learned reduction already covers the whole tree, so it must
    /// not turn away nested work that fitted before.
    pub fn unlearned_bytes(&self, bytes: u64, hint: Hint) -> u64 {
        if self.data.mode != Setting::Reduce
            || self.failed
            || hint.explicit
            || hint.unclassified
            || hint.project.is_none()
            || hint.work == Work::Docker
        {
            return self.bytes(bytes, Some(hint));
        }
        self.project_advice(hint.work, bytes, &[], 0, false).0.bytes
    }
    pub fn diagnostics(&self) -> Vec<String> {
        use clap::ValueEnum;
        let mut lines = vec![format!(
            "learning={:?} storage={}",
            self.data.mode,
            if self.failed { "error" } else { "ok" }
        )];
        for &work in Work::value_variants() {
            let r = self.data.history.recommend(work, baseline(work));
            if r.samples > 0 {
                lines.push(format!(
                    "learned={work:?} trusted={}/{} p90_mib={} recommend_mib={} confidence={}",
                    r.trusted,
                    r.samples,
                    r.p90_bytes
                        .map_or_else(|| "unknown".into(), |v| v.div_ceil(1 << 20).to_string()),
                    r.recommended_bytes.div_ceil(1 << 20),
                    r.confidence
                ));
            }
        }
        lines
    }
    pub fn control(&mut self, cmd: Command) -> io::Result<Value> {
        use clap::ValueEnum;
        match cmd {
            Command::Explain {
                profile,
                project,
                family,
            } => {
                let fixed = baseline(profile);
                let hint = Hint {
                    work: profile,
                    explicit: false,
                    project,
                    root: None,
                    unclassified: false,
                    family,
                    bounded: false,
                };
                let local::Evidence {
                    rows,
                    high_water,
                    shared,
                } = match (project, self.db.as_ref()) {
                    (Some(id), Some(c)) => local::evidence(c, id, family, profile)?,
                    _ => Default::default(),
                };
                let (advice, initial) =
                    self.project_advice(profile, fixed, &rows, high_water, false);
                let bootstrapping = project.is_some()
                    && self.data.mode == Setting::Reduce
                    && !self.failed
                    && initial < fixed
                    && advice.streak < reduction::GLIDE_START_STREAK;
                let mut history = History::default();
                for row in &rows {
                    history.observe(profile, *row);
                }
                let report = history.recommend(profile, fixed);
                let reason = match self.data.mode {
                    _ if self.failed => "storage_error",
                    _ if profile == Work::Docker => "external_builder",
                    Setting::Off => "learning_off",
                    Setting::Observe => "observe_only",
                    Setting::Apply => "increases_only",
                    Setting::Reduce if project.is_none() => "no_project",
                    Setting::Reduce => advice.reason,
                };
                let minimum_bytes = reduction::class_floor(profile).min(fixed);
                return Ok(
                    json!({"mode":self.data.mode,"profile":profile,"scope":if shared{"repository"}else if project.is_some(){"project"}else{"host"},"report":report,"rows":rows,
                    "fixed_bytes":fixed,"automatic_bytes":self.bytes(fixed,Some(hint)),"reason":reason,
                    "hardware_bytes":initial,"bootstrap":bootstrapping,
                    "minimum_bytes":minimum_bytes,"minimum_streak":reduction::CONVERGED_STREAK,"step_percent":5,"step_samples":5,
                    "empirical_bytes":report.p90_bytes.map(|n|n.saturating_add(n.div_ceil(4))),"advice":advice}),
                );
            }
            Command::Show { profile } => {
                let fixed = baseline(profile);
                let report = self.data.history.recommend(profile, fixed);
                let empirical_bytes = report.p90_bytes.map(|n| n.saturating_add(n.div_ceil(4)));
                return Ok(
                    json!({"mode":self.data.mode,"profile":profile,"fixed_bytes":fixed,"empirical_bytes":empirical_bytes,"automatic_bytes":self.bytes(fixed,Some(Hint{work:profile,explicit:false,project:None,root:None,unclassified:false,family:None,bounded:false})),"qualified":self.data.qualified.contains(&profile),"report":report,"rows":self.data.history.rows(profile)}),
                );
            }
            Command::Status => (),
            Command::Set { mode, yes: true } => self.save(
                Data {
                    mode,
                    ..self.data.clone()
                },
                None,
                false,
            )?,
            Command::Clear { yes: true } => self.save(
                Data {
                    mode: self.data.mode,
                    ..Default::default()
                },
                None,
                true,
            )?,
            _ => return Err(io::Error::other("confirm with --yes")),
        }
        Ok(
            json!({"mode":self.data.mode,"storage_error":self.failed,"profiles":Work::value_variants().iter().map(|&work|json!({"profile":work,"report":self.data.history.recommend(work,baseline(work))})).collect::<Vec<_>>()}),
        )
    }
    pub fn record(&mut self, capture: Capture, success: bool) {
        if !self.enabled() {
            return;
        }
        let mut data = self.data.clone();
        let work = capture.work;
        let keys: Vec<_> = capture.project.into_iter().chain(capture.family).collect();
        let sample = capture.finish(success);
        data.history.observe(
            work,
            Sample {
                exited: false,
                ..sample
            },
        );
        if data.history.recommend(work, baseline(work)).eligible {
            data.qualified.insert(work);
        }
        if self.save(data, Some((&keys, work, sample)), false).is_err() {
            self.failed = true;
        }
    }
}
fn baseline(work: Work) -> u64 {
    crate::calibration::fixed_bytes(if work == Work::Docker {
        Profile::Docker
    } else {
        Profile::Build
    })
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Capture {
    pub project: Option<[u8; 32]>,
    pub family: Option<[u8; 32]>,
    /// Ended with an ordinary exit code, not a signal or a lack of memory.
    pub exited: bool,
    work: Work,
    #[serde(with = "crate::daemon::handoff::elapsed")]
    start: Instant,
    #[serde(with = "crate::daemon::handoff::age")]
    last: Option<Instant>,
    peak: Option<u64>,
    readings: u32,
    partial: bool,
}
impl Capture {
    pub fn new(work: Work) -> Self {
        Self {
            work,
            project: None,
            family: None,
            exited: false,
            start: Instant::now(),
            last: None,
            peak: None,
            readings: 0,
            partial: false,
        }
    }
    pub fn peak_bytes(&self) -> Option<u64> {
        self.peak
    }
    pub fn observe(&mut self, reading: Option<(Instant, Option<u64>)>) {
        let Some((at, rss)) = reading else { return };
        if at < self.start || self.last.is_some_and(|last| last >= at) {
            return;
        }
        self.partial |= at
            .duration_since(self.last.unwrap_or(self.start))
            .as_millis()
            > 1250;
        self.last = Some(at);
        if let Some(bytes) = rss.filter(|n| *n > 0) {
            self.peak = self.peak.max(Some(bytes));
            self.readings += 1;
        } else {
            self.partial = true
        }
    }
    fn finish(self, success: bool) -> Sample {
        let complete = !self.partial
            && self.readings >= 3
            && self.last.is_some_and(|t| t.elapsed().as_millis() <= 1500);
        Sample {
            success,
            exited: self.exited && !success,
            complete,
            readings: self.readings,
            peak_bytes: self.peak,
            duration_ms: self.start.elapsed().as_millis() as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn capture(work: Work, peak: u64) -> Capture {
        let mut c = Capture::new(work);
        c.start = Instant::now() - Duration::from_secs(2);
        for n in 1..=3 {
            c.observe(Some((c.start + Duration::from_millis(n * 500), Some(peak))));
        }
        c
    }
    #[test]
    fn separate_empirical_and_automatic_floors_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        crate::store::State::open(dir.path()).unwrap();
        let mut book = Book::open(dir.path()).unwrap();
        let hint = |explicit| {
            Some(Hint {
                work: Work::Typecheck,
                explicit,
                project: None,
                root: None,
                unclassified: false,
                family: None,
                bounded: false,
            })
        };
        for _ in 0..5 {
            book.record(capture(Work::Typecheck, 400), true);
        }
        let show = book
            .control(Command::Show {
                profile: Work::Typecheck,
            })
            .unwrap();
        assert_eq!(show["empirical_bytes"], 500);
        assert_eq!(show["automatic_bytes"], 5120u64 << 20);
        assert_eq!(book.data.history.rows(Work::Lint).len(), 0);
        let mut partial = capture(Work::Typecheck, 6000 << 20);
        partial.partial = true;
        book.record(partial, false);
        assert_eq!(book.bytes(5120 << 20, hint(false)), 5120 << 20);
        book.control(Command::Set {
            mode: Setting::Apply,
            yes: true,
        })
        .unwrap();
        let mut book = Book::open(dir.path()).unwrap();
        assert_eq!(book.bytes(5120 << 20, hint(false)), 6600 << 20);
        assert_eq!(book.bytes(12 << 20, hint(true)), 12 << 20);
        for _ in 0..33 {
            book.record(capture(Work::Typecheck, 2), false);
        }
        assert_eq!(book.bytes(5120 << 20, hint(false)), 6600 << 20);
        book.control(Command::Clear { yes: true }).unwrap();
        assert_eq!(book.bytes(5120 << 20, hint(false)), 5120 << 20);
    }
}

#[cfg(test)]
mod project_tests {
    use super::*;
    const BASE: u64 = 5120 << 20;
    fn hint(project: u8) -> Hint {
        Hint {
            work: Work::Typecheck,
            explicit: false,
            root: None,
            unclassified: false,
            family: None,
            bounded: false,
            project: Some([project; 32]),
        }
    }
    fn observe(book: &mut Book, project: u8, mib: u64, ok: bool) {
        run(book, hint(project), mib, ok, false);
    }
    fn crash(book: &mut Book, project: u8, mib: u64) {
        run(book, hint(project), mib, false, true);
    }
    fn run(book: &mut Book, hint: Hint, mib: u64, ok: bool, killed: bool) {
        use std::time::Duration;
        let mut c = Capture::new(hint.work);
        c.project = hint.project;
        c.family = hint.family;
        c.start = Instant::now() - Duration::from_secs(2);
        for n in 1..=3 {
            c.observe(Some((
                c.start + Duration::from_millis(n * 500),
                Some(mib << 20),
            )));
        }
        c.exited = !killed;
        book.record(c, ok);
        assert!(!book.failed);
    }
    fn reduce_book(dir: &std::path::Path) -> Book {
        drop(crate::store::State::open(dir).unwrap());
        let mut b = Book::open(dir).unwrap();
        b.capacity(Some(18 << 30), 2 << 30, 4);
        b.control(Command::Set {
            mode: Setting::Reduce,
            yes: true,
        })
        .unwrap();
        b
    }
    /// One worktree of the repository `family`.
    fn worktree(project: u8, family: u8, work: Work, bounded: bool) -> Hint {
        Hint {
            work,
            ..hint(project)
        }
        .keyed(
            Some([project; 32]),
            Some([family; 32]),
            Some(&format!("command {family}")),
            bounded,
        )
    }

    #[test]
    fn a_new_worktree_starts_from_its_siblings_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = reduce_book(dir.path());
        let tree = |n| worktree(n, 200, Work::Lint, false);
        assert_eq!(b.bytes(BASE, Some(tree(1))), 4 << 30);
        // Ten worktrees with one run each: none has evidence of its own.
        for n in 1..=10 {
            run(&mut b, tree(n), 900, true, false);
        }
        assert_eq!(b.bytes(BASE, Some(tree(99))), 1536 << 20);
        // Its first runs do not send it back to the cold start.
        for _ in 0..12 {
            run(&mut b, tree(99), 900, true, false);
            assert_eq!(b.bytes(BASE, Some(tree(99))), 1536 << 20);
        }
        // Another repository, another workload or no repository: no evidence.
        let cold = [
            worktree(99, 201, Work::Vitest, false),
            worktree(98, 201, Work::Lint, false),
            Hint {
                family: None,
                ..tree(97)
            },
        ];
        for h in cold {
            assert_eq!(b.bytes(BASE, Some(h)), 4 << 30);
        }
        // A heavy sibling protects the ones without evidence of their own.
        run(&mut b, tree(3), 4000, true, false);
        assert!(b.bytes(BASE, Some(tree(50))) >= 5000 << 20);
        assert_eq!(b.bytes(BASE, Some(tree(99))), 1536 << 20);
        drop(b);
        let mut b = Book::open(dir.path()).unwrap();
        b.capacity(Some(18 << 30), 2 << 30, 4);
        assert!(b.bytes(BASE, Some(tree(50))) >= 5000 << 20);
        let explained = b
            .control(Command::Explain {
                profile: Work::Lint,
                project: tree(50).project,
                family: tree(50).family,
            })
            .unwrap();
        assert_eq!(explained["scope"], "repository");
    }

    #[test]
    fn siblings_never_hide_a_killed_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = reduce_book(dir.path());
        let tree = |n| worktree(n, 200, Work::Lint, false);
        run(&mut b, tree(1), 900, false, true);
        for _ in 0..12 {
            run(&mut b, tree(2), 900, true, false);
        }
        assert_eq!(b.bytes(BASE, Some(tree(1))), BASE);
        assert_eq!(b.bytes(BASE, Some(tree(3))), 1536 << 20);
        // Nor do red runs of its own push it out of the window.
        for _ in 0..40 {
            run(&mut b, tree(1), 900, false, false);
        }
        assert_eq!(b.bytes(BASE, Some(tree(1))), BASE);
        // A heavy red run protects even when the window is full of clean ones.
        for _ in 0..32 {
            run(&mut b, tree(4), 900, true, false);
        }
        assert_eq!(b.bytes(BASE, Some(tree(4))), 1536 << 20);
        run(&mut b, tree(4), 6000, false, false);
        assert!(b.bytes(BASE, Some(tree(4))) >= 7500 << 20);
        let tree = |n| worktree(n, 202, Work::Lint, false);
        for _ in 0..12 {
            run(&mut b, tree(2), 900, true, false);
        }
        // A red run elsewhere is neutral for everyone, also after a restart.
        run(&mut b, tree(2), 900, false, false);
        drop(b);
        let mut b = Book::open(dir.path()).unwrap();
        b.capacity(Some(18 << 30), 2 << 30, 4);
        assert_eq!(b.bytes(BASE, Some(tree(3))), 1536 << 20);
        // Host rows keep the format that 0.23.1 accepts.
        let marked: i64 =
            b.db.as_ref()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM samples WHERE project='' AND data LIKE '%exited%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(marked, 0);
    }

    #[test]
    fn bounded_vitest_never_sizes_a_whole_suite() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = reduce_book(dir.path());
        let small = worktree(1, 200, Work::Vitest, true);
        let suite = worktree(1, 200, Work::Vitest, false);
        assert_ne!(small.project, suite.project);
        assert_ne!(small.family, suite.family);
        assert!(!worktree(1, 200, Work::Lint, true).bounded);
        assert_eq!(b.bytes(BASE, Some(small)), 2 << 30);
        assert_eq!(b.bytes(BASE, Some(suite)), 4 << 30);
        for _ in 0..10 {
            run(&mut b, small, 900, true, false);
        }
        assert_eq!(b.bytes(BASE, Some(small)), 1536 << 20);
        assert_eq!(b.bytes(BASE, Some(suite)), 4 << 30);
        // Nor does a heavy suite inflate bounded runs that have evidence.
        run(&mut b, suite, 4500, true, false);
        assert!(b.bytes(BASE, Some(suite)) > 4 << 30);
        assert_eq!(b.bytes(BASE, Some(small)), 1536 << 20);
        // Without evidence, the largest Vitest seen on the host protects them.
        // After an update that includes bounded runs recorded before it.
        let elsewhere = worktree(2, 201, Work::Vitest, true);
        assert!(b.bytes(BASE, Some(elsewhere)) >= 4500 << 20);
        for _ in 0..3 {
            run(&mut b, elsewhere, 900, true, false);
        }
        assert_eq!(b.bytes(BASE, Some(elsewhere)), 2 << 30);
        // An explicit size and a serial policy keep their rules.
        let explicit = Hint {
            explicit: true,
            ..small
        };
        assert_eq!(b.bytes(77, Some(explicit)), 77);
        b.capacity(Some(18 << 30), 2 << 30, 1);
        assert!(b.bytes(BASE, Some(worktree(9, 9, Work::Vitest, true))) >= BASE);
    }

    #[test]
    fn partial_runs_of_one_repository_size_the_next_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = reduce_book(dir.path());
        // A host with two slots, where the cold start saves almost nothing.
        b.capacity(Some(12_238_200_832), 2 << 30, 2);
        let partial = |n| worktree(n, 200, Work::Vitest, false);
        let suite = |n| worktree(n, 201, Work::Vitest, false);
        assert_eq!(b.bytes(BASE, Some(partial(1))), 4864 << 20);
        for (n, peak) in (1..).zip([350, 500, 650, 760, 930, 1100, 1210, 1290, 1370, 1464]) {
            run(&mut b, partial(n), peak, true, false);
        }
        // The largest peak plus 25%, or P90 plus 50%, in steps of 256 MiB.
        assert_eq!(b.bytes(BASE, Some(partial(99))), 2304 << 20);
        // Whole suites and other repositories stay at their cold start.
        assert_eq!(b.bytes(BASE, Some(suite(99))), 4864 << 20);
        assert_eq!(
            b.bytes(BASE, Some(worktree(98, 202, Work::Vitest, false))),
            4864 << 20
        );
        // One heavy selection protects every later one.
        run(&mut b, partial(20), 3500, true, false);
        assert!(b.bytes(BASE, Some(partial(99))) >= 4375 << 20);
    }

    #[test]
    fn light_selections_never_size_the_suite_of_their_own_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = reduce_book(dir.path());
        b.capacity(Some(12_238_200_832), 2 << 30, 2);
        let light = worktree(1, 200, Work::Vitest, false);
        let suite = worktree(1, 201, Work::Vitest, false);
        for _ in 0..10 {
            run(&mut b, light, 900, true, false);
        }
        assert_eq!(b.bytes(BASE, Some(suite)), 4864 << 20);
        // A hard scope limit only uses rows of this worktree.
        let scoped = Hint {
            family: None,
            ..suite
        };
        assert_eq!(b.bytes(BASE, Some(scoped)), 4864 << 20);
        // Nor does a heavy suite hold back the selections beside it.
        run(&mut b, suite, 4600, true, false);
        assert_eq!(b.bytes(BASE, Some(light)), 1536 << 20);
        // Runs without a standard name keep the plain key.
        let hint = Hint {
            work: Work::Vitest,
            ..hint(1)
        };
        let other = hint.keyed(Some([1; 32]), None, None, false);
        assert_eq!(other.project, Some([1; 32]));
        assert_ne!(other.project, light.project);
        assert_ne!(other.project, suite.project);
    }

    #[test]
    fn a_killed_sibling_reaches_a_worktree_without_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = reduce_book(dir.path());
        let tree = |n| worktree(n, 200, Work::Vitest, false);
        for n in 1..=10 {
            run(&mut b, tree(n), 900, true, false);
        }
        assert_eq!(b.bytes(BASE, Some(tree(99))), 1536 << 20);
        run(&mut b, tree(3), 900, false, true);
        assert_eq!(b.bytes(BASE, Some(tree(99))), BASE);
    }

    #[test]
    fn a_learned_reduction_keeps_the_room_nested_work_had() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = reduce_book(dir.path());
        let outer = worktree(1, 200, Work::Build, false);
        let before = b.bytes(BASE, Some(outer));
        for _ in 0..10 {
            run(&mut b, outer, 900, true, false);
        }
        assert!(b.bytes(BASE, Some(outer)) < before);
        assert_eq!(b.unlearned_bytes(BASE, outer), before);
        // An explicit size is the user's own limit.
        let explicit = Hint {
            explicit: true,
            ..outer
        };
        assert_eq!(b.unlearned_bytes(77, explicit), 77);
    }

    #[test]
    fn cold_start_requires_project_and_rebounds_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        drop(crate::store::State::open(dir.path()).unwrap());
        let mut b = Book::open(dir.path()).unwrap();
        b.capacity(Some(18 << 30), 2 << 30, 4);
        assert_eq!(b.bytes(BASE, Some(hint(1))), BASE);
        b.control(Command::Set {
            mode: Setting::Reduce,
            yes: true,
        })
        .unwrap();
        assert_eq!(b.bytes(BASE, Some(hint(1))), 4 << 30);
        for h in [
            Hint {
                explicit: true,
                ..hint(1)
            },
            Hint {
                unclassified: true,
                ..hint(1)
            },
            Hint {
                project: None,
                ..hint(1)
            },
            Hint {
                work: Work::Docker,
                ..hint(1)
            },
        ] {
            assert_eq!(b.bytes(BASE, Some(h)), BASE);
        }
        // A red run keeps the cold start. A killed one restores the baseline.
        observe(&mut b, 1, 1000, false);
        assert_eq!(b.bytes(BASE, Some(hint(1))), 4 << 30);
        crash(&mut b, 1, 1000);
        assert_eq!(b.bytes(BASE, Some(hint(1))), BASE);
        assert_eq!(b.bytes(BASE, Some(hint(2))), 4 << 30);
        b.capacity(None, 2 << 30, 4);
        assert_eq!(b.bytes(BASE, Some(hint(2))), BASE);
    }

    #[test]
    fn light_runs_elsewhere_do_not_hide_a_project_peak() {
        let dir = tempfile::tempdir().unwrap();
        drop(crate::store::State::open(dir.path()).unwrap());
        let mut book = Book::open(dir.path()).unwrap();
        book.data.mode = Setting::Apply;
        for _ in 0..5 {
            observe(&mut book, 1, 7000, true);
        }
        for _ in 0..80 {
            observe(&mut book, 2, 300, true);
        }
        assert_eq!(book.bytes(BASE, Some(hint(1))), 7700 << 20);
        assert!(book.bytes(BASE, Some(hint(2))) < 6000 << 20);
    }
    #[test]
    fn only_reduce_uses_clean_project_history_and_fences_old_rows() {
        let dir = tempfile::tempdir().unwrap();
        drop(crate::store::State::open(dir.path()).unwrap());
        let mut b = Book::open(dir.path()).unwrap();
        for _ in 0..10 {
            observe(&mut b, 1, 128, true);
        }
        assert_eq!(b.bytes(BASE, Some(hint(1))), BASE);
        b.control(Command::Set {
            mode: Setting::Apply,
            yes: true,
        })
        .unwrap();
        assert_eq!(b.bytes(BASE, Some(hint(1))), BASE);
        b.control(Command::Set {
            mode: Setting::Reduce,
            yes: true,
        })
        .unwrap();
        drop(b);
        let mut b = Book::open(dir.path()).unwrap();
        // 10 clean Typecheck runs at 128 MiB converge to Typecheck class_floor (1024 MiB).
        assert_eq!(b.bytes(BASE, Some(hint(1))), 1024 << 20);
        assert_eq!(b.bytes(BASE, Some(hint(2))), BASE);
        for h in [
            Hint {
                work: Work::Lint,
                ..hint(1)
            },
            Hint {
                work: Work::Docker,
                ..hint(1)
            },
            Hint {
                project: None,
                ..hint(1)
            },
        ] {
            assert_eq!(b.bytes(BASE, Some(h)), BASE);
        }
        assert_eq!(
            b.bytes(
                77,
                Some(Hint {
                    explicit: true,
                    ..hint(1)
                })
            ),
            77
        );
        observe(&mut b, 1, 128, false);
        assert_eq!(b.bytes(BASE, Some(hint(1))), 1024 << 20);
        crash(&mut b, 1, 128);
        assert_eq!(b.bytes(BASE, Some(hint(1))), BASE);
        observe(&mut b, 1, 6200, true);
        assert!(b.bytes(BASE, Some(hint(1))) >= 6200 << 20);
        b.control(Command::Set {
            mode: Setting::Off,
            yes: true,
        })
        .unwrap();
        assert_eq!(b.bytes(BASE, Some(hint(1))), BASE);
        b.control(Command::Clear { yes: true }).unwrap();
        assert!(
            local::rows(b.db.as_ref().unwrap(), [1; 32], Work::Typecheck)
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn bounded_eviction_and_legacy_export_are_conservative() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::store::State::open(dir.path()).unwrap();
        let mut b = Book::open(dir.path()).unwrap();
        b.control(Command::Set {
            mode: Setting::Reduce,
            yes: true,
        })
        .unwrap();
        for id in 1..=129 {
            observe(&mut b, id, 64, true);
        }
        for _ in 0..35 {
            observe(&mut b, 129, 64, true);
        }
        let c = b.db.as_ref().unwrap();
        assert!(local::rows(c, [1; 32], Work::Typecheck).unwrap().is_empty());
        assert_eq!(
            local::rows(c, [129; 32], Work::Typecheck).unwrap().len(),
            32
        );
        drop(b);
        state.export(dir.path()).unwrap();
        let old: Data =
            serde_json::from_slice(&std::fs::read(dir.path().join("learning.json")).unwrap())
                .unwrap();
        assert_eq!(old.mode, Setting::Observe);
    }

    #[test]
    fn persistent_project_high_water_and_fast_clean_runs_survive_restart_and_eviction() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        drop(crate::store::State::open(dir.path()).unwrap());
        let mut b = Book::open(dir.path()).unwrap();
        b.capacity(Some(16 << 30), 2 << 30, 4);
        b.control(Command::Set {
            mode: Setting::Reduce,
            yes: true,
        })
        .unwrap();

        let observe_work = |book: &mut Book, project: u8, work: Work, mib: u64, ok: bool| {
            let mut c = Capture::new(work);
            c.project = Some([project; 32]);
            c.start = Instant::now() - Duration::from_secs(2);
            for n in 1..=3 {
                c.observe(Some((
                    c.start + Duration::from_millis(n * 500),
                    Some(mib << 20),
                )));
            }
            book.record(c, ok);
            assert!(!book.failed);
        };
        let hint_work = |project: u8, work: Work| Hint {
            work,
            explicit: false,
            root: None,
            unclassified: false,
            family: None,
            bounded: false,
            project: Some([project; 32]),
        };

        // 1. Light Cargo (~872 MiB) converges smoothly to 1536 MiB and ignores fast clean runs.
        let mut prev = BASE;
        for _ in 0..10 {
            observe_work(&mut b, 10, Work::Cargo, 872, true);
            let cur = b.bytes(BASE, Some(hint_work(10, Work::Cargo)));
            assert!(cur <= prev);
            prev = cur;
        }
        assert_eq!(b.bytes(BASE, Some(hint_work(10, Work::Cargo))), 1536 << 20);
        // 40 fast clean (< 1s, 1 reading) runs must neither rebound nor evict trusted history.
        for _ in 0..40 {
            let mut c = Capture::new(Work::Cargo);
            c.project = Some([10; 32]);
            c.start = Instant::now() - Duration::from_millis(300);
            c.observe(Some((
                c.start + Duration::from_millis(200),
                Some(200 << 20),
            )));
            b.record(c, true);
        }
        assert_eq!(b.bytes(BASE, Some(hint_work(10, Work::Cargo))), 1536 << 20);

        // 2. Light Vitest (~850 MiB) glides monotonically from 3584 MiB (sample 0..4) through
        //    sample 9 -> sample 10 with zero upward jump.
        let mut prev_v = b.bytes(BASE, Some(hint_work(11, Work::Vitest)));
        assert_eq!(prev_v, 3584 << 20);
        for _ in 0..10 {
            observe_work(&mut b, 11, Work::Vitest, 850, true);
            let cur = b.bytes(BASE, Some(hint_work(11, Work::Vitest)));
            assert!(cur <= prev_v);
            prev_v = cur;
        }
        assert_eq!(b.bytes(BASE, Some(hint_work(11, Work::Vitest))), 1280 << 20);

        // 3. Heavy Typecheck (~4387 MiB) reserves ~6.5 GiB (6656 MiB) and survives >32 light runs
        //    plus a daemon restart via persistent project high_water.
        for _ in 0..5 {
            observe_work(&mut b, 12, Work::Typecheck, 4387, true);
        }
        assert_eq!(
            b.bytes(BASE, Some(hint_work(12, Work::Typecheck))),
            6656 << 20
        );
        for _ in 0..35 {
            observe_work(&mut b, 12, Work::Typecheck, 600, true);
        }
        // The old peak still protects, but light trusted runs bring it down.
        let faded = b.bytes(BASE, Some(hint_work(12, Work::Typecheck)));
        assert!(((1024 << 20)..(6656 << 20)).contains(&faded), "{faded}");
        drop(b);
        let mut b = Book::open(dir.path()).unwrap();
        b.capacity(Some(16 << 30), 2 << 30, 4);
        assert_eq!(b.bytes(BASE, Some(hint_work(12, Work::Typecheck))), faded);
        b.control(Command::Clear { yes: true }).unwrap();
        assert_eq!(
            b.bytes(BASE, Some(hint_work(12, Work::Typecheck))),
            4096 << 20
        );
    }
}
