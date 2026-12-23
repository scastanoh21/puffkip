//! Pure admission decision. No clocks, files, or platform calls are used here.

use super::{Decision, IdleStart, Input, Outcome, Reason, Sample};

/// Evaluate one host-local admission request.
///
/// All arithmetic is saturating. Ordinary commands (a zero request) bypass the
/// scheduler entirely. Otherwise every applicable blocker is reported in
/// `Reason` declaration order, and a request that can never fit beneath the
/// protected margin is rejected once a fresh sample proves it impossible.
pub fn decide(input: Input<'_>) -> Decision {
    decide_with_ceiling(input, None)
}

/// Evaluate one host-local admission request with an optional static cgroup
/// ceiling (`ancestor_limit_bytes` from `memory.max` / `memory.high`).
///
/// The effective capacity ceiling for `Reason::Impossible` is
/// `sample.total.min(ancestor_limit_bytes)` when a finite cgroup limit is
/// present, preventing requests that exceed a cgroup's static capacity minus
/// protected margin from waiting forever at the head of the queue.
pub fn decide_with_ceiling(input: Input<'_>, ancestor_limit_bytes: Option<u64>) -> Decision {
    if input.requested == 0 {
        return Decision {
            evidence: None,
            outcome: Outcome::Bypass,
            reasons: Vec::new(),
            pending_growth: 0,
            budget: 0,
        };
    }

    let pending_growth = input.active.iter().fold(0u64, |acc, reservation| {
        acc.saturating_add(reservation.requested.saturating_sub(reservation.resident))
    });

    let mut reasons = Vec::new();

    // A sample is fresh only when it is not from the future and its age is at
    // most `max_age_ms` (the boundary itself is still fresh).
    let fresh_sample: Option<Sample> = match input.sample {
        None => {
            reasons.push(Reason::MissingSample);
            None
        }
        Some(sample) => {
            let future = sample.measured_ms > input.now_ms;
            let stale = !future && input.now_ms - sample.measured_ms > input.max_age_ms;
            if future || stale {
                reasons.push(Reason::StaleSample);
                None
            } else {
                Some(sample)
            }
        }
    };

    let mut budget = 0u64;
    let mut impossible = false;
    let mut idle_start = false;
    let mild_grant = input.allow_mild_pressure
        && input.active.is_empty()
        && fresh_sample.is_some_and(|sample| sample.pressure_closed && sample.pressure_mild);

    if let Some(sample) = fresh_sample {
        let capacity = match sample.ancestor_free {
            Some(ancestor_free) => sample.available.min(ancestor_free),
            None => sample.available,
        };
        budget = capacity
            .saturating_sub(input.margin)
            .saturating_sub(pending_growth);

        idle_start = input.active.is_empty()
            && input.ticket == input.head_ticket
            && (!sample.pressure_closed || mild_grant)
            && match input.idle_start {
                IdleStart::No => false,
                IdleStart::Margin => input.requested.saturating_add(input.margin / 4) <= capacity,
                IdleStart::Estimate => true,
            };

        let ceiling = match ancestor_limit_bytes {
            Some(limit) => sample.total.min(limit),
            None => sample.total,
        };
        if input.requested > ceiling.saturating_sub(input.margin) {
            reasons.push(Reason::Impossible);
            impossible = true;
        }

        if sample.pressure_closed && !mild_grant {
            reasons.push(Reason::Pressure);
        }
    }

    if input.ticket != input.head_ticket {
        reasons.push(Reason::BehindHead);
    }

    if input.active.len() >= input.max_active {
        reasons.push(Reason::AtCapacity);
    }

    if fresh_sample.is_some() && budget < input.requested && !idle_start {
        reasons.push(Reason::InsufficientMemory);
    }

    let outcome = if impossible {
        Outcome::Reject
    } else if reasons.is_empty() {
        Outcome::Grant
    } else {
        Outcome::Wait
    };

    Decision {
        evidence: Some(super::Evidence {
            forecast: None,
            configured_limit: None,
            slot_reason: None,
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
            requested: input.requested,
            margin: input.margin,
            available: fresh_sample.map(|s| s.available),
            ancestor_free: fresh_sample.and_then(|s| s.ancestor_free),
            age_ms: input
                .sample
                .and_then(|s| input.now_ms.checked_sub(s.measured_ms)),
            active: input.active.len(),
            limit: input.max_active,
            head: input.head_ticket,
            cpu_bp: None,
            pressure: None,
        }),
        outcome,
        reasons,
        pending_growth,
        budget,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Reservation;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn idle_start_overlooks_only_a_memory_shortfall() {
        let input = Input {
            now_ms: 1000,
            max_age_ms: 1500,
            sample: Some(Sample {
                measured_ms: 1000,
                total: 16 * GIB,
                available: 5 * GIB,
                ancestor_free: None,
                pressure_closed: false,
                pressure_mild: false,
            }),
            margin: 2 * GIB,
            active: &[],
            max_active: 2,
            head_ticket: 1,
            ticket: 1,
            requested: 4 * GIB,
            allow_mild_pressure: false,
            idle_start: IdleStart::Margin,
        };
        assert_eq!(decide(input).outcome, Outcome::Grant);
        // A quarter of the margin stays free.
        let large = Input {
            requested: 4 * GIB + GIB / 2 + 1,
            ..input
        };
        assert_eq!(decide(large).reasons, vec![Reason::InsufficientMemory]);
        // An estimate may exceed what is available, never the machine.
        let estimate = Input {
            requested: 6 * GIB,
            idle_start: IdleStart::Estimate,
            ..input
        };
        assert_eq!(decide(estimate).outcome, Outcome::Grant);
        let impossible = Input {
            requested: 15 * GIB,
            ..estimate
        };
        assert_eq!(decide(impossible).outcome, Outcome::Reject);
        // Every other blocker still holds.
        let short = Reason::InsufficientMemory;
        let closed = Input {
            sample: input.sample.map(|sample| Sample {
                pressure_closed: true,
                ..sample
            }),
            ..estimate
        };
        assert_eq!(decide(closed).reasons, vec![Reason::Pressure, short]);
        // A lasting mild warning on macOS does not keep the machine empty.
        let mild = Input {
            sample: closed.sample.map(|sample| Sample {
                pressure_mild: true,
                ..sample
            }),
            ..closed
        };
        assert_eq!(decide(mild).reasons, vec![Reason::Pressure, short]);
        let ready = Input {
            allow_mild_pressure: true,
            ..mild
        };
        assert_eq!(decide(ready).outcome, Outcome::Grant);
        let behind = Input {
            ticket: 2,
            ..estimate
        };
        assert_eq!(decide(behind).reasons, vec![Reason::BehindHead, short]);
        let running = [Reservation {
            requested: GIB,
            resident: GIB,
        }];
        let busy = Input {
            active: &running,
            ..estimate
        };
        assert_eq!(decide(busy).reasons, vec![short]);
    }

    #[test]
    fn cgroup_ceiling_rejects_impossible_request_instead_of_waiting() {
        let sample = Sample {
            measured_ms: 1000,
            total: 16 * GIB,
            available: 12 * GIB,
            ancestor_free: Some(5 * GIB),
            pressure_closed: false,
            pressure_mild: false,
        };
        let input = Input {
            now_ms: 1000,
            max_age_ms: 1500,
            sample: Some(sample),
            margin: 2 * GIB,
            active: &[],
            max_active: 2,
            head_ticket: 1,
            ticket: 1,
            requested: 5 * GIB,
            allow_mild_pressure: false,
            idle_start: IdleStart::No,
        };
        // Without static cgroup ceiling, 5 GiB <= 16 GiB - 2 GiB so it waits.
        let without_ceiling = decide(input);
        assert_eq!(without_ceiling.outcome, Outcome::Wait);
        assert_eq!(without_ceiling.reasons, vec![Reason::InsufficientMemory]);

        // With 6 GiB cgroup ceiling and 2 GiB margin, max fitting request is 4 GiB,
        // so 5 GiB is immediately rejected as Impossible.
        let with_ceiling = decide_with_ceiling(input, Some(6 * GIB));
        assert_eq!(with_ceiling.outcome, Outcome::Reject);
        assert_eq!(
            with_ceiling.reasons,
            vec![Reason::Impossible, Reason::InsufficientMemory]
        );

        // Request equal to ceiling - margin (4 GiB) is not impossible and waits if
        // current headroom is temporarily below 4 GiB, or grants when headroom >= 6 GiB.
        let feasible = Input {
            requested: 4 * GIB,
            sample: Some(Sample {
                ancestor_free: Some(6 * GIB),
                ..sample
            }),
            ..input
        };
        assert_eq!(
            decide_with_ceiling(feasible, Some(6 * GIB)).outcome,
            Outcome::Grant
        );

        // A cgroup limit higher than physical host memory never raises the ceiling.
        let over_host = Input {
            requested: 15 * GIB,
            ..input
        };
        let rejected = decide_with_ceiling(over_host, Some(32 * GIB));
        assert_eq!(rejected.outcome, Outcome::Reject);
        assert!(rejected.reasons.contains(&Reason::Impossible));
    }

    #[test]
    fn mild_pressure_grants_only_when_allowed_idle_and_within_budget() {
        let sample = Sample {
            measured_ms: 1000,
            total: 16 * GIB,
            available: 8 * GIB,
            ancestor_free: None,
            pressure_closed: true,
            pressure_mild: true,
        };
        let input = Input {
            now_ms: 1000,
            max_age_ms: 1500,
            sample: Some(sample),
            margin: 2 * GIB,
            active: &[],
            max_active: 2,
            head_ticket: 1,
            ticket: 1,
            requested: GIB,
            allow_mild_pressure: true,
            idle_start: IdleStart::No,
        };
        let allowed = decide(input);
        assert_eq!(allowed.outcome, Outcome::Grant);
        assert!(allowed.reasons.is_empty());
        assert_eq!(allowed.budget, 6 * GIB);

        let waiting = decide(Input {
            allow_mild_pressure: false,
            idle_start: IdleStart::No,
            ..input
        });
        assert_eq!(waiting.outcome, Outcome::Wait);
        assert_eq!(waiting.reasons, vec![Reason::Pressure]);

        let not_mild = decide(Input {
            sample: Some(Sample {
                pressure_mild: false,
                ..sample
            }),
            ..input
        });
        assert_eq!(not_mild.outcome, Outcome::Wait);
        assert_eq!(not_mild.reasons, vec![Reason::Pressure]);

        let active = [Reservation {
            requested: GIB,
            resident: GIB,
        }];
        let busy = decide(Input {
            active: &active,
            ..input
        });
        assert_eq!(busy.outcome, Outcome::Wait);
        assert!(busy.reasons.contains(&Reason::Pressure));

        let over_budget = decide(Input {
            requested: 7 * GIB,
            ..input
        });
        assert_eq!(over_budget.outcome, Outcome::Wait);
        assert_eq!(over_budget.reasons, vec![Reason::InsufficientMemory]);
    }
}
