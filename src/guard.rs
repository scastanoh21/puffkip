//! Pure host guard for external builds and sustained pressure.
//!
//! The guard starts clear and only closes on confirmed evidence. External
//! builds close from two observations of the same process identity one to four
//! seconds apart. Sustained pressure closes after five seconds of high CPU or
//! closed memory readings. Each gate recovers independently with ten seconds
//! of positive calm samples; unknown readings, stale gaps and clock regressions
//! never open a closed gate.

const PRESSURE_HIGH_CPU_BP: u64 = 9_000;
const PRESSURE_CALM_CPU_BP: u64 = 6_500;
const PRESSURE_SUSTAIN_MS: u64 = 5_000;
const PRESSURE_RECOVERY_MS: u64 = 10_000;
const PRESSURE_MAX_GAP_MS: u64 = 1_500;

const EXTERNAL_MIN_CONFIRM_MS: u64 = 1_000;
const EXTERNAL_MAX_CONFIRM_MS: u64 = 4_000;
const EXTERNAL_RECOVERY_MS: u64 = 10_000;
const EXTERNAL_MAX_GAP_MS: u64 = 4_000;

/// Tracks two independent guard gates without performing any I/O.
///
/// Process identity is kept private and is never exposed through the API or
/// included in the reported reason.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct Guard {
    external_closed: bool,
    external_last_ms: Option<u64>,
    external_pending: Option<(u32, u64, u64)>,
    external_calm_since: Option<u64>,
    pressure_closed: bool,
    pressure_last_ms: Option<u64>,
    pressure_high_since: Option<u64>,
    pressure_calm_since: Option<u64>,
}

impl Guard {
    /// Feed one host pressure sample at monotonic time `now_ms`.
    ///
    /// `cpu_bp` is CPU busy in basis points (`10_000` is 100%). A sample is
    /// high when CPU is at least `9_000` bp or memory is closed. Sustained high
    /// samples for five seconds close the pressure gate. A closed gate reopens
    /// only after ten seconds of samples with CPU at most `6_500` bp and open
    /// memory. Gaps longer than 1.5 seconds, unknown readings and clock
    /// regressions interrupt the active windows.
    pub fn pressure(&mut self, now_ms: u64, cpu_bp: Option<u64>, memory_closed: Option<bool>) {
        let previous = self.pressure_last_ms;
        let regressed = previous.is_some_and(|last| now_ms < last);
        let fresh = previous.is_none_or(|last| now_ms.saturating_sub(last) <= PRESSURE_MAX_GAP_MS);
        self.pressure_last_ms = Some(now_ms);

        if regressed {
            self.pressure_high_since = None;
            self.pressure_calm_since = None;
            return;
        }

        let high =
            cpu_bp.is_some_and(|bp| bp >= PRESSURE_HIGH_CPU_BP) || memory_closed == Some(true);
        let calm =
            cpu_bp.is_some_and(|bp| bp <= PRESSURE_CALM_CPU_BP) && memory_closed == Some(false);

        if self.pressure_closed {
            self.pressure_high_since = None;
            if !calm {
                self.pressure_calm_since = None;
                return;
            }
            if !fresh {
                self.pressure_calm_since = Some(now_ms);
                return;
            }
            match self.pressure_calm_since {
                None => self.pressure_calm_since = Some(now_ms),
                Some(since) if now_ms - since >= PRESSURE_RECOVERY_MS => {
                    self.pressure_closed = false;
                    self.pressure_calm_since = None;
                }
                Some(_) => {}
            }
            return;
        }

        if high {
            if !fresh {
                self.pressure_high_since = Some(now_ms);
                return;
            }
            match self.pressure_high_since {
                None => self.pressure_high_since = Some(now_ms),
                Some(since) if now_ms - since >= PRESSURE_SUSTAIN_MS => {
                    self.pressure_closed = true;
                    self.pressure_high_since = None;
                    self.pressure_calm_since = None;
                }
                Some(_) => {}
            }
        } else {
            self.pressure_high_since = None;
        }
    }

