//! One long-lived sampler per daemon, polled even while idle.
use crate::policy::Sample;

#[cfg(any(test, target_os = "linux"))]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::Monitor;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::Monitor;

#[derive(Clone, Debug)]
pub struct Reading {
    /// None when admission cannot be evaluated safely.
    pub sample: Option<Sample>,
    pub degraded: bool,
    /// Diagnostic codes and aggregate host measurements only.
    pub diagnostics: Vec<String>,
}

impl Reading {
    /// Effective static cgroup memory ceiling (`min(memory.max, memory.high)`
    /// across constrained ancestors), parsed from diagnostics when reported.
    pub fn ancestor_limit_bytes(&self) -> Option<u64> {
        self.diagnostics
            .iter()
            .find_map(|line| line.strip_prefix("ancestor_limit_bytes=")?.parse().ok())
    }
}

pub trait Sampler {
    /// Synthetic samplers never inspect the host.
    fn native(&self) -> bool {
        false
    }
    /// Linux only. Zero disables the swap floor.
    fn new(swap_floor_bytes: u64) -> Self;
    /// Use the caller's monotonic clock, including for Sample::measured_ms.
    fn read(&mut self, now_ms: u64) -> Reading;
}
