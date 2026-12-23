//! Bounded evidence history for learned reservations.
//!
//! Only successful, complete samples with at least three readings and a
//! nonzero peak contribute to percentile estimates. Every observed peak,
//! including partial and failed runs, contributes to the conservative high
//! water mark, which survives row eviction until explicitly cleared.

use super::Work;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_ROWS: usize = 32;
const MIN_READINGS: u32 = 3;
const MIN_TRUSTED: usize = 5;

/// One observed run of a bounded class of work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    pub peak_bytes: Option<u64>,
    pub duration_ms: u64,
    pub readings: u32,
    pub complete: bool,
    pub success: bool,
    /// The command failed with an ordinary exit code. Only project rows keep
    /// it: older versions reject unknown fields in host rows. Rows without it
    /// are ambiguous failures and stay conservative.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exited: bool,
}

/// Summary evidence and reservation recommendation for one work class.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub samples: usize,
    pub trusted: usize,
    pub p90_bytes: Option<u64>,
    pub p50_ms: Option<u64>,
    pub max_bytes: Option<u64>,
    pub recommended_bytes: u64,
    pub confidence: String,
    pub eligible: bool,
}

/// Bounded per-work observation history with a conservative high water mark.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct History {
    #[serde(default)]
    rows: BTreeMap<Work, Vec<Sample>>,
    #[serde(default)]
    max_peaks: BTreeMap<Work, u64>,
    #[serde(default)]
    high_water: BTreeMap<Work, u64>,
}

fn is_trusted(sample: &Sample) -> bool {
    sample.success
        && sample.duration_ms > 0
        && sample.complete
        && sample.readings >= MIN_READINGS
        && matches!(sample.peak_bytes, Some(bytes) if bytes > 0)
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

fn with_p90_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(4))
}

pub(super) fn with_max_margin(bytes: u64) -> u64 {
    bytes.saturating_add(bytes.div_ceil(10))
}

fn confidence(trusted: usize) -> &'static str {
    if trusted >= MIN_TRUSTED {
        "high"
    } else if trusted >= MIN_READINGS as usize {
        "medium"
    } else if trusted > 0 {
        "low"
    } else {
        "none"
    }
}

impl History {
    /// Record one observation, retaining only the newest 32 rows per work class.
    pub fn observe(&mut self, work: Work, sample: Sample) {
        let bucket = self.rows.entry(work).or_default();
        bucket.push(sample);
        if bucket.len() > MAX_ROWS {
            let excess = bucket.len() - MAX_ROWS;
            bucket.drain(..excess);
        }

        // A maximum describes retained rows. Older spikes fade through the
        // high-water mark instead of fixing the reservation forever.
        match self.known_max(work) {
            Some(peak) => self.max_peaks.insert(work, peak),
            None => self.max_peaks.remove(&work),
        };
        self.update_high_water(work, is_trusted(&sample));
    }

