//! Pure hold timer for a single grant under mild macOS pressure.
//!
//! The timer runs only while a fresh sample reports mild closed pressure and
//! nothing is active, offered, starting or uncertain. Any other state, stale
//! sample, missing tick or clock regression restarts the ten-second window.

const FRESH_MS: u64 = 1_500;
const STABLE_MS: u64 = 10_000;

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MildPressure {
    last_ms: Option<u64>,
    stable_since_ms: Option<u64>,
    ready: bool,
}

impl MildPressure {
    /// Feed one sampler tick. Returns whether one idle grant may ignore mild
    /// pressure now.
    pub(crate) fn update(
        &mut self,
        now_ms: u64,
        sample: Option<crate::policy::Sample>,
        idle: bool,
    ) -> bool {
        let continuous = self
            .last_ms
            .is_none_or(|last| now_ms >= last && now_ms - last <= FRESH_MS);
        self.last_ms = Some(now_ms);
        let fresh =
            sample.is_some_and(|s| s.measured_ms <= now_ms && now_ms - s.measured_ms <= FRESH_MS);
        let mild = idle && fresh && sample.is_some_and(|s| s.pressure_closed && s.pressure_mild);
        if !continuous || !mild {
            self.reset();
            return false;
        }
        let since = *self.stable_since_ms.get_or_insert(now_ms);
        self.ready = now_ms.saturating_sub(since) >= STABLE_MS;
        self.ready
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready
    }

    pub(crate) fn reset(&mut self) {
        self.stable_since_ms = None;
        self.ready = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Sample;

    fn sample(measured_ms: u64, closed: bool, mild: bool) -> Sample {
        Sample {
            measured_ms,
            total: 10_000,
            available: 5_000,
            ancestor_free: None,
            pressure_closed: closed,
            pressure_mild: mild,
        }
    }

    fn mild(now_ms: u64) -> Option<Sample> {
        Some(sample(now_ms, true, true))
    }

    #[test]
    fn requires_ten_seconds_of_continuous_fresh_mild_idle_samples() {
        let mut gate = MildPressure::default();
        for t in (0..=9_500).step_by(500) {
            assert!(!gate.update(t, mild(t), true), "early at {t}");
        }
        assert!(!gate.ready());
        assert!(gate.update(10_000, mild(10_000), true));
        assert!(gate.ready());
    }

    #[test]
    fn interruptions_restart_the_window() {
        let cases: [(&str, Option<Sample>, bool); 4] = [
            ("open pressure", Some(sample(2_000, false, false)), true),
            ("not mild", Some(sample(2_000, true, false)), true),
            ("missing sample", None, true),
            ("busy", mild(2_000), false),
        ];
        for (name, sample, idle) in cases {
            let mut gate = MildPressure::default();
            for t in [0, 500, 1_000, 1_500] {
                assert!(!gate.update(t, mild(t), true), "{name} early at {t}");
            }
            assert!(!gate.update(2_000, sample, idle), "{name} must interrupt");
            assert!(!gate.ready(), "{name} ready after interruption");
            for t in (2_500..=11_500).step_by(500) {
                assert!(!gate.update(t, mild(t), true), "{name} early at {t}");
            }
            assert!(
                !gate.update(12_000, mild(12_000), true),
                "{name} early at 12000"
            );
            assert!(
                gate.update(12_500, mild(12_500), true),
                "{name} must restart after ten seconds"
            );
        }
    }

    #[test]
    fn stale_samples_gaps_and_clock_regressions_reset() {
        let mut gate = MildPressure::default();
        assert!(!gate.update(0, mild(0), true));
        assert!(!gate.update(500, mild(500), true));
        assert!(!gate.update(1_000, mild(1_000), true));
        // A sample older than the freshness limit cannot contribute.
        assert!(!gate.update(1_501, Some(sample(0, true, true)), true));
        assert!(!gate.ready());
        for t in (2_000..=11_000).step_by(500) {
            assert!(!gate.update(t, mild(t), true), "early at {t}");
        }
        assert!(!gate.update(11_500, mild(11_500), true));
        assert!(gate.update(12_000, mild(12_000), true));

        let mut gap = MildPressure::default();
        assert!(!gap.update(0, mild(0), true));
        assert!(!gap.update(500, mild(500), true));
        // A tick gap longer than the freshness limit breaks continuity.
        assert!(!gap.update(2_001, mild(2_001), true));
        assert!(!gap.ready());
        for t in (2_500..=11_500).step_by(500) {
            assert!(!gap.update(t, mild(t), true), "early at {t}");
        }
        assert!(!gap.update(12_000, mild(12_000), true));
        assert!(gap.update(12_500, mild(12_500), true));

        let mut regressed = MildPressure::default();
        assert!(!regressed.update(1_000, mild(1_000), true));
        assert!(!regressed.update(500, mild(500), true));
        assert!(!regressed.ready());
    }

    #[test]
    fn reset_clears_ready_state() {
        let mut gate = MildPressure::default();
        for t in (0..=10_000).step_by(500) {
            gate.update(t, mild(t), true);
        }
        assert!(gate.ready());
        gate.reset();
        assert!(!gate.ready());
    }
}
