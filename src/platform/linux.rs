//! Native Linux sampler based on procfs, PSI and cgroup v2.
//!
//! Every required measurement is parsed before any sampler state advances. A
//! missing or malformed required input, a regressing clock, or a reset
//! `pswpout` counter yields a closed reading (`sample: None`) so admission can
//! never proceed on incomplete evidence.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::policy::Sample;

use super::{Reading, Sampler};

/// PSI full avg10, expressed in hundredths of a percent. Close at 1% and
/// recover strictly below 0.5%.
const PSI_CLOSE_HUNDREDTHS: u64 = 100;
const PSI_RECOVER_HUNDREDTHS: u64 = 50;

/// Swap-out page rate thresholds in bytes per second.
const SWAP_CLOSE_BYTES_PER_SEC: u64 = 8 * 1024 * 1024;
const SWAP_RECOVER_BYTES_PER_SEC: u64 = 1024 * 1024;

/// PSI avg10 already spans ten seconds and closes immediately at 1%. The
/// swap-out rate close condition must hold for 5 seconds; recovery for 30.
const CLOSE_HOLD_MS: u64 = 5_000;
const RECOVER_HOLD_MS: u64 = 30_000;
/// Maximum allowed sampling interval before calm recovery progress is
/// interrupted (matching macOS `SAMPLE_GAP_MS`).
const SAMPLE_GAP_MS: u64 = 1_500;

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default)]
struct PressureState {
    closed: bool,
    last_sample_ms: Option<u64>,
    close_since: Option<u64>,
    open_since: Option<u64>,
    reason: Option<&'static str>,
}

impl PressureState {
    fn reason(&self) -> &'static str {
        self.reason.unwrap_or("uninitialized")
    }

    /// Failed or incomplete evidence must preserve a closed state but cannot
    /// contribute sustain time to either a closure or recovery window.
    fn break_sustain(&mut self) {
        self.close_since = None;
        self.open_since = None;
        if !self.closed {
            self.reason = Some("measurement_unavailable");
        } else if self.reason == Some("calm_recovery_pending") {
            self.reason = Some("closed_measurement_unavailable");
        }
    }

    fn update(
        &mut self,
        now_ms: u64,
        psi_hundredths: u64,
        swap_bytes_per_sec: u64,
        swap_floor_breached: bool,
    ) -> bool {
        let sampling_gap = self
            .last_sample_ms
            .is_some_and(|last| now_ms.saturating_sub(last) > SAMPLE_GAP_MS);
        self.last_sample_ms = Some(now_ms);
        let interrupted_recovery = sampling_gap && self.closed && self.open_since.is_some();
        if sampling_gap {
            self.open_since = None;
            if interrupted_recovery {
                self.reason = Some("sampling_gap_interrupted_recovery");
            }
        }

        if swap_floor_breached {
            self.closed = true;
            self.close_since = None;
            self.open_since = None;
            self.reason = Some("swap_floor_breached");
            return self.closed;
        }

        if self.closed {
            self.close_since = None;
            let recovering = psi_hundredths < PSI_RECOVER_HUNDREDTHS
                && swap_bytes_per_sec < SWAP_RECOVER_BYTES_PER_SEC;
            if recovering {
                match self.open_since {
                    Some(since) => {
                        if now_ms.saturating_sub(since) >= RECOVER_HOLD_MS {
                            self.closed = false;
                            self.open_since = None;
                            self.reason = Some("calm");
                        } else {
                            self.reason = Some("calm_recovery_pending");
                        }
                    }
                    None => {
                        self.open_since = Some(now_ms);
                        self.reason = Some(if interrupted_recovery {
                            "sampling_gap_interrupted_recovery"
                        } else {
                            "calm_recovery_pending"
                        });
                    }
                }
            } else {
                self.open_since = None;
                self.reason = Some(closed_blocker_reason(psi_hundredths, swap_bytes_per_sec));
            }
        } else {
            self.open_since = None;
            if psi_hundredths >= PSI_CLOSE_HUNDREDTHS {
                self.closed = true;
                self.close_since = None;
                self.reason = Some("psi_full_avg10_close");
            } else if swap_bytes_per_sec >= SWAP_CLOSE_BYTES_PER_SEC {
                match self.close_since {
                    Some(since) => {
                        if now_ms.saturating_sub(since) >= CLOSE_HOLD_MS {
                            self.closed = true;
                            self.close_since = None;
                            self.reason = Some("swapout_rate_close");
                        } else {
                            self.reason = Some("swapout_rate_close_pending");
                        }
                    }
                    None => {
                        self.close_since = Some(now_ms);
                        self.reason = Some("swapout_rate_close_pending");
                    }
                }
            } else {
                self.close_since = None;
                self.reason = Some(open_reason(psi_hundredths, swap_bytes_per_sec));
            }
        }

        self.closed
    }
}

fn closed_blocker_reason(psi_hundredths: u64, swap_bytes_per_sec: u64) -> &'static str {
    if psi_hundredths >= PSI_CLOSE_HUNDREDTHS {
        "waiting_psi_below_close"
    } else if swap_bytes_per_sec >= SWAP_CLOSE_BYTES_PER_SEC {
        "waiting_swapout_below_close"
    } else if psi_hundredths >= PSI_RECOVER_HUNDREDTHS {
        "waiting_psi_below_recovery"
    } else if swap_bytes_per_sec >= SWAP_RECOVER_BYTES_PER_SEC {
        "waiting_swapout_below_recovery"
    } else {
        "calm_recovery_pending"
    }
}

