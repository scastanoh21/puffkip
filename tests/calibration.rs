use puffkip::calibration::{Estimate, History, Mode, Profile};
use puffkip::policy::{Input, Outcome, Reservation, Sample, decide};
use std::collections::{BTreeSet, VecDeque};
use std::fs;

const MIB: u64 = 1024 * 1024;
const TOTAL_BYTES: u64 = 11_671 * MIB;
const BASE_AVAILABLE_BYTES: u64 = 8_394 * MIB;
const MARGIN_BYTES: u64 = 2_048 * MIB;
const MAX_AGE_MS: u64 = 100;
const MAX_ACTIVE: usize = 2;

fn expected_fixed_bytes(profile: Profile) -> u64 {
    match profile {
        Profile::Cargo
        | Profile::Rustc
        | Profile::Tsc
        | Profile::Vite
        | Profile::Vitest
        | Profile::Build => 5_120 * MIB,
        Profile::Docker => 6_144 * MIB,
    }
}

fn mib_i64(mib: i64) -> i64 {
    mib * i64::try_from(MIB).expect("MiB fits in i64")
}

fn mib_i128(mib: i128) -> i128 {
    mib * i128::from(MIB)
}

fn estimate_tuple(
    history: &History,
    profile: Profile,
    mode: Mode,
) -> (usize, u64, u64, Option<u64>) {
    let estimate = history.estimate(profile, mode);
    (
        estimate.samples,
        estimate.fixed_bytes,
        estimate.predicted_bytes,
        estimate.predicted_ms,
    )
}

fn assert_same_estimate(actual: &Estimate, expected: &Estimate, now_ms: u64, id: u64) {
    assert_eq!(
        actual.samples, expected.samples,
        "samples changed by future leakage at {now_ms} ms for job {id}"
    );
    assert_eq!(
        actual.fixed_bytes, expected.fixed_bytes,
        "fixed bytes mismatch at {now_ms} ms for job {id}"
    );
    assert_eq!(
        actual.predicted_bytes, expected.predicted_bytes,
        "predicted bytes mismatch at {now_ms} ms for job {id}"
    );
    assert_eq!(
        actual.predicted_ms, expected.predicted_ms,
        "predicted duration mismatch at {now_ms} ms for job {id}"
    );
}

#[test]
fn empty_history_uses_fixed_profile_bytes() {
    let history = History::default();
    for (profile, fixed_mib) in [
        (Profile::Cargo, 5_120u64),
        (Profile::Rustc, 5_120),
        (Profile::Docker, 6_144),
    ] {
        for mode in [Mode::Cold, Mode::Incremental] {
            let estimate = history.estimate(profile, mode);
            assert_eq!(estimate.samples, 0);
            assert_eq!(estimate.fixed_bytes, fixed_mib * MIB);
            assert_eq!(estimate.predicted_bytes, fixed_mib * MIB);
            assert_eq!(estimate.predicted_ms, None);
            assert!(serde_json::to_value(&estimate).is_ok());
            assert!(!format!("{estimate:?}").is_empty());
        }
    }
}

#[test]
fn below_three_samples_falls_back_then_nearest_rank_percentiles_apply() {
    let mut history = History::default();

    history.observe(Profile::Docker, Mode::Cold, 4_000 * MIB, 100);
    assert_eq!(
        estimate_tuple(&history, Profile::Docker, Mode::Cold),
        (1, 6_144 * MIB, 6_144 * MIB, None)
    );

    history.observe(Profile::Docker, Mode::Cold, 4_500 * MIB, 300);
    assert_eq!(
        estimate_tuple(&history, Profile::Docker, Mode::Cold),
        (2, 6_144 * MIB, 6_144 * MIB, None)
    );

    // Observations are separated by profile and by mode.
    let untouched = history.estimate(Profile::Docker, Mode::Incremental);
    assert_eq!(untouched.samples, 0);
    assert_eq!(untouched.fixed_bytes, 6_144 * MIB);
    assert_eq!(untouched.predicted_bytes, 6_144 * MIB);
    assert_eq!(untouched.predicted_ms, None);
    assert_eq!(history.estimate(Profile::Cargo, Mode::Cold).samples, 0);

    history.observe(Profile::Docker, Mode::Cold, 4_300 * MIB, 200);
    // n=3: p90 nearest rank is 3 (4500 MiB), plus 20% is 5400 MiB;
    // p50 rank is 2 of [100, 200, 300].
    assert_eq!(
        estimate_tuple(&history, Profile::Docker, Mode::Cold),
        (3, 6_144 * MIB, 5_400 * MIB, Some(200))
    );

    // The 20% adjustment rounds up and p50 uses nearest rank, not averaging.
    let mut odd = History::default();
    odd.observe(Profile::Rustc, Mode::Incremental, 1_001, 11);
    odd.observe(Profile::Rustc, Mode::Incremental, 1_003, 13);
    odd.observe(Profile::Rustc, Mode::Incremental, 1_002, 12);
    // ceil(1003 * 1.2) = 1204; p50 duration rank 2 of [11, 12, 13].
    assert_eq!(
        estimate_tuple(&odd, Profile::Rustc, Mode::Incremental),
        (3, 5_120 * MIB, 1_204, Some(12))
    );

    // n=4: p90 nearest rank is the maximum; p50 rank 2 of four sorted values.
    let mut four = History::default();
    for (peak, duration) in [(10u64, 40u64), (20, 10), (30, 30), (40, 20)] {
        four.observe(Profile::Cargo, Mode::Cold, peak, duration);
    }
    assert_eq!(
        estimate_tuple(&four, Profile::Cargo, Mode::Cold),
        (4, 5_120 * MIB, 48, Some(20))
    );
}

