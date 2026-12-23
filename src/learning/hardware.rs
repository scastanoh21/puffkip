//! Hardware-specific cold-start baseline for adaptive project reductions.
//!
//! Pure sizing from static host capacity. It never reads live free memory and
//! does not replace the fixed baseline for work classes without a proven
//! cold-start floor.

use super::Work;

const MIB: u128 = 1024 * 1024;
const STEP: u128 = 256 * MIB;
const MIN_SLOTS: usize = 2;
const MAX_SLOTS: usize = 8;

/// Baseline reservation before project samples exist.
///
/// Only automatic project-known requests reach this function. Work classes
/// with a 60% floor are clamped between 60% and 100% of `fixed`; classes with
/// an 80% floor are clamped between 80% and 100%. The hardware share is the
/// per-slot budget `(total - margin) / slots`, rounded up to a 256 MiB step.
/// Everything else, or missing/invalid hardware data, stays at `fixed`.
pub(super) fn initial(work: Work, fixed: u64, total: u64, margin: u64, slots: usize) -> u64 {
    let floor_percent: u128 = match work {
        Work::Vitest | Work::Test | Work::Lint => 60,
        Work::Typecheck | Work::Vite | Work::Build => 80,
        _ => return fixed,
    };

    if fixed == 0 || total == 0 || margin >= total || !(MIN_SLOTS..=MAX_SLOTS).contains(&slots) {
        return fixed;
    }

    let budget = u128::from(total) - u128::from(margin);
    let divisor = (slots as u128) * STEP;
    let share = budget.div_ceil(divisor) * STEP;

    let floor = (u128::from(fixed) * floor_percent).div_ceil(100);
    let ceiling = u128::from(fixed);

    share.clamp(floor, ceiling) as u64
}

/// Cold start of a Vitest run limited to named files and one worker. The host
/// peak floor still applies on top.
///
/// It cannot grow with the suite or the core count, so it starts at 40% of
/// `fixed` instead of a slot's share. A disabled cold start stays disabled.
pub(super) fn bounded_initial(initial: u64, fixed: u64) -> u64 {
    if initial >= fixed {
        return initial;
    }
    initial.min((u128::from(fixed) * 40).div_ceil(100) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * MIB as u64;

    #[test]
    fn vitest_test_and_lint_clamp_between_sixty_and_one_hundred_percent() {
        let fixed = 5 * GIB;
        let low = 3 * GIB;
        let below_floor = initial(Work::Test, fixed, 8 * GIB, 2 * GIB, 8);
        assert_eq!(below_floor, low);
        let below_floor = initial(Work::Lint, fixed, 8 * GIB, 2 * GIB, 8);
        assert_eq!(below_floor, low);
        let below_floor = initial(Work::Vitest, fixed, 8 * GIB, 2 * GIB, 8);
        assert_eq!(below_floor, low);

        // 16 GiB total, 2 GiB margin, 4 slots: 3.5 GiB fits between bounds.
        let mid = 3584 * 1024 * 1024;
        assert_eq!(initial(Work::Test, fixed, 16 * GIB, 2 * GIB, 4), mid);
        assert_eq!(initial(Work::Lint, fixed, 16 * GIB, 2 * GIB, 4), mid);
        assert_eq!(initial(Work::Vitest, fixed, 16 * GIB, 2 * GIB, 4), mid);

        let above_ceiling = initial(Work::Vitest, fixed, 64 * GIB, GIB, 2);
        assert_eq!(above_ceiling, fixed);
    }

    #[test]
    fn share_rounds_up_to_the_next_256_mib_step() {
        let fixed = 3 * GIB;
        // (10 GiB + 1 byte - 1 GiB) / 4 is just over 2.25 GiB.
        let total = 10 * GIB + 1;
        let margin = GIB;
        assert_eq!(
            initial(Work::Test, fixed, total, margin, 4),
            2560 * 1024 * 1024
        );

        // Exact multiples are not rounded further.
        assert_eq!(
            initial(Work::Test, fixed, 10 * GIB, GIB, 4),
            2304 * 1024 * 1024
        );
    }

    #[test]
    fn typecheck_vite_and_build_floor_at_eighty_percent() {
        let fixed = 5 * GIB;
        let floor = 4 * GIB;
        for work in [Work::Typecheck, Work::Vite, Work::Build] {
            // 16 GiB - 2 GiB over 4 slots = 3.5 GiB, below the 80% floor.
            assert_eq!(initial(work, fixed, 16 * GIB, 2 * GIB, 4), floor);
            // 19 GiB - 1 GiB over 4 slots = 4.5 GiB, inside the range.
            assert_eq!(initial(work, fixed, 19 * GIB, GIB, 4), 4608 * 1024 * 1024);
            // Huge hosts never exceed the fixed reservation.
            assert_eq!(initial(work, fixed, 128 * GIB, GIB, 2), fixed);
        }
    }

    #[test]
    fn percentage_floors_round_up_for_odd_fixed_values() {
        // 60% of 5 GiB + 1 is 3 GiB + 0.6, ceiled; 80% is 4 GiB + 0.8, ceiled.
        let fixed = 5 * GIB + 1;
        assert_eq!(initial(Work::Test, fixed, 1, 0, 2), 3 * GIB + 1);
        assert_eq!(initial(Work::Typecheck, fixed, 1, 0, 2), 4 * GIB + 1);
    }

    #[test]
    fn other_work_stays_fixed() {
        let fixed = 5 * GIB;
        for work in [
            Work::CargoCold,
            Work::CargoIncremental,
            Work::Cargo,
            Work::Rustc,
            Work::Docker,
        ] {
            assert_eq!(initial(work, fixed, 8 * GIB, 2 * GIB, 8), fixed);
        }
    }

    #[test]
    fn invalid_or_missing_hardware_stays_fixed() {
        let fixed = 5 * GIB;
        let valid = (8 * GIB, 2 * GIB, 8);
        for slots in [0, 1, 9, usize::MAX] {
            assert_eq!(initial(Work::Test, fixed, valid.0, valid.1, slots), fixed);
        }
        assert_eq!(initial(Work::Test, fixed, 0, 0, 2), fixed);
        assert_eq!(initial(Work::Test, fixed, 4 * GIB, 4 * GIB, 2), fixed);
        assert_eq!(initial(Work::Test, fixed, 4 * GIB, 5 * GIB, 2), fixed);
        assert_eq!(initial(Work::Test, 0, 8 * GIB, GIB, 2), 0);
        assert_eq!(initial(Work::Docker, fixed, 0, 0, 0), fixed);
    }

    #[test]
    fn extremes_never_overflow() {
        assert_eq!(
            initial(Work::Test, u64::MAX, u64::MAX, 0, 2),
            (u64::MAX / 5) * 3
        );
        assert_eq!(
            initial(Work::Typecheck, u64::MAX, u64::MAX, 0, 8),
            (u64::MAX / 5) * 4
        );
        assert_eq!(initial(Work::Test, 1, u64::MAX, 0, 2), 1);
    }
}
