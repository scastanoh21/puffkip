//! Evidence-based reservation sizing and monotonic reduction for `Reduce` mode.
//!
//! Pure evaluation over the retained sample window plus persistent high-water
//! marks. No persistence, CLI or host-global state lives here.

use super::{Work, bootstrap, model::Sample};
use serde::Serialize;

pub(super) const MIN_READINGS: u32 = 3;
pub(super) const MIN_DURATION_MS: u64 = 1_000;
const HOST_FLOOR_TRUSTED: usize = 3;
pub(super) const GLIDE_START_STREAK: usize = 5;
pub(super) const CONVERGED_STREAK: usize = 10;
const MIB: u64 = 1 << 20;
const STEP_BYTES: u64 = 256 * MIB;
/// Stable glide requires `max <= 1.15 * min` across the trailing peaks.
const SPREAD_SCALE: u128 = 100;
const SPREAD_LIMIT_PERCENT: u128 = 115;
/// Tight, contiguous stable streaks advance glide progress twice as fast.
const STABLE_GLIDE_ACCELERATION: u128 = 2;

/// Context for evaluating project-scoped automatic sizing.
#[derive(Clone, Copy, Debug)]
pub(super) struct Context {
    pub work: Work,
    pub fixed: u64,
    pub initial: u64,
    pub project_high_water: u64,
    pub host_high_water: u64,
}

/// Reservation advice derived from the trailing trusted streak, retained peaks
/// and persistent high-water floors.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct Advice {
    pub bytes: u64,
    pub streak: usize,
    pub reason: &'static str,
    pub p90_bytes: Option<u64>,
}

/// Minimum evidence-based floor per work class, in bytes.
pub(super) fn class_floor(work: Work) -> u64 {
    match work {
        Work::Lint => 512 * MIB,
        Work::Test | Work::Vitest => 768 * MIB,
        Work::Typecheck | Work::Vite | Work::CargoIncremental => 1024 * MIB,
        Work::Build | Work::Cargo | Work::Rustc => 1280 * MIB,
        Work::CargoCold => 1536 * MIB,
        Work::Docker => 6144 * MIB,
    }
}

/// Whether a sample represents a complete, trusted measurement.
pub(super) fn is_trusted(sample: &Sample) -> bool {
    sample.success
        && sample.complete
        && sample.readings >= MIN_READINGS
        && sample.duration_ms >= MIN_DURATION_MS
        && matches!(sample.peak_bytes, Some(peak) if peak > 0)
}

/// Whether a run failed on its own terms, such as a red test, after a full
/// measurement. It says nothing against the measured peak, so it neither
/// extends nor breaks the streak. Killed runs never carry `exited`.
pub(super) fn is_measured_failure(sample: &Sample) -> bool {
    !sample.success
        && sample.exited
        && is_trusted(&Sample {
            success: true,
            ..*sample
        })
}

/// Whether a sample is evidence that the reservation may have been too small.
pub(super) fn is_rebound(sample: &Sample) -> bool {
    !sample.success && !is_measured_failure(sample)
}

/// Trailing trusted runs since the last rebound.
pub(super) fn trailing_streak(rows: &[Sample]) -> usize {
    rows.iter()
        .rev()
        .take_while(|sample| !is_rebound(sample))
        .filter(|sample| is_trusted(sample))
        .count()
}

/// Round a reservation target up to a clean 256 MiB boundary without exceeding
/// `fixed` unless `bytes` already requires more than `fixed`.
///
/// For small synthetic values below 256 MiB (`fixed < STEP_BYTES`), return
/// `bytes` unchanged so unit tests over byte-scale fixtures stay exact.
pub(super) fn round_up_step(bytes: u64, fixed: u64) -> u64 {
    if bytes == 0 || fixed < STEP_BYTES {
        return bytes;
    }
    let rounded = u128::from(bytes)
        .div_ceil(u128::from(STEP_BYTES))
        .saturating_mul(u128::from(STEP_BYTES))
        .min(u128::from(u64::MAX)) as u64;
    if bytes <= fixed {
        rounded.min(fixed)
    } else {
        rounded
    }
}