#[test]
fn history_round_trips_through_isolated_temp_state_without_future_leakage() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let path = temp.path().join("calibration.json");

    let mut history = History::default();
    for (peak, duration) in [
        (1_000 * MIB, 100u64),
        (2_000 * MIB, 300),
        (3_000 * MIB, 200),
    ] {
        history.observe(Profile::Cargo, Mode::Cold, peak, duration);
    }
    let expected = (
        3,
        5_120 * MIB,
        3_600 * MIB, // p90 = 3000 MiB, plus 20% = 3600 MiB
        Some(200),   // p50 rank 2 of [100, 200, 300]
    );
    assert_eq!(
        estimate_tuple(&history, Profile::Cargo, Mode::Cold),
        expected
    );
    assert!(!format!("{history:?}").is_empty());

    let encoded = serde_json::to_vec(&history).expect("serialize history");
    fs::write(&path, encoded).expect("persist history");
    let restored: History =
        serde_json::from_slice(&fs::read(&path).expect("read persisted history"))
            .expect("deserialize history");
    assert_eq!(
        estimate_tuple(&restored, Profile::Cargo, Mode::Cold),
        expected
    );

    // Capturing an estimate before a later observation must not change it, and
    // the persisted copy must remain a snapshot of only earlier observations.
    let sealed = estimate_tuple(&history, Profile::Cargo, Mode::Cold);
    history.observe(Profile::Cargo, Mode::Cold, 9_000 * MIB, 900);
    assert_eq!(sealed, expected);
    assert_eq!(
        estimate_tuple(&history, Profile::Cargo, Mode::Cold),
        (4, 5_120 * MIB, 10_800 * MIB, Some(200))
    );
    assert_eq!(
        estimate_tuple(&restored, Profile::Cargo, Mode::Cold),
        expected
    );

    let mut prior = History::default();
    prior.observe(Profile::Cargo, Mode::Cold, 1_000 * MIB, 100);
    prior.observe(Profile::Cargo, Mode::Cold, 2_000 * MIB, 300);
    prior.observe(Profile::Cargo, Mode::Cold, 3_000 * MIB, 200);
    assert_eq!(estimate_tuple(&prior, Profile::Cargo, Mode::Cold), expected);
}

#[derive(Clone, Copy, Debug)]
struct JobSpec {
    id: u64,
    profile: Profile,
    mode: Mode,
    submitted_ms: u64,
    actual_peak_bytes: u64,
    duration_ms: u64,
}

type Observation = (Profile, Mode, u64, u64);

#[derive(Clone, Copy, Debug)]
struct PendingJob {
    spec: JobSpec,
    ticket: u64,
}

