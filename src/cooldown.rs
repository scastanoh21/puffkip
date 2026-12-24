//! Pure bounded loop tracker.
//!
//! A key enters a thirty-second cooldown after two real normal nonzero exits
//! (`1..=124`) within sixty seconds, or immediately after one verified OOM.
//! Exit codes outside that range, including signals and launch failures, are
//! ignored and never imply OOM. A successful exit clears pending failure
//! progress but does not shorten an active cooldown. Cooldowns are never
//! extended while active and always expire. State is kept in memory only and
//! is bounded to [`MAX_KEYS`] keys.

const FAILURE_WINDOW_MS: u64 = 60_000;
const COOLDOWN_MS: u64 = 30_000;
const MAX_KEYS: usize = 128;
const MAX_REAL_EXIT_CODE: i32 = 124;

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    RepeatedFailure,
    ScopeOom,
}

impl Reason {
    fn code(self) -> &'static str {
        match self {
            Self::RepeatedFailure => "repeated_failure",
            Self::ScopeOom => "scope_oom",
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
struct Entry {
    key: [u8; 32],
    last_failure_ms: Option<u64>,
    cooldown: Option<(u64, Reason)>,
    touched_ms: u64,
}

/// Bounded in-memory tracker for repeated failures and verified scope OOMs.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
pub(crate) struct Loops {
    entries: Vec<Entry>,
}

impl Loops {
    /// Record the outcome of one finished run for `key`.
    ///
    /// `code == 0` clears pending failure history. Real normal nonzero exits
    /// `1..=124` count toward a repeated-failure cooldown when two occur
    /// within sixty seconds. Signals, codes `125..=255` and other out-of-range
    /// values are ignored. `verified_oom` activates the OOM cooldown
    /// regardless of exit code. An already active cooldown is never restarted
    /// or extended.
    pub fn finish(&mut self, now_ms: u64, key: [u8; 32], code: i32, verified_oom: bool) {
        self.cleanup(now_ms);

        if verified_oom {
            self.activate_oom(now_ms, key);
            return;
        }

        if code == 0 {
            self.clear_success(now_ms, key);
            return;
        }

        if !(1..=MAX_REAL_EXIT_CODE).contains(&code) {
            return;
        }

        if let Some(entry) = self.find_mut(&key) {
            if active_cooldown(entry, now_ms).is_some() {
                return;
            }
            entry.cooldown = None;
            let repeat = entry
                .last_failure_ms
                .is_some_and(|first| now_ms >= first && now_ms - first <= FAILURE_WINDOW_MS);
            entry.touched_ms = now_ms;
            if repeat {
                entry.last_failure_ms = None;
                entry.cooldown = Some((now_ms, Reason::RepeatedFailure));
            } else {
                entry.last_failure_ms = Some(now_ms);
            }
            return;
        }

        self.insert(
            now_ms,
            Entry {
                key,
                last_failure_ms: Some(now_ms),
                cooldown: None,
                touched_ms: now_ms,
            },
        );
    }

    /// Return the active cooldown reason and remaining milliseconds for `key`.
    pub fn remaining(&self, now_ms: u64, key: [u8; 32]) -> Option<(&'static str, u64)> {
        let entry = self.entries.iter().find(|entry| entry.key == key)?;
        let (reason, remaining_ms) = active_cooldown(entry, now_ms)?;
        Some((reason.code(), remaining_ms))
    }

    fn find_mut(&mut self, key: &[u8; 32]) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.key == *key)
    }

    fn clear_success(&mut self, now_ms: u64, key: [u8; 32]) {
        let Some(index) = self.entries.iter().position(|entry| entry.key == key) else {
            return;
        };
        if active_cooldown(&self.entries[index], now_ms).is_some() {
            self.entries[index].last_failure_ms = None;
        } else {
            self.entries.swap_remove(index);
        }
    }

