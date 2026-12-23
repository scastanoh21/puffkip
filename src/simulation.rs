//! Deterministic, timestamped event replay over the pure policy.
//!
//! The simulator has no clock of its own: every event carries an explicit
//! monotonic millisecond timestamp and every sample carries its own
//! measurement timestamp. A queue is served strictly in FIFO ticket order.

use std::collections::{BTreeSet, VecDeque};

use crate::policy::{Decision, Input, Outcome, Reservation, Sample, decide};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimulationConfig {
    pub margin: u64,
    pub max_age_ms: u64,
    pub max_active: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Install a new host sample. Its `measured_ms` is preserved as given.
    Sample(Sample),
    /// Submit a request. Tickets are assigned in submission order.
    Submit { id: u64, requested: u64 },
    /// Update observed resident bytes for an already active reservation.
    Grow { id: u64, resident: u64 },
    /// Release an active reservation.
    Release { id: u64 },
    /// Re-evaluate the queue without changing state.
    Poll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimedEvent {
    pub at_ms: u64,
    pub event: Event,
}

impl TimedEvent {
    pub fn new(at_ms: u64, event: Event) -> Self {
        Self { at_ms, event }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayError {
    NonMonotonicTimestamp { previous: u64, current: u64 },
    DuplicateRequestId(u64),
    UnknownActiveRequest(u64),
    TicketSpaceExhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingRequest {
    pub ticket: u64,
    pub id: u64,
    pub requested: u64,
    pub submitted_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveReservation {
    pub ticket: u64,
    pub id: u64,
    pub requested: u64,
    pub resident: u64,
}

/// Evidence captured when a request is actually granted.
#[derive(Clone, Debug)]
pub struct GrantEvidence {
    pub at_ms: u64,
    pub ticket: u64,
    pub id: u64,
    pub requested: u64,
    pub decision: Decision,
    pub sample: Sample,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectionEvidence {
    pub at_ms: u64,
    pub ticket: u64,
    pub id: u64,
    pub requested: u64,
    pub decision: Decision,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BypassEvidence {
    pub at_ms: u64,
    pub id: u64,
    pub requested: u64,
    pub decision: Decision,
}

#[derive(Clone, Debug)]
pub struct ReplayTrace {
    pub grants: Vec<GrantEvidence>,
    pub rejections: Vec<RejectionEvidence>,
    pub bypasses: Vec<BypassEvidence>,
    pub pending: Vec<PendingRequest>,
    pub active: Vec<ActiveReservation>,
    pub final_now_ms: Option<u64>,
}

pub struct Simulator {
    config: SimulationConfig,
    now_ms: Option<u64>,
    sample: Option<Sample>,
    queue: VecDeque<PendingRequest>,
    active: Vec<ActiveReservation>,
    seen_ids: BTreeSet<u64>,
    next_ticket: u64,
    grants: Vec<GrantEvidence>,
    rejections: Vec<RejectionEvidence>,
    bypasses: Vec<BypassEvidence>,
}

impl Simulator {
    pub fn new(config: SimulationConfig) -> Self {
        Self {
            config,
            now_ms: None,
            sample: None,
            queue: VecDeque::new(),
            active: Vec::new(),
            seen_ids: BTreeSet::new(),
            next_ticket: 0,
            grants: Vec::new(),
            rejections: Vec::new(),
            bypasses: Vec::new(),
        }
    }

    pub fn now_ms(&self) -> Option<u64> {
        self.now_ms
    }

    pub fn sample(&self) -> Option<Sample> {
        self.sample
    }

    pub fn pending(&self) -> Vec<PendingRequest> {
        self.queue.iter().copied().collect()
    }

    pub fn active(&self) -> &[ActiveReservation] {
        &self.active
    }

    pub fn grants(&self) -> &[GrantEvidence] {
        &self.grants
    }

    pub fn rejections(&self) -> &[RejectionEvidence] {
        &self.rejections
    }

    pub fn bypasses(&self) -> &[BypassEvidence] {
        &self.bypasses
    }

    pub fn trace(&self) -> ReplayTrace {
        ReplayTrace {
            grants: self.grants.clone(),
            rejections: self.rejections.clone(),
            bypasses: self.bypasses.clone(),
            pending: self.pending(),
            active: self.active.clone(),
            final_now_ms: self.now_ms,
        }
    }

    pub fn apply(&mut self, timed: TimedEvent) -> Result<(), ReplayError> {
        if let Some(previous) = self.now_ms
            && timed.at_ms < previous
        {
            return Err(ReplayError::NonMonotonicTimestamp {
                previous,
                current: timed.at_ms,
            });
        }

        match timed.event {
            Event::Submit { id, requested } => {
                if !self.seen_ids.insert(id) {
                    return Err(ReplayError::DuplicateRequestId(id));
                }
                if requested > 0 {
                    let ticket = self.next_ticket;
                    self.next_ticket = self
                        .next_ticket
                        .checked_add(1)
                        .ok_or(ReplayError::TicketSpaceExhausted)?;
                    self.queue.push_back(PendingRequest {
                        ticket,
                        id,
                        requested,
                        submitted_ms: timed.at_ms,
                    });
                } else {
                    let active: Vec<Reservation> = self.reservations();
                    let decision = decide(Input {
                        now_ms: timed.at_ms,
                        max_age_ms: self.config.max_age_ms,
                        sample: self.sample,
                        margin: self.config.margin,
                        active: &active,
                        max_active: self.config.max_active,
                        head_ticket: self.next_ticket,
                        ticket: self.next_ticket,
                        requested: 0,
                        allow_mild_pressure: false,
                        idle_start: Default::default(),
                    });
                    self.bypasses.push(BypassEvidence {
                        at_ms: timed.at_ms,
                        id,
                        requested,
                        decision,
                    });
                }
            }
            Event::Sample(sample) => {
                self.sample = Some(sample);
            }
            Event::Grow { id, resident } => {
                let entry = self
                    .active
                    .iter_mut()
                    .find(|reservation| reservation.id == id)
                    .ok_or(ReplayError::UnknownActiveRequest(id))?;
                entry.resident = resident;
            }
            Event::Release { id } => {
                let index = self
                    .active
                    .iter()
                    .position(|reservation| reservation.id == id)
                    .ok_or(ReplayError::UnknownActiveRequest(id))?;
                self.active.remove(index);
            }
            Event::Poll => {}
        }

        self.now_ms = Some(timed.at_ms);
        self.evaluate(timed.at_ms);
        Ok(())
    }

    fn reservations(&self) -> Vec<Reservation> {
        self.active
            .iter()
            .map(|reservation| Reservation {
                requested: reservation.requested,
                resident: reservation.resident,
            })
            .collect()
    }

    fn evaluate(&mut self, at_ms: u64) {
        loop {
            let Some(front) = self.queue.front().copied() else {
                break;
            };

            let active = self.reservations();
            let decision = decide(Input {
                now_ms: at_ms,
                max_age_ms: self.config.max_age_ms,
                sample: self.sample,
                margin: self.config.margin,
                active: &active,
                max_active: self.config.max_active,
                head_ticket: front.ticket,
                ticket: front.ticket,
                requested: front.requested,
                allow_mild_pressure: false,
                idle_start: Default::default(),
            });

            match decision.outcome {
                Outcome::Grant => {
                    self.queue.pop_front();
                    let sample = self
                        .sample
                        .expect("a grant requires a fresh sample to have been evaluated");
                    self.grants.push(GrantEvidence {
                        at_ms,
                        ticket: front.ticket,
                        id: front.id,
                        requested: front.requested,
                        decision,
                        sample,
                    });
                    self.active.push(ActiveReservation {
                        ticket: front.ticket,
                        id: front.id,
                        requested: front.requested,
                        resident: 0,
                    });
                }
                Outcome::Reject => {
                    self.queue.pop_front();
                    self.rejections.push(RejectionEvidence {
                        at_ms,
                        ticket: front.ticket,
                        id: front.id,
                        requested: front.requested,
                        decision,
                    });
                }
                Outcome::Bypass => {
                    self.queue.pop_front();
                    self.bypasses.push(BypassEvidence {
                        at_ms,
                        id: front.id,
                        requested: front.requested,
                        decision,
                    });
                }
                Outcome::Wait => break,
            }
        }
    }
}

pub fn replay(config: SimulationConfig, events: &[TimedEvent]) -> Result<ReplayTrace, ReplayError> {
    let mut simulator = Simulator::new(config);
    for timed in events.iter().copied() {
        simulator.apply(timed)?;
    }
    Ok(simulator.trace())
}