#[derive(Clone, Copy, Debug)]
struct ActiveJob {
    spec: JobSpec,
    requested_bytes: u64,
    finish_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct CompletedJob {
    profile: Profile,
    mode: Mode,
    actual_peak_bytes: u64,
    duration_ms: u64,
    completed_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Strategy {
    FixedFifo,
    PredictedDryRun,
}

#[derive(Debug)]
struct GrantRecord {
    id: u64,
    ticket: u64,
    at_ms: u64,
    requested_bytes: u64,
    estimate_samples: usize,
    estimate_fixed_bytes: u64,
    estimate_predicted_bytes: u64,
    estimate_predicted_ms: Option<u64>,
    sample_measured_ms: u64,
    decision_budget: u64,
    decision_pending_growth: u64,
}

#[derive(Debug)]
struct Run {
    strategy: Strategy,
    launch_count: usize,
    completed: usize,
    unfinished: usize,
    completion_ms: u64,
    first_submission_ms: u64,
    last_completion_ms: u64,
    duplicate_submissions: usize,
    duplicate_launches: usize,
    untracked_launches: usize,
    untracked_peak_bytes: u64,
    underestimates: usize,
    underpredicted_bytes: u64,
    max_underprediction_bytes: u64,
    absolute_error_bytes: u64,
    signed_error_bytes: i128,
    duration_forecasts: usize,
    duration_underestimates: usize,
    underpredicted_ms: u64,
    duration_absolute_error_ms: u64,
    duration_signed_error_ms: i128,
    minimum_headroom_bytes: i64,
    margin_breached: bool,
    rejections: usize,
    grants: Vec<GrantRecord>,
    samples: Vec<Sample>,
}

fn build_history(initial: &[Observation], completed: &[CompletedJob], through_ms: u64) -> History {
    let mut history = History::default();
    for &(profile, mode, peak_bytes, duration_ms) in initial {
        history.observe(profile, mode, peak_bytes, duration_ms);
    }
    for job in completed {
        if job.completed_ms <= through_ms {
            history.observe(
                job.profile,
                job.mode,
                job.actual_peak_bytes,
                job.duration_ms,
            );
        }
    }
    history
}

struct Sim<'a> {
    strategy: Strategy,
    initial: &'a [Observation],
    history: History,
    queue: VecDeque<PendingJob>,
    active: Vec<ActiveJob>,
    completed: Vec<CompletedJob>,
    samples: Vec<Sample>,
    grants: Vec<GrantRecord>,
    seen_ids: BTreeSet<u64>,
    granted_ids: BTreeSet<u64>,
    launched_ids: BTreeSet<u64>,
    next_ticket: u64,
    duplicate_submissions: usize,
    duplicate_launches: usize,
    untracked_peak_bytes: u64,
    underestimates: usize,
    underpredicted_bytes: u64,
    max_underprediction_bytes: u64,
    absolute_error_bytes: u64,
    signed_error_bytes: i128,
    duration_forecasts: usize,
    duration_underestimates: usize,
    underpredicted_ms: u64,
    duration_absolute_error_ms: u64,
    duration_signed_error_ms: i128,
    minimum_headroom_bytes: i64,
    margin_breached: bool,
    rejections: usize,
    first_submission_ms: Option<u64>,
    last_completion_ms: Option<u64>,
}

impl<'a> Sim<'a> {
    fn new(strategy: Strategy, initial: &'a [Observation]) -> Self {
        let history = build_history(initial, &[], 0);
        let idle_headroom = i64::try_from(BASE_AVAILABLE_BYTES).expect("available fits i64")
            - i64::try_from(MARGIN_BYTES).expect("margin fits i64");
        Self {
            strategy,
            initial,
            history,
            queue: VecDeque::new(),
            active: Vec::new(),
            completed: Vec::new(),
            samples: Vec::new(),
            grants: Vec::new(),
            seen_ids: BTreeSet::new(),
            granted_ids: BTreeSet::new(),
            launched_ids: BTreeSet::new(),
            next_ticket: 0,
            duplicate_submissions: 0,
            duplicate_launches: 0,
            untracked_peak_bytes: 0,
            underestimates: 0,
            underpredicted_bytes: 0,
            max_underprediction_bytes: 0,
            absolute_error_bytes: 0,
            signed_error_bytes: 0,
            duration_forecasts: 0,
            duration_underestimates: 0,
            underpredicted_ms: 0,
            duration_absolute_error_ms: 0,
            duration_signed_error_ms: 0,
            minimum_headroom_bytes: idle_headroom,
            margin_breached: false,
            rejections: 0,
            first_submission_ms: None,
            last_completion_ms: None,
        }
    }

    fn available(&self) -> u64 {
        let used = self.active.iter().fold(0u64, |total, active| {
            total.saturating_add(active.spec.actual_peak_bytes)
        });
        BASE_AVAILABLE_BYTES.saturating_sub(used)
    }

    fn record_state(&mut self) {
        let headroom = i64::try_from(self.available()).expect("available fits i64")
            - i64::try_from(MARGIN_BYTES).expect("margin fits i64");
        self.minimum_headroom_bytes = self.minimum_headroom_bytes.min(headroom);
        if headroom < 0 {
            self.margin_breached = true;
        }
        let excess = self.active.iter().fold(0u64, |total, active| {
            total.saturating_add(
                active
                    .spec
                    .actual_peak_bytes
                    .saturating_sub(active.requested_bytes),
            )
        });
        self.untracked_peak_bytes = self.untracked_peak_bytes.max(excess);
    }

    fn take_sample(&mut self, now_ms: u64) -> Sample {
        if let Some(previous) = self.samples.last() {
            assert!(
                now_ms >= previous.measured_ms,
                "samples must be monotonic: {} after {}",
                previous.measured_ms,
                now_ms
            );
        }
        let sample = Sample {
            measured_ms: now_ms,
            total: TOTAL_BYTES,
            available: self.available(),
            ancestor_free: None,
            pressure_closed: false,
            pressure_mild: false,
        };
        self.samples.push(sample);
        self.record_state();
        sample
    }

