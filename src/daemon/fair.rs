//! Volatile scheduling state. Queued streams do not survive daemon restart.
use super::*;
use crate::{
    adaptive::Fairness,
    rotation::{self, Candidate},
};

#[derive(Default)]
pub(super) struct Turns {
    pub(super) arrived: BTreeMap<u64, u64>,
    recent: Vec<Option<String>>,
    idle_since: Option<u64>,
}

/// Time an idle host waits for a memory-blocked job before smaller ones pass.
/// It covers the next few samples after another job has just released memory.
const IDLE_GRACE_MS: u64 = 3_000;

/// Time the queue must stand still before one job may start without its full
/// reservation. Pressure reopens only after thirty calm seconds of its own.
const IDLE_START_MS: u64 = 30_000;

impl Turns {
    fn idle_ms(&self, now: u64) -> Option<u64> {
        self.idle_since.map(|since| now.saturating_sub(since))
    }
    pub(super) fn idle(&mut self, now: u64, busy: bool) {
        self.idle_since = (!busy).then(|| self.idle_since.unwrap_or(now));
    }
    pub(super) fn served(&mut self, session: Option<String>) {
        self.recent.retain(|s| *s != session);
        self.recent.push(session);
        if self.recent.len() > 160 {
            self.recent.remove(0);
        }
    }
}

impl Queue {
    pub(super) fn session(&self, ticket: u64) -> Option<String> {
        self.state
            .attributions
            .get(&ticket)?
            .origin
            .as_ref()?
            .session
            .value
            .clone()
    }
    pub(super) fn wait_ms(&self, ticket: u64) -> u64 {
        self.now()
            .saturating_sub(self.turns.arrived.get(&ticket).copied().unwrap_or_default())
    }
    /// An idle host cannot free memory for a request that does not fit, so
    /// holding back the ones that do only wastes the machine. The blocked
    /// request keeps its place and is tried first at every step. Setting
    /// either backfill limit to zero keeps strict order.
    pub(super) fn idle_pass(&self) -> bool {
        self.config.adaptive
            && self.config.max_bypasses > 0
            && self.config.backfill_mib > 0
            && self
                .turns
                .idle_ms(self.now())
                .is_some_and(|ms| ms >= IDLE_GRACE_MS)
    }
    /// Nothing has run or been offered for a while. The CPU gate protects
    /// running jobs from each other, so by then it has nothing to protect.
    pub(super) fn stands_still(&self) -> bool {
        self.idle()
            && self
                .turns
                .idle_ms(self.now())
                .is_some_and(|ms| ms >= IDLE_START_MS)
    }
    /// What this ticket may overlook on a queue that has stood still. macOS
    /// compresses and swaps before a job fails, so an automatic estimate may
    /// not keep the machine empty. A size the caller chose is respected there.
    /// Elsewhere any request may only reach into the margin.
    pub(super) fn idle_start(&self, ticket: u64, macos: bool) -> policy::IdleStart {
        use policy::IdleStart;
        let Some(index) = self.state.jobs.iter().position(|j| j.ticket == ticket) else {
            return IdleStart::No;
        };
        if !self.stands_still() {
            IdleStart::No
        } else if !macos {
            IdleStart::Margin
        } else if self.hints.get(&index).is_some_and(|h| !h.explicit) {
            IdleStart::Estimate
        } else {
            IdleStart::No
        }
    }
    /// Return the next safe turn and whether it crosses a memory blocker.
    /// All tickets share the same capacity snapshot. Recheck the selected
    /// request in full before offer and again before permission.
    pub(super) fn turn(&self, f: Fairness) -> Option<(usize, bool)> {
        let mut waiting = self
            .state
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| self.eligible(j))
            .peekable();
        let (_, head) = *waiting.peek()?;
        let decision = self.raw(head.bytes, head.ticket, head.ticket, false);
        if decision.outcome != Outcome::Grant
            && decision.reasons != [policy::Reason::InsufficientMemory]
        {
            return None;
        }
        let capacity = self.reading.sample?.total.saturating_sub(self.margin);
        let mut queue = Vec::new();
        let mut indices = Vec::new();
        let mut blocked_at = None;
        let mut limit_hit = false;
        let idle = self.idle_pass();
        let mut skipped = false;
        for (i, j) in waiting {
            // Rejected once it reaches the head. It must not hide later jobs.
            if j.bytes > capacity {
                continue;
            }
            if idle && j.bytes > decision.budget {
                skipped = true;
                continue;
            }
            let passes = self.overtakes.get(&j.ticket).copied().unwrap_or_default();
            if let Some(position) = blocked_at
                && (!self.config.adaptive || limit_hit || queue.len() - position > 8)
            {
                break;
            }
            let fits = j.bytes <= decision.budget;
            let safe = fits && (blocked_at.is_none() || j.bytes <= self.config.backfill_mib << 20);
            indices.push((i, skipped || blocked_at.is_some()));
            if !fits {
                blocked_at.get_or_insert(queue.len());
            }
            let wait_ms = self.wait_ms(j.ticket);
            queue.push(Candidate {
                ticket: j.ticket,
                session: self.session(j.ticket),
                passes,
                wait_ms,
                safe,
            });
            limit_hit |= passes >= self.config.max_bypasses;
            if passes >= f.max_passes || wait_ms >= f.aging_seconds * 1000 {
                break;
            }
        }
        let ticket = rotation::pick(
            &queue,
            &self.turns.recent,
            f.max_passes,
            f.aging_seconds * 1000,
        )?;
        Some(indices[queue.iter().position(|c| c.ticket == ticket)?])
    }
}