/// Convenience entry point for tests without hardware/host context.
#[cfg(test)]
pub(super) fn evaluate(rows: &[Sample], fixed: u64) -> Advice {
    evaluate_with(
        rows,
        &[],
        Context {
            work: Work::Build,
            fixed,
            initial: fixed,
            project_high_water: 0,
            host_high_water: 0,
        },
    )
}

/// Evaluate smooth, monotonic project sizing from cold start through evidence
/// convergence.
///
/// * Fast or incomplete successful runs (`exit == 0` with `< 3` readings,
///   `< 1000 ms`, or partial sampling) are treated as insufficient samples:
///   they are a no-op for the clean streak rather than triggering a rebound.
///   Any observed peak still protects against spikes.
/// * Failures without a full measurement, including killed runs, break the
///   trailing streak and rebound to at least `fixed` (or higher if observed
///   peaks / high-water require more). Fully measured failures are neutral.
/// * Once `streak >= 3`, local evidence supersedes host-wide peaks; from
///   `streak = 5..=10`, reservations glide monotonically from `initial` (or
///   `fixed` after a recent failure) to the evidence target
///   `round_up_256mib(max(p90 * 1.5, max_peak * 1.25, high_water, class_floor))`.
/// * When at least `GLIDE_START_STREAK` trusted positive peaks are retained
///   contiguously with no failure or gap and their spread is tight
///   (`max <= 1.15 * min`), glide progress advances twice as fast. This reaches
///   the same existing target sooner without changing floors, target selection,
///   early eligibility or unstable `5..=10` pacing.
pub(super) fn evaluate_with(rows: &[Sample], host: &[Sample], ctx: Context) -> Advice {
    let initial = ctx.initial.min(ctx.fixed);

    let mut streak = 0usize;
    let mut streak_peaks = Vec::new();
    let mut failed_at_tail = false;
    for sample in rows.iter().rev() {
        if is_rebound(sample) {
            if streak == 0 {
                failed_at_tail = true;
            }
            break;
        }
        if is_trusted(sample) {
            streak += 1;
            if let Some(peak) = sample.peak_bytes {
                streak_peaks.push(peak);
            }
        }
    }

    let p90_bytes = nearest_rank(&mut streak_peaks, 90);
    let has_failure = rows.iter().any(is_rebound);

    // Cold-start / early-evidence phase (< 3 trusted local samples):
    // preserve hardware_initial and host-level peak/high-water protection.
    if streak < HOST_FLOOR_TRUSTED {
        let (bytes, reason) = bootstrap::seed_with_high_water(
            rows,
            host,
            initial,
            ctx.fixed,
            ctx.host_high_water,
            ctx.project_high_water,
        );
        return Advice {
            bytes,
            streak,
            reason,
            p90_bytes,
        };
    }

    let class_min = class_floor(ctx.work).min(ctx.fixed);
    let p90_floor = p90_bytes.map(with_half_margin).unwrap_or(0);
    let recent_peak_floor = rows
        .iter()
        .filter_map(|sample| sample.peak_bytes.filter(|peak| *peak > 0))
        .max()
        .map(with_quarter_margin)
        .unwrap_or(0);
    let hw_floor = ctx.project_high_water;

    let rounded_class = round_up_step(class_min, ctx.fixed);
    let rounded_p90 = round_up_step(p90_floor, ctx.fixed);
    let rounded_recent = round_up_step(recent_peak_floor, ctx.fixed);
    let rounded_hw = round_up_step(hw_floor, ctx.fixed);
    let target = rounded_class
        .max(rounded_p90)
        .max(rounded_recent)
        .max(rounded_hw);

    let anchor = if has_failure || failed_at_tail {
        ctx.fixed
    } else {
        initial
    };

    let stable_streak = !has_failure
        && !failed_at_tail
        && streak == rows.iter().filter(|row| !is_measured_failure(row)).count()
        && streak >= GLIDE_START_STREAK
        && tight_spread(&streak_peaks);

    let (mut bytes, mut reason) = if streak >= GLIDE_START_STREAK && target < anchor {
        let steps = (CONVERGED_STREAK - GLIDE_START_STREAK + 1) as u128;
        let base_progress = (streak - GLIDE_START_STREAK + 1).min(steps as usize) as u128;
        let progress = if stable_streak {
            base_progress
                .saturating_mul(STABLE_GLIDE_ACCELERATION)
                .min(steps)
        } else {
            base_progress
        };
        let span = u128::from(anchor - target);
        let reduction = (span * progress) / steps;
        let candidate = anchor.saturating_sub(reduction as u64);
        let reduced = round_up_step(candidate, ctx.fixed).clamp(target, anchor);
        let label = if reduced < ctx.fixed {
            "reduced"
        } else {
            "warming"
        };
        (reduced, label)
    } else if anchor < ctx.fixed {
        (anchor, "hardware_initial")
    } else {
        (ctx.fixed, "warming")
    };

    for (floor, label) in [
        (rounded_class, "class_floor"),
        (rounded_recent, "recent_peak_floor"),
        (rounded_p90, "p90_floor"),
        (rounded_hw, "high_water_floor"),
    ] {
        if floor > bytes {
            bytes = floor;
            reason = label;
        }
    }

    Advice {
        bytes,
        streak,
        reason,
        p90_bytes,
    }
}