    fn launch(
        &mut self,
        job: PendingJob,
        now_ms: u64,
        requested_bytes: u64,
        estimate: &Estimate,
        budget: u64,
        pending_growth: u64,
    ) {
        let sample_measured_ms = self
            .samples
            .last()
            .expect("admission records a sample before deciding")
            .measured_ms;
        assert_eq!(sample_measured_ms, now_ms);

        self.granted_ids.insert(job.spec.id);
        if !self.launched_ids.insert(job.spec.id) {
            self.duplicate_launches += 1;
            return;
        }

        let delta = i128::from(requested_bytes) - i128::from(job.spec.actual_peak_bytes);
        self.signed_error_bytes += delta;
        self.absolute_error_bytes +=
            u64::try_from(delta.unsigned_abs()).expect("memory error fits u64");
        if requested_bytes < job.spec.actual_peak_bytes {
            let shortfall = job.spec.actual_peak_bytes - requested_bytes;
            self.underestimates += 1;
            self.underpredicted_bytes += shortfall;
            self.max_underprediction_bytes = self.max_underprediction_bytes.max(shortfall);
        }

        if let Some(predicted_ms) = estimate.predicted_ms {
            self.duration_forecasts += 1;
            let duration_delta = i128::from(predicted_ms) - i128::from(job.spec.duration_ms);
            self.duration_signed_error_ms += duration_delta;
            self.duration_absolute_error_ms +=
                u64::try_from(duration_delta.unsigned_abs()).expect("duration error fits u64");
            if predicted_ms < job.spec.duration_ms {
                self.duration_underestimates += 1;
                self.underpredicted_ms += job.spec.duration_ms - predicted_ms;
            }
        }

        self.grants.push(GrantRecord {
            id: job.spec.id,
            ticket: job.ticket,
            at_ms: now_ms,
            requested_bytes,
            estimate_samples: estimate.samples,
            estimate_fixed_bytes: estimate.fixed_bytes,
            estimate_predicted_bytes: estimate.predicted_bytes,
            estimate_predicted_ms: estimate.predicted_ms,
            sample_measured_ms,
            decision_budget: budget,
            decision_pending_growth: pending_growth,
        });
        self.active.push(ActiveJob {
            spec: job.spec,
            requested_bytes,
            finish_ms: now_ms + job.spec.duration_ms,
        });
        self.record_state();
    }

