//! Native macOS sampler.
//!
//! Physical memory comes from `hw.memsize`, page counts and swap-out counters
//! come from `host_statistics64(HOST_VM_INFO64)`, kernel pressure notifications
//! arrive through a libdispatch memory-pressure source, and the current
//! `kern.memorystatus_vm_pressure_level` sysctl is sampled every read. Stale
//! retained notifications are reconciled conservatively only after a full
//! calm window with continuously normal sysctl pressure. No shell commands are
//! used and no Linux swap floor or synthetic PSI is applied.
//!
//! Reclaimable accounting is deliberately conservative. `free_count` already
//! includes speculative pages according to the kernel header, so speculative
//! pages are not added again. Only free and inactive pages are credited under
//! pressure, warmup, or active swap-out; when kernel pressure is normal and
//! measured swap-out is zero, a conservative bounded fraction of purgeable
//! pages conservatively outside free, inactive, and external pages plus excess
//! external file-cache pages beyond inactive pages (strictly capped below
//! `total - wired - compressed`) may be added. Purgeable pages may overlap
//! those categories, so their full bytes are subtracted before crediting to
//! avoid double counting. The physical footprint of the compressor is
//! reported in diagnostics (`compressed_bytes`, alongside `free_bytes` and
//! `reclaimable_bytes`) and never credited, and logical uncompressed pages
//! held by the compressor are never treated as reclaimable capacity.

use std::ffi::{c_int, c_void};
use std::mem::{offset_of, size_of};
use std::ptr::{addr_of, from_mut, null_mut};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use super::{Reading, Sampler};
use crate::policy::Sample;

// ---------------------------------------------------------------------------
// Public sampler
// ---------------------------------------------------------------------------

/// One long-lived macOS sampler. `read` requires `&mut self`, so host port and
/// notification state are accessed serially.
pub struct Monitor {
    host_port: u32,
    pressure: Option<PressureHandle>,
    tracker: PressureTracker,
}

// SAFETY: Monitor owns its mach host port and the dispatch source plus its
// atomic pressure context exclusively. libdispatch sources may be created and
// cancelled from any thread, the context is only touched atomically by the
// event handler, and `Sampler::read` takes `&mut self`, so moving the monitor
// between threads transfers sole ownership without aliasing.
unsafe impl Send for Monitor {}

impl Monitor {
    /// Create a monitor. `swap_floor_bytes` exists only for the shared
    /// `Sampler` interface; macOS applies no Linux swap floor and the value is
    /// ignored.
    pub fn new(swap_floor_bytes: u64) -> Self {
        let _ = swap_floor_bytes;
        // SAFETY: `mach_host_self` takes no arguments and returns a send right
        // to the host port. The port is retained in `Monitor` and deallocated
        // in `Drop`.
        let host_port = unsafe { mach_host_self() };
        Self {
            host_port,
            pressure: PressureHandle::new(),
            tracker: PressureTracker::default(),
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if self.host_port != 0 {
            // SAFETY: `host_port` was returned by `mach_host_self` and is
            // deallocated exactly once here. `mach_task_self_` is the current
            // task's send right exported by libSystem.
            unsafe {
                let _ = mach_port_deallocate(mach_task_self_, self.host_port);
            }
        }
    }
}

impl Sampler for Monitor {
    fn native(&self) -> bool {
        true
    }
    fn new(swap_floor_bytes: u64) -> Self {
        Monitor::new(swap_floor_bytes)
    }

