//! Advisory in-memory duplicate hints. Only keyed digests and ticket metadata
//! are kept; raw commands, paths, branches and origin fields never enter.
use crate::{
    learning::{Hint, Work},
    origin::{self, Evidence, Origin},
    protocol::{Job, Phase},
};
use sha2::{Digest, Sha256};

const MAX_ENTRIES: usize = 160;
const TTL_MS: u64 = 300_000;
const DOMAIN: &[u8] = b"puffkip.duplicates.v1\0";

#[derive(serde::Serialize, serde::Deserialize)]
struct Entry {
    ticket: u64,
    at: u64,
    digest: [u8; 32],
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct Index {
    entries: Vec<Entry>,
}

fn fresh(at: u64, now: u64) -> bool {
    now.checked_sub(at).is_some_and(|age| age < TTL_MS)
}

fn active(ticket: u64, jobs: &[Job]) -> bool {
    jobs.binary_search_by_key(&ticket, |j| j.ticket)
        .is_ok_and(|i| {
            let job = &jobs[i];
            matches!(job.phase, Phase::Queued | Phase::Running)
        })
}

fn trusted_field(field: &origin::Field) -> Option<&str> {
    if field.source != Evidence::Git {
        return None;
    }
    let value = field.value.as_deref()?;
    origin::valid_id(value).then_some(value)
}

fn eligible_origin(origin: &Origin) -> Option<(&str, &str, &str)> {
    if !origin.valid() {
        return None;
    }
    let project = trusted_field(&origin.project)?;
    let worktree = trusted_field(&origin.worktree)?;
    let branch = trusted_field(&origin.branch)?;
    Some((project, worktree, branch))
}

fn work_tag(work: Work) -> &'static [u8] {
    match work {
        Work::Typecheck => b"typecheck",
        Work::Lint => b"lint",
        Work::Test => b"test",
        Work::CargoCold => b"cargo-cold",
        Work::CargoIncremental => b"cargo-incremental",
        Work::Cargo => b"cargo",
        Work::Rustc => b"rustc",
        Work::Build => b"build",
        Work::Vite => b"vite",
        Work::Vitest => b"vitest",
        Work::Docker => b"docker",
    }
}

fn digest(
    epoch: &str,
    key: &[u8; 32],
    work: Work,
    project: &str,
    worktree: &str,
    branch: &str,
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(DOMAIN);
    hash.update((epoch.len() as u64).to_le_bytes());
    hash.update(epoch.as_bytes());
    hash.update(key);
    let tag = work_tag(work);
    hash.update((tag.len() as u64).to_le_bytes());
    hash.update(tag);
    for value in [project, worktree, branch] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    }
    hash.finalize().into()
}

impl Index {
    pub(crate) fn insert(
        &mut self,
        ticket: u64,
        now_ms: u64,
        epoch: &str,
        key: Option<[u8; 32]>,
        hint: Option<Hint>,
        origin: Option<&Origin>,
    ) {
        self.entries
            .retain(|entry| entry.ticket != ticket && fresh(entry.at, now_ms));
        let Some(key) = key else { return };
        let Some(hint) = hint else { return };
        if epoch.is_empty() || hint.unclassified || hint.work == Work::Docker {
            return;
        }
        let Some(origin) = origin else { return };
        let Some((project, worktree, branch)) = eligible_origin(origin) else {
            return;
        };
        self.entries.push(Entry {
            ticket,
            at: now_ms,
            digest: digest(epoch, &key, hint.work, project, worktree, branch),
        });
        self.enforce_cap();
    }

    pub(crate) fn earlier(&self, ticket: u64, now_ms: u64, jobs: &[Job]) -> Option<u64> {
        if !active(ticket, jobs) {
            return None;
        }
        let current = self.entries.iter().find(|entry| entry.ticket == ticket)?;
        if !fresh(current.at, now_ms) {
            return None;
        }
        self.entries
            .iter()
            .filter(|entry| entry.ticket < ticket)
            .filter(|entry| entry.digest == current.digest)
            .filter(|entry| fresh(entry.at, now_ms) && active(entry.ticket, jobs))
            .map(|entry| entry.ticket)
            .min()
    }

    pub(crate) fn prune(&mut self, now_ms: u64, jobs: &[Job]) {
        self.entries
            .retain(|entry| fresh(entry.at, now_ms) && active(entry.ticket, jobs));
        self.enforce_cap();
    }

