//! Legacy R4 host-local calibration, kept for shadow planning only.
//!
//! **Deprecated.** Admission never reads these estimates. Operators should use
//! `puffkip learning explain` for learned, per-project sizing and
//! `puffkip plan` for an admission preview. The `estimate` command and its
//! request remain for compatibility. [`Profile`] and [`Mode`] are not
//! deprecated: the learning model, `run --mode` labels and stored main-exit
//! observations still use them.
use serde::{Deserialize, Serialize};

/// One operator-facing deprecation notice for the R4 `estimate` command.
pub const DEPRECATION: &str = "R4 shadow estimates never affect admission. Use `learning explain` for learned sizing or `plan` for an admission preview.";

mod model;
pub(crate) use model::fixed_bytes;
pub use model::{Estimate, History};

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
pub enum Profile {
    Cargo,
    Rustc,
    Docker,
    Tsc,
    Vite,
    Vitest,
    Build,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
pub enum Mode {
    Cold,
    Incremental,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Observation {
    pub profile: Profile,
    pub mode: Mode,
    pub peak_bytes: u64,
    pub duration_ms: u64,
}