    fn activate_oom(&mut self, now_ms: u64, key: [u8; 32]) {
        if let Some(entry) = self.find_mut(&key) {
            if active_cooldown(entry, now_ms).is_some() {
                return;
            }
            entry.last_failure_ms = None;
            entry.cooldown = Some((now_ms, Reason::ScopeOom));
            entry.touched_ms = now_ms;
            return;
        }
        self.insert(
            now_ms,
            Entry {
                key,
                last_failure_ms: None,
                cooldown: Some((now_ms, Reason::ScopeOom)),
                touched_ms: now_ms,
            },
        );
    }

    fn insert(&mut self, now_ms: u64, entry: Entry) {
        if self.entries.len() >= MAX_KEYS {
            self.evict_one(now_ms);
        }
        self.entries.push(entry);
    }

    fn evict_one(&mut self, now_ms: u64) {
        let victim = self
            .entries
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| (active_cooldown(entry, now_ms).is_some(), entry.touched_ms))
            .map(|(index, _)| index);
        if let Some(index) = victim {
            self.entries.swap_remove(index);
        }
    }

    fn cleanup(&mut self, now_ms: u64) {
        self.entries.retain_mut(|entry| {
            let cooling = active_cooldown(entry, now_ms).is_some();
            if !cooling {
                entry.cooldown = None;
            }
            let pending_failure = entry
                .last_failure_ms
                .is_some_and(|first| now_ms < first || now_ms - first <= FAILURE_WINDOW_MS);
            cooling || pending_failure
        });
    }
}

