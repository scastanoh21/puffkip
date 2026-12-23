//! Pure early-evidence reservation seeding for automatic project reduction.
//!
//! Covers cold start and early local evidence (`< 3` trailing trusted local
//! samples). Fast or incomplete successful runs (`exit == 0`) are treated as
//! insufficient samples (no-op) rather than rebounding to `fixed`, and so are
//! fully measured failures. Other failures rebound to at least `fixed`.
//! Persistent project and host high-water floors protect against spikes even
//! after older rows roll out of the 32-sample window.

use super::model::Sample;
use super::reduction::{
    is_rebound, is_trusted, round_up_step, with_half_margin, with_quarter_margin,
};

const HOST_FLOOR_TRUSTED: usize = 3;

/// Seed a project reservation during early local evidence (`< 3` trusted runs).
pub(super) fn seed_with_high_water(
    local: &[Sample],
    host: &[Sample],
    initial: u64,
    fixed: u64,
    host_high_water: u64,
    project_high_water: u64,
) -> (u64, &'static str) {
    let initial = initial.min(fixed);
    let trusted = local.iter().filter(|sample| is_trusted(sample)).count();
    let has_failure = local.iter().any(is_rebound);

    let local_peak = max_peak(local);
    let local_floor = local_peak
        .map(with_half_margin)
        .map(|b| round_up_step(b, fixed))
        .unwrap_or(0);
    let project_hw_floor = round_up_step(project_high_water, fixed);
    let host_floor = if trusted < HOST_FLOOR_TRUSTED {
        let host_retained = max_peak(host).map(with_quarter_margin).unwrap_or(0);
        round_up_step(host_retained.max(host_high_water), fixed)
    } else {
        0
    };

    let (mut bytes, mut reason) = if has_failure {
        (fixed, "rebound")
    } else if initial < fixed {
        (initial, "hardware_initial")
    } else if local.is_empty() {
        (fixed, "no_samples")
    } else {
        (fixed, "warming")
    };

    for (floor, label) in [
        (project_hw_floor, "high_water_floor"),
        (local_floor, "local_peak_floor"),
        (host_floor, "host_peak_floor"),
    ] {
        if floor > bytes {
            bytes = floor;
            reason = label;
        }
    }
    (bytes, reason)
}

fn max_peak(samples: &[Sample]) -> Option<u64> {
    samples
        .iter()
        .filter_map(|sample| sample.peak_bytes.filter(|peak| *peak > 0))
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learning::reduction::{MIN_DURATION_MS, MIN_READINGS};

    fn clean(peak: u64) -> Sample {
        Sample {
            peak_bytes: Some(peak),
            duration_ms: MIN_DURATION_MS,
            readings: MIN_READINGS,
            complete: true,
            success: true,
            exited: false,
        }
    }

    fn seed(local: &[Sample], host: &[Sample], initial: u64, fixed: u64) -> (u64, &'static str) {
        seed_with_high_water(local, host, initial, fixed, 0, 0)
    }

    #[test]
    fn empty_local_uses_initial_and_host_peak_floor() {
        let fixed = 5_000;
        assert_eq!(seed(&[], &[], 1_000, fixed), (1_000, "hardware_initial"));
        assert_eq!(
            seed(&[], &[clean(200), clean(400)], 1_000, fixed),
            (1_000, "hardware_initial")
        );
        // 900 + ceil(900 / 4) = 1_125.
        assert_eq!(
            seed(&[], &[clean(900)], 1_000, fixed),
            (1_125, "host_peak_floor")
        );
        // Failed host rows still contribute their retained peak.
        let failed = Sample {
            peak_bytes: Some(4_000),
            duration_ms: 100,
            readings: 0,
            complete: false,
            success: false,
            exited: false,
        };
        assert_eq!(
            seed(&[], &[failed], 1_000, fixed),
            (5_000, "host_peak_floor")
        );
        // Persistent host high_water protects even after host rows roll out.
        assert_eq!(
            seed_with_high_water(&[], &[], 1_000, fixed, 3_500, 0),
            (3_500, "host_peak_floor")
        );
        // Persistent project high_water protects even when local rows are empty.
        assert_eq!(
            seed_with_high_water(&[], &[], 1_000, fixed, 0, 2_500),
            (2_500, "high_water_floor")
        );
    }

    #[test]
    fn margins_round_up_and_saturate() {
        assert_eq!(seed(&[], &[clean(1)], 0, 100), (2, "host_peak_floor"));
        assert_eq!(seed(&[], &[clean(5)], 0, 100), (7, "host_peak_floor"));
        assert_eq!(seed(&[clean(1)], &[], 0, 100), (2, "local_peak_floor"));
        assert_eq!(seed(&[clean(3)], &[], 0, 100), (5, "local_peak_floor"));

        let max = clean(u64::MAX);
        assert_eq!(
            seed(&[], &[max], 0, u64::MAX),
            (u64::MAX, "host_peak_floor")
        );
        assert_eq!(
            seed(&[max], &[], 0, u64::MAX),
            (u64::MAX, "local_peak_floor")
        );
    }

    #[test]
    fn fast_clean_samples_are_noop_while_failures_rebound() {
        let fixed = 50_000;
        let fast_cases = [
            Sample {
                complete: false,
                ..clean(100)
            },
            Sample {
                duration_ms: 999,
                ..clean(100)
            },
            Sample {
                readings: 2,
                ..clean(100)
            },
            Sample {
                peak_bytes: None,
                ..clean(100)
            },
            Sample {
                peak_bytes: Some(0),
                ..clean(100)
            },
        ];
        for fast in fast_cases {
            assert_eq!(
                seed(&[fast], &[], 1_000, fixed),
                (1_000, "hardware_initial")
            );
            assert_eq!(
                seed(&[clean(100), fast], &[], 1_000, fixed),
                (1_000, "hardware_initial")
            );
        }

        // A fully measured failure, such as a red test, is a no-op as well.
        let red = Sample {
            success: false,
            exited: true,
            ..clean(100)
        };
        assert_eq!(
            seed(&[clean(100), red], &[], 1_000, fixed),
            (1_000, "hardware_initial")
        );
        // A failure cut short rebounds to fixed.
        let failed = Sample {
            exited: false,
            ..red
        };
        assert_eq!(seed(&[failed], &[], 1_000, fixed), (fixed, "rebound"));
        assert_eq!(
            seed(&[clean(100), failed], &[], 1_000, fixed),
            (fixed, "rebound")
        );

        // A high peak on a fast or failed sample still reserves its own margin.
        let high_fast = Sample {
            complete: false,
            duration_ms: 400,
            readings: 1,
            ..clean(40_000)
        };
        assert_eq!(
            seed(&[high_fast], &[], 1_000, fixed),
            (60_000, "local_peak_floor")
        );
    }

    #[test]
    fn host_peak_floor_applies_until_three_trusted_local_samples() {
        let fixed = 10_000;
        let host = vec![clean(4_000)]; // 4_000 + ceil(4_000 / 4) = 5_000.
        for count in 1..=2 {
            let local = vec![clean(100); count];
            assert_eq!(
                seed(&local, &host, 1_000, fixed),
                (5_000, "host_peak_floor")
            );
        }
        let three = vec![clean(100); 3];
        assert_eq!(
            seed(&three, &host, 1_000, fixed),
            (1_000, "hardware_initial")
        );
    }
}