    /// Feed one external process scan at monotonic time `now_ms`.
    ///
    /// `Some((pid, start))` identifies a process root, `Some((0, 0))` confirms
    /// a clean scan and `None` is an unknown scan. Two readings of the same
    /// identity one to four seconds apart close the external gate. A closed
    /// gate reopens only after ten seconds of clean scans no more than four
    /// seconds apart. Unknown scans, other identities, malformed roots and
    /// clock regressions interrupt the active windows.
    pub fn external(&mut self, now_ms: u64, observed: Option<(u32, u64)>) {
        let previous = self.external_last_ms;
        let regressed = previous.is_some_and(|last| now_ms < last);
        let fresh = previous.is_none_or(|last| now_ms.saturating_sub(last) <= EXTERNAL_MAX_GAP_MS);
        self.external_last_ms = Some(now_ms);

        if regressed {
            self.external_pending = None;
            self.external_calm_since = None;
            return;
        }

        if self.external_closed {
            self.external_pending = None;
            if observed != Some((0, 0)) {
                self.external_calm_since = None;
                return;
            }
            if !fresh {
                self.external_calm_since = Some(now_ms);
                return;
            }
            match self.external_calm_since {
                None => self.external_calm_since = Some(now_ms),
                Some(since) if now_ms - since >= EXTERNAL_RECOVERY_MS => {
                    self.external_closed = false;
                    self.external_calm_since = None;
                }
                Some(_) => {}
            }
            return;
        }

        match observed {
            Some((0, _)) | None => {
                self.external_pending = None;
            }
            Some((pid, start)) => match self.external_pending {
                Some((pending_pid, pending_start, since))
                    if pending_pid == pid && pending_start == start =>
                {
                    let span = now_ms - since;
                    if span > EXTERNAL_MAX_CONFIRM_MS {
                        self.external_pending = Some((pid, start, now_ms));
                    } else if span >= EXTERNAL_MIN_CONFIRM_MS {
                        self.external_closed = true;
                        self.external_pending = None;
                        self.external_calm_since = None;
                    }
                }
                _ => {
                    self.external_pending = Some((pid, start, now_ms));
                }
            },
        }
    }

    /// Count only time between valid observations, never extrapolate from wall time.
    pub fn calm_ms(&self) -> u64 {
        let pair = if self.external_closed {
            (self.external_calm_since, self.external_last_ms)
        } else if self.pressure_closed {
            (self.pressure_calm_since, self.pressure_last_ms)
        } else {
            return 0;
        };
        pair.0
            .zip(pair.1)
            .map_or(0, |(start, last)| last.saturating_sub(start))
    }

