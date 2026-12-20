//! Pure early-evidence reservation seeding for automatic project reduction.
//!
//! Gating to automatic project `Reduce` mode, including the `initial < fixed`
//! precondition, remains with the caller. This module only computes the seeded
//! bytes and a stable reason from retained local and host samples.
//!
//! Reasons:
//! * `hardware_initial`: the hardware initial reservation dominates.
//! * `host_peak_floor`: the largest retained host peak plus 25% dominates.
//! * `local_peak_floor`: the largest retained local peak plus 50% dominates.
//! * `untrusted_fixed_floor`: an unusable local sample restores at least `fixed`.
//! * With ten or more local samples, the reasons from
//!   [`super::reduction::evaluate`] are returned unchanged.

use super::model::Sample;
use super::reduction::evaluate;

const REDUCTION_SAMPLES: usize = 10;
const HOST_FLOOR_TRUSTED: usize = 3;
const MIN_READINGS: u32 = 3;
const MIN_DURATION_MS: u64 = 1_000;

/// Seed a project reservation from hardware initial, host history and local evidence.
pub(super) fn seed(
    local: &[Sample],
    host: &[Sample],
    initial: u64,
    fixed: u64,
) -> (u64, &'static str) {
    if local.len() >= REDUCTION_SAMPLES {
        let advice = evaluate(local, fixed);
        return (advice.bytes, advice.reason);
    }

    if local.is_empty() {
        let host_floor = max_peak(host).map(with_quarter_margin).unwrap_or(0);
        return if host_floor > initial {
            (host_floor, "host_peak_floor")
        } else {
            (initial, "hardware_initial")
        };
    }

    let trusted = local.iter().filter(|sample| is_trusted(sample)).count();
    let has_untrusted = trusted < local.len();
    let local_floor = max_peak(local).map(with_half_margin).unwrap_or(0);
    let host_floor = if trusted < HOST_FLOOR_TRUSTED {
        max_peak(host).map(with_quarter_margin).unwrap_or(0)
    } else {
        0
    };

    let mut bytes = initial;
    let mut reason = "hardware_initial";
    if local_floor > bytes {
        bytes = local_floor;
        reason = "local_peak_floor";
    }
    if host_floor > bytes {
        bytes = host_floor;
        reason = "host_peak_floor";
    }
    if has_untrusted && fixed >= bytes {
        bytes = fixed;
        reason = "untrusted_fixed_floor";
    }
    (bytes, reason)
}

fn is_trusted(sample: &Sample) -> bool {
    sample.success
        && sample.complete
        && sample.duration_ms >= MIN_DURATION_MS
        && sample.readings >= MIN_READINGS
        && matches!(sample.peak_bytes, Some(peak) if peak > 0)
}

fn max_peak(samples: &[Sample]) -> Option<u64> {
    samples.iter().filter_map(|sample| sample.peak_bytes).max()
}

fn with_half_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(2))
}