pub(super) fn with_half_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(2))
}

pub(super) fn with_quarter_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(4))
}

/// Whether every retained peak is positive and lies within 15% of the min.
///
/// Cross-multiplication in `u128` keeps the ratio check exact and overflow-safe
/// for all `u64` peaks.
fn tight_spread(peaks: &[u64]) -> bool {
    let Some(&first) = peaks.first() else {
        return false;
    };
    if first == 0 {
        return false;
    }
    let (mut min, mut max) = (first, first);
    for &peak in &peaks[1..] {
        if peak == 0 {
            return false;
        }
        min = min.min(peak);
        max = max.max(peak);
    }
    u128::from(max) * SPREAD_SCALE <= u128::from(min) * SPREAD_LIMIT_PERCENT
}

fn nearest_rank(values: &mut [u64], percentile: usize) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let rank = (values.len() * percentile).div_ceil(100).max(1);
    let index = rank.min(values.len()).saturating_sub(1);
    Some(values[index])
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 5120 * MIB;

    fn trusted(peak: u64) -> Sample {
        Sample {
            peak_bytes: Some(peak),
            duration_ms: 1_500,
            readings: 3,
            complete: true,
            success: true,
            exited: false,
        }
    }

    fn fast_clean(peak: Option<u64>, duration_ms: u64, readings: u32) -> Sample {
        Sample {
            peak_bytes: peak,
            duration_ms,
            readings,
            complete: false,
            success: true,
            exited: false,
        }
    }

    fn with_streak(count: usize, peak: u64) -> Vec<Sample> {
        vec![trusted(peak); count]
    }

    fn with_peaks(peaks: &[u64]) -> Vec<Sample> {
        peaks.iter().copied().map(trusted).collect()
    }

    fn cargo_ctx() -> Context {
        Context {
            work: Work::Cargo,
            fixed: BASE,
            initial: BASE,
            project_high_water: 0,
            host_high_water: 0,
        }
    }

    #[test]
    fn empty_rows_stay_at_fixed_or_hardware_initial() {
        let advice = evaluate(&[], BASE);
        assert_eq!(advice.bytes, BASE);
        assert_eq!(advice.streak, 0);
        assert_eq!(advice.p90_bytes, None);
        assert_eq!(advice.reason, "no_samples");

        let hw = evaluate_with(
            &[],
            &[],
            Context {
                work: Work::Vitest,
                fixed: BASE,
                initial: 3584 * MIB,
                project_high_water: 0,
                host_high_water: 0,
            },
        );
        assert_eq!(hw.bytes, 3584 * MIB);
        assert_eq!(hw.reason, "hardware_initial");
    }

    #[test]
    fn sample_nine_to_ten_continuity_has_zero_upward_jump_for_light_projects() {
        // Vitest on a 16 GiB host (hardware initial = 3584 MiB), constant 850 MiB peak.
        let ctx = Context {
            work: Work::Vitest,
            fixed: BASE,
            initial: 3584 * MIB,
            project_high_water: 0,
            host_high_water: 0,
        };
        let mut prev = u64::MAX;
        for n in 0..=15 {
            let advice = evaluate_with(&with_streak(n, 850 * MIB), &[], ctx);
            assert!(
                advice.bytes <= prev,
                "regression at sample {n}: {} > {prev}",
                advice.bytes >> 20
            );
            prev = advice.bytes;
        }
        let s9 = evaluate_with(&with_streak(9, 850 * MIB), &[], ctx);
        let s10 = evaluate_with(&with_streak(10, 850 * MIB), &[], ctx);
        assert!(s10.bytes <= s9.bytes);
        assert_eq!(s10.bytes, 1280 * MIB);
        assert_eq!(s10.reason, "reduced");

        // Vitest with p90 = 850 MiB and a realistic tail peak of 1050 MiB -> 1536 MiB.
        let mut vitest_tail = with_streak(9, 850 * MIB);
        vitest_tail.push(trusted(1050 * MIB));
        let tail_advice = evaluate_with(&vitest_tail, &[], ctx);
        assert_eq!(tail_advice.p90_bytes, Some(850 * MIB));
        assert_eq!(tail_advice.bytes, 1536 * MIB);
        assert_eq!(tail_advice.reason, "reduced");
    }

    #[test]
    fn cargo_light_project_converges_to_1536_mib_not_4096_mib() {
        let ctx = Context {
            work: Work::Cargo,
            fixed: BASE,
            initial: BASE,
            project_high_water: 0,
            host_high_water: 0,
        };
        let mut prev = BASE;
        for n in 0..=12 {
            let advice = evaluate_with(&with_streak(n, 872 * MIB), &[], ctx);
            assert!(advice.bytes <= prev);
            prev = advice.bytes;
        }
        let converged = evaluate_with(&with_streak(10, 872 * MIB), &[], ctx);
        // 872 * 1.5 = 1308 MiB -> rounded up to 256 MiB = 1536 MiB.
        assert_eq!(converged.bytes, 1536 * MIB);
        assert_eq!(converged.reason, "reduced");
    }

    #[test]
    fn heavy_typecheck_reserves_above_fixed_and_survives_eviction_via_high_water() {
        let p90 = 4387 * MIB;
        let ctx = Context {
            work: Work::Typecheck,
            fixed: BASE,
            initial: 4096 * MIB,
            project_high_water: 0,
            host_high_water: 0,
        };
        let heavy = evaluate_with(&with_streak(10, p90), &[], ctx);
        // 4387 * 1.5 = 6580.5 MiB -> rounded up to 256 MiB = 6656 MiB (~6.5 GiB).
        assert_eq!(heavy.bytes, 6656 * MIB);
        assert_eq!(heavy.reason, "p90_floor");

        // Even after 32+ light runs evict the heavy rows, persistent project high_water
        // protects the project at >= 5.5 GiB (single spike) or 6.5 GiB (sustained p90).
        let single_spike_hw = with_quarter_margin(p90); // 5483.75 MiB -> 5632 MiB (5.5 GiB)
        let after_eviction = evaluate_with(
            &with_streak(32, 600 * MIB),
            &[],
            Context {
                project_high_water: single_spike_hw,
                ..ctx
            },
        );
        assert_eq!(after_eviction.bytes, 5632 * MIB);
        assert_eq!(after_eviction.reason, "high_water_floor");
    }

    #[test]
    fn fast_clean_runs_are_noop_for_streak_while_failures_rebound() {
        let ctx = Context {
            work: Work::Cargo,
            fixed: BASE,
            initial: BASE,
            project_high_water: 0,
            host_high_water: 0,
        };
        let mut rows = with_streak(10, 872 * MIB);
        let before = evaluate_with(&rows, &[], ctx);
        assert_eq!(before.bytes, 1536 * MIB);
        assert_eq!(before.streak, 10);

        // Append several fast clean runs (< 1000 ms, < 3 readings, exit == 0).
        rows.push(fast_clean(Some(200 * MIB), 350, 1));
        rows.push(fast_clean(None, 80, 0));
        rows.push(fast_clean(Some(400 * MIB), 999, 2));
        rows.push(Sample {
            peak_bytes: Some(500 * MIB),
            duration_ms: 2_000,
            readings: 3,
            complete: false,
            success: true,
            exited: false,
        });
        let after_fast = evaluate_with(&rows, &[], ctx);
        assert_eq!(after_fast.streak, 10);
        assert_eq!(after_fast.bytes, 1536 * MIB);
        assert_eq!(after_fast.reason, "reduced");

        // A fast clean run with a genuinely huge spike STILL raises the floor.
        let mut spiked = rows.clone();
        spiked.push(fast_clean(Some(4500 * MIB), 700, 2));
        let spiked_advice = evaluate_with(&spiked, &[], ctx);
        assert_eq!(spiked_advice.streak, 10);
        assert_eq!(spiked_advice.bytes, 5632 * MIB);
        assert_eq!(spiked_advice.reason, "recent_peak_floor");

        // A fully measured failure, such as a red test, changes nothing.
        let red = Sample {
            success: false,
            exited: true,
            ..trusted(800 * MIB)
        };
        rows.push(red);
        let after_red = evaluate_with(&rows, &[], ctx);
        assert_eq!(after_red.streak, 10);
        assert_eq!(after_red.bytes, 1536 * MIB);
        // Nor does it slow a stable glide that has not finished.
        let mut gliding = with_streak(7, 872 * MIB);
        gliding.push(red);
        assert_eq!(evaluate_with(&gliding, &[], ctx).bytes, 1536 * MIB);
        // Older rows cannot tell a red test from a killed run.
        let mut old = with_streak(10, 872 * MIB);
        old.push(Sample {
            exited: false,
            ..red
        });
        assert_eq!(evaluate_with(&old, &[], ctx).bytes, BASE);
        // Its peak still protects.
        let mut heavy_red = rows.clone();
        heavy_red.push(Sample {
            peak_bytes: Some(4500 * MIB),
            ..red
        });
        assert_eq!(evaluate_with(&heavy_red, &[], ctx).bytes, 5632 * MIB);
        // Red runs alone never earn a reduction.
        assert_eq!(evaluate_with(&vec![red; 20], &[], ctx).bytes, BASE);

        // A failure without a full measurement resets the streak and rebounds.
        rows.push(Sample {
            complete: false,
            ..red
        });
        let failed = evaluate_with(&rows, &[], ctx);
        assert_eq!(failed.streak, 0);
        assert_eq!(failed.bytes, BASE);
        assert_eq!(failed.reason, "rebound");
    }

    #[test]
    fn class_floors_never_exceed_fixed_and_vary_by_work_class() {
        assert_eq!(class_floor(Work::Lint), 512 * MIB);
        assert_eq!(class_floor(Work::Test), 768 * MIB);
        assert_eq!(class_floor(Work::Vitest), 768 * MIB);
        assert_eq!(class_floor(Work::Typecheck), 1024 * MIB);
        assert_eq!(class_floor(Work::Vite), 1024 * MIB);
        assert_eq!(class_floor(Work::CargoIncremental), 1024 * MIB);
        assert_eq!(class_floor(Work::Build), 1280 * MIB);
        assert_eq!(class_floor(Work::Cargo), 1280 * MIB);
        assert_eq!(class_floor(Work::Rustc), 1280 * MIB);
        assert_eq!(class_floor(Work::CargoCold), 1536 * MIB);

        // Tiny observed peaks clamp down to class_floor, never below it.
        for work in [
            Work::Lint,
            Work::Test,
            Work::Vitest,
            Work::Typecheck,
            Work::Vite,
            Work::CargoIncremental,
            Work::Build,
            Work::Cargo,
            Work::Rustc,
            Work::CargoCold,
        ] {
            let advice = evaluate_with(
                &with_streak(10, 64 * MIB),
                &[],
                Context {
                    work,
                    fixed: BASE,
                    initial: BASE,
                    project_high_water: 0,
                    host_high_water: 0,
                },
            );
            assert_eq!(advice.bytes, class_floor(work));
        }

        // Class floor never pushes above a smaller fixed value.
        let small_fixed = 512 * MIB;
        let advice = evaluate_with(
            &with_streak(10, 64 * MIB),
            &[],
            Context {
                work: Work::CargoCold,
                fixed: small_fixed,
                initial: small_fixed,
                project_high_water: 0,
                host_high_water: 0,
            },
        );
        assert_eq!(advice.bytes, small_fixed);
    }

    #[test]
    fn saturation_and_large_boundaries_never_overflow() {
        let max_failure = Sample {
            peak_bytes: Some(u64::MAX),
            duration_ms: 0,
            readings: 0,
            complete: false,
            success: false,
            exited: false,
        };
        let saturated = evaluate(&[max_failure], BASE);
        assert_eq!(saturated.streak, 0);
        assert_eq!(saturated.bytes, u64::MAX);

        let huge = u64::MAX;
        let reduced = evaluate(&with_streak(10, 1), huge);
        assert_eq!(reduced.streak, 10);
        assert!(reduced.bytes < huge);
    }

    #[test]
    fn advice_serializes_with_public_fields() {
        let advice = evaluate(&with_streak(10, 872 * MIB), BASE);
        let value = serde_json::to_value(&advice).unwrap();
        assert_eq!(value["bytes"], 1536 * MIB);
        assert_eq!(value["streak"], 10);
        assert_eq!(value["reason"], "reduced");
        assert_eq!(value["p90_bytes"], 872 * MIB);
        assert!(format!("{advice:?}").contains("Advice"));
    }

    #[test]
    fn stable_tight_streaks_accelerate_glide_to_the_existing_target() {
        let ctx = cargo_ctx();
        let mut prev = BASE;
        for n in 0..=12 {
            let advice = evaluate_with(&with_streak(n, 872 * MIB), &[], ctx);
            assert!(
                advice.bytes <= prev,
                "regression at stable sample {n}: {} > {prev}",
                advice.bytes >> 20
            );
            prev = advice.bytes;
        }

        // Two glide stages per sample once five tight trusted peaks exist:
        // n=5 advances from 1/6 to 2/6, n=6 to 4/6, n=7 reaches the target.
        assert_eq!(
            evaluate_with(&with_streak(5, 872 * MIB), &[], ctx).bytes,
            4096 * MIB
        );
        assert_eq!(
            evaluate_with(&with_streak(6, 872 * MIB), &[], ctx).bytes,
            2816 * MIB
        );
        let reached = evaluate_with(&with_streak(7, 872 * MIB), &[], ctx);
        assert_eq!(reached.bytes, 1536 * MIB);
        assert_eq!(reached.reason, "reduced");

        // The floor and target are unchanged even for very low stable peaks.
        let floor = evaluate_with(&with_streak(7, 64 * MIB), &[], ctx);
        assert_eq!(floor.bytes, class_floor(Work::Cargo));
    }

    #[test]
    fn tight_spread_boundary_is_exact_and_overflow_safe() {
        assert!(!tight_spread(&[]));
        assert!(!tight_spread(&[0, 0]));
        assert!(!tight_spread(&[100, 0]));
        assert!(tight_spread(&[100, 115]));
        assert!(tight_spread(&[115, 100]));
        assert!(!tight_spread(&[100, 116]));
        assert!(!tight_spread(&[100, 86]));

        // Values near u64::MAX must not overflow the cross-multiplied ratio.
        assert!(tight_spread(&[u64::MAX, u64::MAX]));
        assert!(!tight_spread(&[u64::MAX / 2, u64::MAX]));
        let min = 100u64 << 50;
        let max = 115u64 << 50;
        assert!(tight_spread(&[min, max]));
        assert!(!tight_spread(&[min, max + 1]));

        // Exactly max == 1.15 * min accelerates; one MiB more keeps old pacing.
        let ctx = cargo_ctx();
        let boundary = with_peaks(&[800 * MIB, 800 * MIB, 800 * MIB, 800 * MIB, 920 * MIB]);
        assert_eq!(evaluate_with(&boundary, &[], ctx).bytes, 4096 * MIB);
        let above = with_peaks(&[800 * MIB, 800 * MIB, 800 * MIB, 800 * MIB, 921 * MIB]);
        assert_eq!(evaluate_with(&above, &[], ctx).bytes, 4608 * MIB);
    }

    #[test]
    fn unstable_spread_keeps_baseline_glide_pacing() {
        let ctx = cargo_ctx();
        let peaks = [800 * MIB, 1000 * MIB];
        for (n, expected) in [
            (5, 4608 * MIB),
            (6, 4096 * MIB),
            (7, 3328 * MIB),
            (8, 2816 * MIB),
            (9, 2304 * MIB),
            (10, 1536 * MIB),
        ] {
            let rows: Vec<Sample> = (0..n).map(|i| trusted(peaks[i % 2])).collect();
            let advice = evaluate_with(&rows, &[], ctx);
            assert_eq!(advice.bytes, expected, "unstable streak {n}");
        }
    }

    #[test]
    fn retained_failure_or_gap_blocks_acceleration() {
        let ctx = cargo_ctx();

        let failed = Sample {
            peak_bytes: Some(872 * MIB),
            duration_ms: 1_500,
            readings: 3,
            complete: true,
            success: false,
            exited: false,
        };
        let mut after_failure = vec![failed];
        after_failure.extend(with_streak(5, 872 * MIB));
        let advice = evaluate_with(&after_failure, &[], ctx);
        assert_eq!(advice.streak, 5);
        assert_eq!(advice.bytes, 4608 * MIB);

        after_failure.push(trusted(872 * MIB));
        let advice = evaluate_with(&after_failure, &[], ctx);
        assert_eq!(advice.streak, 6);
        assert_eq!(advice.bytes, 4096 * MIB);

        // Untrusted successful samples are gaps even when the trusted peaks
        // themselves are tight and a full five-sample streak is present.
        let mut leading_gap = vec![fast_clean(Some(200 * MIB), 350, 1)];
        leading_gap.extend(with_streak(5, 872 * MIB));
        let advice = evaluate_with(&leading_gap, &[], ctx);
        assert_eq!(advice.streak, 5);
        assert_eq!(advice.bytes, 4608 * MIB);

        let mut trailing_gap = with_streak(5, 872 * MIB);
        trailing_gap.push(fast_clean(Some(200 * MIB), 350, 1));
        let advice = evaluate_with(&trailing_gap, &[], ctx);
        assert_eq!(advice.streak, 5);
        assert_eq!(advice.bytes, 4608 * MIB);
    }
}