    /// Return the active closure reason, if any.
    ///
    /// When both gates are closed, the external build reason takes precedence.
    pub fn reason(&self) -> Option<&'static str> {
        if self.external_closed {
            Some("external_build")
        } else if self.pressure_closed {
            Some("sustained_pressure")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = "external_build";
    const PRESSURE: &str = "sustained_pressure";

    fn close_external_at(guard: &mut Guard, now_ms: u64) {
        guard.external(now_ms - 1_000, Some((7, 9)));
        guard.external(now_ms, Some((7, 9)));
        assert_eq!(guard.reason(), Some(BUILD));
    }

    fn close_pressure_at(guard: &mut Guard, now_ms: u64) {
        let start = now_ms - 5_000;
        let mut sample = start;
        loop {
            guard.pressure(sample, Some(9_000), Some(false));
            if sample == now_ms {
                break;
            }
            sample = (sample + 1_000).min(now_ms);
        }
        assert!(guard.pressure_closed);
        assert_eq!(
            guard.reason(),
            Some(if guard.external_closed {
                BUILD
            } else {
                PRESSURE
            })
        );
    }

    #[test]
    fn default_is_clear_and_unknown_samples_do_not_close() {
        let mut guard = Guard::default();
        assert_eq!(guard.reason(), None);

        for step in 0..10 {
            guard.external(step * 1_000, None);
            guard.pressure(step * 1_000, None, None);
            assert_eq!(guard.reason(), None);
        }

        for step in 0..10 {
            guard.external(step * 5_000, Some((0, 0)));
            assert_eq!(guard.reason(), None);
        }
    }

    #[test]
    fn external_closes_from_same_identity_one_to_four_seconds_apart() {
        let mut guard = Guard::default();
        guard.external(0, Some((42, 7)));
        guard.external(999, Some((42, 7)));
        assert_eq!(guard.reason(), None);
        guard.external(1_000, Some((42, 7)));
        assert_eq!(guard.reason(), Some(BUILD));

        let mut at_max = Guard::default();
        at_max.external(0, Some((1, 2)));
        at_max.external(4_000, Some((1, 2)));
        assert_eq!(at_max.reason(), Some(BUILD));

        let mut too_long = Guard::default();
        too_long.external(0, Some((1, 2)));
        too_long.external(4_001, Some((1, 2)));
        assert_eq!(too_long.reason(), None);
        too_long.external(5_000, Some((1, 2)));
        assert_eq!(too_long.reason(), None);
        too_long.external(5_001, Some((1, 2)));
        assert_eq!(too_long.reason(), Some(BUILD));
    }

    #[test]
    fn repeated_readings_under_one_second_keep_the_first_timestamp() {
        let mut guard = Guard::default();
        guard.external(0, Some((5, 6)));
        guard.external(400, Some((5, 6)));
        guard.external(800, Some((5, 6)));
        guard.external(999, Some((5, 6)));
        assert_eq!(guard.reason(), None);
        guard.external(1_000, Some((5, 6)));
        assert_eq!(guard.reason(), Some(BUILD));
    }

    #[test]
    fn external_identity_change_resets_confirmation() {
        let mut guard = Guard::default();
        guard.external(0, Some((10, 1)));
        guard.external(1_000, Some((11, 1)));
        assert_eq!(guard.reason(), None);
        guard.external(1_999, Some((11, 1)));
        assert_eq!(guard.reason(), None);
        guard.external(2_000, Some((11, 1)));
        assert_eq!(guard.reason(), Some(BUILD));

        let mut start_change = Guard::default();
        start_change.external(0, Some((10, 1)));
        start_change.external(1_000, Some((10, 2)));
        assert_eq!(start_change.reason(), None);
        start_change.external(2_000, Some((10, 1)));
        assert_eq!(start_change.reason(), None);
        start_change.external(3_000, Some((10, 1)));
        assert_eq!(start_change.reason(), Some(BUILD));
    }

    #[test]
    fn clean_unknown_and_malformed_scans_reset_external_confirmation() {
        let mut clean = Guard::default();
        clean.external(0, Some((3, 4)));
        clean.external(1_000, Some((0, 0)));
        assert_eq!(clean.reason(), None);
        clean.external(2_000, Some((3, 4)));
        assert_eq!(clean.reason(), None);
        clean.external(3_000, Some((3, 4)));
        assert_eq!(clean.reason(), Some(BUILD));

        let mut unknown = Guard::default();
        unknown.external(0, Some((3, 4)));
        unknown.external(1_000, None);
        unknown.external(2_000, Some((3, 4)));
        assert_eq!(unknown.reason(), None);
        unknown.external(2_999, Some((3, 4)));
        assert_eq!(unknown.reason(), None);
        unknown.external(3_000, Some((3, 4)));
        assert_eq!(unknown.reason(), Some(BUILD));

        let mut malformed = Guard::default();
        malformed.external(0, Some((3, 4)));
        malformed.external(500, Some((0, 99)));
        malformed.external(1_000, Some((3, 4)));
        assert_eq!(malformed.reason(), None);
        malformed.external(1_500, Some((3, 4)));
        assert_eq!(malformed.reason(), None);
        malformed.external(2_000, Some((3, 4)));
        assert_eq!(malformed.reason(), Some(BUILD));
    }

    #[test]
    fn external_recovery_requires_ten_seconds_of_clean_scans() {
        let mut guard = Guard::default();
        close_external_at(&mut guard, 1_000);

        guard.external(1_000, Some((0, 0)));
        guard.external(5_000, Some((0, 0)));
        guard.external(9_000, Some((0, 0)));
        guard.external(10_999, Some((0, 0)));
        assert_eq!(guard.reason(), Some(BUILD));
        guard.external(11_000, Some((0, 0)));
        assert_eq!(guard.reason(), None);
    }

    #[test]
    fn external_recovery_gap_over_four_seconds_restarts_window() {
        let mut guard = Guard::default();
        close_external_at(&mut guard, 1_000);

        guard.external(1_000, Some((0, 0)));
        guard.external(5_000, Some((0, 0)));
        guard.external(9_000, Some((0, 0)));
        guard.external(13_001, Some((0, 0)));
        assert_eq!(guard.reason(), Some(BUILD));

        guard.external(17_000, Some((0, 0)));
        guard.external(20_000, Some((0, 0)));
        guard.external(23_000, Some((0, 0)));
        assert_eq!(guard.reason(), Some(BUILD));
        guard.external(23_001, Some((0, 0)));
        assert_eq!(guard.reason(), None);
    }

    #[test]
    fn external_recovery_is_interrupted_by_unknown_or_identity() {
        let mut unknown = Guard::default();
        close_external_at(&mut unknown, 1_000);
        unknown.external(1_000, Some((0, 0)));
        unknown.external(5_000, Some((0, 0)));
        unknown.external(6_000, None);
        assert_eq!(unknown.reason(), Some(BUILD));
        unknown.external(7_000, Some((0, 0)));
        unknown.external(11_000, Some((0, 0)));
        unknown.external(15_000, Some((0, 0)));
        unknown.external(16_999, Some((0, 0)));
        assert_eq!(unknown.reason(), Some(BUILD));
        unknown.external(17_000, Some((0, 0)));
        assert_eq!(unknown.reason(), None);

        let mut identity = Guard::default();
        close_external_at(&mut identity, 1_000);
        identity.external(1_000, Some((0, 0)));
        identity.external(5_000, Some((0, 0)));
        identity.external(6_000, Some((8, 9)));
        assert_eq!(identity.reason(), Some(BUILD));
        identity.external(7_000, Some((0, 0)));
        identity.external(11_000, Some((0, 0)));
        identity.external(15_000, Some((0, 0)));
        identity.external(16_999, Some((0, 0)));
        assert_eq!(identity.reason(), Some(BUILD));
        identity.external(17_000, Some((0, 0)));
        assert_eq!(identity.reason(), None);
    }

    #[test]
    fn external_clock_regression_resets_confirmation_and_never_reopens() {
        let mut opening = Guard::default();
        opening.external(5_000, Some((9, 1)));
        opening.external(4_000, Some((9, 1)));
        assert_eq!(opening.reason(), None);
        opening.external(5_000, Some((9, 1)));
        assert_eq!(opening.reason(), None);
        opening.external(5_999, Some((9, 1)));
        assert_eq!(opening.reason(), None);
        opening.external(6_000, Some((9, 1)));
        assert_eq!(opening.reason(), Some(BUILD));

        let mut closed = Guard::default();
        close_external_at(&mut closed, 5_000);
        for time in [6_000, 7_500, 9_000, 10_500, 12_000, 13_500, 15_000, 15_999] {
            closed.external(time, Some((0, 0)));
        }
        assert_eq!(closed.reason(), Some(BUILD));

        closed.external(7_000, Some((0, 0)));
        assert_eq!(closed.reason(), Some(BUILD));
        closed.external(7_001, Some((0, 0)));
        closed.external(11_000, Some((0, 0)));
        closed.external(15_000, Some((0, 0)));
        closed.external(17_000, Some((0, 0)));
        assert_eq!(closed.reason(), Some(BUILD));
        closed.external(17_001, Some((0, 0)));
        assert_eq!(closed.reason(), None);
    }

    #[test]
    fn pressure_closes_after_five_seconds_of_sustained_high_cpu() {
        let mut guard = Guard::default();
        for time in [0, 1_000, 2_000, 3_000, 4_000, 4_999] {
            guard.pressure(time, Some(9_000), Some(false));
            assert_eq!(guard.reason(), None);
        }
        guard.pressure(5_000, Some(9_000), Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));

        let mut below = Guard::default();
        for step in 0..=20 {
            below.pressure(step * 500, Some(8_999), Some(false));
            assert_eq!(below.reason(), None);
        }
    }

