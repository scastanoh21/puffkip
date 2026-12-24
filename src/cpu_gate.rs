//! Pure CPU hysteresis gate.
//!
//! The gate starts closed and warming up. Missing readings, regressed clocks
//! and gaps longer than [`MAX_GAP_MS`] fail closed; a reading at or above the
//! high threshold closes immediately, while reopening after a closure requires
//! sustained low readings for [`RECOVERY_MS`]. A missing reading is never
//! treated as a zero reading.

const MAX_GAP_MS: u64 = 1_500;
const RECOVERY_MS: u64 = 3_000;

/// A CPU admission gate with asymmetric high and low thresholds.
///
/// Thresholds are whole percentages such as `85` and `65`, but values already
/// expressed in basis points (`8_500` and `6_500`) are accepted as well.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Gate {
    open: bool,
    initialized: bool,
    last_ms: Option<u64>,
    low_since: Option<u64>,
}

impl Gate {
    /// Feed one sample at monotonic time `now_ms`.
    ///
    /// `cpu_bp` is CPU busy in basis points (`10_000` is 100%). The initial
    /// valid sample opens the gate when below `high`; initial missing samples
    /// keep it closed in warmup until the first valid sample arrives.
    pub(crate) fn update(&mut self, now_ms: u64, cpu_bp: Option<u64>, high: u64, low: u64) {
        let high_bp = threshold_bp(high);
        let low_bp = threshold_bp(low);

        // Warmup: no valid sample has been observed yet. Missing readings keep
        // the gate closed and do not start a recovery window. The first valid
        // reading opens below high, even if missing readings preceded it.
        if !self.initialized {
            self.last_ms = Some(now_ms);
            if let Some(bp) = cpu_bp {
                self.initialized = true;
                self.open = bp < high_bp;
            } else {
                self.open = false;
            }
            self.low_since = None;
            return;
        }

        let fresh = self
            .last_ms
            .is_none_or(|last| now_ms >= last && now_ms - last <= MAX_GAP_MS);
        self.last_ms = Some(now_ms);

        if !fresh {
            self.open = false;
            self.low_since = None;
        }

        let Some(bp) = cpu_bp else {
            self.open = false;
            self.low_since = None;
            return;
        };

        if bp >= high_bp {
            self.open = false;
            self.low_since = None;
            return;
        }

        if self.open {
            self.low_since = None;
            return;
        }

        if bp <= low_bp {
            match self.low_since {
                Some(since) if now_ms.saturating_sub(since) >= RECOVERY_MS => {
                    self.open = true;
                    self.low_since = None;
                }
                Some(_) => {}
                None => self.low_since = Some(now_ms),
            }
        } else {
            self.low_since = None;
        }
    }

    // Never clear a pressure latch just because an operator changed thresholds.
    pub(crate) fn reconfigure(&mut self) {
        if self.initialized {
            self.open = false;
            self.low_since = None;
        }
    }

    pub(crate) fn open(&self) -> bool {
        self.open
    }
}