    fn enforce_cap(&mut self) {
        while self.entries.len() > MAX_ENTRIES {
            let mut oldest = 0;
            for index in 1..self.entries.len() {
                let candidate = &self.entries[index];
                let current = &self.entries[oldest];
                if (candidate.at, candidate.ticket) < (current.at, current.ticket) {
                    oldest = index;
                }
            }
            self.entries.remove(oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::origin::{Confidence, Field};

    fn id(n: u8) -> String {
        format!("{:064x}", n)
    }

    fn field(n: u8) -> Field {
        Field {
            value: Some(id(n)),
            source: Evidence::Git,
            confidence: Confidence::High,
        }
    }

    fn origin(project: u8, worktree: u8, branch: u8) -> Origin {
        Origin {
            version: 1,
            agent: Field::default(),
            launcher: Field::default(),
            session: Field::default(),
            terminal: Field::default(),
            parent: Field::default(),
            project: field(project),
            worktree: field(worktree),
            branch: field(branch),
        }
    }

    fn hint(work: Work) -> Hint {
        Hint {
            work,
            explicit: false,
            project: None,
            root: None,
            family: None,
            bounded: false,
            unclassified: false,
        }
    }

    fn key(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    fn job(ticket: u64, phase: Phase) -> Job {
        Job {
            id: format!("job-{ticket}"),
            ticket,
            bytes: 1 << 30,
            phase,
            duplicate_of: None,
        }
    }

    fn pair(
        first: Option<[u8; 32]>,
        second: Option<[u8; 32]>,
        first_hint: Option<Hint>,
        second_hint: Option<Hint>,
        first_origin: Option<&Origin>,
        second_origin: Option<&Origin>,
    ) -> Option<u64> {
        let mut index = Index::default();
        let jobs = vec![job(1, Phase::Queued), job(2, Phase::Queued)];
        index.insert(1, 0, "test", first, first_hint, first_origin);
        index.insert(2, 1, "test", second, second_hint, second_origin);
        index.earlier(2, 2, &jobs)
    }

    #[test]
    fn labelled_trace_warns_only_for_matching_eligible_pairs() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Cargo);
        let jobs = vec![job(1, Phase::Queued), job(2, Phase::Queued)];
        let mut index = Index::default();
        index.insert(1, 0, "epoch-a", Some(key(1)), Some(work), Some(&base));
        index.insert(2, 10, "epoch-a", Some(key(1)), Some(work), Some(&base));
        assert_eq!(index.earlier(2, 20, &jobs), Some(1));
        assert_eq!(index.earlier(1, 20, &jobs), None);

        let argv = |flag: &str| {
            crate::prevention::key(&["cargo".into(), "check".into(), flag.into()], None).unwrap()
        };
        let k = argv("--all");
        let mut counts = [0usize; 4]; // TP, TN, FP, FN against synthetic input equivalence
        for (case, candidate, workload, evidence, equivalent, expect) in [
            ("identical", k, work, Some(base.clone()), true, true),
            ("project", k, work, Some(origin(9, 2, 3)), false, false),
            (
                "flags",
                argv("--tests"),
                work,
                Some(base.clone()),
                false,
                false,
            ),
            ("branch", k, work, Some(origin(1, 2, 8)), false, false),
            ("worktree", k, work, Some(origin(1, 7, 3)), false, false),
            (
                "workload",
                k,
                hint(Work::CargoIncremental),
                Some(base.clone()),
                false,
                false,
            ),
            ("dirty edit", k, work, Some(base.clone()), false, true),
            ("missing evidence", k, work, None, true, false),
        ] {
            let warning = pair(
                Some(k),
                Some(candidate),
                Some(work),
                Some(workload),
                Some(&base),
                evidence.as_ref(),
            )
            .is_some();
            assert_eq!(warning, expect, "{case}");
            counts[match (equivalent, warning) {
                (true, true) => 0,
                (false, false) => 1,
                (false, true) => 2,
                (true, false) => 3,
            }] += 1;
        }
        assert_eq!(counts, [1, 5, 1, 1]);
    }

    #[test]
    fn queued_and_running_match_but_uncertain_and_terminal_do_not() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Rustc);
        let mut index = Index::default();
        index.insert(1, 0, "epoch", Some(key(4)), Some(work), Some(&base));
        index.insert(2, 1, "epoch", Some(key(4)), Some(work), Some(&base));
        for phase in [Phase::Queued, Phase::Running] {
            let jobs = vec![job(1, phase.clone()), job(2, phase.clone())];
            assert_eq!(index.earlier(2, 2, &jobs), Some(1));
        }
        let mixed = vec![job(1, Phase::Queued), job(2, Phase::Running)];
        assert_eq!(index.earlier(2, 2, &mixed), Some(1));
        let reverse = vec![job(1, Phase::Running), job(2, Phase::Queued)];
        assert_eq!(index.earlier(2, 2, &reverse), Some(1));

        for inactive in [
            Phase::Uncertain,
            Phase::Cancelled,
            Phase::Rejected,
            Phase::Finished(0),
            Phase::Finished(1),
        ] {
            let current_inactive = vec![job(1, Phase::Queued), job(2, inactive.clone())];
            assert_eq!(index.earlier(2, 2, &current_inactive), None);
            let candidate_inactive = vec![job(1, inactive), job(2, Phase::Queued)];
            assert_eq!(index.earlier(2, 2, &candidate_inactive), None);
        }
        let missing = vec![job(2, Phase::Queued)];
        assert_eq!(index.earlier(2, 2, &missing), None);
    }