    fn read(&mut self, now_ms: u64) -> Reading {
        let mut diagnostics: Vec<String> = Vec::new();
        let mut degraded = false;
        let mut missing_required = false;

        let page_size = match query_page_size() {
            Some(size) => size,
            None => {
                missing_required = true;
                diagnostics.push("page_size_unavailable".to_owned());
                0
            }
        };
        let total = match query_total_memory() {
            Some(bytes) => bytes,
            None => {
                missing_required = true;
                diagnostics.push("physical_memory_unavailable".to_owned());
                0
            }
        };
        let counters = match query_vm_counters(self.host_port) {
            Some(counters) => counters,
            None => {
                missing_required = true;
                diagnostics.push("vm_statistics_unavailable".to_owned());
                VmCounters::default()
            }
        };

        let notification = self.pressure.as_ref().map(PressureHandle::snapshot);
        // Always sample the kernel's current pressure state. Dispatch
        // notifications can remain retained at WARN/CRITICAL after pressure
        // has returned to normal, so they cannot be the sole authority.
        let sysctl_level = query_sysctl_pressure_level();
        let swap_usage = query_swap_usage();
        if let Some(code) = pressure_input_error(notification, sysctl_level) {
            degraded = true;
            diagnostics.push(code.to_owned());
        }

        if missing_required {
            self.tracker.mark_missing();
            diagnostics.extend(pressure_detail_lines(
                notification,
                sysctl_level,
                None,
                swap_usage,
                &self.tracker,
                now_ms,
            ));
            return Reading {
                sample: None,
                degraded: true,
                diagnostics,
            };
        }

        if account_memory(counters, page_size, total, None, None).is_none() {
            diagnostics.push("memory_accounting_invalid".to_owned());
            self.tracker.mark_missing();
            diagnostics.extend(pressure_detail_lines(
                notification,
                sysctl_level,
                None,
                swap_usage,
                &self.tracker,
                now_ms,
            ));
            return Reading {
                sample: None,
                degraded: true,
                diagnostics,
            };
        }

        self.tracker.check_sampling_gap(now_ms);
        let observation = self.tracker.observe(
            now_ms,
            counters.swapouts_pages,
            page_size,
            notification,
            sysctl_level,
        );
        if observation.clock_regressed {
            degraded = true;
            diagnostics.push("clock_regression".to_owned());
        }
        if observation.counter_regressed {
            degraded = true;
            diagnostics.push("swap_counter_regressed".to_owned());
        }

        // `observation.closed` is already fail-closed for warning, critical,
        // unknown, unavailable, and uninitialized pressure evidence.
        let pressure_closed = observation.closed;
        let pressure_mild = observation.mild;
        let effective_swapout = if pressure_closed {
            None
        } else {
            observation.swap_bytes_per_sec
        };
        let accounting =
            account_memory(counters, page_size, total, sysctl_level, effective_swapout)
                .expect("validated VM counters");
        diagnostics.extend(accounting_detail_lines(accounting));
        diagnostics.extend(pressure_detail_lines(
            notification,
            sysctl_level,
            observation.swap_bytes_per_sec,
            swap_usage,
            &self.tracker,
            now_ms,
        ));

        Reading {
            sample: Some(Sample {
                measured_ms: now_ms,
                total: accounting.total,
                available: accounting.available,
                // macOS has no cgroup ancestor limits; do not claim any.
                ancestor_free: None,
                pressure_closed,
                pressure_mild,
            }),
            degraded,
            diagnostics,
        }
    }
}

// ---------------------------------------------------------------------------
// Conservative memory accounting (pure, unit tested)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VmCounters {
    free_pages: u64,
    inactive_pages: u64,
    wired_pages: u64,
    purgeable_pages: u64,
    external_pages: u64,
    compressor_pages: u64,
    swapouts_pages: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Accounting {
    total: u64,
    free: u64,
    reclaimable: u64,
    compressed: u64,
    available: u64,
}

fn accounting_detail_lines(accounting: Accounting) -> [String; 3] {
    [
        format!("free_bytes={}", accounting.free),
        format!("reclaimable_bytes={}", accounting.reclaimable),
        format!("compressed_bytes={}", accounting.compressed),
    ]
}

/// Account physical memory conservatively.
///
/// Base available capacity is free plus inactive pages (`free_count` already
/// includes speculative pages per `vm_statistics.h`). Only when kernel pressure
/// is confirmed normal (`sysctl_level == Some(LEVEL_NORMAL)`) and measured
/// swap-out activity is zero (`swapout_bytes_per_sec == Some(0)`), a
/// conservative fraction of purgeable pages (50%) plus external file-cache
/// pages beyond `inactive_pages` (25%) is added, strictly capped below
/// `total - wired - compressed` (at 7/8 of non-wired, non-compressed memory,
/// never reducing below `free + inactive`). Purgeable pages can overlap free,
/// inactive, and external pages, so free, inactive, and external bytes are
/// subtracted from `purgeable` with saturation before applying the 50%
/// fraction; overlapping purgeable pages are never counted twice. Under
/// warning/critical/unknown pressure or any non-zero/unknown swap-out rate,
/// accounting drops back to `free + inactive`. Compressor pages occupy physical
/// memory and are excluded from available capacity. Any value that cannot fit
/// inside physical memory is rejected so the caller fails closed instead of
/// emitting an impossible sample.
fn account_memory(
    counters: VmCounters,
    page_size: u64,
    total: u64,
    sysctl_level: Option<u8>,
    swapout_bytes_per_sec: Option<u64>,
) -> Option<Accounting> {
    if page_size == 0 || total == 0 {
        return None;
    }
    let page_size = u128::from(page_size);
    let total_u128 = u128::from(total);

    let free = u128::from(counters.free_pages) * page_size;
    let inactive = u128::from(counters.inactive_pages) * page_size;
    let wired = u128::from(counters.wired_pages) * page_size;
    let purgeable = u128::from(counters.purgeable_pages) * page_size;
    let external = u128::from(counters.external_pages) * page_size;
    let compressed = u128::from(counters.compressor_pages) * page_size;
    let base_available = free.checked_add(inactive)?;

    if free > total_u128
        || compressed > total_u128
        || wired > total_u128
        || wired.checked_add(compressed)? > total_u128
        || base_available > total_u128
    {
        return None;
    }

    let calm = sysctl_level == Some(LEVEL_NORMAL) && swapout_bytes_per_sec == Some(0);
    let bonus = if calm {
        // Purgeable pages can overlap free, inactive, and external pages that
        // are already credited below. Subtract those categories with saturation
        // before crediting so overlap can never be double counted; the union
        // bound is deliberately conservative when counters are ambiguous.
        let purgeable_outside_base_and_external = purgeable
            .saturating_sub(free)
            .saturating_sub(inactive)
            .saturating_sub(external);
        let purgeable_credit = purgeable_outside_base_and_external / 2;
        let excess_external = external.saturating_sub(inactive);
        let external_credit = excess_external / 4;
        let raw_bonus = purgeable_credit.saturating_add(external_credit);
        let non_locked = total_u128.saturating_sub(wired).saturating_sub(compressed);
        let ceiling = non_locked.saturating_mul(7) / 8;
        raw_bonus.min(ceiling.saturating_sub(base_available))
    } else {
        0
    };

    let reclaimable = inactive.checked_add(bonus)?;
    let available = free.checked_add(reclaimable)?;
    if available > total_u128 {
        return None;
    }

    Some(Accounting {
        total,
        free: u64::try_from(free).ok()?,
        reclaimable: u64::try_from(reclaimable).ok()?,
        compressed: u64::try_from(compressed).ok()?,
        available: u64::try_from(available).ok()?,
    })
}

// ---------------------------------------------------------------------------
// Swap activity and pressure hysteresis (pure, unit tested)
// ---------------------------------------------------------------------------

const MIB: u64 = 1024 * 1024;

/// Swap-out rate at or above which pressure closes: 8 MiB/s.
const SWAP_CLOSE_BYTES_PER_SEC: u64 = 8 * MIB;
/// Swap-out rate strictly below which recovery is possible: 1 MiB/s.
const SWAP_RECOVER_BYTES_PER_SEC: u64 = MIB;
/// The high swap-out rate must be sustained for 5 seconds.
const SWAP_CLOSE_SUSTAIN_MS: u64 = 5_000;
/// Calm swap-out activity must be sustained for 30 seconds.
const SWAP_RECOVER_SUSTAIN_MS: u64 = 30_000;

const LEVEL_NORMAL: u8 = 0;
const LEVEL_WARNING: u8 = 1;
const LEVEL_CRITICAL: u8 = 2;
const LEVEL_UNKNOWN: u8 = u8::MAX;

const SAMPLE_GAP_MS: u64 = 1_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PressureObservation {
    closed: bool,
    mild: bool,
    swap_bytes_per_sec: Option<u64>,
    clock_regressed: bool,
    counter_regressed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct PressureTracker {
    closed: bool,
    baseline_established: bool,
    last_sample_ms: Option<u64>,
    last_swapouts_pages: Option<u64>,
    high_since_ms: Option<u64>,
    calm_since_ms: Option<u64>,
    last_alert_generation: Option<u64>,
    reason: Option<&'static str>,
    /// Critical, missing or heavy swap-out evidence not yet followed by calm.
    severe: bool,
    severe_calm_since_ms: Option<u64>,
}

impl PressureTracker {
    fn reason(&self) -> &'static str {
        self.reason.unwrap_or("initializing")
    }

    // The daemon normally samples every 500 ms. A stale sample can no
    // longer attest to normal kernel pressure during the intervening gap.
    fn check_sampling_gap(&mut self, now_ms: u64) {
        if self
            .last_sample_ms
            .is_some_and(|last| now_ms.saturating_sub(last) > SAMPLE_GAP_MS)
        {
            self.calm_since_ms = None;
            if self.closed && self.reason == Some("calm_recovery_pending") {
                self.reason = Some("sampling_gap_interrupted_recovery");
            }
        }
    }

    /// Advance pressure state using the caller's monotonic clock.
    ///
    /// A fresh or repeated notification alert closes immediately and resets
    /// the calm window, even when the notification level is unchanged. A
    /// retained notification alert is reconciled only after 30 seconds of
    /// continuously normal sysctl pressure and swap-out activity strictly
    /// below 1 MiB/s. Active sysctl warning or critical pressure always closes
    /// and clears recovery windows regardless of the notification level.
    /// Missing or invalid pressure inputs, regressed clocks, and regressed
    /// counters never reopen a closed state. Reading gaps between valid
    /// samples preserve an already running window because the swap-out counter
    /// is cumulative and the measured delta covers the full gap.
    fn observe(
        &mut self,
        now_ms: u64,
        swapouts_pages: u64,
        page_size: u64,
        notification: Option<NotificationSnapshot>,
        sysctl_level: Option<u8>,
    ) -> PressureObservation {
        let mut clock_regressed = false;
        let mut counter_regressed = false;
        let mut swap_bytes_per_sec: Option<u64> = None;
        let mut skip_thresholds = false;
        let stale_gap = self
            .last_sample_ms
            .is_some_and(|last| now_ms > last && now_ms - last > SAMPLE_GAP_MS);

        if let (Some(last_ms), Some(last_pages)) = (self.last_sample_ms, self.last_swapouts_pages) {
            if now_ms <= last_ms {
                clock_regressed = true;
                skip_thresholds = true;
            } else if swapouts_pages < last_pages {
                counter_regressed = true;
                skip_thresholds = true;
            } else if page_size != 0 {
                let elapsed_ms = now_ms - last_ms;
                let delta_pages = swapouts_pages - last_pages;
                let delta_bytes = u128::from(delta_pages) * u128::from(page_size);
                let rate = delta_bytes
                    .saturating_mul(1_000)
                    .checked_div(u128::from(elapsed_ms))
                    .unwrap_or(0);
                swap_bytes_per_sec = Some(u64::try_from(rate).unwrap_or(u64::MAX));
            }
        }

        self.last_sample_ms = Some(now_ms);
        self.last_swapouts_pages = Some(swapouts_pages);

        let alert_level = notification
            .is_some_and(|snapshot| matches!(snapshot.level, LEVEL_WARNING | LEVEL_CRITICAL));
        // Alert generations only advance for warning/critical events. Track
        // unseen generations even if a later normal event already overwrote
        // the level byte before this sample.
        let alert_generation = notification.map_or(0, |snapshot| snapshot.alert_generation);
        let mut fresh_alert = false;
        if alert_generation != 0 && self.last_alert_generation != Some(alert_generation) {
            fresh_alert = true;
            self.last_alert_generation = Some(alert_generation);
        }

        let notifications_unavailable = notification.is_none();
        let sysctl_known = matches!(
            sysctl_level,
            Some(LEVEL_NORMAL | LEVEL_WARNING | LEVEL_CRITICAL)
        );
        let sysctl_active = matches!(sysctl_level, Some(LEVEL_WARNING | LEVEL_CRITICAL));
        let pressure_unavailable = notifications_unavailable || !sysctl_known;
        if !skip_thresholds && swap_bytes_per_sec.is_some() {
            self.baseline_established = true;
        }

        if skip_thresholds {
            // The interval is unusable for sustain evidence. Never recover on
            // uncertainty; a fresh or retained alert, active sysctl pressure,
            // or unavailable evidence still closes immediately, and an
            // already closed state is otherwise preserved.
            if fresh_alert || alert_level || sysctl_active || pressure_unavailable {
                self.closed = true;
                self.reason = Some(if fresh_alert || alert_level {
                    "notification_alert"
                } else if sysctl_active {
                    sysctl_active_reason(sysctl_level)
                } else {
                    "pressure_evidence_unavailable"
                });
            } else if !self.closed || self.reason.is_none() {
                self.reason = Some("measurement_regressed");
            }
            self.high_since_ms = None;
            self.calm_since_ms = None;
        } else if fresh_alert || sysctl_active || pressure_unavailable {
            // Fresh alerts, active kernel pressure, and missing evidence are
            // authoritative. Do not start a calm window on this observation.
            self.closed = true;
            self.high_since_ms = None;
            self.calm_since_ms = None;
            self.reason = Some(if fresh_alert {
                "fresh_notification_alert"
            } else if sysctl_active {
                sysctl_active_reason(sysctl_level)
            } else {
                "pressure_evidence_unavailable"
            });
        } else {
            match swap_bytes_per_sec {
                Some(rate) if rate >= SWAP_CLOSE_BYTES_PER_SEC => {
                    self.calm_since_ms = None;
                    if self.closed {
                        self.high_since_ms = None;
                        self.reason = Some("closed_swapout_rate_at_or_above_close");
                    } else {
                        let since = *self.high_since_ms.get_or_insert(now_ms);
                        if now_ms.saturating_sub(since) >= SWAP_CLOSE_SUSTAIN_MS {
                            self.closed = true;
                            self.high_since_ms = None;
                            self.reason = Some("swapout_rate_sustained_close");
                        } else {
                            self.reason = Some("swapout_rate_close_pending");
                        }
                    }
                }
                Some(rate) if rate < SWAP_RECOVER_BYTES_PER_SEC => {
                    self.high_since_ms = None;
                    if self.closed {
                        let since = *self.calm_since_ms.get_or_insert(now_ms);
                        if now_ms.saturating_sub(since) >= SWAP_RECOVER_SUSTAIN_MS {
                            self.closed = false;
                            self.calm_since_ms = None;
                            self.reason = Some("calm");
                        } else {
                            self.reason = Some("calm_recovery_pending");
                        }
                    } else {
                        self.calm_since_ms = None;
                        self.reason = Some("calm");
                    }
                }
                Some(_) => {
                    // Between recovery and closure thresholds: hold current
                    // state and break both sustain windows.
                    self.high_since_ms = None;
                    self.calm_since_ms = None;
                    self.reason = Some(if self.closed {
                        "closed_swapout_mid_band"
                    } else {
                        "swapout_mid_band"
                    });
                }
                None => {
                    // Warmup or otherwise unknown rate cannot establish calm
                    // recovery or sustained closure; stay fail-closed until a
                    // swap-rate baseline has been observed.
                    self.high_since_ms = None;
                    self.calm_since_ms = None;
                    self.reason = Some(if self.closed {
                        "closed_swapout_rate_unknown"
                    } else if !self.baseline_established {
                        "swap_rate_baseline"
                    } else {
                        "swapout_rate_unknown"
                    });
                }
            }
        }

        // A retained level is old news once the kernel reports another one. A
        // new alert counts unless it is known to be only a warning. macOS may
        // never deliver an alert to this process, so a level that is still
        // unknown says nothing: the sampled kernel level is the evidence.
        let critical = sysctl_level == Some(LEVEL_CRITICAL)
            || (fresh_alert
                && notification.is_some_and(|snapshot| snapshot.level != LEVEL_WARNING));
        let heavy_swap = swap_bytes_per_sec.is_some_and(|rate| rate >= SWAP_CLOSE_BYTES_PER_SEC);
        let quiet = !skip_thresholds
            && !stale_gap
            && swap_bytes_per_sec.is_some_and(|rate| rate < SWAP_RECOVER_BYTES_PER_SEC);
        // Kernel warnings come and go for hours on a busy Mac. Severity has
        // its own calm window, so a warning cannot keep an old burst alive.
        if critical || pressure_unavailable || heavy_swap {
            self.severe = true;
            self.severe_calm_since_ms = None;
        } else if quiet {
            let since = *self.severe_calm_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= SWAP_RECOVER_SUSTAIN_MS {
                self.severe = false;
            }
        } else {
            self.severe_calm_since_ms = None;
        }
        let closed = self.closed || !self.baseline_established;
        let mild = self.closed && self.baseline_established && quiet && !self.severe;
        PressureObservation {
            closed,
            mild,
            swap_bytes_per_sec,
            clock_regressed,
            counter_regressed,
        }
    }

    /// A required measurement was missing or invalid. Preserve the current
    /// open/closed state, but break sustain windows and discard the swap
    /// baseline so the next valid observation cannot reopen from the gap.
    fn mark_missing(&mut self) {
        self.baseline_established = false;
        self.last_sample_ms = None;
        self.last_swapouts_pages = None;
        self.high_since_ms = None;
        self.calm_since_ms = None;
        if !self.closed {
            self.reason = Some("measurement_missing");
        } else if self.reason == Some("calm_recovery_pending") {
            self.reason = Some("closed_measurement_unavailable");
        }
    }

    fn recovery_diagnostic(&self, now_ms: u64) -> String {
        if self.closed || !self.baseline_established {
            match self.calm_since_ms {
                Some(since) => {
                    let elapsed = now_ms.saturating_sub(since);
                    format!(
                        "recovery_state=closed_calm_pending({elapsed}/{SWAP_RECOVER_SUSTAIN_MS}ms)"
                    )
                }
                None => "recovery_state=closed".to_owned(),
            }
        } else {
            match self.high_since_ms {
                Some(since) => {
                    let elapsed = now_ms.saturating_sub(since);
                    format!(
                        "recovery_state=open_high_swap_pending({elapsed}/{SWAP_CLOSE_SUSTAIN_MS}ms)"
                    )
                }
                None => "recovery_state=open".to_owned(),
            }
        }
    }
}

fn notification_level_name(notification: Option<NotificationSnapshot>) -> &'static str {
    match notification {
        None => "unavailable",
        Some(snapshot) => pressure_level_name(snapshot.level),
    }
}