fn threshold_bp(value: u64) -> u64 {
    if value <= 100 {
        value.saturating_mul(100)
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH: u64 = 85;
    const LOW: u64 = 65;

    #[test]
    fn reconfigure_preserves_closure_and_restarts_calm() {
        let mut g = Gate::default();
        g.update(0, Some(9000), 85, 65);
        g.update(1000, Some(5000), 85, 65);
        g.reconfigure();
        for t in [2000, 3000, 4000] {
            g.update(t, Some(5000), 90, 70);
            assert!(!g.open());
        }
        g.update(5000, Some(5000), 90, 70);
        assert!(g.open());
    }

    #[test]
    fn default_is_closed_during_warmup() {
        let gate = Gate::default();
        assert!(!gate.open());
    }

    #[test]
    fn initial_valid_sample_opens_below_high_but_not_at_high() {
        let mut below = Gate::default();
        below.update(0, Some(8_499), HIGH, LOW);
        assert!(below.open());

        let mut mid = Gate::default();
        mid.update(0, Some(7_000), HIGH, LOW);
        assert!(mid.open());

        let mut at_low = Gate::default();
        at_low.update(0, Some(6_500), HIGH, LOW);
        assert!(at_low.open());

        let mut at_high = Gate::default();
        at_high.update(0, Some(8_500), HIGH, LOW);
        assert!(!at_high.open());

        let mut above = Gate::default();
        above.update(0, Some(9_000), HIGH, LOW);
        assert!(!above.open());
    }

    #[test]
    fn initial_missing_samples_keep_warmup_until_first_valid_sample() {
        let mut gate = Gate::default();
        gate.update(0, None, HIGH, LOW);
        assert!(!gate.open());
        gate.update(1_000, None, HIGH, LOW);
        assert!(!gate.open());
        gate.update(10_000, Some(3_000), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn high_boundary_closes_immediately_and_mid_band_does_not_reopen() {
        let mut gate = Gate::default();
        gate.update(0, Some(3_000), HIGH, LOW);
        assert!(gate.open());

        gate.update(1_000, Some(8_499), HIGH, LOW);
        assert!(gate.open());

        gate.update(2_000, Some(8_500), HIGH, LOW);
        assert!(!gate.open());

        gate.update(3_000, Some(7_000), HIGH, LOW);
        assert!(!gate.open());
        gate.update(4_000, Some(6_501), HIGH, LOW);
        assert!(!gate.open());
    }

    #[test]
    fn recovery_requires_exactly_three_seconds_of_low_samples() {
        let mut gate = Gate::default();
        gate.update(0, Some(8_500), HIGH, LOW);
        assert!(!gate.open());

        gate.update(1_000, Some(6_500), HIGH, LOW);
        assert!(!gate.open());
        gate.update(2_000, Some(6_500), HIGH, LOW);
        assert!(!gate.open());
        gate.update(3_000, Some(6_500), HIGH, LOW);
        assert!(!gate.open());
        gate.update(3_999, Some(6_500), HIGH, LOW);
        assert!(!gate.open());
        gate.update(4_000, Some(6_500), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn recovery_low_and_high_boundaries() {
        let mut gate = Gate::default();
        gate.update(0, Some(8_500), HIGH, LOW);

        gate.update(500, Some(6_501), HIGH, LOW);
        gate.update(1_000, Some(6_501), HIGH, LOW);
        gate.update(1_500, Some(6_501), HIGH, LOW);
        assert!(!gate.open());

        gate.update(2_000, Some(6_500), HIGH, LOW);
        gate.update(3_000, Some(6_499), HIGH, LOW);
        gate.update(4_000, Some(6_500), HIGH, LOW);
        assert!(!gate.open());
        gate.update(5_000, Some(6_500), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn mid_band_interrupts_recovery_and_restarts_window() {
        let mut gate = Gate::default();
        gate.update(0, Some(8_500), HIGH, LOW);

        gate.update(100, Some(6_000), HIGH, LOW);
        gate.update(1_100, Some(7_000), HIGH, LOW);
        assert!(!gate.open());

        gate.update(1_200, Some(6_000), HIGH, LOW);
        gate.update(2_200, Some(6_000), HIGH, LOW);
        gate.update(3_200, Some(6_000), HIGH, LOW);
        gate.update(4_100, Some(6_000), HIGH, LOW);
        assert!(!gate.open());
        gate.update(4_200, Some(6_000), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn high_sample_interrupts_recovery_and_restarts_window() {
        let mut gate = Gate::default();
        gate.update(0, Some(8_500), HIGH, LOW);
        gate.update(100, Some(6_000), HIGH, LOW);
        gate.update(1_000, Some(6_000), HIGH, LOW);

        gate.update(2_000, Some(8_500), HIGH, LOW);
        assert!(!gate.open());

        gate.update(2_100, Some(6_000), HIGH, LOW);
        gate.update(3_100, Some(6_000), HIGH, LOW);
        gate.update(4_100, Some(6_000), HIGH, LOW);
        gate.update(5_099, Some(6_000), HIGH, LOW);
        assert!(!gate.open());
        gate.update(5_100, Some(6_000), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn missing_sample_closes_open_gate_and_never_counts_as_low() {
        let mut gate = Gate::default();
        gate.update(0, Some(3_000), HIGH, LOW);
        assert!(gate.open());

        gate.update(1_000, None, HIGH, LOW);
        assert!(!gate.open());

        gate.update(1_500, Some(3_000), HIGH, LOW);
        gate.update(2_500, Some(3_000), HIGH, LOW);
        gate.update(3_500, Some(3_000), HIGH, LOW);
        gate.update(4_499, Some(3_000), HIGH, LOW);
        assert!(!gate.open());
        gate.update(4_500, Some(3_000), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn missing_during_recovery_restarts_the_window() {
        let mut gate = Gate::default();
        gate.update(0, Some(8_500), HIGH, LOW);
        gate.update(100, Some(6_000), HIGH, LOW);
        gate.update(600, None, HIGH, LOW);
        assert!(!gate.open());

        gate.update(700, Some(6_000), HIGH, LOW);
        gate.update(2_200, Some(6_000), HIGH, LOW);
        gate.update(3_699, Some(6_000), HIGH, LOW);
        assert!(!gate.open());
        gate.update(3_700, Some(6_000), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn fresh_gap_boundary_is_1500_ms() {
        let mut gate = Gate::default();
        gate.update(0, Some(3_000), HIGH, LOW);
        gate.update(1_500, Some(3_000), HIGH, LOW);
        assert!(gate.open());
        gate.update(3_001, Some(3_000), HIGH, LOW);
        assert!(!gate.open());

        // Low samples at the maximum fresh interval still need a full
        // three-second window.
        let mut recovering = Gate::default();
        recovering.update(0, Some(8_500), HIGH, LOW);
        recovering.update(1_000, Some(6_000), HIGH, LOW);
        recovering.update(2_500, Some(6_000), HIGH, LOW);
        assert!(!recovering.open());
        recovering.update(3_999, Some(6_000), HIGH, LOW);
        assert!(!recovering.open());
        recovering.update(4_000, Some(6_000), HIGH, LOW);
        assert!(recovering.open());

        // A gap larger than the limit cannot carry recovery progress.
        let mut gap = Gate::default();
        gap.update(0, Some(8_500), HIGH, LOW);
        gap.update(100, Some(6_000), HIGH, LOW);
        gap.update(1_601, Some(6_000), HIGH, LOW);
        assert!(!gap.open());
        gap.update(2_601, Some(6_000), HIGH, LOW);
        gap.update(3_601, Some(6_000), HIGH, LOW);
        assert!(!gap.open());
        gap.update(4_601, Some(6_000), HIGH, LOW);
        assert!(gap.open());
    }

    #[test]
    fn clock_regression_closes_and_resets_recovery() {
        let mut gate = Gate::default();
        gate.update(5_000, Some(3_000), HIGH, LOW);
        assert!(gate.open());

        gate.update(4_000, Some(3_000), HIGH, LOW);
        assert!(!gate.open());

        gate.update(5_000, Some(6_000), HIGH, LOW);
        gate.update(6_000, Some(6_000), HIGH, LOW);
        gate.update(6_999, Some(6_000), HIGH, LOW);
        assert!(!gate.open());
        gate.update(7_000, Some(6_000), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn regression_during_recovery_restarts_the_window() {
        let mut gate = Gate::default();
        gate.update(0, Some(8_500), HIGH, LOW);
        gate.update(1_000, Some(6_000), HIGH, LOW);
        gate.update(2_000, Some(6_000), HIGH, LOW);

        gate.update(1_500, Some(6_000), HIGH, LOW);
        assert!(!gate.open());

        gate.update(2_500, Some(6_000), HIGH, LOW);
        gate.update(3_500, Some(6_000), HIGH, LOW);
        gate.update(4_499, Some(6_000), HIGH, LOW);
        assert!(!gate.open());
        gate.update(4_500, Some(6_000), HIGH, LOW);
        assert!(gate.open());
    }

    #[test]
    fn liveness_keeps_open_gate_open_between_thresholds() {
        let mut gate = Gate::default();
        gate.update(0, Some(3_000), HIGH, LOW);
        assert!(gate.open());
        for step in 1..=20 {
            let sample = if step % 2 == 0 { 6_500 } else { 8_499 };
            gate.update(step * 1_000, Some(sample), HIGH, LOW);
            assert!(gate.open());
        }
    }

    #[test]
    fn whole_percent_and_basis_point_thresholds_behave_identically() {
        let mut percent = Gate::default();
        let mut basis_points = Gate::default();

        let script = [
            (0, Some(8_500)),
            (1_000, Some(6_500)),
            (2_000, Some(6_500)),
            (3_000, Some(6_500)),
            (4_000, Some(6_500)),
            (5_000, Some(8_500)),
            (6_000, Some(7_000)),
            (7_000, Some(8_499)),
        ];

        for (now_ms, sample) in script {
            percent.update(now_ms, sample, 85, 65);
            basis_points.update(now_ms, sample, 8_500, 6_500);
            assert_eq!(percent.open(), basis_points.open());
        }
    }
}