fn open_reason(psi_hundredths: u64, swap_bytes_per_sec: u64) -> &'static str {
    if psi_hundredths >= PSI_RECOVER_HUNDREDTHS {
        "psi_above_recovery"
    } else if swap_bytes_per_sec >= SWAP_RECOVER_BYTES_PER_SEC {
        "swapout_above_recovery"
    } else {
        "calm"
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct DiagnosticsContext {
    psi_hundredths: Option<u64>,
    swap_rate: Option<u64>,
    swap_total: Option<u64>,
    swap_free: Option<u64>,
    ancestor_limit: Option<u64>,
}

fn format_percent_hundredths(value: u64) -> String {
    format!("{}.{:02}%", value / 100, value % 100)
}

fn recovery_state(state: &PressureState, now_ms: u64) -> String {
    if state.closed {
        match state.open_since {
            Some(since) => {
                let elapsed = now_ms.saturating_sub(since);
                format!("recovery_state=closed_calm_pending({elapsed}/{RECOVER_HOLD_MS}ms)")
            }
            None => "recovery_state=closed".to_owned(),
        }
    } else {
        match state.close_since {
            Some(since) => {
                let elapsed = now_ms.saturating_sub(since);
                format!("recovery_state=open_high_swap_pending({elapsed}/{CLOSE_HOLD_MS}ms)")
            }
            None => "recovery_state=open".to_owned(),
        }
    }
}

fn pressure_detail_lines(
    now_ms: u64,
    context: DiagnosticsContext,
    state: &PressureState,
    swap_floor_bytes: u64,
) -> Vec<String> {
    let swap_total = match context.swap_total {
        Some(value) => format!("swap_total_bytes={value}"),
        None => "swap_total_bytes=unknown".to_owned(),
    };
    let swap_free = match context.swap_free {
        Some(value) => format!("swap_free_bytes={value}"),
        None => "swap_free_bytes=unknown".to_owned(),
    };
    let swap_rate = match context.swap_rate {
        Some(value) => format!("swapout_bytes_per_sec={value}"),
        None => "swapout_bytes_per_sec=unknown".to_owned(),
    };
    let psi = match context.psi_hundredths {
        Some(value) => {
            let psi_value = format_percent_hundredths(value);
            format!("psi_full_avg10={psi_value}")
        }
        None => "psi_full_avg10=unknown".to_owned(),
    };
    let ancestor_limit = match context.ancestor_limit {
        Some(value) => format!("ancestor_limit_bytes={value}"),
        None => "ancestor_limit_bytes=none".to_owned(),
    };
    let psi_close = format_percent_hundredths(PSI_CLOSE_HUNDREDTHS);
    let psi_recover = format_percent_hundredths(PSI_RECOVER_HUNDREDTHS);
    let swap_close_mib = SWAP_CLOSE_BYTES_PER_SEC / MIB;
    let swap_recover_mib = SWAP_RECOVER_BYTES_PER_SEC / MIB;
    vec![
        swap_total,
        swap_free,
        swap_rate,
        psi,
        ancestor_limit,
        format!("pressure_reason={}", state.reason()),
        format!(
            "pressure_thresholds=psi_close={psi_close},psi_recover={psi_recover},swap_close={swap_close_mib}MiB/s,swap_recover={swap_recover_mib}MiB/s,close_hold={CLOSE_HOLD_MS}ms,recover_hold={RECOVER_HOLD_MS}ms,sampling_gap={SAMPLE_GAP_MS}ms,swap_floor_bytes={swap_floor_bytes}"
        ),
        recovery_state(state, now_ms),
    ]
}

/// Long-lived Linux sampler. The source root is `/` for production and a
/// temporary directory for synthetic tests.
pub struct Monitor {
    root: PathBuf,
    swap_floor_bytes: u64,
    page_size: Option<u64>,
    last_seen_ms: Option<u64>,
    last_pswpout: Option<(u64, u64)>,
    pressure: PressureState,
}

impl Sampler for Monitor {
    fn native(&self) -> bool {
        true
    }
    fn new(swap_floor_bytes: u64) -> Self {
        let raw_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = u64::try_from(raw_page_size).ok().filter(|value| *value > 0);
        Self {
            root: PathBuf::from("/"),
            swap_floor_bytes,
            page_size,
            last_seen_ms: None,
            last_pswpout: None,
            pressure: PressureState::default(),
        }
    }

    fn read(&mut self, now_ms: u64) -> Reading {
        self.measure(now_ms)
    }
}

impl Monitor {
    #[cfg(test)]
    fn synthetic(root: PathBuf, page_size: Option<u64>, swap_floor_bytes: u64) -> Self {
        Self {
            root,
            swap_floor_bytes,
            page_size,
            last_seen_ms: None,
            last_pswpout: None,
            pressure: PressureState::default(),
        }
    }

    fn fail(&mut self, code: &'static str, now_ms: u64, context: DiagnosticsContext) -> Reading {
        self.pressure.break_sustain();
        let mut diagnostics = vec![code.to_owned()];
        diagnostics.extend(pressure_detail_lines(
            now_ms,
            context,
            &self.pressure,
            self.swap_floor_bytes,
        ));
        Reading {
            sample: None,
            degraded: true,
            diagnostics,
        }
    }

    fn rooted(&self, absolute: &str) -> PathBuf {
        rooted_path(&self.root, absolute)
    }

    fn read_required(&self, absolute: &str) -> Result<String, &'static str> {
        fs::read_to_string(self.rooted(absolute)).map_err(|_| "file_unreadable")
    }

    fn measure(&mut self, now_ms: u64) -> Reading {
        let mut context = DiagnosticsContext::default();
        let Some(page_size) = self.page_size else {
            return self.fail("page_size_unavailable", now_ms, context);
        };
        if let Some(last) = self.last_seen_ms
            && now_ms < last
        {
            return self.fail("clock_non_monotonic", now_ms, context);
        }
        self.last_seen_ms = Some(now_ms);

        let meminfo_text = match self.read_required("/proc/meminfo") {
            Ok(text) => text,
            Err(_) => return self.fail("meminfo_unreadable", now_ms, context),
        };
        let meminfo = match parse_meminfo(&meminfo_text) {
            Ok(value) => value,
            Err(code) => return self.fail(code, now_ms, context),
        };
        context.swap_total = Some(meminfo.swap_total);
        context.swap_free = Some(meminfo.swap_free);

        let psi_text = match self.read_required("/proc/pressure/memory") {
            Ok(text) => text,
            Err(_) => return self.fail("psi_unreadable", now_ms, context),
        };
        let psi_hundredths = match parse_psi_full_avg10(&psi_text) {
            Ok(value) => value,
            Err(code) => return self.fail(code, now_ms, context),
        };
        context.psi_hundredths = Some(psi_hundredths);

        let vmstat_text = match self.read_required("/proc/vmstat") {
            Ok(text) => text,
            Err(_) => return self.fail("vmstat_unreadable", now_ms, context),
        };
        let pswpout = match parse_vmstat_pswpout(&vmstat_text) {
            Ok(value) => value,
            Err(code) => return self.fail(code, now_ms, context),
        };

        let cgroup_text = match self.read_required("/proc/self/cgroup") {
            Ok(text) => text,
            Err(_) => return self.fail("cgroup_unreadable", now_ms, context),
        };
        let cgroup_path = match parse_proc_cgroup_v2(&cgroup_text) {
            Ok(path) => path,
            Err(code) => return self.fail(code, now_ms, context),
        };

        let mountinfo_text = match self.read_required("/proc/self/mountinfo") {
            Ok(text) => text,
            Err(_) => return self.fail("mountinfo_unreadable", now_ms, context),
        };
        let mounts = match parse_cgroup_mounts(&mountinfo_text) {
            Ok(value) => value,
            Err(code) => return self.fail(code, now_ms, context),
        };
        let ancestor = match cgroup_ancestor_limits(&self.root, &mounts, &cgroup_path) {
            Ok(value) => value,
            Err(code) => return self.fail(code, now_ms, context),
        };
        context.ancestor_limit = ancestor.limit;

        let (previous_pages, previous_ms) = match self.last_pswpout {
            Some(previous) => previous,
            None => {
                self.last_pswpout = Some((pswpout, now_ms));
                return self.fail("swap_rate_baseline", now_ms, context);
            }
        };

        if now_ms <= previous_ms {
            return self.fail("clock_not_advancing", now_ms, context);
        }

        if pswpout < previous_pages {
            self.last_pswpout = Some((pswpout, now_ms));
            return self.fail("swap_counter_reset", now_ms, context);
        }

        let elapsed_ms = now_ms - previous_ms;
        let delta_pages = pswpout - previous_pages;
        let swap_rate = swap_rate_bytes_per_sec(delta_pages, page_size, elapsed_ms);
        self.last_pswpout = Some((pswpout, now_ms));
        context.swap_rate = Some(swap_rate);

        let swap_floor_breached = self.swap_floor_bytes > 0
            && meminfo.swap_total > 0
            && meminfo.swap_free < self.swap_floor_bytes;
        let pressure_closed =
            self.pressure
                .update(now_ms, psi_hundredths, swap_rate, swap_floor_breached);
        let diagnostics =
            pressure_detail_lines(now_ms, context, &self.pressure, self.swap_floor_bytes);

        Reading {
            sample: Some(Sample {
                measured_ms: now_ms,
                total: meminfo.total,
                available: meminfo.available,
                ancestor_free: ancestor.free,
                pressure_closed,
                pressure_mild: false,
            }),
            degraded: false,
            diagnostics,
        }
    }
}

fn rooted_path(root: &Path, absolute: &str) -> PathBuf {
    if root == Path::new("/") {
        PathBuf::from(absolute)
    } else {
        root.join(absolute.trim_start_matches('/'))
    }
}