    #[test]
    fn pressure_closes_from_memory_or_mixed_sustained_signals() {
        let mut memory = Guard::default();
        for time in [0, 1_000, 2_000, 3_000, 4_000] {
            memory.pressure(time, None, Some(true));
            assert_eq!(memory.reason(), None);
        }
        memory.pressure(5_000, None, Some(true));
        assert_eq!(memory.reason(), Some(PRESSURE));

        let mut mixed = Guard::default();
        mixed.pressure(0, Some(9_000), None);
        mixed.pressure(1_000, None, Some(true));
        mixed.pressure(2_000, Some(9_500), Some(false));
        mixed.pressure(3_000, Some(1_000), Some(true));
        mixed.pressure(4_000, Some(9_000), Some(false));
        assert_eq!(mixed.reason(), None);
        mixed.pressure(5_000, Some(9_000), None);
        assert_eq!(mixed.reason(), Some(PRESSURE));
    }

    #[test]
    fn pressure_gap_over_1500_ms_interrupts_sustained_window() {
        let mut guard = Guard::default();
        guard.pressure(0, Some(9_000), Some(false));
        guard.pressure(1_500, Some(9_000), Some(false));
        guard.pressure(3_000, Some(9_000), Some(false));
        assert_eq!(guard.reason(), None);

        guard.pressure(4_501, Some(9_000), Some(false));
        assert_eq!(guard.reason(), None);
        guard.pressure(6_000, Some(9_000), Some(false));
        guard.pressure(7_500, Some(9_000), Some(false));
        guard.pressure(9_000, Some(9_000), Some(false));
        assert_eq!(guard.reason(), None);
        guard.pressure(9_501, Some(9_000), Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));