    fn admit(&mut self, now_ms: u64) {
        loop {
            let Some(head) = self.queue.front().copied() else {
                break;
            };

            // Rebuild the expected history from scratch using only observations
            // that existed at or before this event time, then verify the live
            // history matches before using its estimate for admission.
            let reference = build_history(self.initial, &self.completed, now_ms);
            let estimate = self.history.estimate(head.spec.profile, head.spec.mode);
            let reference_estimate = reference.estimate(head.spec.profile, head.spec.mode);
            assert_same_estimate(&estimate, &reference_estimate, now_ms, head.spec.id);

            let sample = self.take_sample(now_ms);
            let requested_bytes = match self.strategy {
                Strategy::FixedFifo => expected_fixed_bytes(head.spec.profile),
                Strategy::PredictedDryRun => estimate.predicted_bytes,
            };
            let active_reservations: Vec<Reservation> = self
                .active
                .iter()
                .map(|active| Reservation {
                    requested: active.requested_bytes,
                    resident: active.spec.actual_peak_bytes,
                })
                .collect();
            let decision = decide(Input {
                now_ms,
                max_age_ms: MAX_AGE_MS,
                sample: Some(sample),
                margin: MARGIN_BYTES,
                active: &active_reservations,
                max_active: MAX_ACTIVE,
                head_ticket: head.ticket,
                ticket: head.ticket,
                requested: requested_bytes,
                allow_mild_pressure: false,
                idle_start: Default::default(),
            });

            match decision.outcome {
                Outcome::Grant => {
                    assert!(decision.reasons.is_empty(), "grant must have no blockers");
                    assert!(
                        decision.budget >= requested_bytes,
                        "granted request must fit the reported budget"
                    );
                    self.queue.pop_front();
                    self.launch(
                        head,
                        now_ms,
                        requested_bytes,
                        &estimate,
                        decision.budget,
                        decision.pending_growth,
                    );
                }
                Outcome::Wait => break,
                Outcome::Reject => {
                    self.queue.pop_front();
                    self.rejections += 1;
                }
                Outcome::Bypass => {
                    panic!("heavy request {} unexpectedly bypassed", head.spec.id);
                }
            }
        }
    }
}

fn simulate(strategy: Strategy, initial: &[Observation], jobs: &[JobSpec]) -> Run {
    let mut sim = Sim::new(strategy, initial);
    let mut submissions: Vec<(u64, usize, JobSpec)> = jobs
        .iter()
        .enumerate()
        .map(|(index, job)| (job.submitted_ms, index, *job))
        .collect();
    submissions.sort_by_key(|(submitted_ms, index, _)| (*submitted_ms, *index));
    let mut next_submission = 0usize;

    loop {
        let next_submit_ms = submissions.get(next_submission).map(|(at, _, _)| *at);
        let next_complete_ms = sim.active.iter().map(|active| active.finish_ms).min();
        let now_ms = match (next_submit_ms, next_complete_ms) {
            (Some(submit), Some(complete)) => submit.min(complete),
            (Some(submit), None) => submit,
            (None, Some(complete)) => complete,
            (None, None) => break,
        };

        // Completions release memory and become history observations before
        // submissions and admissions at the same timestamp.
        let mut completed_now = Vec::new();
        let mut remaining = Vec::new();
        for active in sim.active.drain(..) {
            if active.finish_ms == now_ms {
                completed_now.push(active);
            } else {
                remaining.push(active);
            }
        }
        sim.active = remaining;
        for active in completed_now {
            sim.completed.push(CompletedJob {
                profile: active.spec.profile,
                mode: active.spec.mode,
                actual_peak_bytes: active.spec.actual_peak_bytes,
                duration_ms: active.spec.duration_ms,
                completed_ms: now_ms,
            });
            sim.history.observe(
                active.spec.profile,
                active.spec.mode,
                active.spec.actual_peak_bytes,
                active.spec.duration_ms,
            );
            sim.last_completion_ms = Some(
                sim.last_completion_ms
                    .map_or(now_ms, |last| last.max(now_ms)),
            );
        }
        sim.record_state();

        while let Some((submitted_ms, _, job)) = submissions.get(next_submission).copied() {
            if submitted_ms != now_ms {
                break;
            }
            next_submission += 1;
            sim.first_submission_ms = Some(
                sim.first_submission_ms
                    .map_or(submitted_ms, |first| first.min(submitted_ms)),
            );
            if !sim.seen_ids.insert(job.id) {
                sim.duplicate_submissions += 1;
                continue;
            }
            let ticket = sim.next_ticket;
            sim.next_ticket += 1;
            sim.queue.push_back(PendingJob { spec: job, ticket });
        }

        sim.admit(now_ms);
    }

    assert!(sim.queue.is_empty(), "queue must drain");
    assert!(sim.active.is_empty(), "all active jobs must complete");
    assert_eq!(
        sim.rejections, 0,
        "synthetic requests must not be impossible"
    );

    let unfinished = sim.seen_ids.len().saturating_sub(sim.completed.len());
    let first_submission_ms = sim
        .first_submission_ms
        .expect("trace contains at least one submission");
    let last_completion_ms = sim
        .last_completion_ms
        .expect("trace contains at least one completion");
    let untracked_launches = sim.launched_ids.difference(&sim.granted_ids).count();
    let grants = sim.grants;
    let samples = sim.samples;
    for pair in samples.windows(2) {
        assert!(
            pair[1].measured_ms >= pair[0].measured_ms,
            "sample timestamps must be monotonic"
        );
    }

    Run {
        strategy,
        launch_count: grants.len(),
        completed: sim.completed.len(),
        unfinished,
        completion_ms: last_completion_ms - first_submission_ms,
        first_submission_ms,
        last_completion_ms,
        duplicate_submissions: sim.duplicate_submissions,
        duplicate_launches: sim.duplicate_launches,
        untracked_launches,
        untracked_peak_bytes: sim.untracked_peak_bytes,
        underestimates: sim.underestimates,
        underpredicted_bytes: sim.underpredicted_bytes,
        max_underprediction_bytes: sim.max_underprediction_bytes,
        absolute_error_bytes: sim.absolute_error_bytes,
        signed_error_bytes: sim.signed_error_bytes,
        duration_forecasts: sim.duration_forecasts,
        duration_underestimates: sim.duration_underestimates,
        underpredicted_ms: sim.underpredicted_ms,
        duration_absolute_error_ms: sim.duration_absolute_error_ms,
        duration_signed_error_ms: sim.duration_signed_error_ms,
        minimum_headroom_bytes: sim.minimum_headroom_bytes,
        margin_breached: sim.margin_breached,
        rejections: sim.rejections,
        grants,
        samples,
    }
}

struct ExpectedGrant {
    id: u64,
    at_ms: u64,
    requested_bytes: u64,
    estimate_samples: usize,
    estimate_predicted_bytes: u64,
    estimate_predicted_ms: Option<u64>,
    budget_bytes: u64,
    pending_growth_bytes: u64,
}

fn assert_grants(run: &Run, expected: &[ExpectedGrant]) {
    assert_eq!(run.launch_count, expected.len());
    assert_eq!(run.grants.len(), expected.len());
    for (index, (grant, expected)) in run.grants.iter().zip(expected).enumerate() {
        assert_eq!(grant.id, expected.id, "grant {index} id");
        assert_eq!(grant.ticket, index as u64, "grant {index} ticket");
        assert_eq!(grant.at_ms, expected.at_ms, "grant {index} timestamp");
        assert_eq!(
            grant.requested_bytes, expected.requested_bytes,
            "grant {index} requested bytes"
        );
        assert_eq!(
            grant.estimate_samples, expected.estimate_samples,
            "grant {index} estimate samples"
        );
        assert_eq!(
            grant.estimate_fixed_bytes,
            5_120 * MIB,
            "grant {index} fixed bytes"
        );
        assert_eq!(
            grant.estimate_predicted_bytes, expected.estimate_predicted_bytes,
            "grant {index} predicted bytes"
        );
        assert_eq!(
            grant.estimate_predicted_ms, expected.estimate_predicted_ms,
            "grant {index} predicted duration"
        );
        assert_eq!(
            grant.decision_budget, expected.budget_bytes,
            "grant {index} budget"
        );
        assert_eq!(
            grant.decision_pending_growth, expected.pending_growth_bytes,
            "grant {index} pending growth"
        );
        assert_eq!(
            grant.sample_measured_ms, expected.at_ms,
            "grant {index} sample timestamp"
        );
    }
}

fn assert_monotonic_samples(run: &Run) {
    assert!(!run.samples.is_empty());
    for pair in run.samples.windows(2) {
        assert!(
            pair[1].measured_ms >= pair[0].measured_ms,
            "samples must be monotonic: {} then {}",
            pair[0].measured_ms,
            pair[1].measured_ms
        );
    }
    for sample in &run.samples {
        assert_eq!(sample.total, TOTAL_BYTES);
        assert_eq!(sample.ancestor_free, None);
        assert!(!sample.pressure_closed);
        assert!(sample.measured_ms <= run.last_completion_ms);
    }
}

const COLD_TRACE: &[JobSpec] = &[
    JobSpec {
        id: 1,
        profile: Profile::Cargo,
        mode: Mode::Cold,
        submitted_ms: 0,
        actual_peak_bytes: 2_000 * MIB,
        duration_ms: 600,
    },
    JobSpec {
        id: 2,
        profile: Profile::Cargo,
        mode: Mode::Cold,
        submitted_ms: 10,
        actual_peak_bytes: 2_200 * MIB,
        duration_ms: 500,
    },
    JobSpec {
        id: 3,
        profile: Profile::Cargo,
        mode: Mode::Cold,
        submitted_ms: 20,
        actual_peak_bytes: 2_100 * MIB,
        duration_ms: 400,
    },
    JobSpec {
        id: 4,
        profile: Profile::Cargo,
        mode: Mode::Cold,
        submitted_ms: 1_500,
        actual_peak_bytes: 2_050 * MIB,
        duration_ms: 400,
    },
    JobSpec {
        id: 5,
        profile: Profile::Cargo,
        mode: Mode::Cold,
        submitted_ms: 1_510,
        actual_peak_bytes: 2_000 * MIB,
        duration_ms: 300,
    },
    JobSpec {
        id: 6,
        profile: Profile::Cargo,
        mode: Mode::Cold,
        submitted_ms: 1_520,
        actual_peak_bytes: 6_200 * MIB,
        duration_ms: 200,
    },
];

#[test]
fn cold_trace_compares_fixed_fifo_and_dry_run_predictions() {
    let fixed = simulate(Strategy::FixedFifo, &[], COLD_TRACE);
    let predicted = simulate(Strategy::PredictedDryRun, &[], COLD_TRACE);

    assert_eq!(fixed.strategy, Strategy::FixedFifo);
    assert_eq!(predicted.strategy, Strategy::PredictedDryRun);
    for run in [&fixed, &predicted] {
        assert_eq!(run.completed, 6);
        assert_eq!(run.unfinished, 0);
        assert_eq!(run.first_submission_ms, 0);
        assert_eq!(run.duplicate_submissions, 0);
        assert_eq!(run.duplicate_launches, 0);
        assert_eq!(run.untracked_launches, 0);
        assert_eq!(run.rejections, 0);
        assert_monotonic_samples(run);
    }

    // Fixed FIFO serializes the cold jobs and only the final unexpected peak
    // overruns the fixed reservation.
    assert_eq!(fixed.launch_count, 6);
    assert_eq!(fixed.completion_ms, 2_400);
    assert_eq!(fixed.last_completion_ms, 2_400);
    assert_eq!(fixed.underestimates, 1);
    assert_eq!(fixed.underpredicted_bytes, 1_080 * MIB);
    assert_eq!(fixed.max_underprediction_bytes, 1_080 * MIB);
    assert_eq!(fixed.absolute_error_bytes, 16_330 * MIB);
    assert_eq!(fixed.signed_error_bytes, mib_i128(14_170));
    assert_eq!(fixed.untracked_peak_bytes, 1_080 * MIB);
    assert_eq!(fixed.minimum_headroom_bytes, mib_i64(146));
    assert!(!fixed.margin_breached);
    assert_eq!(fixed.duration_forecasts, 3);
    assert_eq!(fixed.duration_underestimates, 0);
    assert_eq!(fixed.underpredicted_ms, 0);
    assert_eq!(fixed.duration_absolute_error_ms, 400);
    assert_eq!(fixed.duration_signed_error_ms, 400);

    assert_grants(
        &fixed,
        &[
            ExpectedGrant {
                id: 1,
                at_ms: 0,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 0,
                estimate_predicted_bytes: 5_120 * MIB,
                estimate_predicted_ms: None,
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 2,
                at_ms: 600,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 1,
                estimate_predicted_bytes: 5_120 * MIB,
                estimate_predicted_ms: None,
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 3,
                at_ms: 1_100,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 2,
                estimate_predicted_bytes: 5_120 * MIB,
                estimate_predicted_ms: None,
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 4,
                at_ms: 1_500,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 3,
                estimate_predicted_bytes: 2_640 * MIB,
                estimate_predicted_ms: Some(500),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 5,
                at_ms: 1_900,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 4,
                estimate_predicted_bytes: 2_640 * MIB,
                estimate_predicted_ms: Some(400),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 6,
                at_ms: 2_200,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 5,
                estimate_predicted_bytes: 2_640 * MIB,
                estimate_predicted_ms: Some(400),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
        ],
    );

    // Dry-run predictions allow two shorter cold jobs to overlap. That lowers
    // total time and absolute memory error, but the unexpected 6200 MiB peak
    // creates a much larger underestimate, untracked overrun and margin breach.
    assert_eq!(predicted.launch_count, 6);
    assert_eq!(predicted.completion_ms, 2_010);
    assert_eq!(predicted.last_completion_ms, 2_010);
    assert_eq!(predicted.underestimates, 1);
    assert_eq!(predicted.underpredicted_bytes, 3_560 * MIB);
    assert_eq!(predicted.max_underprediction_bytes, 3_560 * MIB);
    assert_eq!(predicted.absolute_error_bytes, 13_850 * MIB);
    assert_eq!(predicted.signed_error_bytes, mib_i128(6_730));
    assert_eq!(predicted.untracked_peak_bytes, 3_560 * MIB);
    assert_eq!(predicted.minimum_headroom_bytes, mib_i64(-1_904));
    assert!(predicted.margin_breached);
    assert_eq!(predicted.duration_forecasts, 3);
    assert_eq!(predicted.duration_underestimates, 0);
    assert_eq!(predicted.underpredicted_ms, 0);
    assert_eq!(predicted.duration_absolute_error_ms, 500);
    assert_eq!(predicted.duration_signed_error_ms, 500);

    assert_grants(
        &predicted,
        &[
            ExpectedGrant {
                id: 1,
                at_ms: 0,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 0,
                estimate_predicted_bytes: 5_120 * MIB,
                estimate_predicted_ms: None,
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 2,
                at_ms: 600,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 1,
                estimate_predicted_bytes: 5_120 * MIB,
                estimate_predicted_ms: None,
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 3,
                at_ms: 1_100,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 2,
                estimate_predicted_bytes: 5_120 * MIB,
                estimate_predicted_ms: None,
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 4,
                at_ms: 1_500,
                requested_bytes: 2_640 * MIB,
                estimate_samples: 3,
                estimate_predicted_bytes: 2_640 * MIB,
                estimate_predicted_ms: Some(500),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 5,
                at_ms: 1_510,
                requested_bytes: 2_640 * MIB,
                estimate_samples: 3,
                estimate_predicted_bytes: 2_640 * MIB,
                estimate_predicted_ms: Some(500),
                budget_bytes: 3_706 * MIB,
                pending_growth_bytes: 590 * MIB,
            },
            ExpectedGrant {
                id: 6,
                at_ms: 1_810,
                requested_bytes: 2_640 * MIB,
                estimate_samples: 4,
                estimate_predicted_bytes: 2_640 * MIB,
                estimate_predicted_ms: Some(400),
                budget_bytes: 3_706 * MIB,
                pending_growth_bytes: 590 * MIB,
            },
        ],
    );
}

const INCREMENTAL_TRAINING: &[Observation] = &[
    (Profile::Rustc, Mode::Incremental, 2_100 * MIB, 250),
    (Profile::Rustc, Mode::Incremental, 2_300 * MIB, 350),
    (Profile::Rustc, Mode::Incremental, 2_200 * MIB, 300),
    (Profile::Rustc, Mode::Incremental, 2_400 * MIB, 400),
];

const INCREMENTAL_TRACE: &[JobSpec] = &[
    JobSpec {
        id: 1,
        profile: Profile::Rustc,
        mode: Mode::Incremental,
        submitted_ms: 0,
        actual_peak_bytes: 2_200 * MIB,
        duration_ms: 400,
    },
    JobSpec {
        id: 2,
        profile: Profile::Rustc,
        mode: Mode::Incremental,
        submitted_ms: 10,
        actual_peak_bytes: 2_300 * MIB,
        duration_ms: 300,
    },
    JobSpec {
        id: 3,
        profile: Profile::Rustc,
        mode: Mode::Incremental,
        submitted_ms: 20,
        actual_peak_bytes: 5_600 * MIB,
        duration_ms: 200,
    },
    JobSpec {
        id: 2,
        profile: Profile::Rustc,
        mode: Mode::Incremental,
        submitted_ms: 25,
        actual_peak_bytes: 2_300 * MIB,
        duration_ms: 300,
    },
];

#[test]
fn incremental_trace_compares_fixed_fifo_and_dry_run_predictions() {
    let fixed = simulate(Strategy::FixedFifo, INCREMENTAL_TRAINING, INCREMENTAL_TRACE);
    let predicted = simulate(
        Strategy::PredictedDryRun,
        INCREMENTAL_TRAINING,
        INCREMENTAL_TRACE,
    );

    assert_eq!(fixed.strategy, Strategy::FixedFifo);
    assert_eq!(predicted.strategy, Strategy::PredictedDryRun);
    for run in [&fixed, &predicted] {
        assert_eq!(run.completed, 3);
        assert_eq!(run.unfinished, 0);
        assert_eq!(run.first_submission_ms, 0);
        assert_eq!(run.duplicate_submissions, 1);
        assert_eq!(run.duplicate_launches, 0);
        assert_eq!(run.untracked_launches, 0);
        assert_eq!(run.rejections, 0);
        assert_monotonic_samples(run);
    }

    assert_eq!(fixed.launch_count, 3);
    assert_eq!(fixed.completion_ms, 900);
    assert_eq!(fixed.last_completion_ms, 900);
    assert_eq!(fixed.underestimates, 1);
    assert_eq!(fixed.underpredicted_bytes, 480 * MIB);
    assert_eq!(fixed.max_underprediction_bytes, 480 * MIB);
    assert_eq!(fixed.absolute_error_bytes, 6_220 * MIB);
    assert_eq!(fixed.signed_error_bytes, mib_i128(5_260));
    assert_eq!(fixed.untracked_peak_bytes, 480 * MIB);
    assert_eq!(fixed.minimum_headroom_bytes, mib_i64(746));
    assert!(!fixed.margin_breached);
    assert_eq!(fixed.duration_forecasts, 3);
    assert_eq!(fixed.duration_underestimates, 1);
    assert_eq!(fixed.underpredicted_ms, 100);
    assert_eq!(fixed.duration_absolute_error_ms, 250);
    assert_eq!(fixed.duration_signed_error_ms, 50);

    assert_grants(
        &fixed,
        &[
            ExpectedGrant {
                id: 1,
                at_ms: 0,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 4,
                estimate_predicted_bytes: 2_880 * MIB,
                estimate_predicted_ms: Some(300),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 2,
                at_ms: 400,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 5,
                estimate_predicted_bytes: 2_880 * MIB,
                estimate_predicted_ms: Some(350),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 3,
                at_ms: 700,
                requested_bytes: 5_120 * MIB,
                estimate_samples: 6,
                estimate_predicted_bytes: 2_880 * MIB,
                estimate_predicted_ms: Some(300),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
        ],
    );

    // Warm incremental history predicts 2880 MiB and lets two jobs overlap.
    // The 5600 MiB surprise is admitted with job 1 still active, breaching the
    // margin and creating a 2720 MiB untracked overrun.
    assert_eq!(predicted.launch_count, 3);
    assert_eq!(predicted.completion_ms, 510);
    assert_eq!(predicted.last_completion_ms, 510);
    assert_eq!(predicted.underestimates, 1);
    assert_eq!(predicted.underpredicted_bytes, 2_720 * MIB);
    assert_eq!(predicted.max_underprediction_bytes, 2_720 * MIB);
    assert_eq!(predicted.absolute_error_bytes, 3_980 * MIB);
    assert_eq!(predicted.signed_error_bytes, mib_i128(-1_460));
    assert_eq!(predicted.untracked_peak_bytes, 2_720 * MIB);
    assert_eq!(predicted.minimum_headroom_bytes, mib_i64(-1_454));
    assert!(predicted.margin_breached);
    assert_eq!(predicted.duration_forecasts, 3);
    assert_eq!(predicted.duration_underestimates, 1);
    assert_eq!(predicted.underpredicted_ms, 100);
    assert_eq!(predicted.duration_absolute_error_ms, 200);
    assert_eq!(predicted.duration_signed_error_ms, 0);

    assert_grants(
        &predicted,
        &[
            ExpectedGrant {
                id: 1,
                at_ms: 0,
                requested_bytes: 2_880 * MIB,
                estimate_samples: 4,
                estimate_predicted_bytes: 2_880 * MIB,
                estimate_predicted_ms: Some(300),
                budget_bytes: 6_346 * MIB,
                pending_growth_bytes: 0,
            },
            ExpectedGrant {
                id: 2,
                at_ms: 10,
                requested_bytes: 2_880 * MIB,
                estimate_samples: 4,
                estimate_predicted_bytes: 2_880 * MIB,
                estimate_predicted_ms: Some(300),
                budget_bytes: 3_466 * MIB,
                pending_growth_bytes: 680 * MIB,
            },
            ExpectedGrant {
                id: 3,
                at_ms: 310,
                requested_bytes: 2_880 * MIB,
                estimate_samples: 5,
                estimate_predicted_bytes: 2_880 * MIB,
                estimate_predicted_ms: Some(300),
                budget_bytes: 3_466 * MIB,
                pending_growth_bytes: 680 * MIB,
            },
        ],
    );
}