fn swap_rate_bytes_per_sec(delta_pages: u64, page_size: u64, elapsed_ms: u64) -> u64 {
    let numerator = (delta_pages as u128)
        .saturating_mul(page_size as u128)
        .saturating_mul(1000);
    let rate = numerator / (elapsed_ms as u128);
    if rate > u64::MAX as u128 {
        u64::MAX
    } else {
        rate as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Meminfo {
    total: u64,
    available: u64,
    swap_total: u64,
    swap_free: u64,
}

fn parse_meminfo(text: &str) -> Result<Meminfo, &'static str> {
    let mut total: Option<u64> = None;
    let mut available: Option<u64> = None;
    let mut swap_total: Option<u64> = None;
    let mut swap_free: Option<u64> = None;

    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(raw_key) = fields.next() else {
            continue;
        };
        let Some(key) = raw_key.strip_suffix(':') else {
            continue;
        };
        if !matches!(key, "MemTotal" | "MemAvailable" | "SwapTotal" | "SwapFree") {
            continue;
        }
        let raw_value = fields.next().ok_or("meminfo_invalid")?;
        let value = raw_value.parse::<u64>().map_err(|_| "meminfo_invalid")?;
        let bytes = match fields.next() {
            Some("kB") => value.checked_mul(1024).ok_or("meminfo_invalid")?,
            Some(_) => return Err("meminfo_invalid"),
            None => value,
        };
        let slot = match key {
            "MemTotal" => &mut total,
            "MemAvailable" => &mut available,
            "SwapTotal" => &mut swap_total,
            "SwapFree" => &mut swap_free,
            _ => continue,
        };
        if slot.replace(bytes).is_some() {
            return Err("meminfo_invalid");
        }
    }

    let total = total.ok_or("meminfo_incomplete")?;
    let available = available.ok_or("meminfo_incomplete")?;
    let swap_total = swap_total.ok_or("meminfo_incomplete")?;
    let swap_free = swap_free.ok_or("meminfo_incomplete")?;
    if total == 0 || available > total || swap_free > swap_total {
        return Err("meminfo_invalid");
    }
    Ok(Meminfo {
        total,
        available,
        swap_total,
        swap_free,
    })
}

fn parse_percent_hundredths(raw: &str) -> Option<u64> {
    let (whole, fraction) = match raw.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (raw, None),
    };
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let whole_value = whole.parse::<u64>().ok()?;
    let fraction_value = match fraction {
        None => 0,
        Some(fraction) => {
            if fraction.is_empty()
                || fraction.len() > 2
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let value = fraction.parse::<u64>().ok()?;
            if fraction.len() == 1 {
                value * 10
            } else {
                value
            }
        }
    };
    whole_value.checked_mul(100)?.checked_add(fraction_value)
}

fn parse_psi_full_avg10(text: &str) -> Result<u64, &'static str> {
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(kind) = fields.next() else {
            continue;
        };
        if kind != "full" {
            continue;
        }
        for field in fields {
            if let Some(raw) = field.strip_prefix("avg10=") {
                let value = parse_percent_hundredths(raw).ok_or("psi_invalid")?;
                if value > 10_000 {
                    return Err("psi_invalid");
                }
                return Ok(value);
            }
        }
        return Err("psi_invalid");
    }
    Err("psi_invalid")
}

fn parse_vmstat_pswpout(text: &str) -> Result<u64, &'static str> {
    let mut found: Option<u64> = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(key) = fields.next() else {
            continue;
        };
        if key != "pswpout" {
            continue;
        }
        let raw_value = fields.next().ok_or("vmstat_invalid")?;
        if fields.next().is_some() {
            return Err("vmstat_invalid");
        }
        let value = raw_value.parse::<u64>().map_err(|_| "vmstat_invalid")?;
        if found.replace(value).is_some() {
            return Err("vmstat_invalid");
        }
    }
    found.ok_or("vmstat_invalid")
}

fn normalize_absolute_path(raw: &str) -> Option<String> {
    if !raw.starts_with('/') || raw.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for component in raw.split('/') {
        if component.is_empty() {
            continue;
        }
        if component == "." || component == ".." {
            return None;
        }
        parts.push(component);
    }
    if parts.is_empty() {
        Some("/".to_string())
    } else {
        Some(format!("/{}", parts.join("/")))
    }
}

fn parse_proc_cgroup_v2(text: &str) -> Result<String, &'static str> {
    let mut found: Option<String> = None;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(hierarchy) = parts.next() else {
            continue;
        };
        let Some(controllers) = parts.next() else {
            continue;
        };
        let Some(path) = parts.next() else {
            continue;
        };
        if hierarchy == "0" && controllers.is_empty() {
            let normalized = normalize_absolute_path(path).ok_or("cgroup_path_invalid")?;
            if found.replace(normalized).is_some() {
                return Err("cgroup_path_invalid");
            }
        }
    }
    found.ok_or("cgroup_v2_missing")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CgroupMount {
    root: String,
    mount_point: String,
}

fn unescape_mountinfo(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            if index + 3 >= bytes.len() {
                return None;
            }
            let d1 = bytes[index + 1].checked_sub(b'0')?;
            let d2 = bytes[index + 2].checked_sub(b'0')?;
            let d3 = bytes[index + 3].checked_sub(b'0')?;
            if d1 > 7 || d2 > 7 || d3 > 7 {
                return None;
            }
            let value = u32::from(d1) * 64 + u32::from(d2) * 8 + u32::from(d3);
            out.push(u8::try_from(value).ok()?);
            index += 4;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_cgroup_mounts(text: &str) -> Result<Vec<CgroupMount>, &'static str> {
    let mut mounts = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(separator) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        if separator < 6 || separator + 1 >= fields.len() {
            continue;
        }
        if fields[separator + 1] != "cgroup2" {
            continue;
        }
        let root_raw = unescape_mountinfo(fields[3]).ok_or("mountinfo_invalid")?;
        let mount_raw = unescape_mountinfo(fields[4]).ok_or("mountinfo_invalid")?;
        let root = normalize_absolute_path(&root_raw).ok_or("mountinfo_invalid")?;
        let mount_point = normalize_absolute_path(&mount_raw).ok_or("mountinfo_invalid")?;
        mounts.push(CgroupMount { root, mount_point });
    }
    if mounts.is_empty() {
        Err("cgroup_mount_missing")
    } else {
        Ok(mounts)
    }
}

fn path_is_within(path: &str, root: &str) -> bool {
    if root == "/" {
        return path.starts_with('/');
    }
    if path == root {
        return true;
    }
    path.len() > root.len()
        && path.starts_with(root)
        && path.as_bytes().get(root.len()) == Some(&b'/')
}

fn relative_under_root(path: &str, root: &str) -> Option<String> {
    if root == "/" {
        Some(path.to_string())
    } else if path == root {
        Some("/".to_string())
    } else if path_is_within(path, root) {
        Some(path[root.len()..].to_string())
    } else {
        None
    }
}

