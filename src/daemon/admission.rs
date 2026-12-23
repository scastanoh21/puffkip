//! Shared decision path for preview, offers and confirmation.
use super::*;
use policy::Reason;

impl Queue {
    pub(super) fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    fn cooling(&self, ticket: u64) -> Option<(&'static str, u64)> {
        self.protection
            .remaining(self.now(), *self.keys.get(&ticket)?)
    }
    pub(super) fn eligible(&self, j: &crate::protocol::Job) -> bool {
        j.phase == Phase::Queued
            && !self.unanswered.contains(&j.ticket)
            && self.cooling(j.ticket).is_none()
    }
    pub(super) fn preview(&self, bytes: u64, key: Option<crate::prevention::Key>) -> Decision {
        let mut d = self.decision(bytes, u64::MAX);
        if let Some((reason, ms)) = key.and_then(|k| self.protection.remaining(self.now(), k))
            && let Some(e) = &mut d.evidence
        {
            e.prevention = Some(reason.into());
            e.cooldown_ms = Some(ms);
            e.backfill = false;
            if !d.reasons.contains(&Reason::Pressure) {
                d.reasons.push(Reason::Pressure)
            }
            if d.outcome == Outcome::Grant {
                d.outcome = Outcome::Wait;
            }
        }
        d
    }
    fn cpu_bp(&self) -> Option<u64> {
        self.reading
            .diagnostics
            .iter()
            .find_map(|s| s.strip_prefix("cpu_bp=")?.parse().ok())
    }
    pub(super) fn idle(&self) -> bool {
        self.unanswered.is_empty()
            && self.issued.is_empty()
            && self
                .state
                .jobs
                .iter()
                .all(|j| !matches!(j.phase, Phase::Running | Phase::Uncertain))
    }
    pub(super) fn update_cpu(&mut self, now: u64) {
        // A second slot helps when any waiting reservation fits. One large
        // or unrelated request must not close it for the others.
        let smallest_waiting = self
            .state
            .jobs
            .iter()
            .filter(|j| self.eligible(j))
            .map(|j| j.bytes)
            .min();
        let idle = self.idle();
        self.mild.update(now, self.reading.sample, idle);
        self.elastic.update(
            now,
            &self.config,
            self.reading.sample,
            self.cpu_bp(),
            self.margin,
            smallest_waiting,
        );
        self.protection.pressure(
            now,
            self.cpu_bp(),
            self.reading
                .sample
                .filter(|s| s.measured_ms <= now && now - s.measured_ms <= 1500)
                .map(|s| s.pressure_closed),
        );
        self.cpu.update(
            now,
            self.cpu_bp(),
            self.config.cpu_high,
            self.config.cpu_low,
        );
    }
    pub(super) fn raw(&self, bytes: u64, ticket: u64, head: u64, backfill: bool) -> Decision {
        let mut uncertain = false;
        let mut freeze = false;
        let mut credited = 0u64;
        let now_instant = Instant::now();
        let host_sample_at = self
            .reading
            .sample
            .map(|s| self.start + Duration::from_millis(s.measured_ms));
        let active: Vec<_> = self
            .state
            .jobs
            .iter()
            .filter(|j| matches!(j.phase, Phase::Running | Phase::Uncertain))
            .map(|j| {
                if j.phase == Phase::Uncertain {
                    uncertain = true;
                    freeze |= self.strict_uncertain
                        || self
                            .state
                            .launches
                            .get(&j.ticket)
                            .is_none_or(|l| !l.identity_verified);
                }
                // Private footprint can offset host growth only with synchronized,
                // damped consecutive readings and never against an unverified cgroup charge.
                let resident = if self.config.adaptive
                    && j.phase == Phase::Running
                    && self
                        .reading
                        .sample
                        .is_some_and(|s| s.ancestor_free.is_none())
                    && self
                        .state
                        .launches
                        .get(&j.ticket)
                        .is_some_and(|l| !l.external && l.main_exit.is_none())
                {
                    host_sample_at.map_or(0, |sample_at| {
                        self.usage
                            .credit_synced(j.ticket, j.bytes, sample_at, now_instant)
                    })
                } else {
                    0
                };
                credited = credited.saturating_add(resident);
                Reservation {
                    requested: j.bytes,
                    resident,
                }
            })
            .collect();
        let now_ms = self.start.elapsed().as_millis() as u64;
        let mild_sample = self.reading.sample.is_some_and(|sample| {
            sample.pressure_closed
                && sample.pressure_mild
                && sample.measured_ms <= now_ms
                && now_ms - sample.measured_ms <= 1500
        });
        let allow_mild_pressure = mild_sample && self.idle() && self.mild.ready();
        let mut d = policy::decide_with_ceiling(
            Input {
                now_ms,
                max_age_ms: 1500,
                sample: self.reading.sample,
                margin: self.margin,
                active: &active,
                max_active: self.elastic.limit(&self.config),
                head_ticket: if backfill { ticket } else { head },
                ticket,
                requested: bytes,
                allow_mild_pressure,
                idle_start: self.idle_start(ticket, cfg!(target_os = "macos")),
            },
            self.reading.ancestor_limit_bytes(),
        );
        let cpu_blocked = self.config.adaptive && !self.cpu.open() && !self.stands_still();
        if let Some(e) = &mut d.evidence {
            let cooling = self.cooling(ticket);
            e.prevention = cooling
                .map(|x| x.0)
                .or_else(|| self.protection.reason())
                .map(str::to_owned);
            e.cooldown_ms = cooling.map(|x| x.1);
            e.cpu_bp = self.cpu_bp();
            e.pressure = self
                .reading
                .diagnostics
                .iter()
                .find_map(|s| s.strip_prefix("pressure_reason="))
                .map(str::to_owned);
            e.adaptive = self.config.adaptive;
            e.configured_limit = Some(self.config.max_active);
            e.slot_reason = Some(self.elastic.reason().into());
            e.uncertain = uncertain;
            e.cpu_blocked = cpu_blocked;
            e.backfill = backfill;
            e.head = head;
            e.bypasses = self.overtakes.get(&head).copied().unwrap_or_default();
            e.bypass_limit = self.config.max_bypasses;
            e.credited_bytes = credited;
            // Keep the 0.6 wire vocabulary. New clients can distinguish each gate.
            for (closed, reason) in [
                (cpu_blocked || e.prevention.is_some(), Reason::Pressure),
                (freeze, Reason::AtCapacity),
                (self.state.draining, Reason::Draining),
            ] {
                if closed && !d.reasons.contains(&reason) {
                    d.reasons.push(reason);
                    if d.outcome == Outcome::Grant {
                        d.outcome = Outcome::Wait;
                    }
                }
            }
        }
        if d.outcome == Outcome::Grant
            && d.budget < bytes
            && let Some(e) = &mut d.evidence
        {
            e.pressure = Some("idle_start".to_owned());
        }
        if mild_sample && let Some(e) = &mut d.evidence {
            let label = if d.outcome == Outcome::Grant {
                "mild_pressure_single"
            } else {
                "mild_pressure_wait"
            };
            e.pressure = Some(label.to_owned());
        }
        d
    }
    pub(super) fn backfill(&self, preview: Option<u64>) -> Option<usize> {
        if !self.config.adaptive || self.config.max_bypasses == 0 || self.config.backfill_mib == 0 {
            return None;
        }
        let mut waiting = self
            .state
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| self.eligible(j));
        let (_, head) = waiting.next()?;
        if self
            .raw(head.bytes, head.ticket, head.ticket, false)
            .reasons
            != [Reason::InsufficientMemory]
        {
            return None;
        }
        let idle = self.idle_pass();
        let mut previous = head.ticket;
        let candidates = waiting
            .map(|(i, j)| (i, j.ticket, j.bytes))
            .chain(preview.map(|bytes| (usize::MAX, u64::MAX, bytes)));
        for (i, ticket, bytes) in candidates.take(8) {
            if !idle
                && self.overtakes.get(&previous).copied().unwrap_or(0) >= self.config.max_bypasses
            {
                return None;
            }
            if (idle || bytes <= self.config.backfill_mib << 20)
                && self.raw(bytes, ticket, head.ticket, true).outcome == Outcome::Grant
            {
                return Some(i);
            }
            previous = ticket;
        }
        None
    }
    pub(super) fn record_grant(&mut self, index: usize) {
        let Some(job) = self.state.jobs.get(index) else {
            return;
        };
        self.turns.served(self.session(job.ticket));
        self.overtakes.retain(|t, _| {
            *t > job.ticket
                || self.state.jobs[..index]
                    .iter()
                    .any(|j| j.ticket == *t && j.phase == Phase::Queued)
        });
        for j in self.state.jobs[..index]
            .iter()
            .filter(|j| j.phase == Phase::Queued)
        {
            if self.cooling(j.ticket).is_some() {
                continue;
            }
            *self.overtakes.entry(j.ticket).or_default() += 1;
        }
    }
    pub(super) fn decision(&self, bytes: u64, ticket: u64) -> Decision {
        let head = self
            .state
            .jobs
            .iter()
            .find(|j| self.eligible(j))
            .map_or(ticket, |j| j.ticket);
        if let Some(f) = self.config.fairness {
            let turn = self.turn(f);
            let selected = turn.map(|(i, _)| self.state.jobs[i].ticket);
            let mut d = self.raw(bytes, ticket, selected.unwrap_or(head), false);
            if let Some(e) = &mut d.evidence {
                e.head = head;
                e.bypasses = self.overtakes.get(&head).copied().unwrap_or_default();
                e.backfill = selected == Some(ticket) && turn.is_some_and(|(_, b)| b);
                if ticket != u64::MAX {
                    let passes = self.overtakes.get(&ticket).copied().unwrap_or_default();
                    let wait_ms = self.wait_ms(ticket);
                    let aging_ms = f.aging_seconds * 1000;
                    e.fairness = Some(policy::FairEvidence {
                        passes,
                        max_passes: f.max_passes,
                        wait_ms,
                        aging_ms,
                        protected: passes >= f.max_passes || wait_ms >= aging_ms,
                        selected,
                    });
                }
            }
            return d;
        }
        let backfill = ticket != head
            && self
                .backfill((ticket == u64::MAX).then_some(bytes))
                .is_some_and(|i| self.state.jobs.get(i).map_or(u64::MAX, |j| j.ticket) == ticket);
        self.raw(bytes, ticket, head, backfill)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn queue(dir: &Path) -> Queue {
        let mut q = Queue {
            strict_uncertain: false,
            turns: Default::default(),
            duplicates: Default::default(),
            epoch: String::new(),
            generation: 0,
            protection: Default::default(),
            keys: Default::default(),
            book: Default::default(),
            measurements: Default::default(),
            hints: Default::default(),
            ignore_before: 0,
            config: crate::adaptive::Config {
                adaptive: true,
                max_active: 3,
                ..Default::default()
            },
            elastic: Default::default(),
            cpu: Default::default(),
            mild: Default::default(),
            overtakes: Default::default(),
            usage: Default::default(),
            observations: Default::default(),
            state: State::open(dir).unwrap(),
            streams: Default::default(),
            issued: Default::default(),
            unanswered: Default::default(),
            incoming: Default::default(),
            frames: Default::default(),
            finishing: Default::default(),
            margin: 100,
            start: Instant::now(),
            reading: Reading {
                sample: Some(policy::Sample {
                    measured_ms: 0,
                    total: 2000,
                    available: 600,
                    ancestor_free: None,
                    pressure_closed: false,
                    pressure_mild: false,
                }),
                degraded: false,
                diagnostics: vec!["cpu_bp=1000".into()],
            },
        };
        q.update_cpu(0);
        for bytes in [800, 700, 400, 300, 200] {
            q.state.enqueue(bytes.to_string(), bytes).unwrap();
        }
        // Start the synthetic sample clock after SQLite setup on slow runners.
        q.start = Instant::now();
        q
    }
    #[test]
    fn bounded_passes_protect_every_skipped_job() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = queue(dir.path());
        assert_eq!(q.decision(1, u64::MAX).outcome, Outcome::Wait);
        for i in [2, 3] {
            assert_eq!(q.backfill(None), Some(i));
            let j = &q.state.jobs[i];
            assert_eq!(q.decision(j.bytes, j.ticket).outcome, Outcome::Grant);
            q.state.transition(i, Phase::Running).unwrap();
            q.record_grant(i);
            q.state.transition(i, Phase::Finished(0)).unwrap();
        }
        assert_eq!(q.backfill(None), None);
        q.state.transition(0, Phase::Cancelled).unwrap();
        assert_eq!(q.backfill(None), None);
        assert_eq!(q.decision(200, 5).outcome, Outcome::Wait);
        q.reading.sample.as_mut().unwrap().available = 800;
        assert_eq!(q.decision(700, 2).outcome, Outcome::Grant);
    }
    #[test]
    fn fair_passes_respect_every_blocker_and_survive_cancellation() {
        use crate::{
            integration::{Attribution, Source},
            origin::{Confidence, Evidence, Field, Origin},
        };
        let dir = tempfile::tempdir().unwrap();
        let mut q = queue(dir.path());
        let fair = crate::adaptive::Fairness::default();
        q.config.fairness = Some(fair);
        // All unknowns form one FIFO lane, even when small jobs fit.
        assert_eq!(q.turn(fair), None);
        for (ticket, id) in [(3, "b"), (4, "c"), (5, "d")] {
            let session = Field {
                value: Some(id.repeat(64)),
                source: Evidence::Declared,
                confidence: Confidence::Medium,
            };
            q.state.attributions.insert(
                ticket,
                Attribution {
                    source: Source::Shell,
                    terminal: None,
                    parent: None,
                    workspace: None,
                    degraded: false,
                    origin: Some(Box::new(Origin {
                        version: 1,
                        session,
                        ..Default::default()
                    })),
                },
            );
        }
        assert_eq!(q.turn(fair), Some((2, true)));
        q.config.backfill_mib = 0;
        assert_eq!(q.turn(fair), None);
        q.config.backfill_mib = 256;
        q.state.draining = true;
        assert_eq!(q.turn(fair), None);
        q.state.draining = false;
        q.reading.sample.as_mut().unwrap().pressure_closed = true;
        assert_eq!(q.turn(fair), None);
        q.reading.sample.as_mut().unwrap().pressure_closed = false;
        q.cpu.update(500, Some(8500), 85, 65);
        assert_eq!(q.turn(fair), None);
        for ms in (1000..=4000).step_by(500) {
            q.cpu.update(ms, Some(6500), 85, 65);
        }
        for i in [2, 3] {
            assert_eq!(q.turn(fair), Some((i, true)));
            q.state.transition(i, Phase::Running).unwrap();
            q.record_grant(i);
            q.state.transition(i, Phase::Finished(0)).unwrap();
        }
        q.state.transition(0, Phase::Cancelled).unwrap();
        assert_eq!(q.turn(fair), None);
        let e = q.decision(700, 2).evidence.unwrap().fairness.unwrap();
        assert!(e.protected);
        assert_eq!(e.passes, 2);
        q.reading.sample.as_mut().unwrap().available = 800;
        assert_eq!(q.turn(fair), Some((1, false)));
        q.state.transition(4, Phase::Uncertain).unwrap();
        q.reading.sample.as_mut().unwrap().available = 2000;
        assert!(q.decision(700, 2).evidence.unwrap().uncertain);
        assert_eq!(q.turn(fair), None);
    }
    #[test]
    fn external_hold_charges_one_slot_and_full_bytes_until_healthy_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = queue(dir.path());
        let launch: Launch = serde_json::from_value(serde_json::json!({
            "leader":{"boot":"prior-boot","pid":77,"group":77,"parent":1,"started":5},
            "scoped":false,"external":true,"oom":null,"main_exit":null
        }))
        .unwrap();
        q.state.launches.insert(5, launch);
        q.state.transition(4, Phase::Uncertain).unwrap();
        let d = q.raw(300, 1, 1, false);
        assert_eq!(d.pending_growth, 200);
        assert_eq!(d.outcome, Outcome::Grant);
        assert!(d.evidence.unwrap().uncertain);
        assert_eq!(q.raw(301, 1, 1, false).outcome, Outcome::Wait);
        q.strict_uncertain = true;
        assert_eq!(q.raw(1, 1, 1, false).outcome, Outcome::Wait);
        q.strict_uncertain = false;
        q.config.max_active = 1;
        assert_eq!(q.raw(1, 1, 1, false).outcome, Outcome::Wait);
        let deadline = q.state.launches[&5].quarantine_until_ms.unwrap();
        q.state.reconcile(deadline - 1, true).unwrap();
        assert_eq!(q.state.jobs[4].phase, Phase::Uncertain);
        q.state.launches.get_mut(&5).unwrap().quarantine_until_ms = Some(0);
        let sample = q.reading.sample.take();
        q.reconcile().unwrap();
        assert_eq!(q.state.jobs[4].phase, Phase::Uncertain);
        q.reading.sample = sample;
        q.start = Instant::now() - Duration::from_secs(2);
        q.reconcile().unwrap();
        assert_eq!(q.state.jobs[4].phase, Phase::Uncertain);
        q.start = Instant::now();
        q.reading.sample.as_mut().unwrap().pressure_closed = true;
        q.reconcile().unwrap();
        assert_eq!(q.state.jobs[4].phase, Phase::Uncertain);
        q.reading.sample.as_mut().unwrap().pressure_closed = false;
        q.reconcile().unwrap();
        assert_eq!(q.state.jobs[4].phase, Phase::Cancelled);
        assert_eq!(
            q.state.events.last().unwrap().reason.as_deref(),
            Some("quarantine_expired")
        );
    }

    #[test]
    fn no_shortcut_around_safety_or_serial_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = queue(dir.path());
        q.config.adaptive = false;
        q.config.max_active = 1;
        assert_eq!(q.backfill(None), None);
        q.config.adaptive = true;
        q.config.max_active = 3;
        q.state.draining = true;
        assert_eq!(q.backfill(None), None);
        q.state.draining = false;
        q.reading.sample.as_mut().unwrap().pressure_closed = true;
        assert_eq!(q.backfill(None), None);
        q.reading.sample.as_mut().unwrap().pressure_closed = false;
        q.cpu.update(500, Some(8500), 85, 65);
        assert_eq!(q.backfill(None), None);
        assert!(q.decision(400, 3).evidence.unwrap().cpu_blocked);
        for ms in (1000..=4000).step_by(500) {
            q.cpu.update(ms, Some(6500), 85, 65);
        }
        assert_eq!(q.backfill(None), Some(2));
        q.start = Instant::now() - Duration::from_secs(2);
        assert_eq!(q.backfill(None), None);
        q.start = Instant::now();
        q.state.transition(4, Phase::Uncertain).unwrap();
        assert_eq!(q.backfill(None), None);
        let d = q.decision(1, 1);
        assert_eq!(d.outcome, Outcome::Wait);
        assert!(d.evidence.unwrap().uncertain);
        assert_eq!(d.pending_growth, 200);
    }

    #[test]
    fn cgroup_ceiling_in_reading_rejects_impossible_head() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let mut q = queue(dir.path());
        q.margin = 2 * GIB;
        q.reading = Reading {
            sample: Some(policy::Sample {
                measured_ms: 0,
                total: 16 * GIB,
                available: 12 * GIB,
                ancestor_free: Some(5 * GIB),
                pressure_closed: false,
                pressure_mild: false,
            }),
            degraded: false,
            diagnostics: vec![
                "cpu_bp=1000".into(),
                format!("ancestor_limit_bytes={}", 6 * GIB),
            ],
        };
        q.start = Instant::now();
        let decision = q.raw(5 * GIB, 1, 1, false);
        assert_eq!(decision.outcome, Outcome::Reject);
        assert!(decision.reasons.contains(&Reason::Impossible));
    }

    /// Replace the fixture jobs and leave the host idle past the grace period.
    fn idle_queue(dir: &Path, mib: &[u64]) -> Queue {
        let mut q = queue(dir);
        for i in 0..q.state.jobs.len() {
            q.state.transition(i, Phase::Cancelled).unwrap();
        }
        for bytes in mib {
            q.state
                .enqueue(format!("idle-{bytes}"), bytes << 20)
                .unwrap();
        }
        q.margin = 2048 << 20;
        q.start = Instant::now() - Duration::from_secs(5);
        q.reading.sample = Some(policy::Sample {
            measured_ms: 5_000,
            total: 16_384 << 20,
            available: (2048 + 5000) << 20,
            ancestor_free: None,
            pressure_closed: false,
            pressure_mild: false,
        });
        q.turns.idle(1_000, false);
        q
    }
    fn mib_of(q: &Queue, picked: Option<usize>) -> Option<u64> {
        picked.map(|i| q.state.jobs[i].bytes >> 20)
    }
    #[test]
    fn an_idle_host_runs_what_fits_behind_a_blocked_head() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = idle_queue(dir.path(), &[5659, 3000, 2560]);
        let fair = crate::adaptive::Fairness::default();
        // 3000 MiB is over the 256 MiB backfill size, which only applies
        // while something is running.
        assert_eq!(mib_of(&q, q.backfill(None)), Some(3000));
        assert_eq!(q.turn(fair).map(|t| t.1), Some(true));
        // Spent passes do not leave the machine empty either.
        let head = q.state.jobs[5].ticket;
        q.overtakes.insert(head, 99);
        assert_eq!(mib_of(&q, q.backfill(None)), Some(3000));
        assert_eq!(mib_of(&q, q.turn(fair).map(|t| t.0)), Some(3000));
        // The head still goes first as soon as it fits.
        q.reading.sample.as_mut().unwrap().available = 9000 << 20;
        assert_eq!(q.backfill(None), None);
        assert_eq!(q.turn(fair), Some((5, false)));
    }
    #[test]
    fn idle_pass_needs_the_grace_period_and_respects_every_gate() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = idle_queue(dir.path(), &[5659, 3000]);
        let fair = crate::adaptive::Fairness::default();
        let blocked = |q: &Queue| q.backfill(None).is_none() && q.turn(fair).is_none();
        assert!(!blocked(&q));
        q.turns.idle(4_000, true);
        assert!(blocked(&q));
        q.turns.idle(4_500, false);
        assert!(blocked(&q));
        q.turns = Default::default();
        q.turns.idle(1_000, false);
        q.config.backfill_mib = 0;
        assert!(blocked(&q));
        q.config.backfill_mib = 256;
        q.reading.sample.as_mut().unwrap().pressure_closed = true;
        assert!(blocked(&q));
        q.reading.sample.as_mut().unwrap().pressure_closed = false;
        q.state.draining = true;
        assert!(blocked(&q));
    }
    #[test]
    fn an_impossible_request_does_not_hide_later_ones() {
        let dir = tempfile::tempdir().unwrap();
        // 15000 MiB can never fit under 16384 minus the 2048 MiB margin.
        let mut q = idle_queue(dir.path(), &[1000, 15_000, 1200]);
        q.turns = Default::default();
        let running = 5;
        let fair = crate::adaptive::Fairness::default();
        assert_eq!(mib_of(&q, q.turn(fair).map(|t| t.0)), Some(1000));
        q.unanswered.insert(q.state.jobs[running].ticket);
        // The impossible request is now the head and gets its own rejection.
        assert_eq!(
            q.decision(15_000 << 20, q.state.jobs[6].ticket).outcome,
            Outcome::Reject
        );
        q.unanswered.clear();
        // A blocked head and an impossible request, each from its own session.
        for i in 5..8 {
            let origin = crate::origin::Origin {
                version: 1,
                session: crate::origin::Field {
                    value: Some(i.to_string().repeat(64)),
                    source: crate::origin::Evidence::Declared,
                    confidence: crate::origin::Confidence::Medium,
                },
                ..Default::default()
            };
            q.state.attributions.insert(
                q.state.jobs[i].ticket,
                crate::integration::Attribution {
                    source: crate::integration::Source::Shell,
                    terminal: None,
                    parent: None,
                    workspace: None,
                    degraded: false,
                    origin: Some(Box::new(origin)),
                },
            );
        }
        q.state.jobs[running].bytes = 6000 << 20;
        q.config.backfill_mib = 2560;
        assert_eq!(mib_of(&q, q.turn(fair).map(|t| t.0)), Some(1200));
    }
    #[test]
    fn a_still_queue_starts_one_job_that_does_not_fit() {
        use crate::{adaptive::Fairness, learning::Hint, policy::IdleStart};
        let dir = tempfile::tempdir().unwrap();
        // 7048 MiB are available, 5000 beyond the margin.
        let mut q = idle_queue(dir.path(), &[5659, 6700]);
        let (first, second) = (q.state.jobs[5].ticket, q.state.jobs[6].ticket);
        let hint =
            |explicit| Hint::classify(crate::calibration::Profile::Tsc, None, None, explicit);
        q.hints.insert(5, hint(false));
        q.hints.insert(6, hint(true));
        // The queue stands still since second one. The job waits until 31.
        q.start = Instant::now() - Duration::from_millis(29_000);
        assert_eq!(q.idle_start(first, true), IdleStart::No);
        assert_eq!(q.idle_start(first, false), IdleStart::No);
        q.start = Instant::now() - Duration::from_millis(31_500);
        q.reading.sample.as_mut().unwrap().measured_ms = 31_500;
        assert_eq!(q.idle_start(first, true), IdleStart::Estimate);
        assert_eq!(q.idle_start(second, true), IdleStart::No);
        assert_eq!(q.idle_start(second, false), IdleStart::Margin);
        assert_eq!(q.idle_start(u64::MAX, true), IdleStart::No);
        for fairness in [None, Some(Fairness::default())] {
            q.config.fairness = fairness;
            assert_eq!(q.backfill(None), None);
            assert_eq!(q.turn(Fairness::default()), None);
            let granted = q.decision(5659 << 20, first);
            assert_eq!(granted.outcome, Outcome::Grant, "{granted:?}");
            let evidence = granted.evidence.unwrap();
            assert_eq!(evidence.pressure.as_deref(), Some("idle_start"));
            assert_eq!(q.decision(6700 << 20, second).outcome, Outcome::Wait);
        }
        // One job at a time: the next one waits for it.
        q.state.transition(5, Phase::Running).unwrap();
        assert_eq!(q.idle_start(second, false), IdleStart::No);
        assert_eq!(q.decision(6700 << 20, second).outcome, Outcome::Wait);
    }
    #[test]
    fn a_busy_mac_with_a_lasting_warning_still_runs_one_job() {
        let dir = tempfile::tempdir().unwrap();
        // 7048 MiB are available, so the estimate does not fit the budget.
        let mut q = idle_queue(dir.path(), &[5659]);
        let ticket = q.state.jobs[5].ticket;
        q.reading.diagnostics = vec!["cpu_bp=9600".into()];
        let feed = |q: &mut Queue, from: u64, until: u64| {
            for t in (from..=until).step_by(500) {
                let sample = mild_sample(t);
                q.reading.sample = Some(sample);
                let (idle, cpu) = (q.idle(), q.cpu_bp());
                q.mild.update(t, Some(sample), idle);
                q.cpu.update(t, cpu, q.config.cpu_high, q.config.cpu_low);
            }
            q.start = Instant::now() - Duration::from_millis(until);
        };
        feed(&mut q, 0, 29_000);
        assert!(!q.cpu.open());
        let waiting = q.decision(5659 << 20, ticket);
        assert_eq!(waiting.outcome, Outcome::Wait);
        assert!(waiting.evidence.unwrap().cpu_blocked);
        feed(&mut q, 29_500, 31_500);
        assert!(q.stands_still());
        let still = q.decision(5659 << 20, ticket);
        assert!(!still.evidence.unwrap().cpu_blocked);
        let hint =
            crate::learning::Hint::classify(crate::calibration::Profile::Tsc, None, None, false);
        q.hints.insert(5, hint);
        assert_eq!(q.idle_start(ticket, true), policy::IdleStart::Estimate);
        // Only the Mac build waives the size.
        if cfg!(target_os = "macos") {
            assert_eq!(q.decision(5659 << 20, ticket).outcome, Outcome::Grant);
        }
        q.state.transition(5, Phase::Running).unwrap();
        assert!(!q.stands_still());
    }
    fn mild_sample(at_ms: u64) -> policy::Sample {
        policy::Sample {
            measured_ms: at_ms,
            total: 16_384 << 20,
            available: (2048 + 5000) << 20,
            ancestor_free: None,
            pressure_closed: true,
            pressure_mild: true,
        }
    }
    fn feed_mild_gate(q: &mut Queue, from_ms: u64, until_ms: u64) {
        for t in (from_ms..=until_ms).step_by(500) {
            let sample = mild_sample(t);
            q.reading.sample = Some(sample);
            let idle = q.idle();
            q.mild.update(t, Some(sample), idle);
        }
    }
    #[test]
    fn mild_pressure_allows_one_idle_job_after_ten_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = idle_queue(dir.path(), &[1000, 1000]);
        feed_mild_gate(&mut q, 0, 9_500);
        let first = q.state.jobs[5].ticket;
        q.start = Instant::now() - Duration::from_millis(9_500);
        let waiting = q.decision(1000 << 20, first);
        assert_eq!(waiting.outcome, Outcome::Wait);
        let evidence = waiting.evidence.unwrap();
        assert_eq!(evidence.pressure.as_deref(), Some("mild_pressure_wait"));

        feed_mild_gate(&mut q, 10_000, 10_000);
        assert!(q.mild.ready());
        q.start = Instant::now() - Duration::from_millis(10_000);
        let granted = q.decision(1000 << 20, first);
        assert_eq!(granted.outcome, Outcome::Grant);
        assert!(granted.reasons.is_empty());
        let evidence = granted.evidence.unwrap();
        assert_eq!(evidence.pressure.as_deref(), Some("mild_pressure_single"));

        q.state.transition(5, Phase::Running).unwrap();
        q.record_grant(5);
        q.mild.reset();
        let second = q.state.jobs[6].ticket;
        q.start = Instant::now() - Duration::from_millis(10_000);
        let refused = q.decision(1000 << 20, second);
        assert_eq!(refused.outcome, Outcome::Wait);
        assert!(refused.reasons.contains(&Reason::Pressure));
        let evidence = refused.evidence.unwrap();
        assert_eq!(evidence.pressure.as_deref(), Some("mild_pressure_wait"));
    }
    #[test]
    fn mild_pressure_refuses_request_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = idle_queue(dir.path(), &[6000]);
        feed_mild_gate(&mut q, 0, 10_000);
        assert!(q.mild.ready());
        q.start = Instant::now() - Duration::from_millis(10_000);
        let ticket = q.state.jobs[5].ticket;
        let decision = q.decision(6000 << 20, ticket);
        assert_eq!(decision.outcome, Outcome::Wait);
        assert_eq!(decision.reasons, vec![Reason::InsufficientMemory]);
        let evidence = decision.evidence.unwrap();
        assert_eq!(evidence.pressure.as_deref(), Some("mild_pressure_wait"));
    }
}