fn active_cooldown(entry: &Entry, now_ms: u64) -> Option<(Reason, u64)> {
    let (started_ms, reason) = entry.cooldown?;
    let elapsed = now_ms.saturating_sub(started_ms);
    if elapsed >= COOLDOWN_MS {
        None
    } else {
        Some((reason, COOLDOWN_MS - elapsed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(index: usize) -> [u8; 32] {
        let mut key = [0_u8; 32];
        key[..8].copy_from_slice(&(index as u64).to_le_bytes());
        key
    }

    #[test]
    fn default_has_no_cooldown() {
        let loops = Loops::default();
        assert_eq!(loops.remaining(0, key(1)), None);
    }

    #[test]
    fn two_real_failures_within_window_activate_repeated_failure() {
        let mut loops = Loops::default();
        let a = key(1);

        loops.finish(1_000, a, 1, false);
        assert_eq!(loops.remaining(1_000, a), None);

        loops.finish(2_000, a, MAX_REAL_EXIT_CODE, false);
        assert_eq!(
            loops.remaining(2_000, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );
        assert_eq!(
            loops.remaining(2_001, a),
            Some(("repeated_failure", COOLDOWN_MS - 1))
        );
    }

    #[test]
    fn failure_window_boundary_is_sixty_seconds() {
        let mut within = Loops::default();
        let a = key(1);
        within.finish(5_000, a, 1, false);
        within.finish(65_000, a, 2, false);
        assert_eq!(
            within.remaining(65_000, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );

        let mut outside = Loops::default();
        let b = key(2);
        outside.finish(5_000, b, 1, false);
        outside.finish(65_001, b, 2, false);
        assert_eq!(outside.remaining(65_001, b), None);
        outside.finish(65_002, b, 3, false);
        assert_eq!(
            outside.remaining(65_002, b),
            Some(("repeated_failure", COOLDOWN_MS))
        );
    }

    #[test]
    fn success_clears_pending_progress() {
        let mut loops = Loops::default();
        let a = key(1);
        loops.finish(0, a, 1, false);
        loops.finish(1_000, a, 0, false);
        assert!(loops.entries.is_empty());
        loops.finish(2_000, a, 1, false);
        assert_eq!(loops.remaining(2_000, a), None);
        assert_eq!(loops.entries.len(), 1);

        loops.finish(3_000, a, 2, false);
        assert_eq!(
            loops.remaining(3_000, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );
    }

    #[test]
    fn success_does_not_shorten_active_cooldown() {
        let mut loops = Loops::default();
        let a = key(1);
        loops.finish(0, a, 1, false);
        loops.finish(1_000, a, 2, false);
        loops.finish(5_000, a, 0, false);
        assert_eq!(
            loops.remaining(5_000, a),
            Some(("repeated_failure", COOLDOWN_MS - 4_000))
        );
        assert_eq!(loops.remaining(31_000, a), None);
    }

    #[test]
    fn verified_oom_activates_scope_oom_immediately() {
        let mut loops = Loops::default();
        let a = key(1);
        loops.finish(10_000, a, 137, true);
        assert_eq!(loops.remaining(10_000, a), Some(("scope_oom", COOLDOWN_MS)));
        assert_eq!(loops.remaining(39_999, a), Some(("scope_oom", 1)));
        assert_eq!(loops.remaining(40_000, a), None);
    }

    #[test]
    fn verified_oom_is_explicit_and_does_not_require_a_real_exit_code() {
        let mut loops = Loops::default();
        let launch_error = key(1);
        let success_code = key(2);

        loops.finish(0, launch_error, 127, true);
        loops.finish(0, success_code, 0, true);
        assert_eq!(
            loops.remaining(0, launch_error),
            Some(("scope_oom", COOLDOWN_MS))
        );
        assert_eq!(
            loops.remaining(0, success_code),
            Some(("scope_oom", COOLDOWN_MS))
        );
    }

    #[test]
    fn signals_and_launch_errors_are_ignored_without_inferring_oom() {
        let mut loops = Loops::default();
        let a = key(1);

        for code in 125..=255 {
            loops.finish(1_000, a, code, false);
        }
        for code in [-1, -9, -15, 256, i32::MAX, i32::MIN] {
            loops.finish(1_000, a, code, false);
        }
        assert_eq!(loops.remaining(1_000, a), None);
        assert!(loops.entries.is_empty());

        // Ignored exits do not clear a real pending failure either.
        loops.finish(2_000, a, 1, false);
        loops.finish(2_100, a, 127, false);
        loops.finish(2_200, a, 137, false);
        loops.finish(2_300, a, -9, false);
        assert_eq!(loops.remaining(2_300, a), None);
        loops.finish(2_400, a, 2, false);
        assert_eq!(
            loops.remaining(2_400, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );
    }

    #[test]
    fn unrelated_keys_are_independent() {
        let mut loops = Loops::default();
        let a = key(1);
        let b = key(2);
        let c = key(3);

        loops.finish(0, a, 1, false);
        loops.finish(0, b, 1, false);
        loops.finish(1_000, b, 2, false);
        loops.finish(0, c, 137, true);

        assert_eq!(loops.remaining(1_000, a), None);
        assert_eq!(
            loops.remaining(1_000, b),
            Some(("repeated_failure", COOLDOWN_MS))
        );
        assert_eq!(
            loops.remaining(1_000, c),
            Some(("scope_oom", COOLDOWN_MS - 1_000))
        );

        loops.finish(2_000, a, 2, false);
        assert_eq!(
            loops.remaining(2_000, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );
        assert_eq!(
            loops.remaining(2_000, b),
            Some(("repeated_failure", COOLDOWN_MS - 1_000))
        );
    }

    #[test]
    fn expiry_requires_fresh_failures_and_allows_repeated_cycles() {
        let mut loops = Loops::default();
        let a = key(1);

        for cycle in 0..3_u64 {
            let start = cycle * 100_000;
            loops.finish(start, a, 1, false);
            loops.finish(start + 1_000, a, 2, false);
            assert_eq!(
                loops.remaining(start + 1_000, a),
                Some(("repeated_failure", COOLDOWN_MS))
            );
            assert_eq!(
                loops.remaining(start + 1_000 + COOLDOWN_MS - 1, a),
                Some(("repeated_failure", 1))
            );
            assert_eq!(loops.remaining(start + 1_000 + COOLDOWN_MS, a), None);

            let after = start + 1_000 + COOLDOWN_MS;
            loops.finish(after, a, 1, false);
            assert_eq!(loops.remaining(after, a), None);
        }

        let after = 2 * 100_000 + 1_000 + COOLDOWN_MS;
        assert_eq!(loops.remaining(after, a), None);
        loops.finish(after + 500, a, 2, false);
        assert_eq!(
            loops.remaining(after + 500, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );
    }

    #[test]
    fn active_cooldown_is_not_extended_by_failures_or_oom() {
        let mut loops = Loops::default();
        let a = key(1);
        loops.finish(1_000, a, 1, false);
        loops.finish(2_000, a, 2, false);

        loops.finish(10_000, a, 1, false);
        loops.finish(15_000, a, 127, true);
        assert_eq!(
            loops.remaining(15_000, a),
            Some(("repeated_failure", COOLDOWN_MS - 13_000))
        );
        assert_eq!(loops.remaining(32_000, a), None);
    }

    #[test]
    fn bounded_to_max_keys_and_cleans_expired_entries() {
        let mut loops = Loops::default();
        for index in 0..MAX_KEYS {
            let k = key(index);
            loops.finish(0, k, 1, false);
            loops.finish(1_000, k, 2, false);
        }
        assert_eq!(loops.entries.len(), MAX_KEYS);
        for index in 0..MAX_KEYS {
            assert!(loops.remaining(1_000, key(index)).is_some());
        }

        let extra = key(MAX_KEYS + 10);
        loops.finish(2_000, extra, 1, false);
        assert_eq!(loops.entries.len(), MAX_KEYS);
        loops.finish(3_000, extra, 2, false);
        assert_eq!(loops.entries.len(), MAX_KEYS);
        assert_eq!(
            loops.remaining(3_000, extra),
            Some(("repeated_failure", COOLDOWN_MS))
        );

        let mut single_failures = Loops::default();
        for index in 0..MAX_KEYS {
            single_failures.finish(0, key(index), 1, false);
        }
        assert_eq!(single_failures.entries.len(), MAX_KEYS);
        single_failures.finish(FAILURE_WINDOW_MS + 1, extra, 1, false);
        assert_eq!(single_failures.entries.len(), 1);
        for index in 0..MAX_KEYS {
            assert_eq!(
                single_failures.remaining(FAILURE_WINDOW_MS + 1, key(index)),
                None
            );
        }

        let mut cooling = Loops::default();
        for index in 0..MAX_KEYS {
            let k = key(index);
            cooling.finish(0, k, 1, false);
            cooling.finish(100, k, 2, false);
        }
        cooling.finish(100 + COOLDOWN_MS, extra, 1, false);
        assert_eq!(cooling.entries.len(), 1);
        assert_eq!(cooling.remaining(100 + COOLDOWN_MS, key(0)), None);
    }

    #[test]
    fn clock_regression_is_bounded_and_safe() {
        let mut loops = Loops::default();
        let a = key(1);
        loops.finish(10_000, a, 1, false);
        loops.finish(10_001, a, 2, false);

        assert_eq!(
            loops.remaining(5_000, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );
        loops.finish(9_000, a, 1, false);
        assert_eq!(
            loops.remaining(10_001, a),
            Some(("repeated_failure", COOLDOWN_MS))
        );
        assert_eq!(loops.remaining(40_001, a), None);

        let b = key(2);
        loops.finish(50_000, b, 1, false);
        loops.finish(40_000, b, 2, false);
        assert_eq!(loops.remaining(40_000, b), None);
        loops.finish(100_001, b, 2, false);
        assert_eq!(loops.remaining(100_001, b), None);
        loops.finish(100_002, b, 2, false);
        assert_eq!(
            loops.remaining(100_002, b),
            Some(("repeated_failure", COOLDOWN_MS))
        );
    }

    #[test]
    fn reasons_are_redacted_static_strings() {
        fn assert_static(_: &'static str) {}

        assert_eq!(Reason::RepeatedFailure.code(), "repeated_failure");
        assert_eq!(Reason::ScopeOom.code(), "scope_oom");

        let mut loops = Loops::default();
        let a = key(7);
        loops.finish(0, a, 1, false);
        loops.finish(1, a, 2, false);
        let (reason, _) = loops.remaining(1, a).expect("active cooldown");
        assert_static(reason);
        assert_eq!(reason, "repeated_failure");

        let b = key(8);
        loops.finish(1, b, 9, true);
        let (reason, _) = loops.remaining(1, b).expect("active cooldown");
        assert_static(reason);
        assert_eq!(reason, "scope_oom");
    }
}