fn parse_u64_trimmed(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

fn parse_cgroup_limit(raw: &str) -> Option<Option<u64>> {
    let trimmed = raw.trim();
    if trimmed == "max" {
        Some(None)
    } else {
        parse_u64_trimmed(trimmed).map(Some)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AncestorLimits {
    free: Option<u64>,
    limit: Option<u64>,
}

fn take_min_headroom(minimum: &mut Option<u64>, limit: u64, current: u64) {
    let headroom = limit.saturating_sub(current);
    *minimum = Some(match *minimum {
        Some(existing) => existing.min(headroom),
        None => headroom,
    });
}

fn take_min_limit(minimum: &mut Option<u64>, limit: u64) {
    *minimum = Some(match *minimum {
        Some(existing) => existing.min(limit),
        None => limit,
    });
}

fn cgroup_ancestor_limits(
    root: &Path,
    mounts: &[CgroupMount],
    cgroup_path: &str,
) -> Result<AncestorLimits, &'static str> {
    let mut selected: Option<&CgroupMount> = None;
    for mount in mounts {
        if !path_is_within(cgroup_path, &mount.root) {
            continue;
        }
        if selected.is_none_or(|current| mount.root.len() < current.root.len()) {
            selected = Some(mount);
        }
    }
    let mount = selected.ok_or("cgroup_path_outside_mount")?;
    let relative =
        relative_under_root(cgroup_path, &mount.root).ok_or("cgroup_path_outside_mount")?;
    let mount_dir = rooted_path(root, &mount.mount_point);
    let current_dir = if relative == "/" {
        mount_dir.clone()
    } else {
        mount_dir.join(relative.trim_start_matches('/'))
    };

    let mut limits = AncestorLimits::default();
    let mut directory = current_dir;
    loop {
        let current_result = fs::read_to_string(directory.join("memory.current"));
        let max_result = fs::read_to_string(directory.join("memory.max"));
        let missing_true_root = mount.root == "/"
            && directory == mount_dir
            && current_result
                .as_ref()
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            && max_result
                .as_ref()
                .is_err_and(|error| error.kind() == ErrorKind::NotFound);

        if !missing_true_root {
            let current_raw = current_result.map_err(|_| "cgroup_current_unreadable")?;
            let current = parse_u64_trimmed(&current_raw).ok_or("cgroup_current_invalid")?;

            let max_raw = max_result.map_err(|_| "cgroup_max_unreadable")?;
            let max = parse_cgroup_limit(&max_raw).ok_or("cgroup_max_invalid")?;
            if let Some(limit) = max {
                take_min_headroom(&mut limits.free, limit, current);
                take_min_limit(&mut limits.limit, limit);
            }

            match fs::read_to_string(directory.join("memory.high")) {
                Ok(high_raw) => {
                    let high = parse_cgroup_limit(&high_raw).ok_or("cgroup_high_invalid")?;
                    if let Some(limit) = high {
                        take_min_headroom(&mut limits.free, limit, current);
                        take_min_limit(&mut limits.limit, limit);
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err("cgroup_high_unreadable"),
            }
        }

        if directory == mount_dir {
            break;
        }
        directory = directory
            .parent()
            .map(Path::to_path_buf)
            .ok_or("cgroup_ancestor_invalid")?;
        if !directory.starts_with(&mount_dir) {
            return Err("cgroup_ancestor_invalid");
        }
    }

    Ok(limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct Fixture {
        dir: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let fixture = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            fixture.write(
                "/proc/pressure/memory",
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            );
            fixture.write("/proc/vmstat", "nr_free_pages 123\npswpout 1000\n");
            fixture.write("/proc/self/cgroup", "0::/user.slice/test.scope\n");
            fixture.write(
                "/proc/self/mountinfo",
                "29 30 0:26 / /sys/fs/cgroup rw,nosuid shared:1 - cgroup2 cgroup2 rw,nsdelegate\n",
            );
            fixture.write_meminfo(11671 * 1024, 8394 * 1024, 2 * 1024 * 1024, 2 * 1024 * 1024);
            fixture.set_cgroup(
                "/sys/fs/cgroup/user.slice/test.scope",
                100 * MIB,
                Some(512 * MIB),
                None,
            );
            fixture.set_cgroup(
                "/sys/fs/cgroup/user.slice",
                400 * MIB,
                Some(1024 * MIB),
                None,
            );
            fixture.set_cgroup("/sys/fs/cgroup", 0, None, None);
            fixture
        }

        fn path(&self, absolute: &str) -> PathBuf {
            self.dir.path().join(absolute.trim_start_matches('/'))
        }

        fn write(&self, absolute: &str, content: &str) {
            let path = self.path(absolute);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }

        fn remove(&self, absolute: &str) {
            let _ = fs::remove_file(self.path(absolute));
        }

        fn write_meminfo(
            &self,
            total_kb: u64,
            available_kb: u64,
            swap_total_kb: u64,
            swap_free_kb: u64,
        ) {
            let content = format!(
                "MemTotal:       {total_kb} kB\nMemFree:          42 kB\nMemAvailable:   {available_kb} kB\nSwapTotal:      {swap_total_kb} kB\nSwapFree:       {swap_free_kb} kB\n"
            );
            self.write("/proc/meminfo", &content);
        }

        fn write_psi(&self, full_avg10: &str) {
            let content = format!(
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10={full_avg10} avg60=0.00 avg300=0.00 total=0\n"
            );
            self.write("/proc/pressure/memory", &content);
        }

        fn write_pswpout(&self, pages: u64) {
            let content = format!("nr_free_pages 123\npswpout {pages}\n");
            self.write("/proc/vmstat", &content);
        }

        fn set_cgroup(
            &self,
            absolute_dir: &str,
            current: u64,
            max: Option<u64>,
            high: Option<u64>,
        ) {
            self.write(
                &format!("{absolute_dir}/memory.current"),
                &format!("{current}\n"),
            );
            let max_text = match max {
                Some(value) => format!("{value}\n"),
                None => "max\n".to_string(),
            };
            self.write(&format!("{absolute_dir}/memory.max"), &max_text);
            match high {
                Some(value) => self.write(
                    &format!("{absolute_dir}/memory.high"),
                    &format!("{value}\n"),
                ),
                None => self.remove(&format!("{absolute_dir}/memory.high")),
            }
        }

        fn monitor(&self, swap_floor_bytes: u64) -> Monitor {
            Monitor::synthetic(self.dir.path().to_path_buf(), Some(4096), swap_floor_bytes)
        }
    }

    fn advance_monitor_calm(monitor: &mut Monitor, mut now_ms: u64, until_ms: u64) {
        while now_ms < until_ms {
            now_ms = (now_ms + 1_000).min(until_ms);
            assert!(
                monitor.read(now_ms).sample.unwrap().pressure_closed,
                "expected pressure to remain closed at {now_ms}ms before {until_ms}ms"
            );
        }
    }

    fn advance_state_calm(
        state: &mut PressureState,
        mut now_ms: u64,
        until_ms: u64,
        psi_hundredths: u64,
        swap_bytes_per_sec: u64,
    ) {
        while now_ms < until_ms {
            now_ms = (now_ms + 1_000).min(until_ms);
            assert!(
                state.update(now_ms, psi_hundredths, swap_bytes_per_sec, false),
                "expected state to remain closed at {now_ms}ms before {until_ms}ms"
            );
        }
    }

    #[test]
    fn parses_meminfo_psi_vmstat_and_mountinfo_synthetically() {
        let meminfo = parse_meminfo(
            "MemTotal: 11671 kB\nMemAvailable: 8394 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
        )
        .unwrap();
        assert_eq!(meminfo.total, 11671 * 1024);
        assert_eq!(meminfo.available, 8394 * 1024);
        assert_eq!(meminfo.swap_total, 0);
        assert_eq!(meminfo.swap_free, 0);
        assert_eq!(
            parse_meminfo("MemTotal: 1 kB\n").unwrap_err(),
            "meminfo_incomplete"
        );
        assert_eq!(
            parse_meminfo("MemTotal: 1 MB\nMemAvailable: 1 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n")
                .unwrap_err(),
            "meminfo_invalid"
        );
        assert_eq!(
            parse_meminfo("MemTotal: 0 kB\nMemAvailable: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n")
                .unwrap_err(),
            "meminfo_invalid"
        );
        assert_eq!(
            parse_meminfo("MemTotal: 1 kB\nMemAvailable: 2 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n")
                .unwrap_err(),
            "meminfo_invalid"
        );
        assert_eq!(
            parse_meminfo("MemTotal: 1 kB\nMemAvailable: 1 kB\nSwapTotal: 1 kB\nSwapFree: 2 kB\n")
                .unwrap_err(),
            "meminfo_invalid"
        );

        assert_eq!(
            parse_psi_full_avg10("some avg10=9.00\nfull avg10=1.25 avg60=0.00\n").unwrap(),
            125
        );
        assert_eq!(parse_percent_hundredths("0.5"), Some(50));
        assert_eq!(parse_percent_hundredths("1"), Some(100));
        assert_eq!(parse_percent_hundredths("1.234"), None);
        assert_eq!(
            parse_psi_full_avg10("some avg10=1.00\n"),
            Err("psi_invalid")
        );

        assert_eq!(
            parse_vmstat_pswpout("nr_free_pages 1\npswpout 98765\n").unwrap(),
            98_765
        );
        assert_eq!(
            parse_vmstat_pswpout("nr_free_pages 1\n").unwrap_err(),
            "vmstat_invalid"
        );

        assert_eq!(
            parse_proc_cgroup_v2("3:memory:/old\n0::/user.slice/a\n").unwrap(),
            "/user.slice/a"
        );
        assert_eq!(
            parse_proc_cgroup_v2("0::/../bad\n").unwrap_err(),
            "cgroup_path_invalid"
        );

        let mounts = parse_cgroup_mounts(
            "1 2 0:1 / /proc rw - proc proc rw\n29 30 0:26 /user\\040slice /mnt/cg\\040x rw shared:1 - cgroup2 cgroup2 rw\n",
        )
        .unwrap();
        assert_eq!(
            mounts,
            vec![CgroupMount {
                root: "/user slice".to_string(),
                mount_point: "/mnt/cg x".to_string(),
            }]
        );
        assert_eq!(
            parse_cgroup_mounts("1 2 0:1 / /proc rw - proc proc rw\n").unwrap_err(),
            "cgroup_mount_missing"
        );
    }

    #[test]
    fn first_read_baselines_swap_then_reports_host_and_ancestor_bytes() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(1024 * MIB);

        let warmup = monitor.read(0);
        assert!(warmup.sample.is_none());
        assert!(warmup.degraded);
        assert_eq!(warmup.diagnostics[0], "swap_rate_baseline");
        assert!(
            warmup
                .diagnostics
                .contains(&format!("swap_total_bytes={}", 2 * 1024 * 1024 * 1024u64))
        );
        assert!(
            warmup
                .diagnostics
                .contains(&format!("swap_free_bytes={}", 2 * 1024 * 1024 * 1024u64))
        );
        assert!(
            warmup
                .diagnostics
                .contains(&"swapout_bytes_per_sec=unknown".to_owned())
        );
        assert!(
            warmup
                .diagnostics
                .contains(&"recovery_state=open".to_owned())
        );

        let reading = monitor.read(1000);
        assert!(!reading.degraded);
        let expected_total = 2 * 1024 * MIB;
        assert!(
            reading
                .diagnostics
                .contains(&format!("swap_total_bytes={expected_total}"))
        );
        assert!(
            reading
                .diagnostics
                .contains(&format!("swap_free_bytes={expected_total}"))
        );
        assert!(
            reading
                .diagnostics
                .contains(&"swapout_bytes_per_sec=0".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"psi_full_avg10=0.00%".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"pressure_reason=calm".to_owned())
        );
        assert!(reading.diagnostics.iter().any(|line| {
            line.starts_with("pressure_thresholds=")
                && line.contains("psi_close=1.00%")
                && line.contains("psi_recover=0.50%")
                && line.contains("swap_close=8MiB/s")
                && line.contains("swap_recover=1MiB/s")
                && line.contains("close_hold=5000ms")
                && line.contains("recover_hold=30000ms")
                && line.contains(&format!("swap_floor_bytes={}", 1024 * MIB))
        }));
        assert!(
            reading
                .diagnostics
                .contains(&"recovery_state=open".to_owned())
        );
        assert_eq!(reading.ancestor_limit_bytes(), Some(512 * MIB));
        let sample = reading.sample.expect("valid sample");
        assert_eq!(sample.measured_ms, 1000);
        assert_eq!(sample.total, 11671 * MIB);
        assert_eq!(sample.available, 8394 * MIB);
        assert_eq!(sample.ancestor_free, Some(412 * MIB));
        assert!(!sample.pressure_closed);
        assert!(!sample.pressure_mild);
    }

    #[test]
    fn swap_floor_applies_only_with_configured_swap_and_when_enabled() {
        let fixture = Fixture::new();
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 2 * 1024 * 1024, 900 * 1024);
        let mut monitor = fixture.monitor(1024 * MIB);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert!(sample.pressure_closed);
        assert!(!sample.pressure_mild, "Linux never reports mild pressure");

        let fixture = Fixture::new();
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 0, 0);
        let mut monitor = fixture.monitor(1024 * MIB);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert!(!sample.pressure_closed);

        let fixture = Fixture::new();
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 2 * 1024 * 1024, 100 * 1024);
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert!(!sample.pressure_closed);

        let fixture = Fixture::new();
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 2 * 1024 * 1024, 900 * 1024);
        let mut monitor = fixture.monitor(1024 * MIB);
        assert!(monitor.read(0).sample.is_none());
        assert!(monitor.read(1000).sample.unwrap().pressure_closed);
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 2 * 1024 * 1024, 2 * 1024 * 1024);
        assert!(monitor.read(2000).sample.unwrap().pressure_closed);
        advance_monitor_calm(&mut monitor, 2000, 31999);
        assert!(!monitor.read(32000).sample.unwrap().pressure_closed);
    }

    #[test]
    fn psi_closes_at_one_percent_and_recovers_after_thirty_seconds() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        assert!(!monitor.read(1000).sample.unwrap().pressure_closed);

        fixture.write_psi("1.50");
        assert!(monitor.read(2000).sample.unwrap().pressure_closed);
        assert!(monitor.read(3000).sample.unwrap().pressure_closed);

        fixture.write_psi("0.50");
        assert!(monitor.read(4000).sample.unwrap().pressure_closed);
        assert!(monitor.read(34000).sample.unwrap().pressure_closed);
        assert!(monitor.read(35000).sample.unwrap().pressure_closed);

        fixture.write_psi("0.40");
        assert!(monitor.read(36000).sample.unwrap().pressure_closed);
        advance_monitor_calm(&mut monitor, 36000, 65999);
        assert!(!monitor.read(66000).sample.unwrap().pressure_closed);
    }

    #[test]
    fn pressure_state_enforces_exact_threshold_boundaries() {
        let mut state = PressureState::default();
        assert!(!state.update(0, 99, 0, false));
        assert!(!state.update(60_000, 99, 0, false));
        assert!(state.update(61_000, 100, 0, false));

        let mut state = PressureState::default();
        assert!(!state.update(0, 0, SWAP_CLOSE_BYTES_PER_SEC - 1, false));
        assert!(!state.update(60_000, 0, SWAP_CLOSE_BYTES_PER_SEC - 1, false));
        assert!(!state.update(61_000, 0, SWAP_CLOSE_BYTES_PER_SEC, false));
        assert!(state.update(66_000, 0, SWAP_CLOSE_BYTES_PER_SEC, false));
        assert!(state.update(67_000, 0, SWAP_RECOVER_BYTES_PER_SEC, false));
        assert!(state.update(97_000, 0, SWAP_RECOVER_BYTES_PER_SEC, false));
        assert!(state.update(98_000, 0, SWAP_RECOVER_BYTES_PER_SEC - 1, false));
        advance_state_calm(
            &mut state,
            98_000,
            127_999,
            0,
            SWAP_RECOVER_BYTES_PER_SEC - 1,
        );
        assert!(!state.update(128_000, 0, SWAP_RECOVER_BYTES_PER_SEC - 1, false));

        let mut state = PressureState::default();
        assert!(state.update(10, 0, 0, true));
        assert!(state.update(11, 0, 0, true));
        assert!(state.update(12, 0, 0, false));
        advance_state_calm(&mut state, 12, 30_011, 0, 0);
        assert!(!state.update(30_012, 0, 0, false));
    }

    #[test]
    fn swap_page_rate_close_and_recovery() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());

        // 2048 pages * 4096 bytes per 1s = 8 MiB/s.
        fixture.write_pswpout(1000 + 2048);
        assert!(!monitor.read(1000).sample.unwrap().pressure_closed);

        fixture.write_pswpout(1000 + 2048 * 6);
        assert!(monitor.read(6000).sample.unwrap().pressure_closed);

        fixture.write_pswpout(1000 + 2048 * 6);
        assert!(monitor.read(7000).sample.unwrap().pressure_closed);
        advance_monitor_calm(&mut monitor, 7000, 36999);
        assert!(!monitor.read(37000).sample.unwrap().pressure_closed);
    }

    #[test]
    fn swap_rate_below_close_threshold_does_not_close() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        fixture.write_pswpout(1000 + 2047);
        assert!(!monitor.read(1000).sample.unwrap().pressure_closed);
        fixture.write_pswpout(1000 + 2047 * 6);
        assert!(!monitor.read(6000).sample.unwrap().pressure_closed);
    }

    #[test]
    fn counter_reset_fails_closed_rebaselines_and_keeps_pressure_state() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        fixture.write_pswpout(2000);
        assert!(monitor.read(1000).sample.is_some());

        fixture.write_pswpout(50);
        let reset = monitor.read(2000);
        assert!(reset.sample.is_none());
        assert!(reset.degraded);
        assert_eq!(reset.diagnostics[0], "swap_counter_reset");
        assert!(
            reset
                .diagnostics
                .contains(&"swapout_bytes_per_sec=unknown".to_owned())
        );

        fixture.write_pswpout(50 + 1024);
        let recovered = monitor.read(3000);
        assert!(!recovered.degraded);
        assert!(!recovered.sample.unwrap().pressure_closed);

        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        fixture.write_psi("2.00");
        assert!(monitor.read(1000).sample.unwrap().pressure_closed);
        assert!(monitor.read(6000).sample.unwrap().pressure_closed);

        fixture.write_psi("0.00");
        fixture.write_pswpout(5);
        let reset = monitor.read(7000);
        assert!(reset.sample.is_none());
        assert_eq!(reset.diagnostics[0], "swap_counter_reset");

        let after_reset = monitor.read(8000);
        let sample = after_reset.sample.expect("valid after reset");
        assert!(sample.pressure_closed);
    }

    #[test]
    fn clock_regression_and_non_advancing_clock_fail_closed() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(1000).sample.is_none());
        let regressed = monitor.read(999);
        assert!(regressed.sample.is_none());
        assert_eq!(regressed.diagnostics[0], "clock_non_monotonic");
        let same = monitor.read(1000);
        assert!(same.sample.is_none());
        assert_eq!(same.diagnostics[0], "clock_not_advancing");
        assert!(monitor.read(2000).sample.is_some());
    }

    #[test]
    fn missing_or_malformed_required_measurements_fail_closed() {
        fn check(mutate: impl Fn(&Fixture), code: &str) {
            let fixture = Fixture::new();
            mutate(&fixture);
            let mut monitor = fixture.monitor(0);
            let reading = monitor.read(1000);
            assert!(reading.sample.is_none(), "expected failure for {code}");
            assert!(reading.degraded);
            assert_eq!(reading.diagnostics[0], code);
            assert!(
                reading
                    .diagnostics
                    .iter()
                    .any(|line| line.starts_with("swap_total_bytes="))
            );
            assert!(
                reading
                    .diagnostics
                    .iter()
                    .any(|line| line.starts_with("swap_free_bytes="))
            );
            assert!(
                reading
                    .diagnostics
                    .iter()
                    .any(|line| line.starts_with("swapout_bytes_per_sec="))
            );
            assert!(
                reading
                    .diagnostics
                    .iter()
                    .any(|line| line.starts_with("pressure_reason="))
            );
            assert!(
                reading
                    .diagnostics
                    .iter()
                    .any(|line| line.starts_with("pressure_thresholds="))
            );
            assert!(
                reading
                    .diagnostics
                    .iter()
                    .any(|line| line.starts_with("recovery_state="))
            );
        }

        check(|f| f.remove("/proc/meminfo"), "meminfo_unreadable");
        let fixture = Fixture::new();
        fixture.remove("/proc/meminfo");
        let reading = fixture.monitor(0).read(1000);
        assert_eq!(reading.diagnostics[0], "meminfo_unreadable");
        assert!(
            reading
                .diagnostics
                .contains(&"swap_total_bytes=unknown".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"swap_free_bytes=unknown".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"swapout_bytes_per_sec=unknown".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"psi_full_avg10=unknown".to_owned())
        );
        check(
            |f| {
                f.write(
                    "/proc/meminfo",
                    "MemTotal: 10 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                );
            },
            "meminfo_incomplete",
        );
        check(
            |f| {
                f.write(
                    "/proc/meminfo",
                    "MemTotal: nope kB\nMemAvailable: 1 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                );
            },
            "meminfo_invalid",
        );
        check(
            |f| {
                f.write(
                    "/proc/meminfo",
                    "MemTotal: 0 kB\nMemAvailable: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                );
            },
            "meminfo_invalid",
        );
        check(
            |f| {
                f.write(
                    "/proc/meminfo",
                    "MemTotal: 1 kB\nMemAvailable: 2 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                );
            },
            "meminfo_invalid",
        );
        check(
            |f| {
                f.write(
                    "/proc/meminfo",
                    "MemTotal: 1 kB\nMemAvailable: 1 kB\nSwapTotal: 1 kB\nSwapFree: 2 kB\n",
                );
            },
            "meminfo_invalid",
        );
        check(|f| f.remove("/proc/pressure/memory"), "psi_unreadable");
        check(
            |f| f.write("/proc/pressure/memory", "some avg10=1.00\n"),
            "psi_invalid",
        );
        check(|f| f.write_psi("bogus"), "psi_invalid");
        check(|f| f.remove("/proc/vmstat"), "vmstat_unreadable");
        check(
            |f| f.write("/proc/vmstat", "nr_free_pages 1\n"),
            "vmstat_invalid",
        );
        check(|f| f.remove("/proc/self/cgroup"), "cgroup_unreadable");
        check(
            |f| f.write("/proc/self/cgroup", "1:memory:/legacy\n"),
            "cgroup_v2_missing",
        );
        check(|f| f.remove("/proc/self/mountinfo"), "mountinfo_unreadable");
        check(
            |f| {
                f.write(
                    "/proc/self/mountinfo",
                    "1 2 0:1 / /proc rw - proc proc rw\n",
                )
            },
            "cgroup_mount_missing",
        );
        check(
            |f| {
                f.write(
                    "/proc/self/mountinfo",
                    "29 30 0:26 /user.slice/test.scope /sys/fs/cgroup rw shared:1 - cgroup2 cgroup2 rw\n",
                );
                f.write("/proc/self/cgroup", "0::/other.scope\n");
            },
            "cgroup_path_outside_mount",
        );
        check(
            |f| f.remove("/sys/fs/cgroup/user.slice/test.scope/memory.current"),
            "cgroup_current_unreadable",
        );
        check(
            |f| {
                f.write(
                    "/sys/fs/cgroup/user.slice/test.scope/memory.current",
                    "bad\n",
                );
            },
            "cgroup_current_invalid",
        );
        check(
            |f| f.remove("/sys/fs/cgroup/user.slice/test.scope/memory.max"),
            "cgroup_max_unreadable",
        );
        check(
            |f| {
                f.write("/sys/fs/cgroup/user.slice/test.scope/memory.max", "lots\n");
            },
            "cgroup_max_invalid",
        );
        check(
            |f| {
                f.write("/sys/fs/cgroup/user.slice/test.scope/memory.high", "nope\n");
            },
            "cgroup_high_invalid",
        );
        check(
            |f| {
                f.write("/sys/fs/cgroup/user.slice/test.scope/memory.current", "1\n");
                f.remove("/sys/fs/cgroup/user.slice/memory.max");
            },
            "cgroup_max_unreadable",
        );
    }

    #[test]
    fn cgroup_handles_bind_mount_roots_and_subtree_roots() {
        // Mount root equals the process cgroup: only the mounted directory is
        // inspected, even if a decoy path with the same full cgroup path exists.
        let fixture = Fixture::new();
        fixture.write(
            "/proc/self/mountinfo",
            "29 30 0:26 /user.slice/test.scope /sys/fs/cgroup rw shared:1 - cgroup2 cgroup2 rw\n",
        );
        fixture.write("/proc/self/cgroup", "0::/user.slice/test.scope\n");
        fixture.set_cgroup("/sys/fs/cgroup", 100 * MIB, Some(300 * MIB), None);
        fixture.set_cgroup(
            "/sys/fs/cgroup/user.slice/test.scope",
            0,
            Some(1000 * MIB),
            None,
        );
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert_eq!(sample.ancestor_free, Some(200 * MIB));

        // Mount root is an ancestor: the process path is made relative to the
        // mount root, and the mount root itself is included in the walk.
        let fixture = Fixture::new();
        fixture.write(
            "/proc/self/mountinfo",
            "29 30 0:26 /user.slice /sys/fs/cgroup rw shared:1 - cgroup2 cgroup2 rw\n",
        );
        fixture.write("/proc/self/cgroup", "0::/user.slice/test.scope\n");
        fixture.set_cgroup(
            "/sys/fs/cgroup/test.scope",
            100 * MIB,
            Some(512 * MIB),
            None,
        );
        fixture.set_cgroup("/sys/fs/cgroup", 400 * MIB, Some(1024 * MIB), None);
        fixture.set_cgroup("/sys/fs/cgroup/user.slice/test.scope", 0, Some(MIB), None);
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert_eq!(sample.ancestor_free, Some(412 * MIB));
    }

    #[test]
    fn cgroup_memory_high_is_an_optional_stricter_limit_and_unbounded_reports_none() {
        let fixture = Fixture::new();
        fixture.set_cgroup(
            "/sys/fs/cgroup/user.slice/test.scope",
            100 * MIB,
            Some(1024 * MIB),
            Some(200 * MIB),
        );
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let reading = monitor.read(1000);
        assert_eq!(reading.sample.unwrap().ancestor_free, Some(100 * MIB));
        assert_eq!(reading.ancestor_limit_bytes(), Some(200 * MIB));

        let fixture = Fixture::new();
        fixture.set_cgroup("/sys/fs/cgroup/user.slice/test.scope", 0, None, None);
        fixture.set_cgroup("/sys/fs/cgroup/user.slice", 0, None, None);
        fixture.set_cgroup("/sys/fs/cgroup", 0, None, None);
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let unbounded = monitor.read(1000);
        assert_eq!(unbounded.sample.unwrap().ancestor_free, None);
        assert_eq!(unbounded.ancestor_limit_bytes(), None);
    }

    #[test]
    fn missing_page_size_fails_closed() {
        let fixture = Fixture::new();
        let mut monitor = Monitor::synthetic(fixture.dir.path().to_path_buf(), None, 0);
        let reading = monitor.read(1000);
        assert!(reading.sample.is_none());
        assert!(reading.degraded);
        assert_eq!(reading.diagnostics[0], "page_size_unavailable");
        assert!(
            reading
                .diagnostics
                .contains(&"swap_total_bytes=unknown".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"swap_free_bytes=unknown".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"swapout_bytes_per_sec=unknown".to_owned())
        );
    }

    #[test]
    fn true_cgroup_root_without_memory_controls_is_skipped_preserving_child_limits() {
        let fixture = Fixture::new();
        fixture.remove("/sys/fs/cgroup/memory.current");
        fixture.remove("/sys/fs/cgroup/memory.max");
        fixture.remove("/sys/fs/cgroup/memory.high");
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert_eq!(sample.ancestor_free, Some(412 * MIB));

        let fixture = Fixture::new();
        fixture.write("/proc/self/cgroup", "0::/\n");
        fixture.remove("/sys/fs/cgroup/memory.current");
        fixture.remove("/sys/fs/cgroup/memory.max");
        fixture.remove("/sys/fs/cgroup/memory.high");
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert_eq!(sample.ancestor_free, None);
    }

    #[test]
    fn true_cgroup_root_missing_only_one_control_fails_closed() {
        let fixture = Fixture::new();
        fixture.remove("/sys/fs/cgroup/memory.max");
        fixture.remove("/sys/fs/cgroup/memory.current");
        fixture.remove("/sys/fs/cgroup/memory.high");
        fixture.write("/sys/fs/cgroup/memory.max", "100\n");
        let mut monitor = fixture.monitor(0);
        let reading = monitor.read(1000);
        assert!(reading.sample.is_none());
        assert_eq!(reading.diagnostics[0], "cgroup_current_unreadable");
    }

    #[test]
    fn bind_mount_root_without_controls_and_missing_child_controls_fail_closed() {
        let fixture = Fixture::new();
        fixture.write(
            "/proc/self/mountinfo",
            "29 30 0:26 /user.slice/test.scope /sys/fs/cgroup rw shared:1 - cgroup2 cgroup2 rw\n",
        );
        fixture.write("/proc/self/cgroup", "0::/user.slice/test.scope\n");
        fixture.remove("/sys/fs/cgroup/memory.current");
        fixture.remove("/sys/fs/cgroup/memory.max");
        fixture.remove("/sys/fs/cgroup/memory.high");
        let reading = fixture.monitor(0).read(1000);
        assert!(reading.sample.is_none());
        assert_eq!(reading.diagnostics[0], "cgroup_current_unreadable");

        let fixture = Fixture::new();
        fixture.remove("/sys/fs/cgroup/memory.current");
        fixture.remove("/sys/fs/cgroup/memory.max");
        fixture.remove("/sys/fs/cgroup/memory.high");
        fixture.remove("/sys/fs/cgroup/user.slice/test.scope/memory.max");
        let reading = fixture.monitor(0).read(1000);
        assert!(reading.sample.is_none());
        assert_eq!(reading.diagnostics[0], "cgroup_max_unreadable");
    }

    #[test]
    fn broadest_visible_cgroup_mount_covers_narrower_bind_mount() {
        let fixture = Fixture::new();
        fixture.write(
            "/proc/self/mountinfo",
            "30 29 0:26 /user.slice/test.scope /sys/fs/cgroup/bind rw shared:1 - cgroup2 cgroup2 rw\n29 30 0:26 / /sys/fs/cgroup rw shared:2 - cgroup2 cgroup2 rw\n",
        );
        fixture.write("/proc/self/cgroup", "0::/user.slice/test.scope\n");
        fixture.remove("/sys/fs/cgroup/memory.current");
        fixture.remove("/sys/fs/cgroup/memory.max");
        fixture.remove("/sys/fs/cgroup/memory.high");
        fixture.set_cgroup(
            "/sys/fs/cgroup/user.slice",
            490 * MIB,
            Some(500 * MIB),
            None,
        );
        fixture.set_cgroup("/sys/fs/cgroup/bind", 0, Some(MIB), None);
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());
        let sample = monitor.read(1000).sample.unwrap();
        assert_eq!(sample.ancestor_free, Some(10 * MIB));
    }

    #[test]
    fn sampling_gap_interrupts_calm_recovery_while_high_swap_still_closes() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());

        // Swap rate at 8 MiB/s starts the close window at t=1000.
        fixture.write_pswpout(1000 + 2048);
        assert!(!monitor.read(1000).sample.unwrap().pressure_closed);
        // A long idle gap still holds the cumulative swap rate and closes fail-closed.
        fixture.write_pswpout(1000 + 2048 * 7);
        assert!(monitor.read(7000).sample.unwrap().pressure_closed);

        // Rate drops to zero at t=8000, starting calm recovery.
        assert!(monitor.read(8000).sample.unwrap().pressure_closed);
        // A >1500ms sampling gap (to t=38000) must NOT reopen prematurely; it
        // interrupts and restarts the 30-second calm window.
        let stalled = monitor.read(38000);
        assert!(stalled.sample.unwrap().pressure_closed);
        assert!(
            stalled
                .diagnostics
                .contains(&"pressure_reason=sampling_gap_interrupted_recovery".to_owned())
        );
        assert!(
            stalled
                .diagnostics
                .contains(&"recovery_state=closed_calm_pending(0/30000ms)".to_owned())
        );
        // Regular <=1500ms calm samples recover after a full 30 seconds from t=38000.
        advance_monitor_calm(&mut monitor, 38000, 67999);
        assert!(!monitor.read(68000).sample.unwrap().pressure_closed);
    }

    #[test]
    fn pressure_state_holds_closed_on_sampling_gap_over_1500ms() {
        let mut state = PressureState::default();
        assert!(state.update(0, 150, 0, false));
        assert!(state.update(1_000, 0, 0, false));
        assert_eq!(state.reason(), "calm_recovery_pending");
        // Exactly at 1500ms boundary: still continuous, does not interrupt.
        assert!(state.update(2_500, 0, 0, false));
        assert_eq!(state.reason(), "calm_recovery_pending");
        assert_eq!(state.open_since, Some(1_000));
        // Gap of 1501ms (> SAMPLE_GAP_MS) interrupts recovery and restarts window.
        assert!(state.update(4_001, 0, 0, false));
        assert_eq!(state.reason(), "sampling_gap_interrupted_recovery");
        assert_eq!(state.open_since, Some(4_001));
        // Another large gap past 30s still cannot reopen.
        assert!(state.update(40_000, 0, 0, false));
        assert_eq!(state.reason(), "sampling_gap_interrupted_recovery");
        assert_eq!(state.open_since, Some(40_000));
        // Continuous <=1500ms calm samples recover at 70_000ms.
        advance_state_calm(&mut state, 40_000, 69_999, 0, 0);
        assert!(!state.update(70_000, 0, 0, false));
        assert_eq!(state.reason(), "calm");
    }

    #[test]
    fn swap_floor_boundary_is_strict_and_configured_swap_is_required() {
        let fixture = Fixture::new();
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 2 * 1024, 1024);
        let mut monitor = fixture.monitor(MIB);
        assert!(monitor.read(0).sample.is_none());
        let reading = monitor.read(1000);
        assert!(!reading.sample.unwrap().pressure_closed);
        assert!(
            reading
                .diagnostics
                .contains(&format!("swap_free_bytes={MIB}"))
        );
        assert!(
            reading
                .diagnostics
                .contains(&"pressure_reason=calm".to_owned())
        );

        // One byte below the floor is enough to close immediately.
        let fixture = Fixture::new();
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 2 * 1024, 1024);
        let mut monitor = fixture.monitor(MIB + 1);
        assert!(monitor.read(0).sample.is_none());
        let reading = monitor.read(1000);
        assert!(reading.sample.unwrap().pressure_closed);
        assert!(
            reading
                .diagnostics
                .contains(&"pressure_reason=swap_floor_breached".to_owned())
        );
        assert!(
            reading
                .diagnostics
                .contains(&"recovery_state=closed".to_owned())
        );
        assert!(reading.diagnostics.iter().any(|line| {
            line.starts_with("pressure_thresholds=")
                && line.contains(&format!("swap_floor_bytes={}", MIB + 1))
        }));

        // Hosts without configured swap never apply the floor.
        let fixture = Fixture::new();
        fixture.write_meminfo(11671 * 1024, 8394 * 1024, 0, 0);
        let mut monitor = fixture.monitor(MIB);
        assert!(monitor.read(0).sample.is_none());
        assert!(!monitor.read(1000).sample.unwrap().pressure_closed);
    }

    #[test]
    fn failed_reading_interrupts_calm_recovery_and_restarts_full_window() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());

        fixture.write_psi("2.00");
        let closed = monitor.read(1000);
        assert!(closed.sample.unwrap().pressure_closed);
        assert!(
            closed
                .diagnostics
                .contains(&"pressure_reason=psi_full_avg10_close".to_owned())
        );

        fixture.write_psi("0.00");
        let calm_start = monitor.read(2000);
        assert!(calm_start.sample.unwrap().pressure_closed);
        assert!(
            calm_start
                .diagnostics
                .contains(&"pressure_reason=calm_recovery_pending".to_owned())
        );
        assert!(
            calm_start
                .diagnostics
                .contains(&"recovery_state=closed_calm_pending(0/30000ms)".to_owned())
        );
        advance_monitor_calm(&mut monitor, 2000, 16000);
        let progress = monitor.read(17000);
        assert!(progress.sample.unwrap().pressure_closed);
        assert!(
            progress
                .diagnostics
                .contains(&"recovery_state=closed_calm_pending(15000/30000ms)".to_owned())
        );

        // Missing evidence at t=20000 must break the calm window even though
        // more than 30 seconds elapse before the next valid sample.
        fixture.remove("/proc/pressure/memory");
        let failed = monitor.read(20000);
        assert!(failed.sample.is_none());
        assert_eq!(failed.diagnostics[0], "psi_unreadable");
        assert!(
            failed
                .diagnostics
                .contains(&"recovery_state=closed".to_owned())
        );
        assert!(
            failed
                .diagnostics
                .contains(&"pressure_reason=closed_measurement_unavailable".to_owned())
        );

        fixture.write_psi("0.00");
        let restarted = monitor.read(32000);
        assert!(restarted.sample.unwrap().pressure_closed);
        assert!(
            restarted
                .diagnostics
                .contains(&"recovery_state=closed_calm_pending(0/30000ms)".to_owned())
        );
        advance_monitor_calm(&mut monitor, 32000, 61999);
        assert!(!monitor.read(62000).sample.unwrap().pressure_closed);
    }

    #[test]
    fn failed_reading_clears_pending_swap_close_window() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());

        fixture.write_pswpout(1000 + 2048);
        let pending = monitor.read(1000);
        assert!(!pending.sample.unwrap().pressure_closed);
        assert!(
            pending
                .diagnostics
                .contains(&"recovery_state=open_high_swap_pending(0/5000ms)".to_owned())
        );
        assert!(
            pending
                .diagnostics
                .contains(&"pressure_reason=swapout_rate_close_pending".to_owned())
        );

        fixture.write_pswpout(1000 + 2048 * 4);
        let still_pending = monitor.read(4000);
        assert!(!still_pending.sample.unwrap().pressure_closed);
        assert!(
            still_pending
                .diagnostics
                .contains(&"recovery_state=open_high_swap_pending(3000/5000ms)".to_owned())
        );

        fixture.remove("/proc/pressure/memory");
        let failed = monitor.read(5000);
        assert!(failed.sample.is_none());
        assert_eq!(failed.diagnostics[0], "psi_unreadable");
        assert!(
            failed
                .diagnostics
                .contains(&"recovery_state=open".to_owned())
        );

        fixture.write(
            "/proc/pressure/memory",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        fixture.write_pswpout(1000 + 2048 * 6);
        let restarted = monitor.read(6000);
        assert!(!restarted.sample.unwrap().pressure_closed);
        assert!(
            restarted
                .diagnostics
                .contains(&"recovery_state=open_high_swap_pending(0/5000ms)".to_owned())
        );

        fixture.write_pswpout(1000 + 2048 * 10);
        let at_4000 = monitor.read(10000);
        assert!(!at_4000.sample.unwrap().pressure_closed);
        assert!(
            at_4000
                .diagnostics
                .contains(&"recovery_state=open_high_swap_pending(4000/5000ms)".to_owned())
        );

        fixture.write_pswpout(1000 + 2048 * 11);
        let closed = monitor.read(11000);
        assert!(closed.sample.unwrap().pressure_closed);
        assert!(
            closed
                .diagnostics
                .contains(&"pressure_reason=swapout_rate_close".to_owned())
        );
        assert!(
            closed
                .diagnostics
                .contains(&"recovery_state=closed".to_owned())
        );
    }

    #[test]
    fn exact_one_mib_swap_rate_does_not_recover_until_strictly_below() {
        let fixture = Fixture::new();
        let mut monitor = fixture.monitor(0);
        assert!(monitor.read(0).sample.is_none());

        fixture.write_psi("2.00");
        assert!(monitor.read(1000).sample.unwrap().pressure_closed);

        // 256 pages * 4096 bytes per second is exactly 1 MiB/s.
        fixture.write_psi("0.00");
        fixture.write_pswpout(1000 + 256);
        let boundary = monitor.read(2000);
        assert!(boundary.sample.unwrap().pressure_closed);
        assert!(
            boundary
                .diagnostics
                .contains(&"swapout_bytes_per_sec=1048576".to_owned())
        );
        assert!(
            boundary
                .diagnostics
                .contains(&"recovery_state=closed".to_owned())
        );
        assert!(
            boundary
                .diagnostics
                .contains(&"pressure_reason=waiting_swapout_below_recovery".to_owned())
        );

        // One page fewer over the next second is strictly below 1 MiB/s.
        fixture.write_pswpout(1000 + 256 + 255);
        let calm_start = monitor.read(3000);
        assert!(calm_start.sample.unwrap().pressure_closed);
        assert!(
            calm_start
                .diagnostics
                .contains(&"pressure_reason=calm_recovery_pending".to_owned())
        );
        assert!(
            calm_start
                .diagnostics
                .contains(&"recovery_state=closed_calm_pending(0/30000ms)".to_owned())
        );
        advance_monitor_calm(&mut monitor, 3000, 32999);
        assert!(!monitor.read(33000).sample.unwrap().pressure_closed);
    }
}