fn pressure_level_name(level: u8) -> &'static str {
    match level {
        LEVEL_NORMAL => "normal",
        LEVEL_WARNING => "warning",
        LEVEL_CRITICAL => "critical",
        _ => "unknown",
    }
}

fn sysctl_active_reason(level: Option<u8>) -> &'static str {
    match level {
        Some(LEVEL_CRITICAL) => "sysctl_critical_pressure",
        _ => "sysctl_warning_pressure",
    }
}

fn sysctl_level_name(level: Option<u8>) -> &'static str {
    match level {
        None => "unavailable",
        Some(level) => pressure_level_name(level),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SwapUsage {
    total_bytes: u64,
    free_bytes: u64,
}

fn validate_swap_usage(total_bytes: u64, free_bytes: u64) -> Option<SwapUsage> {
    if free_bytes <= total_bytes {
        Some(SwapUsage {
            total_bytes,
            free_bytes,
        })
    } else {
        None
    }
}

fn pressure_detail_lines(
    notification: Option<NotificationSnapshot>,
    sysctl_level: Option<u8>,
    swap_bytes_per_sec: Option<u64>,
    swap_usage: Option<SwapUsage>,
    tracker: &PressureTracker,
    now_ms: u64,
) -> Vec<String> {
    let swap_total = match swap_usage {
        Some(usage) => format!("swap_total_bytes={}", usage.total_bytes),
        None => "swap_total_bytes=unknown".to_owned(),
    };
    let swap_free = match swap_usage {
        Some(usage) => format!("swap_free_bytes={}", usage.free_bytes),
        None => "swap_free_bytes=unknown".to_owned(),
    };
    let swap_close_mib = SWAP_CLOSE_BYTES_PER_SEC / MIB;
    let swap_recover_mib = SWAP_RECOVER_BYTES_PER_SEC / MIB;
    vec![
        format!(
            "notification_level={}",
            notification_level_name(notification)
        ),
        format!("sysctl_pressure_level={}", sysctl_level_name(sysctl_level)),
        match swap_bytes_per_sec {
            Some(rate) => format!("swapout_bytes_per_sec={rate}"),
            None => "swapout_bytes_per_sec=unknown".to_owned(),
        },
        tracker.recovery_diagnostic(now_ms),
        swap_total,
        swap_free,
        format!("pressure_reason={}", tracker.reason()),
        format!(
            "pressure_thresholds=notification_warning_critical=immediate,sysctl_warning_critical=immediate,swap_close={swap_close_mib}MiB/s,swap_recover={swap_recover_mib}MiB/s,close_hold={SWAP_CLOSE_SUSTAIN_MS}ms,recover_hold={SWAP_RECOVER_SUSTAIN_MS}ms,sampling_gap={SAMPLE_GAP_MS}ms"
        ),
    ]
}

// ---------------------------------------------------------------------------
// libdispatch memory pressure notifications
// ---------------------------------------------------------------------------

const MEMORY_PRESSURE_NORMAL: usize = 0x01;
const MEMORY_PRESSURE_WARN: usize = 0x02;
const MEMORY_PRESSURE_CRITICAL: usize = 0x04;
const MEMORY_PRESSURE_MASK: usize =
    MEMORY_PRESSURE_NORMAL | MEMORY_PRESSURE_WARN | MEMORY_PRESSURE_CRITICAL;

const DISPATCH_QUEUE_PRIORITY_DEFAULT: isize = 0;

/// Pack the notification level in the low byte and the alert generation in
/// the upper 56 bits. A single atomic word keeps both consistent for readers.
const PRESSURE_LEVEL_MASK: u64 = 0xff;
const PRESSURE_GENERATION_MASK: u64 = (1 << 56) - 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NotificationSnapshot {
    level: u8,
    alert_generation: u64,
}

fn pack_pressure_state(level: u8, alert_generation: u64) -> u64 {
    ((alert_generation & PRESSURE_GENERATION_MASK) << 8) | u64::from(level)
}

fn unpack_pressure_state(state: u64) -> NotificationSnapshot {
    NotificationSnapshot {
        level: (state & PRESSURE_LEVEL_MASK) as u8,
        alert_generation: state >> 8,
    }
}

/// Compute the next packed notification state. Every warning or critical
/// event advances the generation, including repeated alerts at the same level.
fn advance_pressure_state(current: u64, level: u8) -> u64 {
    let generation = (current >> 8) & PRESSURE_GENERATION_MASK;
    let next_generation = if matches!(level, LEVEL_WARNING | LEVEL_CRITICAL) {
        generation.wrapping_add(1) & PRESSURE_GENERATION_MASK
    } else {
        generation
    };
    pack_pressure_state(level, next_generation)
}

struct PressureContext {
    state: AtomicU64,
    source: AtomicPtr<c_void>,
}

struct PressureHandle {
    source: *mut c_void,
    context: *mut PressureContext,
}

impl PressureHandle {
    fn new() -> Option<Self> {
        // SAFETY: Ownership of the boxed context is transferred to the
        // dispatch source. It is reclaimed exactly once by
        // `pressure_cancel_handler`, which libdispatch runs after cancellation
        // and after any in-flight event handler has finished.
        let context = Box::into_raw(Box::new(PressureContext {
            state: AtomicU64::new(pack_pressure_state(LEVEL_UNKNOWN, 0)),
            source: AtomicPtr::new(null_mut()),
        }));

        // SAFETY: `dispatch_get_global_queue` returns a process-wide queue
        // valid for the process lifetime.
        let queue = unsafe { dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_DEFAULT, 0) };
        // SAFETY: `_dispatch_source_type_memorypressure` is the libdispatch
        // memory-pressure source type. Handle 0 and the event mask match the
        // public DISPATCH_SOURCE_TYPE_MEMORYPRESSURE contract.
        let source = unsafe {
            dispatch_source_create(
                addr_of!(_dispatch_source_type_memorypressure),
                0,
                MEMORY_PRESSURE_MASK,
                queue,
            )
        };
        if source.is_null() {
            // SAFETY: No dispatch source owns the context when creation fails,
            // so reclaim the allocation here.
            unsafe {
                drop(Box::from_raw(context));
            }
            return None;
        }

        // SAFETY: `source` is a live dispatch source created above and
        // `context` stays alive until the cancel handler runs. The source
        // pointer is stored in the context before `dispatch_resume`, so the
        // event handler cannot observe an uninitialized pointer. Handlers are
        // plain `extern "C"` functions, matching `dispatch_function_t`.
        unsafe {
            dispatch_set_context(source, context.cast());
            dispatch_source_set_event_handler_f(source, Some(pressure_event_handler));
            dispatch_source_set_cancel_handler_f(source, Some(pressure_cancel_handler));
            (*context).source.store(source, Ordering::Release);
            dispatch_resume(source);
        }

        Some(Self { source, context })
    }

    fn snapshot(&self) -> NotificationSnapshot {
        // SAFETY: `context` remains allocated until `PressureHandle::drop`
        // cancels the source and libdispatch invokes the cancel handler. This
        // method takes `&self`, so it cannot be called after drop begins.
        unsafe { unpack_pressure_state((*self.context).state.load(Ordering::Acquire)) }
    }
}

impl Drop for PressureHandle {
    fn drop(&mut self) {
        if !self.source.is_null() {
            // SAFETY: `source` is the live dispatch source created in
            // `PressureHandle::new` and has not been cancelled or released
            // before. Cancellation stops future events; the cancel handler
            // reclaims the boxed context. `dispatch_release` balances the
            // create reference. Neither call touches the context afterwards.
            unsafe {
                dispatch_source_cancel(self.source);
                dispatch_release(self.source);
            }
        }
    }
}

