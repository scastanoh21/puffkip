//! Pure host-local admission contract. All sizes in bytes, all times monotonic.
mod decision;
mod mild;
pub use decision::{decide, decide_with_ceiling};
pub(crate) use mild::MildPressure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub measured_ms: u64,
    pub total: u64,
    pub available: u64,
    /// Minimum remaining capacity across constrained ancestors.
    pub ancestor_free: Option<u64>,
    pub pressure_closed: bool,
    /// True only on macOS while admission is closed by warnings alone, with no
    /// recent critical level, heavy swap-out or missing evidence.
    pub pressure_mild: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub requested: u64,
    pub resident: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Input<'a> {
    pub now_ms: u64,
    pub max_age_ms: u64,
    pub sample: Option<Sample>,
    pub margin: u64,
    pub active: &'a [Reservation],
    pub max_active: usize,
    pub head_ticket: u64,
    pub ticket: u64,
    /// Zero means an ordinary command.
    pub requested: u64,
    /// The daemon allows one idle grant to ignore mild closed pressure.
    pub allow_mild_pressure: bool,
    /// What the daemon lets a long idle host overlook for one request.
    pub idle_start: IdleStart,
}

/// Memory shortfall one request may overlook once the queue has stood still
/// with calm memory. Nothing else can free memory for it by then, so waiting
/// longer only leaves the machine empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdleStart {
    #[default]
    No,
    /// Reach into the margin, keeping a quarter of it free.
    Margin,
    /// Ignore the size, because it is only an automatic estimate.
    Estimate,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Bypass,
    Reject,
    Wait,
    Grant,
}

/// Report all applicable blockers in declaration order.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    MissingSample,
    StaleSample,
    Impossible,
    Pressure,
    BehindHead,
    AtCapacity,
    InsufficientMemory,
    Draining,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    pub reasons: Vec<Reason>,
    pub pending_growth: u64,
    pub budget: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FairEvidence {
    pub passes: u32,
    pub max_passes: u32,
    pub wait_ms: u64,
    pub aging_ms: u64,
    pub protected: bool,
    pub selected: Option<u64>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast: Option<crate::forecast::Forecast>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fairness: Option<FairEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prevention: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_ms: Option<u64>,
    #[serde(default)]
    pub adaptive: bool,
    #[serde(default)]
    pub cpu_blocked: bool,
    #[serde(default)]
    pub uncertain: bool,
    #[serde(default)]
    pub backfill: bool,
    #[serde(default)]
    pub bypasses: u32,
    #[serde(default)]
    pub bypass_limit: u32,
    #[serde(default)]
    pub credited_bytes: u64,
    pub requested: u64,
    pub margin: u64,
    pub available: Option<u64>,
    pub ancestor_free: Option<u64>,
    pub age_ms: Option<u64>,
    pub active: usize,
    pub limit: usize,
    pub head: u64,
    pub cpu_bp: Option<u64>,
    pub pressure: Option<String>,
}

impl crate::forecast::Forecast {
    pub fn summary(&self) -> String {
        let wait = self.wait_ms.map_or_else(
            || "unknown".to_owned(),
            |ms| {
                if ms == 0 {
                    "now".into()
                } else {
                    format!("~{}s", ms.div_ceil(1000))
                }
            },
        );
        let gap = self.deficit_bytes.map_or_else(
            || "unknown".into(),
            |bytes| format!("{} MiB", bytes.div_ceil(1 << 20)),
        );
        format!(
            "ETA {wait} · {} ({}) · short {gap}",
            self.confidence, self.basis
        )
    }
}
