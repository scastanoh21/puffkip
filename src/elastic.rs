//! Pure dynamic concurrency controller for adaptive admission.
const MAX_GAP: u64 = 1_500;
const CPU_MS: u64 = 1_500;
const CALM_MS: u64 = 5_000;
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct Elastic {
    limit: Option<usize>,
    last_ms: Option<u64>,
    high_since: Option<u64>,
    calm_since: Option<u64>,
    config: Option<crate::adaptive::Config>,
    #[serde(skip)]
    reason: Option<&'static str>,
}
fn threshold_bp(v: u64) -> u64 {
    if v <= 100 { v.saturating_mul(100) } else { v }
}
impl Elastic {
    pub(crate) fn update(
        &mut self,
        now: u64,
        config: &crate::adaptive::Config,
        sample: Option<crate::policy::Sample>,
        cpu_bp: Option<u64>,
        margin: u64,
        smallest_waiting: Option<u64>,
    ) {
        if self.config.as_ref().is_some_and(|old| old != config) {
            (self.last_ms, self.high_since, self.calm_since) = (None, None, None);
        }
        self.config = Some(config.clone());
        if !config.adaptive {
            (self.limit, self.reason) = (Some(1), Some("serial"));
            return;
        }
        let cap = config.max_active.max(1);
        let limit = self.limit.unwrap_or(cap).clamp(1, cap);
        self.limit = Some(limit);
        let fresh = self.last_ms.is_none_or(|l| now >= l && now - l <= MAX_GAP);
        self.last_ms = Some(now);
        let sample = sample.filter(|s| s.measured_ms <= now && now - s.measured_ms <= MAX_GAP);
        let cpu_high = cpu_bp.is_some_and(|bp| bp >= threshold_bp(config.cpu_high));
        self.high_since = (fresh && cpu_high).then(|| self.high_since.unwrap_or(now));
        let sustained = fresh && cpu_high && self.high_since.is_some_and(|s| now - s >= CPU_MS);
        let memory = sample.and_then(|s| {
            let free = s.ancestor_free.map_or(s.available, |a| s.available.min(a));
            let free = free.saturating_sub(margin);
            if s.pressure_closed {
                Some("pressure")
            } else if free == 0 || smallest_waiting.is_some_and(|p| free < p) {
                Some("low_memory")
            } else {
                None
            }
        });
        let reduce = if sustained { Some("cpu_high") } else { memory };
        if let Some(reason) = reduce {
            self.limit = Some(limit.saturating_sub(1).max(1));
            (self.calm_since, self.reason) = (None, Some(reason));
            return;
        }
        let calm = fresh
            && memory.is_none()
            && sample.is_some()
            && cpu_bp.is_some_and(|bp| bp <= threshold_bp(config.cpu_low));
        if !calm {
            self.calm_since = None;
            self.reason = Some(match (fresh, sample.is_some(), cpu_bp.is_some()) {
                (false, _, _) => "stale_tick",
                (true, false, _) => "stale_data",
                (true, true, false) => "missing_cpu",
                (true, true, true) => "holding",
            });
            return;
        }
        if limit >= cap {
            self.reason = Some("calm");
            return;
        }
        let since = *self.calm_since.get_or_insert(now);
        self.reason = Some("calm_wait");
        if now.saturating_sub(since) >= CALM_MS {
            (self.limit, self.calm_since) = (Some((limit + 1).min(cap)), Some(now));
            self.reason = Some("ramp_up");
        }
    }
    pub(crate) fn limit(&self, config: &crate::adaptive::Config) -> usize {
        let cap = config.max_active.max(1);
        let value = self.limit.unwrap_or(cap).clamp(1, cap);
        if config.adaptive { value } else { 1 }
    }
    pub(crate) fn reason(&self) -> &'static str {
        self.reason.unwrap_or("initial")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::adaptive::Config;
    use crate::policy::Sample;
    const M: u64 = 100;
    fn cfg(n: usize) -> Config {
        Config {
            adaptive: true,
            max_active: n,
            ..Default::default()
        }
    }
    fn s(t: u64, available: u64, ancestor_free: Option<u64>, pressure_closed: bool) -> Sample {
        Sample {
            measured_ms: t,
            total: 1_000,
            available,
            ancestor_free,
            pressure_closed,
            pressure_mild: false,
        }
    }
    fn ok(t: u64) -> Sample {
        s(t, 500, None, false)
    }
    fn f(e: &mut Elastic, t: u64, c: &Config, x: Sample, cpu: u64) {
        e.update(t, c, Some(x), Some(cpu), M, None);
    }
    fn calm(e: &mut Elastic, c: &Config, a: u64, b: u64) {
        for t in (a..=b).step_by(500) {
            f(e, t, c, ok(t), 6_500);
        }
    }
    #[test]
    fn initial_serial_cap_and_floor() {
        let mut e = Elastic::default();
        let c = cfg(4);
        assert_eq!((e.limit(&c), e.reason()), (4, "initial"));
        assert_eq!(e.limit(&cfg(2)), 2);
        f(&mut e, 0, &c, ok(0), 1);
        assert_eq!((e.limit(&c), e.reason()), (4, "calm"));
        let serial = Config::default();
        f(&mut e, 1_000, &serial, ok(1_000), 1);
        assert_eq!((e.limit(&serial), e.reason()), (1, "serial"));
        let mut e = Elastic::default();
        let c = cfg(2);
        let p = s(0, 300, None, true);
        f(&mut e, 0, &c, p, 1);
        f(&mut e, 500, &c, p, 1);
        assert_eq!((e.limit(&c), e.reason()), (1, "pressure"));
    }
    #[test]
    fn cpu_sustain_hysteresis_and_elapsed_ramp() {
        let mut e = Elastic::default();
        let c = cfg(4);
        f(&mut e, 0, &c, ok(0), 8_500);
        assert_eq!(e.limit(&c), 4);
        f(&mut e, 1_000, &c, ok(1_000), 9_000);
        assert_eq!(e.limit(&c), 4);
        f(&mut e, 2_500, &c, ok(2_500), 9_000);
        assert_eq!((e.limit(&c), e.reason()), (3, "cpu_high"));
        f(&mut e, 3_000, &c, ok(3_000), 9_000);
        assert_eq!(e.limit(&c), 2);
        f(&mut e, 3_500, &c, ok(3_500), 6_500);
        f(&mut e, 4_000, &c, ok(4_000), 7_000);
        f(&mut e, 4_500, &c, ok(4_500), 6_500);
        for t in (5_500..9_000).step_by(1_000) {
            f(&mut e, t, &c, ok(t), 6_500);
            assert_eq!(e.limit(&c), 2);
        }
        f(&mut e, 9_500, &c, ok(9_500), 6_500);
        assert_eq!((e.limit(&c), e.reason()), (3, "ramp_up"));
        calm(&mut e, &c, 10_000, 14_000);
        assert_eq!(e.limit(&c), 3);
        f(&mut e, 14_500, &c, ok(14_500), 6_500);
        assert_eq!((e.limit(&c), e.reason()), (4, "ramp_up"));
    }
    #[test]
    fn gaps_missing_stale_and_regression_hold() {
        let mut e = Elastic::default();
        let c = cfg(4);
        f(&mut e, 0, &c, ok(0), 1);
        f(&mut e, 500, &c, s(500, 300, None, true), 1);
        calm(&mut e, &c, 1_000, 4_500);
        f(&mut e, 7_000, &c, ok(7_000), 1);
        assert_eq!((e.limit(&c), e.reason()), (3, "stale_tick"));
        for t in (8_000..13_000).step_by(1_000) {
            f(&mut e, t, &c, ok(t), 1);
            assert_eq!(e.limit(&c), 3);
        }
        f(&mut e, 13_000, &c, ok(13_000), 1);
        assert_eq!(e.limit(&c), 4);
        f(&mut e, 13_500, &c, s(13_500, 300, None, true), 1);
        calm(&mut e, &c, 14_000, 18_000);
        e.update(18_500, &c, None, Some(1), M, None);
        assert_eq!((e.limit(&c), e.reason()), (3, "stale_data"));
        calm(&mut e, &c, 19_000, 22_500);
        let x = s(20_000, 500, None, false);
        f(&mut e, 23_000, &c, x, 1);
        assert_eq!((e.limit(&c), e.reason()), (3, "stale_data"));
    }
    #[test]
    fn pressure_and_memory_headroom_reduce() {
        let mut e = Elastic::default();
        let c = cfg(5);
        f(&mut e, 0, &c, ok(0), 1);
        let x = s(500, 300, None, false);
        e.update(500, &c, Some(x), Some(1), M, Some(200));
        let x = s(1_000, 300, None, false);
        e.update(1_000, &c, Some(x), Some(1), M, Some(201));
        assert_eq!((e.limit(&c), e.reason()), (4, "low_memory"));
        let x = s(1_500, 900, Some(99), false);
        e.update(1_500, &c, Some(x), Some(1), M, None);
        assert_eq!((e.limit(&c), e.reason()), (3, "low_memory"));
        f(&mut e, 2_000, &c, s(2_000, M, None, false), 1);
        assert_eq!((e.limit(&c), e.reason()), (2, "low_memory"));
        f(&mut e, 2_500, &c, s(2_500, 900, Some(900), true), 1);
        assert_eq!((e.limit(&c), e.reason()), (1, "pressure"));
    }
    #[test]
    fn config_changes_reset_safely() {
        let mut e = Elastic::default();
        let c = cfg(4);
        f(&mut e, 0, &c, ok(0), 1);
        f(&mut e, 500, &c, s(500, 300, None, true), 1);
        calm(&mut e, &c, 1_000, 4_000);
        let mut c2 = cfg(4);
        c2.cpu_high = 90;
        f(&mut e, 4_500, &c2, ok(4_500), 6_500);
        calm(&mut e, &c2, 5_500, 8_500);
        assert_eq!(e.limit(&c2), 3);
        f(&mut e, 9_500, &c2, ok(9_500), 6_500);
        assert_eq!(e.limit(&c2), 4);
        let mut c3 = cfg(4);
        c3.max_active = 2;
        f(&mut e, 10_000, &c3, ok(10_000), 6_500);
        assert_eq!(e.limit(&c3), 2);
        let serial = Config::default();
        f(&mut e, 10_500, &serial, ok(10_500), 6_500);
        assert_eq!((e.limit(&c), e.reason()), (1, "serial"));
    }
}