extern "C" fn pressure_event_handler(context: *mut c_void) {
    if context.is_null() {
        return;
    }
    // SAFETY: libdispatch passes the context registered in `PressureHandle::new`.
    // The allocation stays alive until the cancel handler runs, and libdispatch
    // guarantees the cancel handler runs after in-flight event handlers finish.
    let context = unsafe { &*(context.cast::<PressureContext>()) };
    let source = context.source.load(Ordering::Acquire);
    if source.is_null() {
        return;
    }
    // SAFETY: `source` is a live dispatch source until cancellation; the event
    // handler runs only while the source is active.
    let data = unsafe { dispatch_source_get_data(source) };
    let level = if data & MEMORY_PRESSURE_CRITICAL != 0 {
        LEVEL_CRITICAL
    } else if data & MEMORY_PRESSURE_WARN != 0 {
        LEVEL_WARNING
    } else if data & MEMORY_PRESSURE_NORMAL != 0 {
        LEVEL_NORMAL
    } else {
        return;
    };
    let mut current = context.state.load(Ordering::Acquire);
    loop {
        let next = advance_pressure_state(current, level);
        match context.state.compare_exchange_weak(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

extern "C" fn pressure_cancel_handler(context: *mut c_void) {
    if !context.is_null() {
        // SAFETY: `context` came from `Box::into_raw` in `PressureHandle::new`
        // and is reclaimed exactly once here after source cancellation. The
        // matching `PressureHandle::drop` only calls cancel/release.
        unsafe {
            drop(Box::from_raw(context.cast::<PressureContext>()));
        }
    }
}

// ---------------------------------------------------------------------------
// Native system calls
// ---------------------------------------------------------------------------

const KERN_SUCCESS: c_int = 0;
const HOST_VM_INFO64: c_int = 4;

/// `vm_statistics64` from `mach/vm_statistics.h` (revision 2 layout).
#[repr(C)]
#[allow(dead_code)]
struct VmStatistics64 {
    free_count: u32,
    active_count: u32,
    inactive_count: u32,
    wire_count: u32,
    zero_fill_count: u64,
    reactivations: u64,
    pageins: u64,
    pageouts: u64,
    faults: u64,
    cow_faults: u64,
    lookups: u64,
    hits: u64,
    purges: u64,
    purgeable_count: u32,
    speculative_count: u32,
    decompressions: u64,
    compressions: u64,
    swapins: u64,
    swapouts: u64,
    compressor_page_count: u32,
    throttled_count: u32,
    external_page_count: u32,
    internal_page_count: u32,
    total_uncompressed_pages_in_compressor: u64,
    swapped_count: u64,
}

/// `xsw_usage` from `<sys/sysctl.h>` returned by `vm.swapusage`.
#[repr(C)]
#[allow(dead_code)]
struct RawSwapUsage {
    total: u64,
    avail: u64,
    used: u64,
    page_size: u32,
    encrypted: c_int,
}

#[repr(C)]
struct DispatchSourceType {
    _private: [u8; 0],
}

#[link(name = "System")]
unsafe extern "C" {
    fn mach_host_self() -> u32;
    static mach_task_self_: u32;
    fn mach_port_deallocate(task: u32, name: u32) -> c_int;
    fn host_statistics64(
        host: u32,
        flavor: c_int,
        host_info_out: *mut c_int,
        host_info_out_count: *mut u32,
    ) -> c_int;

    static _dispatch_source_type_memorypressure: DispatchSourceType;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
    fn dispatch_source_create(
        source_type: *const DispatchSourceType,
        handle: usize,
        mask: usize,
        queue: *mut c_void,
    ) -> *mut c_void;
    fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
    fn dispatch_source_set_event_handler_f(
        source: *mut c_void,
        handler: Option<extern "C" fn(*mut c_void)>,
    );
    fn dispatch_source_set_cancel_handler_f(
        source: *mut c_void,
        handler: Option<extern "C" fn(*mut c_void)>,
    );
    fn dispatch_source_get_data(source: *mut c_void) -> usize;
    fn dispatch_resume(object: *mut c_void);
    fn dispatch_source_cancel(source: *mut c_void);
    fn dispatch_release(object: *mut c_void);
}

fn query_page_size() -> Option<u64> {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a read-only libc query with no
    // pointers or process state to maintain.
    let value = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if value > 0 {
        u64::try_from(value).ok()
    } else {
        None
    }
}

fn map_sysctl_pressure_level(raw: c_int) -> u8 {
    match raw {
        1 => LEVEL_NORMAL,
        2 => LEVEL_WARNING,
        4 => LEVEL_CRITICAL,
        _ => LEVEL_UNKNOWN,
    }
}

/// Validate pressure inputs for diagnostics. Missing notification support or
/// an unavailable/unrecognized sysctl reading marks the sample degraded and
/// closes pressure in the tracker. The sysctl reading is required alongside
/// every dispatch notification so retained alerts can be reconciled safely.
fn pressure_input_error(
    notification: Option<NotificationSnapshot>,
    sysctl_level: Option<u8>,
) -> Option<&'static str> {
    if notification.is_none() {
        Some("pressure_notifications_unavailable")
    } else {
        match sysctl_level {
            Some(level) if level != LEVEL_UNKNOWN => None,
            _ => Some("memory_pressure_unavailable"),
        }
    }
}

fn query_sysctl_pressure_level() -> Option<u8> {
    let mut raw: c_int = 0;
    let mut length = size_of::<c_int>();
    // SAFETY: The sysctl name is a NUL-terminated C string literal, the output
    // pointer references a writable c_int with matching length, and no new
    // value is supplied. The sysctl is read-only.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            from_mut(&mut raw).cast::<c_void>(),
            &mut length,
            null_mut(),
            0,
        )
    };
    if result == 0 && length == size_of::<c_int>() {
        Some(map_sysctl_pressure_level(raw))
    } else {
        None
    }
}

fn query_total_memory() -> Option<u64> {
    let mut total: u64 = 0;
    let mut length = size_of::<u64>();
    // SAFETY: The sysctl name is a NUL-terminated C string literal, the output
    // pointer references a writable u64 and matching length, and no new value
    // is supplied.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            from_mut(&mut total).cast::<c_void>(),
            &mut length,
            null_mut(),
            0,
        )
    };
    if result == 0 && length == size_of::<u64>() && total > 0 {
        Some(total)
    } else {
        None
    }
}

fn query_swap_usage() -> Option<SwapUsage> {
    let mut raw = RawSwapUsage {
        total: 0,
        avail: 0,
        used: 0,
        page_size: 0,
        encrypted: 0,
    };
    let mut length = size_of::<RawSwapUsage>();
    // SAFETY: The sysctl name is a NUL-terminated C string literal, the output
    // pointer references a writable RawSwapUsage with matching length, and no
    // new value is supplied. The sysctl is read-only.
    let result = unsafe {
        libc::sysctlbyname(
            c"vm.swapusage".as_ptr(),
            from_mut(&mut raw).cast::<c_void>(),
            &mut length,
            null_mut(),
            0,
        )
    };
    if result == 0 && length == size_of::<RawSwapUsage>() {
        validate_swap_usage(raw.total, raw.avail)
    } else {
        None
    }
}

/// Number of 32-bit words required to cover `vm_statistics64` through
/// `compressor_page_count`, the minimum required field this sampler consumes.
const VM_STATS_MIN_WORDS: u32 =
    (offset_of!(VmStatistics64, compressor_page_count) / size_of::<u32>() + 1) as u32;

/// Number of 32-bit words required to also read `external_page_count`.
const VM_STATS_EXTERNAL_WORDS: u32 =
    (offset_of!(VmStatistics64, external_page_count) / size_of::<u32>() + 1) as u32;

fn vm_stats_word_count_sufficient(count: u32) -> bool {
    count >= VM_STATS_MIN_WORDS
}

fn query_vm_counters(host_port: u32) -> Option<VmCounters> {
    let mut raw = std::mem::MaybeUninit::<VmStatistics64>::zeroed();
    let expected_words = (size_of::<VmStatistics64>() / size_of::<u32>()) as u32;
    let mut count = expected_words;
    // SAFETY: `host_port` is a valid host port owned by `Monitor`;
    // `host_statistics64` writes at most `count` 32-bit words into `raw`, whose
    // allocation is at least that size. The flavor and word count match
    // HOST_VM_INFO64 / HOST_VM_INFO64_COUNT.
    let result = unsafe {
        host_statistics64(
            host_port,
            HOST_VM_INFO64,
            raw.as_mut_ptr().cast::<c_int>(),
            &mut count,
        )
    };
    if result != KERN_SUCCESS || !vm_stats_word_count_sufficient(count) {
        return None;
    }
    // SAFETY: `raw` was zero-initialized (so every byte is initialized) and the
    // kernel initialized at least `VM_STATS_MIN_WORDS` words, covering every
    // required field read below through `compressor_page_count`.
    let raw = unsafe { raw.assume_init() };
    Some(VmCounters {
        free_pages: u64::from(raw.free_count),
        inactive_pages: u64::from(raw.inactive_count),
        wired_pages: u64::from(raw.wire_count),
        purgeable_pages: u64::from(raw.purgeable_count),
        external_pages: if count >= VM_STATS_EXTERNAL_WORDS {
            u64::from(raw.external_page_count)
        } else {
            0
        },
        compressor_pages: u64::from(raw.compressor_page_count),
        swapouts_pages: raw.swapouts,
    })
}