        let mut boundary = Guard::default();
        for time in [0, 1_500, 3_000, 4_500] {
            boundary.pressure(time, Some(9_000), Some(false));
            assert_eq!(boundary.reason(), None);
        }
        boundary.pressure(6_000, Some(9_000), Some(false));
        assert_eq!(boundary.reason(), Some(PRESSURE));
    }

    #[test]
    fn non_high_and_unknown_samples_interrupt_sustained_window() {
        let mut guard = Guard::default();
        guard.pressure(0, Some(9_000), Some(false));
        guard.pressure(1_000, Some(9_000), Some(false));
        guard.pressure(2_000, None, Some(false));
        guard.pressure(3_000, Some(9_000), Some(false));
        guard.pressure(4_000, Some(9_000), Some(false));
        guard.pressure(5_000, Some(7_000), Some(false));
        guard.pressure(6_000, Some(9_000), Some(false));
        guard.pressure(7_000, Some(9_000), Some(false));
        guard.pressure(8_000, Some(9_000), Some(false));
        guard.pressure(9_000, Some(9_000), Some(false));
        guard.pressure(10_000, Some(9_000), Some(false));
        assert_eq!(guard.reason(), None);
        guard.pressure(11_000, Some(9_000), Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));

        let mut unknown = Guard::default();
        unknown.pressure(0, None, Some(true));
        unknown.pressure(1_000, None, Some(true));
        unknown.pressure(2_000, None, None);
        unknown.pressure(3_000, None, Some(true));
        unknown.pressure(4_000, None, Some(true));
        unknown.pressure(5_000, None, Some(true));
        unknown.pressure(6_000, None, Some(true));
        unknown.pressure(7_000, None, Some(true));
        assert_eq!(unknown.reason(), None);
        unknown.pressure(8_000, None, Some(true));
        assert_eq!(unknown.reason(), Some(PRESSURE));
    }

    #[test]
    fn pressure_recovery_requires_ten_seconds_of_calm_samples() {
        let mut guard = Guard::default();
        close_pressure_at(&mut guard, 5_000);

        for time in [6_000, 7_500, 9_000, 10_500, 12_000, 13_500, 15_000, 15_999] {
            guard.pressure(time, Some(6_500), Some(false));
            assert_eq!(guard.reason(), Some(PRESSURE));
        }
        guard.pressure(16_000, Some(6_500), Some(false));
        assert_eq!(guard.reason(), None);
    }

    #[test]
    fn pressure_recovery_is_interrupted_by_mid_unknown_and_memory() {
        let mut guard = Guard::default();
        close_pressure_at(&mut guard, 5_000);

        guard.pressure(6_000, Some(6_000), Some(false));
        guard.pressure(7_500, Some(6_000), Some(false));
        guard.pressure(9_000, Some(6_501), Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));
        guard.pressure(10_500, Some(6_000), Some(false));
        guard.pressure(12_000, Some(6_000), Some(false));
        guard.pressure(13_500, None, Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));
        guard.pressure(15_000, Some(6_000), Some(false));
        guard.pressure(16_500, Some(6_000), Some(false));
        guard.pressure(18_000, Some(6_000), Some(true));
        assert_eq!(guard.reason(), Some(PRESSURE));
        guard.pressure(19_500, Some(6_000), Some(false));
        guard.pressure(21_000, Some(6_000), Some(false));
        guard.pressure(22_500, Some(6_000), Some(false));
        guard.pressure(24_000, Some(6_000), Some(false));
        guard.pressure(25_500, Some(6_000), Some(false));
        guard.pressure(27_000, Some(6_000), Some(false));
        guard.pressure(28_500, Some(6_000), Some(false));
        guard.pressure(29_499, Some(6_000), Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));
        guard.pressure(29_500, Some(6_000), Some(false));
        assert_eq!(guard.reason(), None);
    }

    #[test]
    fn pressure_recovery_gap_over_1500_ms_restarts_window() {
        let mut guard = Guard::default();
        close_pressure_at(&mut guard, 5_000);

        guard.pressure(6_000, Some(6_000), Some(false));
        guard.pressure(7_500, Some(6_000), Some(false));
        guard.pressure(9_000, Some(6_000), Some(false));
        guard.pressure(10_501, Some(6_000), Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));
        guard.pressure(12_000, Some(6_000), Some(false));
        guard.pressure(13_500, Some(6_000), Some(false));
        guard.pressure(15_000, Some(6_000), Some(false));
        guard.pressure(16_500, Some(6_000), Some(false));
        guard.pressure(18_000, Some(6_000), Some(false));
        guard.pressure(19_500, Some(6_000), Some(false));
        guard.pressure(20_500, Some(6_000), Some(false));
        assert_eq!(guard.reason(), Some(PRESSURE));
        guard.pressure(20_501, Some(6_000), Some(false));
        assert_eq!(guard.reason(), None);
    }

    #[test]
    fn pressure_clock_regression_resets_windows_and_never_reopens() {
        let mut opening = Guard::default();
        opening.pressure(5_000, Some(9_000), Some(false));
        opening.pressure(4_000, Some(9_000), Some(false));
        assert_eq!(opening.reason(), None);
        opening.pressure(5_000, Some(9_000), Some(false));
        opening.pressure(6_000, Some(9_000), Some(false));
        opening.pressure(7_000, Some(9_000), Some(false));
        opening.pressure(8_000, Some(9_000), Some(false));
        opening.pressure(9_000, Some(9_000), Some(false));
        assert_eq!(opening.reason(), None);
        opening.pressure(10_000, Some(9_000), Some(false));
        assert_eq!(opening.reason(), Some(PRESSURE));

        let mut closed = Guard::default();
        close_pressure_at(&mut closed, 5_000);
        for time in [6_000, 7_500, 9_000, 10_500, 12_000, 13_500, 15_000, 15_999] {
            closed.pressure(time, Some(6_000), Some(false));
        }
        assert_eq!(closed.reason(), Some(PRESSURE));

        closed.pressure(7_000, Some(6_000), Some(false));
        assert_eq!(closed.reason(), Some(PRESSURE));
        closed.pressure(7_001, Some(6_000), Some(false));
        closed.pressure(8_500, Some(6_000), Some(false));
        closed.pressure(10_000, Some(6_000), Some(false));
        closed.pressure(11_500, Some(6_000), Some(false));
        closed.pressure(13_000, Some(6_000), Some(false));
        closed.pressure(14_500, Some(6_000), Some(false));
        closed.pressure(16_000, Some(6_000), Some(false));
        closed.pressure(17_000, Some(6_000), Some(false));
        assert_eq!(closed.reason(), Some(PRESSURE));
        closed.pressure(17_001, Some(6_000), Some(false));
        assert_eq!(closed.reason(), None);
    }

    #[test]
    fn gates_recover_independently_and_external_reason_takes_precedence() {
        let mut guard = Guard::default();
        close_external_at(&mut guard, 1_000);
        close_pressure_at(&mut guard, 5_000);
        assert_eq!(guard.reason(), Some(BUILD));

        for time in [1_000, 4_000, 7_000, 10_000] {
            guard.external(time, Some((0, 0)));
            assert_eq!(guard.reason(), Some(BUILD));
        }
        guard.external(11_000, Some((0, 0)));
        assert_eq!(guard.reason(), Some(PRESSURE));

        guard.pressure(12_000, Some(6_000), Some(false));
        for time in [13_500, 15_000, 16_500, 18_000, 19_500, 21_000, 21_999] {
            guard.pressure(time, Some(6_000), Some(false));
            assert_eq!(guard.reason(), Some(PRESSURE));
        }
        guard.pressure(22_000, Some(6_000), Some(false));
        assert_eq!(guard.reason(), None);
    }

    #[test]
    fn pressure_calm_does_not_recover_external_gate() {
        let mut guard = Guard::default();
        close_external_at(&mut guard, 1_000);

        for time in [1_000, 2_500, 4_000, 5_500, 7_000, 8_500, 10_000, 10_999] {
            guard.pressure(time, Some(3_000), Some(false));
            assert_eq!(guard.reason(), Some(BUILD));
        }
        guard.pressure(11_000, Some(3_000), Some(false));
        assert_eq!(guard.reason(), Some(BUILD));

        guard.external(12_000, Some((0, 0)));
        guard.external(16_000, Some((0, 0)));
        guard.external(20_000, Some((0, 0)));
        guard.external(21_999, Some((0, 0)));
        assert_eq!(guard.reason(), Some(BUILD));
        guard.external(22_000, Some((0, 0)));
        assert_eq!(guard.reason(), None);
    }
}
