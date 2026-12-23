use puffkip::platform::Reading;
use puffkip::policy::{Input, Outcome, Reason, Reservation, Sample, decide, decide_with_ceiling};
use puffkip::simulation::{Event, ReplayError, SimulationConfig, Simulator, TimedEvent, replay};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

fn sample(
    measured_ms: u64,
    total: u64,
    available: u64,
    ancestor_free: Option<u64>,
    pressure_closed: bool,
) -> Sample {
    Sample {
        measured_ms,
        total,
        available,
        ancestor_free,
        pressure_closed,
        pressure_mild: false,
    }
}

fn simple_input<'a>(
    now_ms: u64,
    max_age_ms: u64,
    sample: Option<Sample>,
    active: &'a [Reservation],
    requested: u64,
) -> Input<'a> {
    Input {
        now_ms,
        max_age_ms,
        sample,
        margin: 0,
        active,
        max_active: 1,
        head_ticket: 0,
        ticket: 0,
        requested,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    }
}

#[test]
fn design_three_builds_grant_in_order_after_release_and_fresh_samples() {
    let build = 6144 * MIB;
    let compiler = 5120 * MIB;
    let total = 11671 * MIB;
    let available = 8394 * MIB;
    let margin = 2048 * MIB;

    let make_sample = |measured_ms| sample(measured_ms, total, available, None, false);
    let config = SimulationConfig {
        margin,
        max_age_ms: 50,
        max_active: 1,
    };

    let events = [
        TimedEvent::new(0, Event::Sample(make_sample(0))),
        TimedEvent::new(
            0,
            Event::Submit {
                id: 10,
                requested: build,
            },
        ),
        TimedEvent::new(
            1,
            Event::Submit {
                id: 20,
                requested: compiler,
            },
        ),
        TimedEvent::new(
            2,
            Event::Submit {
                id: 30,
                requested: compiler,
            },
        ),
        // The previous sample is already stale when the build releases.
        TimedEvent::new(100, Event::Release { id: 10 }),
        TimedEvent::new(100, Event::Sample(make_sample(100))),
        TimedEvent::new(200, Event::Release { id: 20 }),
        TimedEvent::new(200, Event::Sample(make_sample(200))),
    ];

    let trace = replay(config, &events).expect("synthetic trace is valid");

    let grant_ids: Vec<u64> = trace.grants.iter().map(|grant| grant.id).collect();
    let grant_tickets: Vec<u64> = trace.grants.iter().map(|grant| grant.ticket).collect();
    let grant_times: Vec<u64> = trace.grants.iter().map(|grant| grant.at_ms).collect();
    assert_eq!(grant_ids, vec![10, 20, 30]);
    assert_eq!(grant_tickets, vec![0, 1, 2]);
    assert_eq!(grant_times, vec![0, 100, 200]);
    assert!(
        trace
            .grants
            .iter()
            .all(|grant| grant.decision.outcome == Outcome::Grant
                && grant.decision.reasons.is_empty())
    );

    let expected_budget = available - margin;
    for grant in &trace.grants {
        assert_eq!(grant.decision.budget, expected_budget);
        assert_eq!(grant.decision.pending_growth, 0);
        assert_eq!(grant.sample.measured_ms, grant.at_ms);
    }
    assert_eq!(trace.grants[0].decision.budget, 6346 * MIB);
    assert_eq!(trace.grants[0].requested, build);
    assert_eq!(trace.grants[1].requested, compiler);
    assert_eq!(trace.grants[2].requested, compiler);

    assert!(trace.pending.is_empty());
    assert_eq!(trace.active.len(), 1);
    assert_eq!(trace.active[0].id, 30);
    assert_eq!(trace.active[0].resident, 0);
    assert!(trace.rejections.is_empty());
    assert_eq!(trace.final_now_ms, Some(200));

    // Walk the same trace to confirm the queue blocks between grants.
    let mut simulator = Simulator::new(config);
    for timed in events[..4].iter().copied() {
        simulator.apply(timed).expect("valid event");
    }
    assert_eq!(simulator.grants().len(), 1);
    assert_eq!(simulator.pending().len(), 2);

    simulator.apply(events[4]).expect("valid release");
    assert_eq!(
        simulator.grants().len(),
        1,
        "release alone must not grant with a stale sample"
    );
    assert_eq!(simulator.pending().len(), 2);

    simulator.apply(events[5]).expect("valid sample");
    assert_eq!(simulator.grants().len(), 2);
    assert_eq!(simulator.pending().len(), 1);
    assert_eq!(simulator.active()[0].id, 20);

    simulator.apply(events[6]).expect("valid release");
    assert_eq!(simulator.grants().len(), 2);
    simulator.apply(events[7]).expect("valid sample");
    assert_eq!(simulator.grants().len(), 3);
    assert!(simulator.pending().is_empty());
    assert_eq!(simulator.active()[0].id, 30);
}