    /// Retained rows for a work class, oldest first.
    pub fn rows(&self, work: Work) -> &[Sample] {
        self.rows.get(&work).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Largest peak among the retained rows for a work class.
    pub(super) fn max_peak(&self, work: Work) -> Option<u64> {
        self.known_max(work)
    }

    /// Fading high-water reservation floor for a work class.
    pub(super) fn high_water(&self, work: Work) -> u64 {
        self.high_water.get(&work).copied().unwrap_or(0)
    }

    /// Recommend a reservation from trusted percentiles, retained peaks and
    /// the fading high-water mark.
    pub fn recommend(&self, work: Work, fixed: u64) -> Report {
        let rows = self.rows(work);
        let samples = rows.len();
        let mut trusted = 0usize;
        let mut peaks = Vec::new();
        let mut durations = Vec::new();
        for sample in rows {
            if is_trusted(sample) {
                trusted += 1;
                if let Some(peak) = sample.peak_bytes {
                    peaks.push(peak);
                }
                durations.push(sample.duration_ms);
            }
        }

        let p90_bytes = nearest_rank(&mut peaks, 90);
        let p50_ms = nearest_rank(&mut durations, 50);
        let max_bytes = self.known_max(work);
        let p90_estimate = p90_bytes.map(with_p90_margin);
        let max_estimate = max_bytes.map(with_max_margin);
        let stored_high = self.high_water.get(&work).copied().unwrap_or(0);
        let recommended_bytes = fixed
            .max(p90_estimate.unwrap_or(0))
            .max(max_estimate.unwrap_or(0))
            .max(stored_high);

        let confidence = confidence(trusted);
        Report {
            samples,
            trusted,
            p90_bytes,
            p50_ms,
            max_bytes,
            recommended_bytes,
            confidence: confidence.to_owned(),
            eligible: confidence == "high" && trusted >= MIN_TRUSTED,
        }
    }

    /// Discard all retained rows and high water marks.
    #[cfg(test)]
    pub fn clear(&mut self) {
        self.rows.clear();
        self.max_peaks.clear();
        self.high_water.clear();
    }

    /// Discard retained rows and high water marks for one work class.
    #[cfg(test)]
    pub fn clear_work(&mut self, work: Work) {
        self.rows.remove(&work);
        self.max_peaks.remove(&work);
        self.high_water.remove(&work);
    }

    fn known_max(&self, work: Work) -> Option<u64> {
        self.rows(work)
            .iter()
            .filter_map(|sample| sample.peak_bytes)
            .max()
    }

    /// Only a trusted run may lower the mark. Short or failed runs often stop
    /// before their real peak, so they can raise it but never fade it.
    fn update_high_water(&mut self, work: Work, trusted: bool) {
        let mut peaks: Vec<u64> = self
            .rows(work)
            .iter()
            .filter(|sample| is_trusted(sample))
            .filter_map(|sample| sample.peak_bytes)
            .collect();
        let p90_estimate = nearest_rank(&mut peaks, 90).map(with_p90_margin);
        let max_estimate = self.known_max(work).map(with_max_margin);
        let current = p90_estimate.unwrap_or(0).max(max_estimate.unwrap_or(0));
        let previous = self.high_water(work);
        let next = if trusted {
            fade(previous, current)
        } else {
            previous.max(current)
        };
        if next > 0 {
            self.high_water.insert(work, next);
        }
    }
}

/// Lower a high-water mark towards current evidence by a sixteenth of the gap
/// per trusted run. A spike keeps protecting while its row is retained and then
/// loses about seven eighths of its excess over the next 32 trusted runs.
pub(super) fn fade(previous: u64, current: u64) -> u64 {
    if previous <= current {
        current
    } else {
        previous - (previous - current).div_ceil(16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusted(peak: u64, duration: u64) -> Sample {
        Sample {
            peak_bytes: Some(peak),
            duration_ms: duration,
            readings: 3,
            complete: true,
            success: true,
            exited: false,
        }
    }

    const WORK_VARIANTS: [Work; 5] = [
        Work::Typecheck,
        Work::Lint,
        Work::Test,
        Work::CargoCold,
        Work::CargoIncremental,
    ];

    #[test]
    fn empty_history_uses_fixed_floor_only() {
        let history = History::default();
        let report = history.recommend(Work::Test, 512);
        assert_eq!(
            report,
            Report {
                samples: 0,
                trusted: 0,
                p90_bytes: None,
                p50_ms: None,
                max_bytes: None,
                recommended_bytes: 512,
                confidence: "none".to_owned(),
                eligible: false,
            }
        );
        assert!(history.rows(Work::Test).is_empty());
    }

    #[test]
    fn trusted_filter_percentiles_and_untrusted_max() {
        let mut history = History::default();
        for index in 1..=5u64 {
            history.observe(Work::Typecheck, trusted(index * 1_000, index * 100));
        }
        let baseline = history.recommend(Work::Typecheck, 256);
        assert_eq!(baseline.samples, 5);
        assert_eq!(baseline.trusted, 5);
        assert_eq!(baseline.p90_bytes, Some(5_000));
        assert_eq!(baseline.p50_ms, Some(300));
        assert_eq!(baseline.max_bytes, Some(5_000));
        // p90 5_000 + ceil(25%) = 6_250, larger than max 5_000 + ceil(10%) = 5_500.
        assert_eq!(baseline.recommended_bytes, 6_250);
        assert_eq!(baseline.confidence, "high");
        assert!(baseline.eligible);

        let invalid = [
            Sample {
                peak_bytes: Some(9_000),
                duration_ms: 9_999,
                readings: 5,
                complete: true,
                success: false,
                exited: false,
            },
            Sample {
                peak_bytes: Some(100),
                duration_ms: 10,
                readings: 5,
                complete: false,
                success: true,
                exited: false,
            },
            Sample {
                peak_bytes: None,
                duration_ms: 20,
                readings: 5,
                complete: true,
                success: true,
                exited: false,
            },
            Sample {
                peak_bytes: Some(0),
                duration_ms: 30,
                readings: 5,
                complete: true,
                success: true,
                exited: false,
            },
            Sample {
                peak_bytes: Some(300),
                duration_ms: 40,
                readings: 2,
                complete: true,
                success: true,
                exited: false,
            },
        ];
        for sample in invalid {
            history.observe(Work::Typecheck, sample);
        }
        let report = history.recommend(Work::Typecheck, 256);
        assert_eq!(report.samples, 10);
        assert_eq!(report.trusted, 5);
        assert_eq!(report.p90_bytes, Some(5_000));
        assert_eq!(report.p50_ms, Some(300));
        assert_eq!(report.max_bytes, Some(9_000));
        // max 9_000 + ceil(10%) = 9_900 beats p90 + 25% = 6_250.
        assert_eq!(report.recommended_bytes, 9_900);
        assert_eq!(report.confidence, "high");
        assert!(report.eligible);
    }

    #[test]
    fn nearest_rank_rounding_and_eligibility_threshold() {
        let mut history = History::default();
        for peak in [100u64, 200, 300, 400] {
            history.observe(Work::Lint, trusted(peak, peak));
        }
        let four = history.recommend(Work::Lint, 100);
        assert_eq!(four.trusted, 4);
        assert_eq!(four.p90_bytes, Some(400));
        assert_eq!(four.p50_ms, Some(200));
        // 400 + ceil(100) = 500.
        assert_eq!(four.recommended_bytes, 500);
        assert_eq!(four.confidence, "medium");
        assert!(!four.eligible);

        history.observe(Work::Lint, trusted(901, 7));
        let five = history.recommend(Work::Lint, 100);
        assert_eq!(five.trusted, 5);
        assert_eq!(five.p90_bytes, Some(901));
        assert_eq!(five.p50_ms, Some(200));
        // 901 + ceil(225.25) = 901 + 226 = 1_127.
        assert_eq!(five.recommended_bytes, 1_127);
        assert_eq!(five.confidence, "high");
        assert!(five.eligible);
    }

    #[test]
    fn bounded_rows_keep_newest_32_per_work() {
        let mut history = History::default();
        for value in 1..=40u64 {
            history.observe(Work::CargoIncremental, trusted(value, value));
        }
        let rows = history.rows(Work::CargoIncremental);
        assert_eq!(rows.len(), 32);
        assert_eq!(rows.first().and_then(|sample| sample.peak_bytes), Some(9));
        assert_eq!(rows.last().and_then(|sample| sample.peak_bytes), Some(40));

        let mut distinct = History::default();
        for (index, work) in WORK_VARIANTS.into_iter().enumerate() {
            let peak = (index as u64 + 1) * 1_000;
            distinct.observe(work, trusted(peak, peak));
            assert_eq!(distinct.rows(work).len(), 1);
            assert_eq!(
                distinct
                    .rows(work)
                    .first()
                    .and_then(|sample| sample.peak_bytes),
                Some(peak)
            );
        }
        for (index, work) in WORK_VARIANTS.into_iter().enumerate() {
            let peak = (index as u64 + 1) * 1_000;
            let report = distinct.recommend(work, 1);
            assert_eq!(report.samples, 1);
            assert_eq!(report.trusted, 1);
            assert_eq!(report.p90_bytes, Some(peak));
            assert_eq!(report.recommended_bytes, peak + peak.div_ceil(4));
            assert_eq!(report.confidence, "low");
            assert!(!report.eligible);
        }
    }

    #[test]
    fn failed_runs_never_lower_the_high_water_mark() {
        let mut history = History::default();
        for _ in 0..5 {
            history.observe(Work::CargoCold, trusted(1_000, 10));
        }
        let before = history.recommend(Work::CargoCold, 100);
        assert_eq!(before.recommended_bytes, 1_250);
        assert!(before.eligible);

        let low_failure = Sample {
            peak_bytes: Some(1),
            duration_ms: 1,
            readings: 3,
            complete: true,
            success: false,
            exited: false,
        };
        let mut previous = before.recommended_bytes;
        for _ in 0..32 {
            history.observe(Work::CargoCold, low_failure);
            let report = history.recommend(Work::CargoCold, 100);
            assert!(report.recommended_bytes >= previous);
            previous = report.recommended_bytes;
        }
        let after = history.recommend(Work::CargoCold, 100);
        assert_eq!(after.samples, 32);
        assert_eq!(after.trusted, 0);
        assert_eq!(after.p90_bytes, None);
        assert_eq!(after.p50_ms, None);
        assert_eq!(after.max_bytes, Some(1));
        // Failed lows evicted every trusted row, but the 1_250 high water remains.
        assert_eq!(after.recommended_bytes, 1_250);
        assert_eq!(after.confidence, "none");
        assert!(!after.eligible);

        history.clear();
        let cleared = history.recommend(Work::CargoCold, 100);
        assert_eq!(
            cleared,
            Report {
                samples: 0,
                trusted: 0,
                p90_bytes: None,
                p50_ms: None,
                max_bytes: None,
                recommended_bytes: 100,
                confidence: "none".to_owned(),
                eligible: false,
            }
        );
    }

    #[test]
    fn an_old_spike_protects_while_retained_and_then_fades() {
        let mut history = History::default();
        let failure_high = Sample {
            peak_bytes: Some(9_000),
            duration_ms: 5,
            readings: 0,
            complete: false,
            success: false,
            exited: false,
        };
        history.observe(Work::Test, failure_high);
        let partial = history.recommend(Work::Test, 4_000);
        assert_eq!(partial.p90_bytes, None);
        assert_eq!(partial.max_bytes, Some(9_000));
        // Max 9_000 + ceil(10%) = 9_900 beats fixed 4_000.
        assert_eq!(partial.recommended_bytes, 9_900);
        assert_eq!(partial.confidence, "none");
        assert!(!partial.eligible);

        let fixed_dominant = history.recommend(Work::Test, 20_000);
        assert_eq!(fixed_dominant.recommended_bytes, 20_000);

        for _ in 0..31 {
            history.observe(Work::Test, trusted(100, 10));
        }
        let retained = history.recommend(Work::Test, 1_000);
        assert_eq!(retained.max_bytes, Some(9_000));
        assert_eq!(retained.recommended_bytes, 9_900);

        history.observe(Work::Test, trusted(100, 10));
        let evicted = history.recommend(Work::Test, 1_000);
        assert_eq!(evicted.samples, 32);
        assert_eq!(evicted.max_bytes, Some(100));
        // One sixteenth of the 9_775 gap towards the current 125.
        assert_eq!(evicted.recommended_bytes, 9_289);

        let mut previous = evicted.recommended_bytes;
        for _ in 0..31 {
            history.observe(Work::Test, trusted(100, 10));
            let next = history.recommend(Work::Test, 1).recommended_bytes;
            assert!(next < previous);
            previous = next;
        }
        assert!(previous < 1_500, "{previous}");
        // A new spike restores full protection at once.
        history.observe(Work::Test, trusted(9_000, 10));
        assert_eq!(history.recommend(Work::Test, 1).recommended_bytes, 9_900);

        let mut other = History::default();
        other.observe(Work::Test, trusted(500, 5));
        let kept = other.recommend(Work::Test, 1);
        other.clear_work(Work::Test);
        assert_eq!(other.recommend(Work::Test, 1).recommended_bytes, 1);
        assert_eq!(kept.recommended_bytes, 625);
    }

    #[test]
    fn saturation_never_wraps() {
        let mut history = History::default();
        for _ in 0..5 {
            history.observe(Work::Typecheck, trusted(u64::MAX, u64::MAX));
        }
        let report = history.recommend(Work::Typecheck, 1);
        assert_eq!(report.p90_bytes, Some(u64::MAX));
        assert_eq!(report.p50_ms, Some(u64::MAX));
        assert_eq!(report.max_bytes, Some(u64::MAX));
        assert_eq!(report.recommended_bytes, u64::MAX);

        let mut near = History::default();
        for _ in 0..5 {
            near.observe(Work::Typecheck, trusted(u64::MAX - 1, 1));
        }
        let report = near.recommend(Work::Typecheck, 1);
        assert_eq!(report.p90_bytes, Some(u64::MAX - 1));
        assert_eq!(report.recommended_bytes, u64::MAX);

        let empty = History::default();
        assert_eq!(
            empty.recommend(Work::Typecheck, u64::MAX).recommended_bytes,
            u64::MAX
        );
    }

    #[test]
    fn json_roundtrip_preserves_rows_and_high_water() -> Result<(), Box<dyn std::error::Error>> {
        let mut history = History::default();
        for _ in 0..5 {
            history.observe(Work::CargoCold, trusted(1_000, 20));
        }
        let low_failure = Sample {
            peak_bytes: Some(1),
            duration_ms: 1,
            readings: 3,
            complete: true,
            success: false,
            exited: false,
        };
        for _ in 0..32 {
            history.observe(Work::CargoCold, low_failure);
        }
        history.observe(Work::Lint, trusted(2_000, 50));
        let before = history.recommend(Work::CargoCold, 100);
        let before_lint = history.recommend(Work::Lint, 100);

        let encoded = serde_json::to_vec(&history)?;
        let value: serde_json::Value = serde_json::from_slice(&encoded)?;
        assert!(value.get("rows").is_some_and(serde_json::Value::is_object));

        let loaded: History = serde_json::from_slice(&encoded)?;
        assert_eq!(loaded.recommend(Work::CargoCold, 100), before);
        assert_eq!(loaded.recommend(Work::Lint, 100), before_lint);
        assert_eq!(loaded.rows(Work::CargoCold), history.rows(Work::CargoCold));

        let report_json = serde_json::to_string(&before)?;
        let report: Report = serde_json::from_str(&report_json)?;
        assert_eq!(report, before);
        Ok(())
    }
}