    #[test]
    fn missing_unknown_conflict_detached_and_invalid_evidence_are_rejected() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Test);
        assert_eq!(
            pair(
                Some(key(1)),
                Some(key(1)),
                Some(work),
                Some(work),
                None,
                None
            ),
            None
        );
        assert_eq!(
            pair(None, None, Some(work), Some(work), Some(&base), Some(&base)),
            None
        );
        assert_eq!(
            pair(
                Some(key(1)),
                Some(key(1)),
                None,
                None,
                Some(&base),
                Some(&base)
            ),
            None
        );

        let missing_project = {
            let mut value = origin(1, 2, 3);
            value.project = Field::default();
            value
        };
        let missing_worktree = {
            let mut value = origin(1, 2, 3);
            value.worktree = Field::default();
            value
        };
        let missing_branch = {
            let mut value = origin(1, 2, 3);
            value.branch = Field::default();
            value
        };
        let detached = {
            let mut value = origin(1, 2, 3);
            value.branch = Field {
                value: Some("detached".into()),
                source: Evidence::Git,
                confidence: Confidence::High,
            };
            value
        };
        let conflict = {
            let mut value = origin(1, 2, 3);
            value.project = Field {
                value: None,
                source: Evidence::Conflict,
                confidence: Confidence::Unknown,
            };
            value
        };
        let unknown = {
            let mut value = origin(1, 2, 3);
            value.project = Field {
                value: Some(id(1)),
                source: Evidence::Unknown,
                confidence: Confidence::Unknown,
            };
            value
        };
        let old_version = {
            let mut value = origin(1, 2, 3);
            value.version = 2;
            value
        };
        for invalid in [
            &missing_project,
            &missing_worktree,
            &missing_branch,
            &detached,
            &conflict,
            &unknown,
            &old_version,
        ] {
            assert!(eligible_origin(invalid).is_none());
            assert_eq!(
                pair(
                    Some(key(1)),
                    Some(key(1)),
                    Some(work),
                    Some(work),
                    Some(&base),
                    Some(invalid)
                ),
                None
            );
        }

        let unclassified = Hint {
            unclassified: true,
            ..hint(Work::Cargo)
        };
        let docker = hint(Work::Docker);
        for rejected in [unclassified, docker] {
            assert_eq!(
                pair(
                    Some(key(1)),
                    Some(key(1)),
                    Some(rejected),
                    Some(rejected),
                    Some(&base),
                    Some(&base)
                ),
                None
            );
        }
    }

    #[test]
    fn expiry_uses_ttl_since_each_enqueue_and_prune_removes_stale_entries() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Typecheck);
        let mut index = Index::default();
        let jobs = vec![job(1, Phase::Queued), job(2, Phase::Running)];
        index.insert(1, 0, "epoch", Some(key(3)), Some(work), Some(&base));
        index.insert(2, 1_000, "epoch", Some(key(3)), Some(work), Some(&base));
        assert_eq!(index.earlier(2, 999, &jobs), None);
        assert_eq!(index.earlier(2, TTL_MS - 1, &jobs), Some(1));
        assert_eq!(index.earlier(2, TTL_MS, &jobs), None);
        assert_eq!(index.earlier(2, TTL_MS + 1_000, &jobs), None);

        let mut fresh_current = Index::default();
        fresh_current.insert(1, 0, "epoch", Some(key(3)), Some(work), Some(&base));
        fresh_current.insert(2, 1_000, "epoch", Some(key(3)), Some(work), Some(&base));
        assert_eq!(fresh_current.earlier(2, TTL_MS - 1_000, &jobs), Some(1));
        assert_eq!(fresh_current.earlier(2, TTL_MS, &jobs), None);

        fresh_current.prune(TTL_MS, &jobs);
        fresh_current.insert(3, TTL_MS, "epoch", Some(key(3)), Some(work), Some(&base));
        let jobs = vec![job(3, Phase::Queued)];
        assert_eq!(fresh_current.earlier(3, TTL_MS + 1, &jobs), None);
    }

    #[test]
    fn prune_removes_terminal_uncertain_and_missing_candidates() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Build);
        let mut index = Index::default();
        for ticket in 1..=3 {
            index.insert(ticket, 0, "epoch", Some(key(5)), Some(work), Some(&base));
        }
        let jobs = vec![
            job(1, Phase::Queued),
            job(2, Phase::Finished(0)),
            job(3, Phase::Running),
        ];
        index.prune(10, &jobs);
        assert_eq!(index.earlier(3, 10, &jobs), Some(1));
        let reactivated = vec![
            job(1, Phase::Queued),
            job(2, Phase::Queued),
            job(3, Phase::Running),
        ];
        assert_eq!(index.earlier(2, 10, &reactivated), None);

        let mut uncertain = Index::default();
        uncertain.insert(1, 0, "epoch", Some(key(5)), Some(work), Some(&base));
        uncertain.insert(2, 0, "epoch", Some(key(5)), Some(work), Some(&base));
        let jobs = vec![job(1, Phase::Uncertain), job(2, Phase::Running)];
        assert_eq!(uncertain.earlier(2, 10, &jobs), None);
        uncertain.prune(10, &jobs);
        let active_jobs = vec![job(1, Phase::Queued), job(2, Phase::Running)];
        assert_eq!(uncertain.earlier(2, 10, &active_jobs), None);
    }

    #[test]
    fn same_ticket_never_matches_itself_and_epoch_separates_digests() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Lint);
        let mut index = Index::default();
        index.insert(1, 0, "epoch-a", Some(key(6)), Some(work), Some(&base));
        let jobs = vec![job(1, Phase::Running)];
        assert_eq!(index.earlier(1, 1, &jobs), None);

        let jobs = vec![job(1, Phase::Queued), job(2, Phase::Queued)];
        index.insert(2, 1, "epoch-b", Some(key(6)), Some(work), Some(&base));
        assert_eq!(index.earlier(2, 2, &jobs), None);
        index.insert(3, 2, "epoch-a", Some(key(6)), Some(work), Some(&base));
        let jobs = vec![
            job(1, Phase::Queued),
            job(2, Phase::Queued),
            job(3, Phase::Queued),
        ];
        assert_eq!(index.earlier(3, 3, &jobs), Some(1));
    }

    #[test]
    fn dirty_tree_difference_is_uncertain_not_suppressed_and_same_key_still_warns() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Vitest);
        let mut index = Index::default();
        // The command key intentionally excludes working-tree contents. A dirty
        // edit therefore still produces the same advisory match (uncertain input).
        let dirty_key = key(7);
        index.insert(1, 0, "epoch", Some(dirty_key), Some(work), Some(&base));
        index.insert(2, 5, "epoch", Some(dirty_key), Some(work), Some(&base));
        let jobs = vec![job(1, Phase::Running), job(2, Phase::Queued)];
        assert_eq!(index.earlier(2, 10, &jobs), Some(1));
    }

    #[test]
    fn index_is_capped_at_one_hundred_sixty_entries() {
        let base = origin(1, 2, 3);
        let work = hint(Work::Vite);
        let mut index = Index::default();
        let jobs: Vec<_> = (1..=161).map(|ticket| job(ticket, Phase::Queued)).collect();
        for ticket in 1..=161 {
            index.insert(ticket, 0, "epoch", Some(key(8)), Some(work), Some(&base));
        }
        assert_eq!(index.earlier(161, 1, &jobs), Some(2));
        assert_eq!(index.earlier(2, 1, &jobs), None);
    }
}