fn with_quarter_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(4))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(peak: u64) -> Sample {
        Sample {
            peak_bytes: Some(peak),
            duration_ms: MIN_DURATION_MS,
            readings: MIN_READINGS,
            complete: true,
            success: true,
        }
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
        };
        assert_eq!(
            seed(&[], &[failed], 1_000, fixed),
            (5_000, "host_peak_floor")
        );
        let missing = Sample {
            peak_bytes: None,
            ..failed
        };
        assert_eq!(
            seed(&[], &[missing], 1_000, fixed),
            (1_000, "hardware_initial")
        );
        assert!(seed(&[], &[], 1_000, fixed).0 < fixed);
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
        let near = clean(u64::MAX - 1);
        assert_eq!(
            seed(&[near], &[], u64::MAX - 2, u64::MAX),
            (u64::MAX, "local_peak_floor")
        );
    }

    #[test]
    fn early_local_evidence_keeps_initial_and_local_peak_margin() {
        let fixed = 10_000;
        assert_eq!(
            seed(&[clean(100)], &[], 1_000, fixed),
            (1_000, "hardware_initial")
        );
        // 1_000 + ceil(1_000 / 2) = 1_500.
        assert_eq!(
            seed(&[clean(1_000)], &[], 1_000, fixed),
            (1_500, "local_peak_floor")
        );
        // 800 + ceil(800 / 2) = 1_200.
        assert_eq!(
            seed(&[clean(600), clean(800)], &[], 1_000, fixed),
            (1_200, "local_peak_floor")
        );
        // Clean early evidence may stay below fixed without inventing samples.
        let three = vec![clean(100); 3];
        let early = seed(&three, &[], 1_000, fixed);
        assert_eq!(early, (1_000, "hardware_initial"));
        assert!(early.0 < fixed);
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
        for count in 3..=9 {
            let local = vec![clean(100); count];
            assert_eq!(
                seed(&local, &host, 1_000, fixed),
                (1_000, "hardware_initial")
            );
        }
        let strong_local = vec![clean(4_000); 3];
        assert_eq!(
            seed(&strong_local, &host, 1_000, fixed),
            (6_000, "local_peak_floor")
        );
        let local = vec![clean(100)];
        assert_eq!(
            seed(&local, &host, 6_000, fixed),
            (6_000, "hardware_initial")
        );
    }

    #[test]
    fn any_untrusted_local_sample_restores_at_least_fixed() {
        let fixed = 50_000;
        let valid = clean(100);
        let invalid = [
            Sample {
                success: false,
                ..valid
            },
            Sample {
                complete: false,
                ..valid
            },
            Sample {
                duration_ms: 999,
                ..valid
            },
            Sample {
                readings: 2,
                ..valid
            },
            Sample {
                peak_bytes: None,
                ..valid
            },
            Sample {
                peak_bytes: Some(0),
                ..valid
            },
        ];
        for bad in invalid {
            assert_eq!(
                seed(&[bad], &[], 1_000, fixed),
                (fixed, "untrusted_fixed_floor")
            );
            assert_eq!(
                seed(&[clean(100), bad], &[], 1_000, fixed),
                (fixed, "untrusted_fixed_floor")
            );
            let mut four_trusted = vec![clean(100); 4];
            four_trusted.push(bad);
            assert_eq!(
                seed(&four_trusted, &[], 1_000, fixed),
                (fixed, "untrusted_fixed_floor")
            );
        }

        // Boundary values remain trusted and do not force fixed.
        let boundary = Sample {
            peak_bytes: Some(100),
            duration_ms: MIN_DURATION_MS,
            readings: MIN_READINGS,
            complete: true,
            success: true,
        };
        let result = seed(&[boundary], &[], 1_000, fixed);
        assert_eq!(result, (1_000, "hardware_initial"));
        assert!(result.0 < fixed);

        // A higher untrusted local peak still reserves its own margin.
        let bad_high = Sample {
            complete: false,
            ..clean(40_000)
        };
        assert_eq!(
            seed(&[bad_high], &[], 1_000, fixed),
            (60_000, "local_peak_floor")
        );

        // A higher host floor still protects an untrusted local sample.
        assert_eq!(
            seed(&[bad_high], &[clean(100_000)], 1_000, fixed),
            (125_000, "host_peak_floor")
        );
    }

    #[test]
    fn ten_or_more_local_samples_delegate_to_reduction() {
        let fixed = 1_000;
        let ten = vec![clean(100); 10];
        let advice = evaluate(&ten, fixed);
        assert_eq!(advice.bytes, 950);
        assert_eq!(advice.reason, "reduced");
        assert_eq!(
            seed(&ten, &[clean(9_000)], 100, fixed),
            (advice.bytes, advice.reason)
        );

        let mut eleven = ten.clone();
        eleven.push(clean(100));
        let advice = evaluate(&eleven, fixed);
        assert_eq!(
            seed(&eleven, &[], 100, fixed),
            (advice.bytes, advice.reason)
        );

        let mut rebound = ten;
        rebound.push(Sample {
            success: false,
            ..clean(100)
        });
        let advice = evaluate(&rebound, fixed);
        assert_eq!(advice.reason, "rebound");
        assert_eq!(
            seed(&rebound, &[], 100, fixed),
            (advice.bytes, advice.reason)
        );
        assert_eq!(seed(&rebound, &[], 100, fixed), (1_000, "rebound"));
    }
}