#[test]
fn low_memory_admits_none_for_idle_queue_and_unrelated_load() {
    let total = 11671 * MIB;
    let low_available = 913 * MIB;
    let margin = 2048 * MIB;
    let low = sample(1000, total, low_available, None, false);

    for requested in [1, 512 * MIB, 5120 * MIB] {
        let decision = decide(Input {
            now_ms: 1000,
            max_age_ms: 100,
            sample: Some(low),
            margin,
            active: &[],
            max_active: 1,
            head_ticket: 0,
            ticket: 0,
            requested,
            allow_mild_pressure: false,
            idle_start: Default::default(),
        });
        assert_eq!(decision.outcome, Outcome::Wait);
        assert_eq!(decision.reasons, vec![Reason::InsufficientMemory]);
        assert_eq!(decision.budget, 0);
        assert_eq!(decision.pending_growth, 0);
    }

    // A tracked unrelated process that is fully resident contributes no
    // pending growth, and available already accounts for its memory.
    let unrelated = [Reservation {
        requested: 4096 * MIB,
        resident: 4096 * MIB,
    }];
    let tracked = decide(Input {
        now_ms: 1000,
        max_age_ms: 100,
        sample: Some(low),
        margin,
        active: &unrelated,
        max_active: 2,
        head_ticket: 0,
        ticket: 0,
        requested: 512 * MIB,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(tracked.outcome, Outcome::Wait);
    assert_eq!(tracked.reasons, vec![Reason::InsufficientMemory]);
    assert_eq!(tracked.pending_growth, 0);
    assert_eq!(tracked.budget, 0);

    // Replay an idle queue whose low-memory host admits none.
    let config = SimulationConfig {
        margin,
        max_age_ms: 100,
        max_active: 1,
    };
    let events = [
        TimedEvent::new(
            0,
            Event::Sample(sample(0, total, low_available, None, false)),
        ),
        TimedEvent::new(
            0,
            Event::Submit {
                id: 1,
                requested: 512 * MIB,
            },
        ),
        TimedEvent::new(
            10,
            Event::Submit {
                id: 2,
                requested: 6144 * MIB,
            },
        ),
        TimedEvent::new(20, Event::Poll),
    ];
    let trace = replay(config, &events).expect("valid trace");
    assert!(trace.grants.is_empty());
    assert_eq!(trace.pending.len(), 2);
    assert!(trace.active.is_empty());
}

#[test]
fn ordered_blockers_follow_declaration_order() {
    let total = 1000;
    let margin = 100;
    let active = [Reservation {
        requested: 100,
        resident: 100,
    }];
    let fresh_pressure = sample(1000, total, 1000, None, true);

    let decision = decide(Input {
        now_ms: 1000,
        max_age_ms: 100,
        sample: Some(fresh_pressure),
        margin,
        active: &active,
        max_active: 1,
        head_ticket: 1,
        ticket: 2,
        requested: 950,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(decision.outcome, Outcome::Reject);
    assert_eq!(
        decision.reasons,
        vec![
            Reason::Impossible,
            Reason::Pressure,
            Reason::BehindHead,
            Reason::AtCapacity,
            Reason::InsufficientMemory,
        ]
    );
    assert_eq!(decision.pending_growth, 0);
    assert_eq!(decision.budget, 900);

    let missing = decide(Input {
        now_ms: 1000,
        max_age_ms: 100,
        sample: None,
        margin,
        active: &active,
        max_active: 1,
        head_ticket: 1,
        ticket: 2,
        requested: 500,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(missing.outcome, Outcome::Wait);
    assert_eq!(
        missing.reasons,
        vec![
            Reason::MissingSample,
            Reason::BehindHead,
            Reason::AtCapacity
        ]
    );
    assert_eq!(missing.budget, 0);
    assert_eq!(missing.pending_growth, 0);

    let stale_pressure = sample(800, total, 1000, None, true);
    let stale = decide(Input {
        now_ms: 1000,
        max_age_ms: 100,
        sample: Some(stale_pressure),
        margin,
        active: &active,
        max_active: 2,
        head_ticket: 0,
        ticket: 0,
        requested: 500,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(stale.outcome, Outcome::Wait);
    assert_eq!(stale.reasons, vec![Reason::StaleSample]);
    assert_eq!(stale.budget, 0);
}

#[test]
fn bypass_zero_overrides_every_other_condition() {
    let active = [Reservation {
        requested: 10,
        resident: 0,
    }];
    let decision = decide(Input {
        now_ms: 10,
        max_age_ms: 0,
        sample: None,
        margin: u64::MAX,
        active: &active,
        max_active: 0,
        head_ticket: 10,
        ticket: 3,
        requested: 0,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(decision.outcome, Outcome::Bypass);
    assert!(decision.reasons.is_empty());
    assert_eq!(decision.pending_growth, 0);
    assert_eq!(decision.budget, 0);
}

#[test]
fn freshness_boundaries_are_inclusive_at_max_age_and_reject_future_samples() {
    let total = 1000;
    let available = 1000;

    let missing = decide(simple_input(1000, 100, None, &[], 10));
    assert_eq!(missing.outcome, Outcome::Wait);
    assert_eq!(missing.reasons, vec![Reason::MissingSample]);

    let boundary = sample(900, total, available, None, false);
    let fresh = decide(simple_input(1000, 100, Some(boundary), &[], 10));
    assert_eq!(fresh.outcome, Outcome::Grant);
    assert!(fresh.reasons.is_empty());

    let past_boundary = decide(simple_input(1001, 100, Some(boundary), &[], 10));
    assert_eq!(past_boundary.outcome, Outcome::Wait);
    assert_eq!(past_boundary.reasons, vec![Reason::StaleSample]);
    assert_eq!(past_boundary.budget, 0);

    let zero_age_sample = sample(1000, total, available, None, false);
    let zero_age_fresh = decide(simple_input(1000, 0, Some(zero_age_sample), &[], 10));
    assert_eq!(zero_age_fresh.outcome, Outcome::Grant);
    let zero_age_stale = decide(simple_input(1001, 0, Some(zero_age_sample), &[], 10));
    assert_eq!(zero_age_stale.outcome, Outcome::Wait);
    assert_eq!(zero_age_stale.reasons, vec![Reason::StaleSample]);

    let future = sample(1100, total, available, None, false);
    let future_decision = decide(simple_input(1000, 100, Some(future), &[], 10));
    assert_eq!(future_decision.outcome, Outcome::Wait);
    assert_eq!(future_decision.reasons, vec![Reason::StaleSample]);
    assert_eq!(future_decision.budget, 0);

    let oldest = sample(0, total, available, None, false);
    let max_age = decide(simple_input(u64::MAX, u64::MAX, Some(oldest), &[], 10));
    assert_eq!(max_age.outcome, Outcome::Grant);
}

#[test]
fn ancestor_and_growth_arithmetic_never_double_counts() {
    let total = 11671 * MIB;
    let available = 8394 * MIB;

    let stricter_ancestor = sample(0, total, available, Some(3000 * MIB), false);
    let fits = decide(Input {
        now_ms: 0,
        max_age_ms: 0,
        sample: Some(stricter_ancestor),
        margin: 1000 * MIB,
        active: &[],
        max_active: 2,
        head_ticket: 0,
        ticket: 0,
        requested: 2000 * MIB,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(fits.outcome, Outcome::Grant);
    assert_eq!(fits.budget, 2000 * MIB);

    let does_not_fit = decide(Input {
        now_ms: 0,
        max_age_ms: 0,
        sample: Some(stricter_ancestor),
        margin: 1000 * MIB,
        active: &[],
        max_active: 2,
        head_ticket: 0,
        ticket: 0,
        requested: 2000 * MIB + 1,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(does_not_fit.outcome, Outcome::Wait);
    assert_eq!(does_not_fit.reasons, vec![Reason::InsufficientMemory]);
    assert_eq!(does_not_fit.budget, 2000 * MIB);

    // A stricter ancestor is a minimum even when it exceeds available.
    let loose_ancestor = sample(0, total, available, Some(9000 * MIB), false);
    let min_available = decide(Input {
        now_ms: 0,
        max_age_ms: 0,
        sample: Some(loose_ancestor),
        margin: 1000 * MIB,
        active: &[],
        max_active: 2,
        head_ticket: 0,
        ticket: 0,
        requested: 7394 * MIB,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(min_available.outcome, Outcome::Grant);
    assert_eq!(min_available.budget, 7394 * MIB);

    // Only pending growth (requested - resident) is subtracted. Observation
    // of resident memory is already reflected in `available`.
    let active = [
        Reservation {
            requested: 6144 * MIB,
            resident: 1024 * MIB,
        },
        Reservation {
            requested: 500 * MIB,
            resident: 700 * MIB,
        },
    ];
    let growth = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, total, available, None, false)),
        margin: 2048 * MIB,
        active: &active,
        max_active: 3,
        head_ticket: 0,
        ticket: 0,
        requested: 1226 * MIB,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(growth.pending_growth, 5120 * MIB);
    assert_eq!(growth.budget, 1226 * MIB);
    assert_eq!(growth.outcome, Outcome::Grant);

    let over_growth = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, total, available, None, false)),
        margin: 2048 * MIB,
        active: &active,
        max_active: 3,
        head_ticket: 0,
        ticket: 0,
        requested: 1226 * MIB + 1,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(over_growth.outcome, Outcome::Wait);
    assert_eq!(over_growth.reasons, vec![Reason::InsufficientMemory]);
    assert_eq!(over_growth.budget, 1226 * MIB);
}

#[test]
fn growth_and_capacity_arithmetic_saturate_on_overflow() {
    let maxed = [
        Reservation {
            requested: u64::MAX,
            resident: 0,
        },
        Reservation {
            requested: u64::MAX,
            resident: 0,
        },
    ];
    let saturated = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, u64::MAX, u64::MAX, None, false)),
        margin: 0,
        active: &maxed,
        max_active: 3,
        head_ticket: 0,
        ticket: 0,
        requested: 1,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(saturated.pending_growth, u64::MAX);
    assert_eq!(saturated.budget, 0);
    assert_eq!(saturated.outcome, Outcome::Wait);
    assert_eq!(saturated.reasons, vec![Reason::InsufficientMemory]);

    let near_max = [
        Reservation {
            requested: u64::MAX,
            resident: 1,
        },
        Reservation {
            requested: u64::MAX,
            resident: 1,
        },
        Reservation {
            requested: 5,
            resident: 0,
        },
    ];
    let clamped = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, u64::MAX, u64::MAX, None, false)),
        margin: 10,
        active: &near_max,
        max_active: 4,
        head_ticket: 0,
        ticket: 0,
        requested: 1,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(clamped.pending_growth, u64::MAX);
    assert_eq!(clamped.budget, 0);
    assert_eq!(clamped.reasons, vec![Reason::InsufficientMemory]);

    // Impossible boundary uses saturating `total - margin`.
    let margin_equals_total = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, u64::MAX, u64::MAX, None, false)),
        margin: u64::MAX,
        active: &[],
        max_active: 1,
        head_ticket: 0,
        ticket: 0,
        requested: 1,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(margin_equals_total.outcome, Outcome::Reject);
    assert_eq!(
        margin_equals_total.reasons,
        vec![Reason::Impossible, Reason::InsufficientMemory]
    );
    assert_eq!(margin_equals_total.budget, 0);

    // Requesting exactly `total - margin` with enough budget is allowed.
    let exact_total = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, u64::MAX, u64::MAX, None, false)),
        margin: 0,
        active: &[],
        max_active: 1,
        head_ticket: 0,
        ticket: 0,
        requested: u64::MAX,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(exact_total.outcome, Outcome::Grant);
    assert_eq!(exact_total.budget, u64::MAX);
    assert_eq!(exact_total.pending_growth, 0);
}

#[test]
fn pressure_reports_with_memory_blocker_in_order() {
    let blocked_by_pressure = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, 1000, 1000, None, true)),
        margin: 0,
        active: &[],
        max_active: 1,
        head_ticket: 0,
        ticket: 0,
        requested: 500,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(blocked_by_pressure.outcome, Outcome::Wait);
    assert_eq!(blocked_by_pressure.reasons, vec![Reason::Pressure]);
    assert_eq!(blocked_by_pressure.budget, 1000);

    let pressure_and_memory = decide(Input {
        now_ms: 0,
        max_age_ms: 100,
        sample: Some(sample(0, 1000, 400, None, true)),
        margin: 100,
        active: &[],
        max_active: 1,
        head_ticket: 0,
        ticket: 0,
        requested: 500,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(pressure_and_memory.outcome, Outcome::Wait);
    assert_eq!(
        pressure_and_memory.reasons,
        vec![Reason::Pressure, Reason::InsufficientMemory]
    );
    assert_eq!(pressure_and_memory.budget, 300);
}

#[test]
fn replay_bypasses_zero_rejects_impossible_and_keeps_fifo_tickets() {
    let config = SimulationConfig {
        margin: 2048 * MIB,
        max_age_ms: 100,
        max_active: 1,
    };
    let total = 11671 * MIB;
    let available = 8394 * MIB;
    let events = [
        TimedEvent::new(0, Event::Sample(sample(0, total, available, None, false))),
        TimedEvent::new(
            1,
            Event::Submit {
                id: 1,
                requested: 0,
            },
        ),
        TimedEvent::new(
            2,
            Event::Submit {
                id: 2,
                requested: 20_000 * MIB,
            },
        ),
        TimedEvent::new(
            3,
            Event::Submit {
                id: 3,
                requested: 1024 * MIB,
            },
        ),
        TimedEvent::new(
            4,
            Event::Submit {
                id: 4,
                requested: 1024 * MIB,
            },
        ),
    ];
    let trace = replay(config, &events).expect("valid trace");

    assert_eq!(trace.bypasses.len(), 1);
    assert_eq!(trace.bypasses[0].id, 1);
    assert_eq!(trace.bypasses[0].decision.outcome, Outcome::Bypass);

    assert_eq!(trace.rejections.len(), 1);
    assert_eq!(trace.rejections[0].id, 2);
    assert_eq!(trace.rejections[0].ticket, 0);
    assert_eq!(trace.rejections[0].decision.outcome, Outcome::Reject);
    assert!(
        trace.rejections[0]
            .decision
            .reasons
            .contains(&Reason::Impossible)
    );

    assert_eq!(trace.grants.len(), 1);
    assert_eq!(trace.grants[0].id, 3);
    assert_eq!(trace.grants[0].ticket, 1);
    assert_eq!(trace.grants[0].at_ms, 3);

    // The rejected ticket did not consume FIFO ordering for later requests.
    assert_eq!(trace.pending.len(), 1);
    assert_eq!(trace.pending[0].id, 4);
    assert_eq!(trace.pending[0].ticket, 2);

    // A zero request submitted while the queue is blocked bypasses at once and
    // does not consume a ticket.
    let mut simulator = Simulator::new(SimulationConfig {
        margin: 0,
        max_age_ms: 10,
        max_active: 1,
    });
    simulator
        .apply(TimedEvent::new(
            0,
            Event::Submit {
                id: 50,
                requested: 10,
            },
        ))
        .unwrap();
    simulator
        .apply(TimedEvent::new(
            1,
            Event::Submit {
                id: 51,
                requested: 0,
            },
        ))
        .unwrap();
    assert_eq!(simulator.pending().len(), 1);
    assert_eq!(simulator.pending()[0].ticket, 0);
    assert_eq!(simulator.bypasses().len(), 1);
    simulator
        .apply(TimedEvent::new(
            2,
            Event::Sample(sample(2, 100, 100, None, false)),
        ))
        .unwrap();
    assert_eq!(simulator.grants().len(), 1);
    assert_eq!(simulator.grants()[0].ticket, 0);
}

#[test]
fn replay_errors_enforce_monotonic_time_unique_ids_and_known_active_releases() {
    let config = SimulationConfig {
        margin: 0,
        max_age_ms: 100,
        max_active: 1,
    };
    let mut simulator = Simulator::new(config);

    simulator
        .apply(TimedEvent::new(
            10,
            Event::Submit {
                id: 1,
                requested: 10,
            },
        ))
        .unwrap();
    assert_eq!(
        simulator.apply(TimedEvent::new(
            10,
            Event::Submit {
                id: 1,
                requested: 20
            }
        )),
        Err(ReplayError::DuplicateRequestId(1))
    );
    assert_eq!(
        simulator.apply(TimedEvent::new(10, Event::Grow { id: 1, resident: 5 })),
        Err(ReplayError::UnknownActiveRequest(1))
    );
    assert_eq!(
        simulator.apply(TimedEvent::new(10, Event::Release { id: 1 })),
        Err(ReplayError::UnknownActiveRequest(1))
    );
    assert_eq!(
        simulator.apply(TimedEvent::new(9, Event::Poll)),
        Err(ReplayError::NonMonotonicTimestamp {
            previous: 10,
            current: 9
        })
    );

    simulator
        .apply(TimedEvent::new(
            10,
            Event::Sample(sample(10, 100, 100, None, false)),
        ))
        .unwrap();
    simulator.apply(TimedEvent::new(10, Event::Poll)).unwrap();
    assert_eq!(simulator.grants().len(), 1);

    simulator
        .apply(TimedEvent::new(11, Event::Grow { id: 1, resident: 4 }))
        .unwrap();
    assert_eq!(simulator.active()[0].resident, 4);

    simulator
        .apply(TimedEvent::new(12, Event::Release { id: 1 }))
        .unwrap();
    assert!(simulator.active().is_empty());
    assert_eq!(
        simulator.apply(TimedEvent::new(12, Event::Release { id: 1 })),
        Err(ReplayError::UnknownActiveRequest(1))
    );
    assert_eq!(
        simulator.apply(TimedEvent::new(
            12,
            Event::Submit {
                id: 1,
                requested: 10
            }
        )),
        Err(ReplayError::DuplicateRequestId(1))
    );
    assert_eq!(simulator.grants().len(), 1);
}

#[test]
fn replay_waits_for_fresh_samples_and_rejects_future_measurements() {
    let config = SimulationConfig {
        margin: 0,
        max_age_ms: 10,
        max_active: 1,
    };
    let events = [
        TimedEvent::new(
            5,
            Event::Submit {
                id: 1,
                requested: 10,
            },
        ),
        TimedEvent::new(6, Event::Sample(sample(20, 100, 100, None, false))),
        TimedEvent::new(7, Event::Poll),
        TimedEvent::new(20, Event::Sample(sample(20, 100, 100, None, false))),
        TimedEvent::new(
            21,
            Event::Submit {
                id: 2,
                requested: 10,
            },
        ),
        TimedEvent::new(40, Event::Release { id: 1 }),
        TimedEvent::new(40, Event::Poll),
        TimedEvent::new(40, Event::Sample(sample(40, 100, 100, None, false))),
    ];
    let trace = replay(config, &events).expect("valid trace");
    let grant_ids: Vec<u64> = trace.grants.iter().map(|grant| grant.id).collect();
    let grant_times: Vec<u64> = trace.grants.iter().map(|grant| grant.at_ms).collect();
    assert_eq!(grant_ids, vec![1, 2]);
    assert_eq!(grant_times, vec![20, 40]);
    assert!(trace.pending.is_empty());
    assert_eq!(trace.active.len(), 1);
    assert_eq!(trace.active[0].id, 2);
}

#[test]
fn damped_synchronized_credit_unlocks_concurrency_without_margin_violation_on_release_regrow() {
    let total = 16 * GIB;
    let baseline_available = 12 * GIB;
    let margin = 2 * GIB;
    let job_a_req = 6 * GIB;
    let job_b_req = 2 * GIB;
    let job_c_req = 5 * GIB;

    let damped_credit = |curr: u64, prev: u64, req: u64| curr.min(prev).min(req) / 2;

    // Step 1: Job A is stably resident at 4 GiB across two consecutive samples.
    // Available host memory reflects Job A's 4 GiB footprint: 12 - 4 = 8 GiB.
    let s_stable = sample(1000, total, baseline_available - 4 * GIB, None, false);

    // With credit = 0, Job B (2 GiB) is blocked (budget = 8 - 2 - 6 = 0).
    let zero_credit_active = [Reservation {
        requested: job_a_req,
        resident: 0,
    }];
    let with_zero = decide(Input {
        now_ms: 1000,
        max_age_ms: 1500,
        sample: Some(s_stable),
        margin,
        active: &zero_credit_active,
        max_active: 2,
        head_ticket: 1,
        ticket: 1,
        requested: job_b_req,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(with_zero.outcome, Outcome::Wait);
    assert_eq!(with_zero.reasons, vec![Reason::InsufficientMemory]);

    // With synchronized damped credit min(4, 4, 6) / 2 = 2 GiB, Job B (2 GiB)
    // is safely admitted (budget = 8 - 2 - (6 - 2) = 2 GiB).
    let credit_stable = damped_credit(4 * GIB, 4 * GIB, job_a_req);
    assert_eq!(credit_stable, 2 * GIB);
    let damped_active = [Reservation {
        requested: job_a_req,
        resident: credit_stable,
    }];
    let with_damped = decide(Input {
        now_ms: 1000,
        max_age_ms: 1500,
        sample: Some(s_stable),
        margin,
        active: &damped_active,
        max_active: 2,
        head_ticket: 1,
        ticket: 1,
        requested: job_b_req,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(with_damped.outcome, Outcome::Grant);
    assert_eq!(with_damped.budget, 2 * GIB);
    // Even if Job A releases and regrows to its full 6 GiB reservation while
    // Job B hits its full 2 GiB reservation, host memory never violates margin.
    let worst_case_remaining = baseline_available - job_a_req - job_b_req;
    assert!(worst_case_remaining >= margin);

    // Step 2: Release-and-regrow TOCTOU trace.
    // Job A drops from 4 GiB to 1 GiB (available jumps to 11 GiB), while Job C
    // requests 5 GiB. Naive stale undamped credit (4 GiB) would admit Job C and
    // violate the 2 GiB margin once Job A regrows (12 - 6 - 5 = 1 GiB < 2 GiB).
    let s_release = sample(1500, total, baseline_available - GIB, None, false);
    let naive_stale_active = [Reservation {
        requested: job_a_req,
        resident: 4 * GIB,
    }];
    let naive_decision = decide(Input {
        now_ms: 1500,
        max_age_ms: 1500,
        sample: Some(s_release),
        margin,
        active: &naive_stale_active,
        max_active: 2,
        head_ticket: 2,
        ticket: 2,
        requested: job_c_req,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(naive_decision.outcome, Outcome::Grant);
    assert!(baseline_available - job_a_req - job_c_req < margin);

    // Synchronized damped credit min(1, 4, 6) / 2 = 0.5 GiB holds Job C back
    // during both the release tick and the immediate regrow tick.
    let credit_release = damped_credit(GIB, 4 * GIB, job_a_req);
    assert_eq!(credit_release, 512 * MIB);
    let release_active = [Reservation {
        requested: job_a_req,
        resident: credit_release,
    }];
    let damped_release = decide(Input {
        now_ms: 1500,
        max_age_ms: 1500,
        sample: Some(s_release),
        margin,
        active: &release_active,
        max_active: 2,
        head_ticket: 2,
        ticket: 2,
        requested: job_c_req,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(damped_release.outcome, Outcome::Wait);
    assert_eq!(damped_release.reasons, vec![Reason::InsufficientMemory]);

    let s_regrow = sample(2000, total, baseline_available - 4 * GIB, None, false);
    let credit_regrow = damped_credit(4 * GIB, GIB, job_a_req);
    assert_eq!(credit_regrow, 512 * MIB);
    let regrow_active = [Reservation {
        requested: job_a_req,
        resident: credit_regrow,
    }];
    let damped_regrow = decide(Input {
        now_ms: 2000,
        max_age_ms: 1500,
        sample: Some(s_regrow),
        margin,
        active: &regrow_active,
        max_active: 2,
        head_ticket: 2,
        ticket: 2,
        requested: job_c_req,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    });
    assert_eq!(damped_regrow.outcome, Outcome::Wait);
    assert_eq!(damped_regrow.reasons, vec![Reason::InsufficientMemory]);
}

#[test]
fn cgroup_ceiling_six_gib_with_two_gib_margin_rejects_five_gib_as_impossible() {
    let reading = Reading {
        sample: Some(sample(1000, 16 * GIB, 12 * GIB, Some(5 * GIB), false)),
        degraded: false,
        diagnostics: vec![format!("ancestor_limit_bytes={}", 6 * GIB)],
    };
    assert_eq!(reading.ancestor_limit_bytes(), Some(6 * GIB));

    let input = Input {
        now_ms: 1000,
        max_age_ms: 1500,
        sample: reading.sample,
        margin: 2 * GIB,
        active: &[],
        max_active: 1,
        head_ticket: 0,
        ticket: 0,
        requested: 5 * GIB,
        allow_mild_pressure: false,
        idle_start: Default::default(),
    };

    // Without static cgroup ceiling, the request appears feasible against 16 GiB
    // host memory and stalls in Wait forever.
    let without_ceiling = decide(input);
    assert_eq!(without_ceiling.outcome, Outcome::Wait);
    assert_eq!(without_ceiling.reasons, vec![Reason::InsufficientMemory]);

    // With the 6 GiB static cgroup ceiling and 2 GiB margin (4 GiB ceiling),
    // a 5 GiB request is rejected immediately as Impossible.
    let with_ceiling = decide_with_ceiling(input, reading.ancestor_limit_bytes());
    assert_eq!(with_ceiling.outcome, Outcome::Reject);
    assert_eq!(
        with_ceiling.reasons,
        vec![Reason::Impossible, Reason::InsufficientMemory]
    );

    // A 4 GiB request fits beneath 6 GiB - 2 GiB, so it waits if current
    // headroom is 5 GiB and grants once headroom reaches 6 GiB.
    let feasible_wait = decide_with_ceiling(
        Input {
            requested: 4 * GIB,
            ..input
        },
        reading.ancestor_limit_bytes(),
    );
    assert_eq!(feasible_wait.outcome, Outcome::Wait);
    assert_eq!(feasible_wait.reasons, vec![Reason::InsufficientMemory]);

    let feasible_grant = decide_with_ceiling(
        Input {
            requested: 4 * GIB,
            sample: Some(sample(1000, 16 * GIB, 12 * GIB, Some(6 * GIB), false)),
            ..input
        },
        reading.ancestor_limit_bytes(),
    );
    assert_eq!(feasible_grant.outcome, Outcome::Grant);
    assert!(feasible_grant.reasons.is_empty());
}
