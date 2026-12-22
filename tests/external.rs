use puffkip::{
    policy::Sample,
    simulation::{Event, SimulationConfig, TimedEvent, replay},
};

#[test]
fn external_consumption_blocks_until_it_disappears() {
    const MIB: u64 = 1 << 20;
    let measure = |at, free: u64| {
        TimedEvent::new(
            at,
            Event::Sample(Sample {
                measured_ms: at,
                total: 11671 * MIB,
                available: free * MIB,
                ancestor_free: None,
                pressure_closed: false,
                pressure_mild: false,
            }),
        )
    };
    let trace = replay(
        SimulationConfig {
            margin: 2048 * MIB,
            max_age_ms: 50,
            max_active: 1,
        },
        &[
            measure(0, 913),
            TimedEvent::new(
                0,
                Event::Submit {
                    id: 10,
                    requested: 6144 * MIB,
                },
            ),
            TimedEvent::new(
                1,
                Event::Submit {
                    id: 20,
                    requested: 5120 * MIB,
                },
            ),
            TimedEvent::new(
                2,
                Event::Submit {
                    id: 30,
                    requested: 5120 * MIB,
                },
            ),
            measure(100, 8394),
            TimedEvent::new(200, Event::Release { id: 10 }),
            measure(200, 8394),
            TimedEvent::new(300, Event::Release { id: 20 }),
            measure(300, 8394),
            TimedEvent::new(400, Event::Release { id: 30 }),
        ],
    )
    .unwrap();
    assert_eq!(
        trace
            .grants
            .iter()
            .map(|g| (g.id, g.at_ms))
            .collect::<Vec<_>>(),
        [(10, 100), (20, 200), (30, 300)]
    );
    assert!(trace.pending.is_empty() && trace.active.is_empty());
}