// ---------------------------------------------------------------------------
// Synthetic unit tests (pure state only; no live measurements or processes)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: u64 = 4096;
    const GIB: u64 = 1024 * 1024 * 1024;

    fn counters(free: u64, inactive: u64, compressor: u64, swapouts: u64) -> VmCounters {
        VmCounters {
            free_pages: free,
            inactive_pages: inactive,
            wired_pages: 0,
            purgeable_pages: 0,
            external_pages: 0,
            compressor_pages: compressor,
            swapouts_pages: swapouts,
        }
    }

    fn notification(level: u8, alert_generation: u64) -> Option<NotificationSnapshot> {
        Some(NotificationSnapshot {
            level,
            alert_generation,
        })
    }

    fn normal_notification() -> Option<NotificationSnapshot> {
        notification(LEVEL_NORMAL, 0)
    }

    fn observe(
        tracker: &mut PressureTracker,
        now_ms: u64,
        swapouts_pages: u64,
        notification: Option<NotificationSnapshot>,
        sysctl_level: Option<u8>,
    ) -> PressureObservation {
        tracker.observe(now_ms, swapouts_pages, PAGE, notification, sysctl_level)
    }

    #[test]
    fn accounting_counts_only_free_and_inactive() {
        let page = 16 * 1024;
        let total = 16 * GIB;
        let result = account_memory(
            counters(1_000, 2_000, 700, 42),
            page,
            total,
            Some(LEVEL_NORMAL),
            Some(0),
        )
        .expect("synthetic accounting must be valid");
        assert_eq!(result.total, total);
        assert_eq!(result.free, 1_000 * page);
        assert_eq!(result.reclaimable, 2_000 * page);
        assert_eq!(result.compressed, 700 * page);
        assert_eq!(result.available, 3_000 * page);
        // Compression footprint is reported in diagnostics and does not inflate availability.
        assert_eq!(
            accounting_detail_lines(result),
            [
                format!("free_bytes={}", 1_000 * page),
                format!("reclaimable_bytes={}", 2_000 * page),
                format!("compressed_bytes={}", 700 * page),
            ]
        );
        assert!(result.available < total);
    }

    #[test]
    fn accounting_credits_reclaimable_cache_only_when_calm_and_zero_swapout() {
        let page = 16 * 1024;
        let gib_pages = GIB / page;
        let total = 24 * GIB;
        // Realistic Apple Silicon snapshot: low free + inactive (2.5 GiB),
        // healthy external file cache (10 GiB) and purgeable buffers (1 GiB).
        let snapshot = VmCounters {
            free_pages: gib_pages / 2,       // 0.5 GiB
            inactive_pages: 2 * gib_pages,   // 2.0 GiB
            wired_pages: 4 * gib_pages,      // 4.0 GiB
            purgeable_pages: gib_pages,      // 1.0 GiB overlaps free/inactive/external -> 0 credit
            external_pages: 10 * gib_pages,  // 10.0 GiB -> 25% of (10 - 2) = 2.0 GiB
            compressor_pages: 3 * gib_pages, // 3.0 GiB
            swapouts_pages: 0,
        };
        let base_free = snapshot.free_pages * page;
        let base_inactive = snapshot.inactive_pages * page;
        let base_available = base_free + base_inactive;
        let expected_bonus = 8 * GIB / 4; // 2.0 GiB; overlapping purgeable adds nothing

        // Calm + zero swapout credits conservative reclaimable cache.
        let calm = account_memory(snapshot, page, total, Some(LEVEL_NORMAL), Some(0))
            .expect("calm accounting valid");
        assert_eq!(calm.free, base_free);
        assert_eq!(calm.reclaimable, base_inactive + expected_bonus);
        assert_eq!(calm.compressed, 3 * GIB);
        assert_eq!(calm.available, base_available + expected_bonus);
        assert!(calm.available < total - (4 * GIB) - (3 * GIB));
        assert_eq!(
            accounting_detail_lines(calm),
            [
                format!("free_bytes={}", calm.free),
                format!("reclaimable_bytes={}", calm.reclaimable),
                format!("compressed_bytes={}", calm.compressed),
            ]
        );

        // Warning / critical / unknown pressure drops strictly back to free + inactive.
        for level in [
            Some(LEVEL_WARNING),
            Some(LEVEL_CRITICAL),
            Some(LEVEL_UNKNOWN),
            None,
        ] {
            let under_pressure = account_memory(snapshot, page, total, level, Some(0))
                .expect("pressure accounting valid");
            assert_eq!(under_pressure.reclaimable, base_inactive);
            assert_eq!(under_pressure.available, base_available);
        }

        // Non-zero or unknown swapout rate drops strictly back to free + inactive.
        for swapout in [Some(1), Some(MIB), None] {
            let swapping = account_memory(snapshot, page, total, Some(LEVEL_NORMAL), swapout)
                .expect("swapout accounting valid");
            assert_eq!(swapping.reclaimable, base_inactive);
            assert_eq!(swapping.available, base_available);
        }

        // Excessive non-overlapping purgeable/external counts are capped
        // sensibly below `total - wired - compressed`.
        let capped_snapshot = VmCounters {
            free_pages: gib_pages,
            inactive_pages: gib_pages,
            wired_pages: 4 * gib_pages,
            purgeable_pages: 60 * gib_pages,
            external_pages: 20 * gib_pages,
            compressor_pages: 4 * gib_pages,
            swapouts_pages: 0,
        };
        let non_locked = total - (4 * GIB) - (4 * GIB); // 16 GiB
        let capped = account_memory(capped_snapshot, page, total, Some(LEVEL_NORMAL), Some(0))
            .expect("capped accounting valid");
        assert_eq!(capped.available, non_locked * 7 / 8);
        assert!(capped.available < non_locked);
    }

    #[test]
    fn accounting_never_double_counts_purgeable_overlaps() {
        let page = 16 * 1024;
        let gib_pages = GIB / page;
        let total = 64 * GIB;

        // Purgeable bytes lying entirely inside already-credited free and
        // inactive pages earn no additional bonus.
        let base_overlap = VmCounters {
            free_pages: gib_pages,
            inactive_pages: 2 * gib_pages,
            wired_pages: 8 * gib_pages,
            purgeable_pages: 3 * gib_pages,
            external_pages: 0,
            compressor_pages: 4 * gib_pages,
            swapouts_pages: 0,
        };
        let base_result = account_memory(base_overlap, page, total, Some(LEVEL_NORMAL), Some(0))
            .expect("base-overlap accounting valid");
        assert_eq!(base_result.reclaimable, 2 * GIB);
        assert_eq!(base_result.available, 3 * GIB);

        // Purgeable pages overlapping external pages cannot add a separate
        // purgeable credit; the bonus equals the result with no purgeable
        // pages present and only the conservative external fraction remains.
        let external_overlap = VmCounters {
            free_pages: gib_pages,
            inactive_pages: gib_pages,
            wired_pages: 8 * gib_pages,
            purgeable_pages: 5 * gib_pages,
            external_pages: 5 * gib_pages,
            compressor_pages: 4 * gib_pages,
            swapouts_pages: 0,
        };
        let without_purgeable = VmCounters {
            purgeable_pages: 0,
            ..external_overlap
        };
        let overlap_result =
            account_memory(external_overlap, page, total, Some(LEVEL_NORMAL), Some(0))
                .expect("external-overlap accounting valid");
        let baseline_result =
            account_memory(without_purgeable, page, total, Some(LEVEL_NORMAL), Some(0))
                .expect("baseline accounting valid");
        assert_eq!(overlap_result, baseline_result);
        assert_eq!(overlap_result.reclaimable, GIB + (4 * GIB / 4));

        // Only purgeable bytes conservatively beyond free, inactive, and
        // external can receive the 50% fraction.
        let disjoint_purgeable = VmCounters {
            free_pages: gib_pages,
            inactive_pages: gib_pages,
            wired_pages: 8 * gib_pages,
            purgeable_pages: 4 * gib_pages,
            external_pages: 0,
            compressor_pages: 4 * gib_pages,
            swapouts_pages: 0,
        };
        let disjoint = account_memory(disjoint_purgeable, page, total, Some(LEVEL_NORMAL), Some(0))
            .expect("disjoint purgeable accounting valid");
        assert_eq!(disjoint.reclaimable, 2 * GIB); // 1 GiB inactive + 50% of 2 GiB
        assert_eq!(disjoint.available, 3 * GIB);
    }

    #[test]
    fn accounting_rejects_missing_or_impossible_values() {
        assert!(account_memory(counters(10, 10, 0, 0), 0, 16 * GIB, None, None).is_none());
        assert!(account_memory(counters(10, 10, 0, 0), PAGE, 0, None, None).is_none());
        // Available pages exceed physical memory.
        assert!(account_memory(counters(1, 1, 0, 0), 1024, 1024, None, None).is_none());
        // Compressor footprint alone exceeds physical memory.
        assert!(account_memory(counters(0, 0, 2, 0), 1024, 1024, None, None).is_none());
        // Wired plus compressor exceeds physical memory.
        let mut impossible_locked = counters(0, 0, 1, 0);
        impossible_locked.wired_pages = 1;
        assert!(account_memory(impossible_locked, 1024, 1024, None, None).is_none());
        // Huge synthetic values fail closed without overflowing.
        assert!(
            account_memory(counters(1 << 40, 0, 0, 0), 1 << 30, u64::MAX, None, None).is_none()
        );
        // Exact fit at the physical limit is accepted.
        let exact = account_memory(
            counters(1, 0, 0, 0),
            1024,
            1024,
            Some(LEVEL_NORMAL),
            Some(0),
        )
        .unwrap();
        assert_eq!(exact.available, 1024);
    }

    #[test]
    fn high_swap_rate_closes_after_five_seconds() {
        let mut tracker = PressureTracker::default();
        // First sample fails closed until swap-rate baseline is established.
        let baseline = observe(
            &mut tracker,
            0,
            0,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(baseline.closed);
        assert_eq!(baseline.swap_bytes_per_sec, None);
        assert_eq!(tracker.reason(), "swap_rate_baseline");

        // 4096 pages over 1 s = 16 MiB/s. Baseline is established; close window starts.
        let first = observe(
            &mut tracker,
            1_000,
            4_096,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert_eq!(first.swap_bytes_per_sec, Some(16 * MIB));
        assert!(!first.closed);

        // Same 16 MiB/s average across the next 5 s; sustain reaches 5 s.
        let closed = observe(
            &mut tracker,
            6_000,
            4_096 + 5 * 4_096,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert_eq!(closed.swap_bytes_per_sec, Some(16 * MIB));
        assert!(closed.closed);
    }

    #[test]
    fn brief_swap_burst_does_not_close() {
        let mut tracker = PressureTracker::default();
        // First sample fails closed pending swap-rate baseline.
        assert!(
            observe(
                &mut tracker,
                0,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        let burst = observe(
            &mut tracker,
            1_000,
            4_096,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(!burst.closed);
        let calm = observe(
            &mut tracker,
            2_000,
            4_096,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(!calm.closed);
        // New burst starts a fresh window rather than extending the old one.
        let restart = observe(
            &mut tracker,
            3_000,
            8_192,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(!restart.closed);
        let still_short = observe(
            &mut tracker,
            5_000,
            8_192 + 2 * 4_096,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert_eq!(still_short.swap_bytes_per_sec, Some(16 * MIB));
        assert!(!still_short.closed);
    }

    #[test]
    fn recovery_requires_thirty_calm_seconds() {
        let mut tracker = PressureTracker::default();
        let warned = observe(
            &mut tracker,
            0,
            0,
            notification(LEVEL_WARNING, 1),
            Some(LEVEL_NORMAL),
        );
        assert!(warned.closed);
        let normal = observe(
            &mut tracker,
            1_000,
            0,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(normal.closed);
        let almost = observe(
            &mut tracker,
            30_999,
            0,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(almost.closed);
        let recovered = observe(
            &mut tracker,
            31_000,
            0,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(!recovered.closed);
    }

    #[test]
    fn mid_band_swap_breaks_recovery_window() {
        let mut tracker = PressureTracker::default();
        assert!(
            observe(
                &mut tracker,
                0,
                0,
                notification(LEVEL_WARNING, 1),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                1_000,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );

        // 76 MiB over 19 s = 4 MiB/s, between recovery and closure thresholds.
        let mid = observe(
            &mut tracker,
            20_000,
            19 * 4 * 256,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert_eq!(mid.swap_bytes_per_sec, Some(4 * MIB));
        assert!(mid.closed);

        let restart = observe(
            &mut tracker,
            21_000,
            19 * 4 * 256,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(restart.closed);
        assert!(
            observe(
                &mut tracker,
                50_999,
                19 * 4 * 256,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                51_000,
                19 * 4 * 256,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
    }

    #[test]
    fn recovery_threshold_is_strict() {
        let mut tracker = PressureTracker::default();
        assert!(
            observe(
                &mut tracker,
                0,
                0,
                notification(LEVEL_WARNING, 1),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        // Exactly 1 MiB/s over the interval is not calm.
        let boundary = observe(
            &mut tracker,
            1_000,
            256,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert_eq!(boundary.swap_bytes_per_sec, Some(MIB));
        assert!(boundary.closed);
        // Tracker must now observe a fresh 30 s calm window.
        assert!(
            observe(
                &mut tracker,
                2_000,
                256,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                31_999,
                256,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                32_000,
                256,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
    }

    #[test]
    fn notifications_close_immediately_and_unknown_fails_closed() {
        let mut tracker = PressureTracker::default();
        // First sample fails closed pending swap-rate baseline; second opens.
        assert!(
            observe(
                &mut tracker,
                0,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                50,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                100,
                0,
                notification(LEVEL_CRITICAL, 1),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                200,
                0,
                notification(LEVEL_WARNING, 2),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        // Returning to normal still waits out the calm window.
        assert!(
            observe(
                &mut tracker,
                300,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                30_299,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                30_300,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );

        let mut unknown = PressureTracker::default();
        assert!(
            observe(
                &mut unknown,
                0,
                0,
                notification(LEVEL_UNKNOWN, 0),
                Some(LEVEL_UNKNOWN)
            )
            .closed
        );
        assert!(
            observe(
                &mut unknown,
                60_000,
                0,
                notification(LEVEL_UNKNOWN, 0),
                Some(LEVEL_UNKNOWN)
            )
            .closed
        );
    }

    #[test]
    fn idle_gap_preserves_stable_windows() {
        let mut close = PressureTracker::default();
        assert!(observe(&mut close, 0, 0, normal_notification(), Some(LEVEL_NORMAL)).closed);
        observe(
            &mut close,
            1_000,
            4_096,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        // 16 MiB/s average over the 9 s idle gap = 144 MiB = 36_864 pages.
        let across_gap = observe(
            &mut close,
            10_000,
            4_096 + 36_864,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert_eq!(across_gap.swap_bytes_per_sec, Some(16 * MIB));
        assert!(across_gap.closed);

        let mut recover = PressureTracker::default();
        observe(
            &mut recover,
            0,
            0,
            notification(LEVEL_WARNING, 1),
            Some(LEVEL_NORMAL),
        );
        observe(
            &mut recover,
            1_000,
            0,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        let across_idle = observe(
            &mut recover,
            40_000,
            0,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(!across_idle.closed);
    }

    #[test]
    fn clock_regression_never_recovers() {
        let mut open = PressureTracker::default();
        // Establish swap baseline first so tracker is genuinely open.
        assert!(
            observe(
                &mut open,
                4_500,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL),
            )
            .closed
        );
        assert!(
            !observe(
                &mut open,
                5_000,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL),
            )
            .closed
        );
        let regressed = observe(
            &mut open,
            4_000,
            4_096,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(regressed.clock_regressed);
        assert_eq!(regressed.swap_bytes_per_sec, None);
        assert!(!regressed.closed);

        let mut closed = PressureTracker::default();
        assert!(
            observe(
                &mut closed,
                5_000,
                0,
                notification(LEVEL_WARNING, 1),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        let regressed = observe(
            &mut closed,
            4_000,
            0,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(regressed.clock_regressed);
        assert!(regressed.closed);
    }

    #[test]
    fn swap_counter_regression_breaks_recovery() {
        let mut tracker = PressureTracker::default();
        assert!(
            observe(
                &mut tracker,
                0,
                1_000,
                notification(LEVEL_WARNING, 1),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        let reset = observe(
            &mut tracker,
            1_000,
            500,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(reset.counter_regressed);
        assert_eq!(reset.swap_bytes_per_sec, None);
        assert!(reset.closed);
        // Calm window begins only after the reset observation.
        assert!(
            observe(
                &mut tracker,
                2_000,
                500,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                31_999,
                500,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                32_000,
                500,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
    }

    #[test]
    fn warning_and_unknown_stay_closed_across_regressions() {
        for level in [LEVEL_WARNING, LEVEL_CRITICAL] {
            let mut clock = PressureTracker::default();
            assert!(
                observe(
                    &mut clock,
                    4_500,
                    0,
                    normal_notification(),
                    Some(LEVEL_NORMAL)
                )
                .closed
            );
            assert!(
                !observe(
                    &mut clock,
                    5_000,
                    0,
                    normal_notification(),
                    Some(LEVEL_NORMAL)
                )
                .closed
            );
            let regressed = observe(
                &mut clock,
                4_000,
                4_096,
                notification(level, 1),
                Some(LEVEL_NORMAL),
            );
            assert!(regressed.clock_regressed);
            assert!(regressed.closed);

            let mut counter = PressureTracker::default();
            assert!(
                observe(
                    &mut counter,
                    0,
                    1_000,
                    normal_notification(),
                    Some(LEVEL_NORMAL)
                )
                .closed
            );
            assert!(
                !observe(
                    &mut counter,
                    500,
                    1_000,
                    normal_notification(),
                    Some(LEVEL_NORMAL)
                )
                .closed
            );
            let reset = observe(
                &mut counter,
                1_000,
                500,
                notification(level, 1),
                Some(LEVEL_NORMAL),
            );
            assert!(reset.counter_regressed);
            assert!(reset.closed);
        }

        let mut unknown_clock = PressureTracker::default();
        assert!(
            observe(
                &mut unknown_clock,
                4_500,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut unknown_clock,
                5_000,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        let regressed = observe(
            &mut unknown_clock,
            4_000,
            4_096,
            notification(LEVEL_UNKNOWN, 0),
            Some(LEVEL_UNKNOWN),
        );
        assert!(regressed.clock_regressed);
        assert!(regressed.closed);

        let mut unknown_counter = PressureTracker::default();
        assert!(
            observe(
                &mut unknown_counter,
                0,
                1_000,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut unknown_counter,
                500,
                1_000,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        let reset = observe(
            &mut unknown_counter,
            1_000,
            500,
            notification(LEVEL_UNKNOWN, 0),
            Some(LEVEL_UNKNOWN),
        );
        assert!(reset.counter_regressed);
        assert!(reset.closed);
    }

    #[test]
    fn sysctl_pressure_level_mapping_and_input_errors() {
        assert_eq!(map_sysctl_pressure_level(1), LEVEL_NORMAL);
        assert_eq!(map_sysctl_pressure_level(2), LEVEL_WARNING);
        assert_eq!(map_sysctl_pressure_level(4), LEVEL_CRITICAL);
        for raw in [0, 3, 5, -1, c_int::MAX] {
            assert_eq!(map_sysctl_pressure_level(raw), LEVEL_UNKNOWN);
        }

        assert_eq!(
            pressure_input_error(None, Some(LEVEL_NORMAL)),
            Some("pressure_notifications_unavailable")
        );
        assert_eq!(
            pressure_input_error(normal_notification(), Some(LEVEL_NORMAL)),
            None
        );
        assert_eq!(
            pressure_input_error(normal_notification(), Some(LEVEL_WARNING)),
            None
        );
        assert_eq!(
            pressure_input_error(notification(LEVEL_UNKNOWN, 0), Some(LEVEL_NORMAL)),
            None
        );
        assert_eq!(
            pressure_input_error(normal_notification(), Some(LEVEL_UNKNOWN)),
            Some("memory_pressure_unavailable")
        );
        assert_eq!(
            pressure_input_error(normal_notification(), None),
            Some("memory_pressure_unavailable")
        );
        assert_eq!(
            pressure_input_error(notification(LEVEL_UNKNOWN, 0), Some(LEVEL_UNKNOWN)),
            Some("memory_pressure_unavailable")
        );
    }

    #[test]
    fn startup_unknown_with_normal_sysctl_fails_closed_until_baseline_then_opens() {
        let mut tracker = PressureTracker::default();
        // First sample fails closed until swap-rate baseline is measured.
        let first = observe(
            &mut tracker,
            0,
            0,
            notification(LEVEL_UNKNOWN, 0),
            Some(LEVEL_NORMAL),
        );
        assert!(first.closed);
        assert_eq!(first.swap_bytes_per_sec, None);
        assert_eq!(tracker.reason(), "swap_rate_baseline");
        assert_eq!(tracker.recovery_diagnostic(0), "recovery_state=closed");

        // Once swap baseline confirms calm with normal sysctl, an unknown
        // startup notification does not hold the tracker closed for 30s.
        let second = observe(
            &mut tracker,
            500,
            0,
            notification(LEVEL_UNKNOWN, 0),
            Some(LEVEL_NORMAL),
        );
        assert!(!second.closed);
        assert_eq!(second.swap_bytes_per_sec, Some(0));
        assert_eq!(tracker.reason(), "calm");
        assert_eq!(tracker.recovery_diagnostic(500), "recovery_state=open");
    }

    #[test]
    fn alert_generation_advances_for_repeated_alerts() {
        let initial = pack_pressure_state(LEVEL_UNKNOWN, 0);
        assert_eq!(unpack_pressure_state(initial).level, LEVEL_UNKNOWN);
        assert_eq!(unpack_pressure_state(initial).alert_generation, 0);

        let warning = advance_pressure_state(initial, LEVEL_WARNING);
        let first = unpack_pressure_state(warning);
        assert_eq!(first.level, LEVEL_WARNING);
        assert_eq!(first.alert_generation, 1);

        // Repeating the same level still advances the generation.
        let warning_again = advance_pressure_state(warning, LEVEL_WARNING);
        let second = unpack_pressure_state(warning_again);
        assert_eq!(second.level, LEVEL_WARNING);
        assert_eq!(second.alert_generation, 2);

        let critical = advance_pressure_state(warning_again, LEVEL_CRITICAL);
        let third = unpack_pressure_state(critical);
        assert_eq!(third.level, LEVEL_CRITICAL);
        assert_eq!(third.alert_generation, 3);

        let normal = advance_pressure_state(critical, LEVEL_NORMAL);
        let normal_snapshot = unpack_pressure_state(normal);
        assert_eq!(normal_snapshot.level, LEVEL_NORMAL);
        assert_eq!(normal_snapshot.alert_generation, 3);

        let later_warning = advance_pressure_state(normal, LEVEL_WARNING);
        assert_eq!(unpack_pressure_state(later_warning).alert_generation, 4);
    }

    #[test]
    fn stalled_sampling_cannot_clear_a_retained_alert() {
        let mut tracker = PressureTracker::default();
        for now in [0, 500, 31_000] {
            tracker.check_sampling_gap(now);
            assert!(
                observe(
                    &mut tracker,
                    now,
                    0,
                    notification(LEVEL_WARNING, 1),
                    Some(LEVEL_NORMAL)
                )
                .closed
            );
        }
        assert_eq!(tracker.calm_since_ms, Some(31_000));
    }

    #[test]
    fn stale_warning_reconciles_after_full_calm_window() {
        let mut tracker = PressureTracker::default();
        let sticky_warning = notification(LEVEL_WARNING, 1);

        // Fresh alert closes and does not start the calm window.
        let first = observe(&mut tracker, 0, 0, sticky_warning, Some(LEVEL_NORMAL));
        assert!(first.closed);
        assert_eq!(first.swap_bytes_per_sec, None);

        // Retained alert with normal sysctl and zero swap starts the window.
        let calm_start = observe(&mut tracker, 1_000, 0, sticky_warning, Some(LEVEL_NORMAL));
        assert!(calm_start.closed);
        assert_eq!(calm_start.swap_bytes_per_sec, Some(0));
        assert_eq!(
            tracker.recovery_diagnostic(1_000),
            "recovery_state=closed_calm_pending(0/30000ms)"
        );

        assert!(observe(&mut tracker, 30_999, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 31_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        // The same retained generation no longer re-closes an open tracker.
        assert!(!observe(&mut tracker, 32_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
    }

    #[test]
    fn alert_generation_closes_even_after_normal_level_overwrite() {
        let mut tracker = PressureTracker::default();
        assert!(
            observe(
                &mut tracker,
                0,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                500,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );

        // A warning event advanced the generation, then a normal event
        // overwrote the level before this sample observed it.
        let overwritten = notification(LEVEL_NORMAL, 1);
        assert!(observe(&mut tracker, 1_000, 0, overwritten, Some(LEVEL_NORMAL)).closed);
        assert_eq!(tracker.recovery_diagnostic(1_000), "recovery_state=closed");

        // Once consumed, the same generation follows normal calm recovery.
        assert!(observe(&mut tracker, 2_000, 0, overwritten, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 32_000, 0, overwritten, Some(LEVEL_NORMAL)).closed);
    }

    #[test]
    fn stale_critical_reconciles_after_full_calm_window() {
        let mut tracker = PressureTracker::default();
        let sticky_critical = notification(LEVEL_CRITICAL, 1);
        assert!(observe(&mut tracker, 0, 0, sticky_critical, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 1_000, 0, sticky_critical, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 30_999, 0, sticky_critical, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 31_000, 0, sticky_critical, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 32_000, 0, sticky_critical, Some(LEVEL_NORMAL)).closed);
    }

    #[test]
    fn repeated_warning_after_reconciliation_resets_calm_window() {
        let mut tracker = PressureTracker::default();
        let warning_one = notification(LEVEL_WARNING, 1);
        assert!(observe(&mut tracker, 0, 0, warning_one, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 1_000, 0, warning_one, Some(LEVEL_NORMAL)).closed);
        // Calm window is still running before the repeated alert.
        assert!(observe(&mut tracker, 20_000, 0, warning_one, Some(LEVEL_NORMAL)).closed);

        // Same level, new generation: close immediately and reset calm.
        let warning_two = notification(LEVEL_WARNING, 2);
        let repeated = observe(&mut tracker, 20_500, 0, warning_two, Some(LEVEL_NORMAL));
        assert!(repeated.closed);
        assert_eq!(tracker.recovery_diagnostic(20_500), "recovery_state=closed");

        // The old window would have expired at 31_000; it must not reopen.
        assert!(observe(&mut tracker, 31_000, 0, warning_two, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 60_999, 0, warning_two, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 61_000, 0, warning_two, Some(LEVEL_NORMAL)).closed);
    }

    #[test]
    fn active_sysctl_warning_closes_even_with_normal_notification() {
        let mut tracker = PressureTracker::default();
        assert!(
            observe(
                &mut tracker,
                0,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                500,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                1_000,
                0,
                normal_notification(),
                Some(LEVEL_WARNING)
            )
            .closed
        );
        // Active sysctl pressure keeps closure and never accumulates calm.
        assert!(
            observe(
                &mut tracker,
                40_000,
                0,
                normal_notification(),
                Some(LEVEL_CRITICAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                41_000,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            observe(
                &mut tracker,
                70_999,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        assert!(
            !observe(
                &mut tracker,
                71_000,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
    }

    #[test]
    fn missing_or_invalid_sysctl_never_reopens_closed_pressure() {
        let mut tracker = PressureTracker::default();
        let sticky_warning = notification(LEVEL_WARNING, 1);
        assert!(observe(&mut tracker, 0, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 1_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);

        // Missing then invalid sysctl evidence both break the calm window.
        assert!(observe(&mut tracker, 20_000, 0, sticky_warning, None).closed);
        assert!(observe(&mut tracker, 21_000, 0, sticky_warning, Some(LEVEL_UNKNOWN)).closed);
        assert!(observe(&mut tracker, 22_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 51_999, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 52_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);

        // Missing dispatch support remains fail-closed even with normal sysctl.
        let mut missing = PressureTracker::default();
        assert!(observe(&mut missing, 0, 0, None, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut missing, 60_000, 0, None, Some(LEVEL_NORMAL)).closed);
    }

    #[test]
    fn missing_required_measurement_breaks_recovery_and_warmup_is_unknown() {
        let mut tracker = PressureTracker::default();
        let sticky_warning = notification(LEVEL_WARNING, 1);
        assert!(observe(&mut tracker, 0, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 1_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);

        // Monitor::read calls mark_missing when a required metric fails.
        tracker.mark_missing();
        assert_eq!(tracker.reason(), "closed_measurement_unavailable");
        let resumed = observe(&mut tracker, 21_000, 0, sticky_warning, Some(LEVEL_NORMAL));
        assert!(resumed.closed);
        assert_eq!(resumed.swap_bytes_per_sec, None);
        assert_eq!(tracker.recovery_diagnostic(21_000), "recovery_state=closed");

        // A fresh baseline and full calm window are required after the gap.
        assert!(observe(&mut tracker, 22_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(observe(&mut tracker, 51_999, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 52_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
    }

    #[test]
    fn pressure_diagnostics_include_levels_rate_and_recovery() {
        let mut tracker = PressureTracker::default();
        let sticky_warning = notification(LEVEL_WARNING, 1);
        let first = observe(&mut tracker, 0, 0, sticky_warning, Some(LEVEL_NORMAL));
        assert_eq!(
            pressure_detail_lines(
                sticky_warning,
                Some(LEVEL_NORMAL),
                first.swap_bytes_per_sec,
                Some(SwapUsage {
                    total_bytes: 2 * GIB,
                    free_bytes: GIB,
                }),
                &tracker,
                0
            ),
            vec![
                "notification_level=warning".to_owned(),
                "sysctl_pressure_level=normal".to_owned(),
                "swapout_bytes_per_sec=unknown".to_owned(),
                "recovery_state=closed".to_owned(),
                format!("swap_total_bytes={}", 2 * GIB),
                format!("swap_free_bytes={GIB}"),
                "pressure_reason=fresh_notification_alert".to_owned(),
                "pressure_thresholds=notification_warning_critical=immediate,sysctl_warning_critical=immediate,swap_close=8MiB/s,swap_recover=1MiB/s,close_hold=5000ms,recover_hold=30000ms,sampling_gap=1500ms".to_owned(),
            ]
        );

        let calm = observe(&mut tracker, 1_000, 0, sticky_warning, Some(LEVEL_NORMAL));
        let lines = pressure_detail_lines(
            sticky_warning,
            Some(LEVEL_NORMAL),
            calm.swap_bytes_per_sec,
            None,
            &tracker,
            1_000,
        );
        assert_eq!(lines[2], "swapout_bytes_per_sec=0");
        assert_eq!(lines[3], "recovery_state=closed_calm_pending(0/30000ms)");
        assert_eq!(lines[4], "swap_total_bytes=unknown");
        assert_eq!(lines[5], "swap_free_bytes=unknown");
        assert_eq!(lines[6], "pressure_reason=calm_recovery_pending");

        assert_eq!(notification_level_name(None), "unavailable");
        assert_eq!(
            notification_level_name(notification(LEVEL_UNKNOWN, 0)),
            "unknown"
        );
        assert_eq!(notification_level_name(normal_notification()), "normal");
        assert_eq!(sysctl_level_name(None), "unavailable");
        assert_eq!(sysctl_level_name(Some(LEVEL_UNKNOWN)), "unknown");
        assert_eq!(sysctl_level_name(Some(LEVEL_CRITICAL)), "critical");
    }

    #[test]
    fn swap_usage_validation_and_native_layout() {
        assert_eq!(
            validate_swap_usage(0, 0),
            Some(SwapUsage {
                total_bytes: 0,
                free_bytes: 0,
            })
        );
        assert_eq!(
            validate_swap_usage(1024, 1024),
            Some(SwapUsage {
                total_bytes: 1024,
                free_bytes: 1024,
            })
        );
        assert_eq!(
            validate_swap_usage(u64::MAX, 0),
            Some(SwapUsage {
                total_bytes: u64::MAX,
                free_bytes: 0,
            })
        );
        assert_eq!(validate_swap_usage(1024, 1025), None);

        // Synthetic layout check only; no system calls are made.
        assert_eq!(size_of::<RawSwapUsage>(), 32);
        assert_eq!(offset_of!(RawSwapUsage, total), 0);
        assert_eq!(offset_of!(RawSwapUsage, avail), 8);
        assert_eq!(offset_of!(RawSwapUsage, used), 16);
        assert_eq!(offset_of!(RawSwapUsage, page_size), 24);
        assert_eq!(offset_of!(RawSwapUsage, encrypted), 28);
    }

    #[test]
    fn close_threshold_is_strict_and_requires_full_five_seconds() {
        let mut tracker = PressureTracker::default();
        // First sample fails closed pending swap-rate baseline.
        assert!(
            observe(
                &mut tracker,
                0,
                0,
                normal_notification(),
                Some(LEVEL_NORMAL)
            )
            .closed
        );
        // 2048 pages * 4096 bytes per 1 s is exactly 8 MiB/s.
        let first = observe(
            &mut tracker,
            1_000,
            2_048,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert_eq!(first.swap_bytes_per_sec, Some(SWAP_CLOSE_BYTES_PER_SEC));
        assert!(!first.closed);
        assert_eq!(tracker.reason(), "swapout_rate_close_pending");
        assert_eq!(
            tracker.recovery_diagnostic(1_000),
            "recovery_state=open_high_swap_pending(0/5000ms)"
        );

        // One millisecond before the sustain window completes, still open.
        let before = observe(
            &mut tracker,
            5_999,
            2_048 + 10_238,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(
            before
                .swap_bytes_per_sec
                .is_some_and(|rate| rate >= SWAP_CLOSE_BYTES_PER_SEC)
        );
        assert!(!before.closed);
        assert_eq!(tracker.reason(), "swapout_rate_close_pending");
        assert_eq!(
            tracker.recovery_diagnostic(5_999),
            "recovery_state=open_high_swap_pending(4999/5000ms)"
        );

        // At exactly five seconds of sustained rate it closes.
        let closed = observe(
            &mut tracker,
            6_000,
            2_048 + 10_238 + 3,
            normal_notification(),
            Some(LEVEL_NORMAL),
        );
        assert!(closed.closed);
        assert_eq!(tracker.reason(), "swapout_rate_sustained_close");
        assert_eq!(tracker.recovery_diagnostic(6_000), "recovery_state=closed");
    }

    #[test]
    fn sampling_gap_interrupts_calm_progress_and_restarts_window() {
        let mut tracker = PressureTracker::default();
        let sticky_warning = notification(LEVEL_WARNING, 1);
        let first = observe(&mut tracker, 0, 0, sticky_warning, Some(LEVEL_NORMAL));
        assert!(first.closed);
        assert_eq!(tracker.reason(), "fresh_notification_alert");

        let calm = observe(&mut tracker, 500, 0, sticky_warning, Some(LEVEL_NORMAL));
        assert!(calm.closed);
        assert_eq!(tracker.reason(), "calm_recovery_pending");
        assert_eq!(
            tracker.recovery_diagnostic(500),
            "recovery_state=closed_calm_pending(0/30000ms)"
        );

        // A stale interval clears the calm window before the next sample.
        tracker.check_sampling_gap(16_000);
        assert_eq!(tracker.calm_since_ms, None);
        assert_eq!(tracker.reason(), "sampling_gap_interrupted_recovery");
        assert_eq!(tracker.recovery_diagnostic(16_000), "recovery_state=closed");

        let restarted = observe(&mut tracker, 16_000, 0, sticky_warning, Some(LEVEL_NORMAL));
        assert!(restarted.closed);
        assert_eq!(tracker.reason(), "calm_recovery_pending");
        assert_eq!(
            tracker.recovery_diagnostic(16_000),
            "recovery_state=closed_calm_pending(0/30000ms)"
        );
        assert!(observe(&mut tracker, 45_999, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert!(!observe(&mut tracker, 46_000, 0, sticky_warning, Some(LEVEL_NORMAL)).closed);
        assert_eq!(tracker.reason(), "calm");
    }

    #[test]
    fn vm_statistics_accepts_shorter_revision_through_compressor() {
        // Synthetic layout/count check only; no system calls are made.
        assert_eq!(size_of::<VmStatistics64>() % size_of::<u32>(), 0);
        assert_eq!(size_of::<VmStatistics64>(), 160);
        assert_eq!(size_of::<VmStatistics64>() / size_of::<u32>(), 40);
        assert_eq!(offset_of!(VmStatistics64, compressor_page_count), 128);
        assert_eq!(VM_STATS_MIN_WORDS, 33);

        assert!(!vm_stats_word_count_sufficient(0));
        assert!(!vm_stats_word_count_sufficient(32));
        assert!(vm_stats_word_count_sufficient(33));
        // Revision 1 (without swapped_count) and current revision are accepted.
        assert!(vm_stats_word_count_sufficient(38));
        assert!(vm_stats_word_count_sufficient(40));
        assert_eq!(size_of::<DispatchSourceType>(), 0);
    }

    #[test]
    fn warning_only_pressure_is_mild_but_other_causes_are_not() {
        let normal = normal_notification();
        let warning = notification(LEVEL_WARNING, 1);

        // Warning sysctl is mild once the swap-rate baseline exists.
        let mut tracker = PressureTracker::default();
        let uninitialised = observe(&mut tracker, 0, 0, normal, Some(LEVEL_WARNING));
        assert!(uninitialised.closed);
        assert!(!uninitialised.mild);
        let mild = observe(&mut tracker, 500, 0, normal, Some(LEVEL_WARNING));
        assert!(mild.closed);
        assert!(mild.mild);

        // A notification warning is mild, and stays so while the gate waits
        // for its calm period after the kernel level returns to normal.
        let mut fresh = PressureTracker::default();
        observe(&mut fresh, 0, 0, normal, Some(LEVEL_NORMAL));
        let warned = observe(&mut fresh, 500, 0, warning, Some(LEVEL_NORMAL));
        assert!(warned.closed && warned.mild);
        let retained = observe(&mut fresh, 1_000, 0, warning, Some(LEVEL_NORMAL));
        assert!(retained.closed && retained.mild);

        // Critical pressure from either source is never mild.
        let mut critical_sysctl = PressureTracker::default();
        observe(&mut critical_sysctl, 0, 0, normal, Some(LEVEL_CRITICAL));
        let critical = observe(&mut critical_sysctl, 500, 0, normal, Some(LEVEL_CRITICAL));
        assert!(critical.closed && !critical.mild);
        let mut critical_notification = PressureTracker::default();
        observe(&mut critical_notification, 0, 0, normal, Some(LEVEL_NORMAL));
        let critical = observe(
            &mut critical_notification,
            500,
            0,
            notification(LEVEL_CRITICAL, 1),
            Some(LEVEL_WARNING),
        );
        assert!(critical.closed && !critical.mild);

        // A new alert of unknown level and missing evidence are never mild.
        let mut unknown_notification = PressureTracker::default();
        observe(&mut unknown_notification, 0, 0, normal, Some(LEVEL_WARNING));
        let unknown = observe(
            &mut unknown_notification,
            500,
            0,
            notification(LEVEL_UNKNOWN, 1),
            Some(LEVEL_WARNING),
        );
        assert!(unknown.closed && !unknown.mild);
        let mut missing_sysctl = PressureTracker::default();
        observe(&mut missing_sysctl, 0, 0, warning, Some(LEVEL_WARNING));
        let missing = observe(&mut missing_sysctl, 500, 0, warning, None);
        assert!(missing.closed && !missing.mild);
        let mut unknown_sysctl = PressureTracker::default();
        observe(&mut unknown_sysctl, 0, 0, normal, Some(LEVEL_NORMAL));
        let unknown = observe(&mut unknown_sysctl, 500, 0, normal, Some(LEVEL_UNKNOWN));
        assert!(unknown.closed && !unknown.mild);
        let mut unavailable = PressureTracker::default();
        observe(&mut unavailable, 0, 0, normal, Some(LEVEL_WARNING));
        let missing = observe(&mut unavailable, 500, 0, None, Some(LEVEL_WARNING));
        assert!(missing.closed && !missing.mild);

        // Elevated or unknown swap-out rate excludes mild even under warning.
        let mut swapping = PressureTracker::default();
        observe(&mut swapping, 0, 0, normal, Some(LEVEL_WARNING));
        let high = observe(&mut swapping, 500, 4_096, normal, Some(LEVEL_WARNING));
        assert!(high.closed && !high.mild);
        let mut mid = PressureTracker::default();
        observe(&mut mid, 0, 0, normal, Some(LEVEL_WARNING));
        let mid_band = observe(&mut mid, 4_000, 4_096, normal, Some(LEVEL_WARNING));
        assert_eq!(mid_band.swap_bytes_per_sec, Some(4 * MIB));
        assert!(mid_band.closed && !mid_band.mild);

        // Stale sampling, clock regression and an earlier swap closure are
        // never mild until a fresh stable baseline returns.
        let mut stale = PressureTracker::default();
        observe(&mut stale, 0, 0, normal, Some(LEVEL_WARNING));
        let mild = observe(&mut stale, 500, 0, normal, Some(LEVEL_WARNING));
        assert!(mild.mild);
        stale.check_sampling_gap(3_000);
        let after_gap = observe(&mut stale, 3_000, 0, normal, Some(LEVEL_WARNING));
        assert!(after_gap.closed && !after_gap.mild);

        let mut regressed = PressureTracker::default();
        observe(&mut regressed, 1_000, 0, normal, Some(LEVEL_WARNING));
        let mild = observe(&mut regressed, 1_500, 0, normal, Some(LEVEL_WARNING));
        assert!(mild.mild);
        let regressed = observe(&mut regressed, 1_400, 0, normal, Some(LEVEL_WARNING));
        assert!(regressed.clock_regressed);
        assert!(regressed.closed && !regressed.mild);

        let mut swapped = PressureTracker::default();
        observe(&mut swapped, 0, 0, normal, Some(LEVEL_NORMAL));
        observe(&mut swapped, 1_000, 4_096, normal, Some(LEVEL_NORMAL));
        let closed = observe(
            &mut swapped,
            6_000,
            4_096 + 5 * 4_096,
            normal,
            Some(LEVEL_NORMAL),
        );
        assert!(closed.closed && !closed.mild);
        let calm_warning = observe(
            &mut swapped,
            7_000,
            4_096 + 5 * 4_096,
            notification(LEVEL_WARNING, 1),
            Some(LEVEL_WARNING),
        );
        assert!(calm_warning.closed && !calm_warning.mild);
    }

    #[test]
    fn lasting_warning_is_mild_when_no_alert_was_ever_delivered() {
        let silent = notification(LEVEL_UNKNOWN, 0);
        let mut tracker = PressureTracker::default();
        observe(&mut tracker, 0, 0, silent, Some(LEVEL_NORMAL));
        observe(&mut tracker, 1_000, 0, silent, Some(LEVEL_NORMAL));
        let warning = observe(&mut tracker, 2_000, 0, silent, Some(LEVEL_WARNING));
        assert!(warning.closed && warning.mild);
        let critical = observe(&mut tracker, 3_000, 0, silent, Some(LEVEL_CRITICAL));
        assert!(critical.closed && !critical.mild);
    }

    #[test]
    fn alert_severity_follows_new_alerts_not_the_retained_level() {
        let warning = Some(LEVEL_WARNING);
        let normal = Some(LEVEL_NORMAL);
        // A critical level that stays in the snapshot stops counting.
        let retained = notification(LEVEL_CRITICAL, 1);
        let mut tracker = PressureTracker::default();
        observe(&mut tracker, 0, 0, retained, normal);
        for t in (1_000..=40_000).step_by(1_000) {
            observe(&mut tracker, t, 0, retained, normal);
        }
        let later = observe(&mut tracker, 41_000, 0, retained, warning);
        assert!(later.closed && later.mild);
        // An alert overwritten before it was read may have been critical.
        let hidden = observe(
            &mut tracker,
            42_000,
            0,
            notification(LEVEL_NORMAL, 2),
            warning,
        );
        assert!(hidden.closed && !hidden.mild);
    }

    #[test]
    fn severe_pressure_expires_after_quiet_samples_under_a_lasting_warning() {
        let warning = Some(LEVEL_WARNING);
        for critical in [false, true] {
            let mut tracker = PressureTracker::default();
            observe(&mut tracker, 0, 0, normal_notification(), warning);
            let (pages, level) = if critical {
                (0, Some(LEVEL_CRITICAL))
            } else {
                (16_384, warning)
            };
            let burst = observe(&mut tracker, 1_000, pages, normal_notification(), level);
            assert!(burst.closed && !burst.mild);
            for t in (2_000..32_000).step_by(1_000) {
                let quiet = observe(&mut tracker, t, pages, normal_notification(), warning);
                assert!(quiet.closed && !quiet.mild, "early at {t}");
            }
            let mild = observe(&mut tracker, 32_000, pages, normal_notification(), warning);
            assert!(mild.closed && mild.mild);
        }
    }
}
