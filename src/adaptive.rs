//! Opt-in adaptive admission policy configuration.
//!
//! The policy is stored as `policy.json` in the private runtime directory.
//! Reads never create the runtime directory, previews never write, and writes
//! use the transactional `changes` module. Online changes are committed by the daemon.

use crate::brand::{SLUG, STATE_ENV};
use crate::changes::{self, Change, Node};
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const POLICY_FILE: &str = "policy.json";
const DEFAULT_MAX_ACTIVE: usize = 2;
const DEFAULT_CPU_HIGH: u64 = 85;
const DEFAULT_CPU_LOW: u64 = 65;
const DEFAULT_BACKFILL_MIB: u64 = 256;
pub const MAX_BACKFILL_MIB: u64 = 4096;
const DEFAULT_MAX_BYPASSES: u32 = 2;
const DEFAULT_MAX_PASSES: u32 = 2;
const DEFAULT_AGING_SECONDS: u64 = 30;

/// Opt-in bounded fairness rotation among attributable sessions.
#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Fairness {
    pub max_passes: u32,
    pub aging_seconds: u64,
}

impl Default for Fairness {
    fn default() -> Self {
        Self {
            max_passes: DEFAULT_MAX_PASSES,
            aging_seconds: DEFAULT_AGING_SECONDS,
        }
    }
}

/// Admission policy persisted between daemon runs.
///
/// Serial admission is the safe default with a single active job. Adaptive
/// mode permits two to eight active jobs and bounded CPU-based backfill.
/// Fairness is disabled by default and omitted from serialized JSON unless
/// explicitly enabled.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub adaptive: bool,
    pub max_active: usize,
    pub cpu_high: u64,
    pub cpu_low: u64,
    pub backfill_mib: u64,
    pub max_bypasses: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fairness: Option<Fairness>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            adaptive: false,
            max_active: 1,
            cpu_high: DEFAULT_CPU_HIGH,
            cpu_low: DEFAULT_CPU_LOW,
            backfill_mib: DEFAULT_BACKFILL_MIB,
            max_bypasses: DEFAULT_MAX_BYPASSES,
            fairness: None,
        }
    }
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn refuse(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

impl Config {
    /// Reject values outside the supported admission bounds.
    pub fn validate(&self) -> io::Result<()> {
        if self.cpu_low >= self.cpu_high || self.cpu_high > 100 {
            return Err(invalid_input(format!(
                "CPU thresholds must satisfy low < high <= 100 (got low={}, high={})",
                self.cpu_low, self.cpu_high
            )));
        }
        if self.backfill_mib > MAX_BACKFILL_MIB {
            return Err(invalid_input(format!(
                "backfill_mib must be between 0 and {MAX_BACKFILL_MIB} (got {})",
                self.backfill_mib
            )));
        }
        if self.max_bypasses > 8 {
            return Err(invalid_input(format!(
                "max_bypasses must be between 0 and 8 (got {})",
                self.max_bypasses
            )));
        }
        if let Some(fairness) = self.fairness {
            if fairness.max_passes > 8 {
                return Err(invalid_input(format!(
                    "max_passes must be between 0 and 8 (got {})",
                    fairness.max_passes
                )));
            }
            if !(1..=600).contains(&fairness.aging_seconds) {
                return Err(invalid_input(format!(
                    "aging_seconds must be between 1 and 600 (got {})",
                    fairness.aging_seconds
                )));
            }
        }
        if self.adaptive {
            if !(2..=8).contains(&self.max_active) {
                return Err(invalid_input(format!(
                    "adaptive max_active must be between 2 and 8 (got {})",
                    self.max_active
                )));
            }
        } else if self.max_active != 1 {
            return Err(invalid_input(format!(
                "serial admission requires max_active = 1 (got {})",
                self.max_active
            )));
        }
        Ok(())
    }
}

fn parse_max_active(value: &str) -> Result<usize, String> {
    let parsed = value
        .parse::<usize>()
        .map_err(|_| format!("max-active must be an integer from 2 to 8: {value}"))?;
    if (2..=8).contains(&parsed) {
        Ok(parsed)
    } else {
        Err(format!("max-active must be between 2 and 8: {value}"))
    }
}

fn parse_cpu(value: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| format!("CPU threshold must be an integer from 0 to 100: {value}"))?;
    if parsed <= 100 {
        Ok(parsed)
    } else {
        Err(format!("CPU threshold must be between 0 and 100: {value}"))
    }
}

fn parse_backfill(value: &str) -> Result<u64, String> {
    let parsed = value.parse::<u64>().map_err(|_| {
        format!("backfill-miB must be an integer from 0 to {MAX_BACKFILL_MIB}: {value}")
    })?;
    if parsed <= MAX_BACKFILL_MIB {
        Ok(parsed)
    } else {
        Err(format!(
            "backfill-miB must be between 0 and {MAX_BACKFILL_MIB}: {value}"
        ))
    }
}

fn parse_max_bypasses(value: &str) -> Result<u32, String> {
    let parsed = value
        .parse::<u32>()
        .map_err(|_| format!("max-bypasses must be an integer from 0 to 8: {value}"))?;
    if parsed <= 8 {
        Ok(parsed)
    } else {
        Err(format!("max-bypasses must be between 0 and 8: {value}"))
    }
}

fn parse_max_passes(value: &str) -> Result<u32, String> {
    let parsed = value
        .parse::<u32>()
        .map_err(|_| format!("max-passes must be an integer from 0 to 8: {value}"))?;
    if parsed <= 8 {
        Ok(parsed)
    } else {
        Err(format!("max-passes must be between 0 and 8: {value}"))
    }
}

fn parse_aging_seconds(value: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| format!("aging-seconds must be an integer from 1 to 600: {value}"))?;
    if (1..=600).contains(&parsed) {
        Ok(parsed)
    } else {
        Err(format!("aging-seconds must be between 1 and 600: {value}"))
    }
}

/// Admission policy overrides from the command line.
///
/// An entirely default value means "no overrides" and resolves to the
/// persisted policy. Supplying `--adaptive` enables adaptive admission with
/// the defaults `max_active=2, cpu_high=85, cpu_low=65, backfill_mib=256,
/// max_bypasses=2`. Supplying `--serial` forces serial admission. Supplying
/// `--fair` enables bounded fairness with the defaults `max_passes=2,
/// aging_seconds=30`.
#[derive(clap::Args, Debug, Default)]
pub struct Options {
    /// Enable adaptive admission with safe defaults or explicit overrides.
    #[arg(long, conflicts_with = "serial")]
    pub adaptive: bool,
    /// Enable bounded fairness rotation alongside adaptive or serial admission.
    #[arg(long)]
    pub fair: bool,
    /// Explicitly turn session rotation off.
    #[arg(long, conflicts_with = "fair")]
    pub no_fair: bool,
    /// Maximum eligible passes before the oldest waiter is protected.
    #[arg(long, requires = "fair", value_parser = parse_max_passes)]
    pub max_passes: Option<u32>,
    /// Seconds a waiter ages before the oldest waiter is protected.
    #[arg(long, requires = "fair", value_parser = parse_aging_seconds)]
    pub aging_seconds: Option<u64>,
    /// Maximum concurrently granted jobs in adaptive mode.
    #[arg(long, value_parser = parse_max_active)]
    pub max_active: Option<usize>,
    /// CPU utilisation percentage that closes the gate.
    #[arg(long, value_parser = parse_cpu)]
    pub cpu_high: Option<u64>,
    /// CPU utilisation percentage that reopens the gate.
    #[arg(long, value_parser = parse_cpu)]
    pub cpu_low: Option<u64>,
    /// Largest request allowed to pass a memory-blocked job, in MiB.
    #[arg(long, value_parser = parse_backfill)]
    pub backfill_mib: Option<u64>,
    /// Maximum times each waiting job may be passed.
    #[arg(long, value_parser = parse_max_bypasses)]
    pub max_bypasses: Option<u32>,
    /// Force serial admission regardless of the persisted or default policy.
    #[arg(long, conflicts_with = "adaptive")]
    pub serial: bool,
}

impl Options {
    fn is_empty(&self) -> bool {
        !self.adaptive
            && !self.serial
            && !self.no_fair
            && !self.fair
            && self.max_passes.is_none()
            && self.aging_seconds.is_none()
            && self.max_active.is_none()
            && self.cpu_high.is_none()
            && self.cpu_low.is_none()
            && self.backfill_mib.is_none()
            && self.max_bypasses.is_none()
    }
}

fn load_persisted(dir: &Path) -> io::Result<Config> {
    let path = dir.join(POLICY_FILE);
    match changes::read(&path)? {
        Node::Missing => Ok(Config::default()),
        Node::File(bytes) => {
            let config: Config = serde_json::from_slice(&bytes)
                .map_err(|error| invalid_data(format!("invalid policy configuration: {error}")))?;
            config.validate()?;
            Ok(config)
        }
        Node::Link(_) => Err(refuse(format!(
            "refusing symlink policy configuration {}",
            path.display()
        ))),
    }
}

fn adaptive_defaults() -> Config {
    Config {
        adaptive: true,
        max_active: DEFAULT_MAX_ACTIVE,
        cpu_high: DEFAULT_CPU_HIGH,
        cpu_low: DEFAULT_CPU_LOW,
        backfill_mib: DEFAULT_BACKFILL_MIB,
        max_bypasses: DEFAULT_MAX_BYPASSES,
        fairness: None,
    }
}

fn with_overrides(config: &mut Config, opts: &Options) {
    if let Some(max_active) = opts.max_active {
        config.max_active = max_active;
    }
    if let Some(cpu_high) = opts.cpu_high {
        config.cpu_high = cpu_high;
    }
    if let Some(cpu_low) = opts.cpu_low {
        config.cpu_low = cpu_low;
    }
    if let Some(backfill_mib) = opts.backfill_mib {
        config.backfill_mib = backfill_mib;
    }
    if let Some(max_bypasses) = opts.max_bypasses {
        config.max_bypasses = max_bypasses;
    }
    if opts.no_fair {
        config.fairness = None;
    }
    if opts.fair {
        let fairness = config.fairness.get_or_insert(Fairness::default());
        if let Some(max_passes) = opts.max_passes {
            fairness.max_passes = max_passes;
        }
        if let Some(aging_seconds) = opts.aging_seconds {
            fairness.aging_seconds = aging_seconds;
        }
    }
}

/// Resolve command-line overrides or the persisted policy.
///
/// With no options at all the persisted `policy.json` under `dir` is read, and
/// a missing file selects the safe serial default. Any override validates
/// before returning and never touches the filesystem.
pub fn resolve(opts: Options, dir: &Path) -> io::Result<Config> {
    if opts.is_empty() {
        return load_persisted(dir);
    }
    if !opts.fair && (opts.max_passes.is_some() || opts.aging_seconds.is_some()) {
        return Err(invalid_input(
            "--max-passes and --aging-seconds require --fair",
        ));
    }
    if opts.adaptive && opts.serial {
        return Err(invalid_input("--adaptive and --serial conflict"));
    }
    if opts.serial {
        let mut config = Config::default();
        with_overrides(&mut config, &opts);
        config.validate()?;
        return Ok(config);
    }
    if opts.adaptive {
        let mut config = adaptive_defaults();
        with_overrides(&mut config, &opts);
        config.validate()?;
        return Ok(config);
    }
    Err(invalid_input(
        "specify --adaptive or --serial when overriding the admission policy",
    ))
}

/// Policy management actions. Changes preview unless `--yes` is supplied.
#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Show the saved policy from disk, or the serial default when absent.
    Show {
        #[arg(long)]
        live: bool,
    },
    /// Apply the saved policy to a running daemon.
    Reload {
        #[arg(long)]
        yes: bool,
    },
    /// Preview or persist an adaptive or serial policy.
    Set {
        #[command(flatten)]
        options: Options,
        /// Apply the previewed policy file.
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
        /// Print the plan without writing the policy file.
        #[arg(long)]
        dry_run: bool,
    },
    /// Preview or remove the persisted policy, restoring serial defaults.
    Reset {
        /// Apply the previewed removal.
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
        /// Print the plan without touching the policy file.
        #[arg(long)]
        dry_run: bool,
    },
}

fn runtime_directory() -> io::Result<PathBuf> {
    let dir = match std::env::var_os(STATE_ENV) {
        Some(value) => PathBuf::from(value),
        None => {
            PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?)
                .join(format!(".{SLUG}"))
        }
    };
    if !dir.is_absolute() {
        return Err(io::Error::other("private directory must be absolute"));
    }
    Ok(dir)
}

pub(crate) fn encode_config(config: &Config) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_config_human(out: &mut dyn Write, config: &Config) -> io::Result<()> {
    writeln!(
        out,
        "admission: {}",
        if config.adaptive {
            "adaptive"
        } else {
            "serial"
        }
    )?;
    writeln!(out, "max active: {}", config.max_active)?;
    writeln!(out, "cpu high: {}", config.cpu_high)?;
    writeln!(out, "cpu low: {}", config.cpu_low)?;
    writeln!(out, "backfill mib: {}", config.backfill_mib)?;
    writeln!(out, "max bypasses: {}", config.max_bypasses)?;
    if let Some(fairness) = config.fairness {
        writeln!(out, "fairness: enabled")?;
        writeln!(out, "max passes: {}", fairness.max_passes)?;
        writeln!(out, "aging seconds: {}", fairness.aging_seconds)?;
    }
    Ok(())
}

fn refuse_link(path: &Path, before: &Node) -> io::Result<()> {
    if matches!(before, Node::Link(_)) {
        return Err(refuse(format!(
            "refusing symlink policy configuration {}",
            path.display()
        )));
    }
    Ok(())
}

// Policy edits patch the active snapshot (offline, the saved policy).
// A mode change adjusts capacity only; rotation is independently reversible.
fn patch(mut cfg: Config, opts: Options) -> io::Result<Config> {
    if opts.is_empty() || (opts.adaptive && opts.serial) {
        return Err(invalid_input("choose a policy setting to change"));
    }
    if opts.serial {
        cfg.adaptive = false;
        cfg.max_active = 1;
    } else if opts.adaptive && !cfg.adaptive {
        cfg.adaptive = true;
        cfg.max_active = DEFAULT_MAX_ACTIVE;
    }
    with_overrides(&mut cfg, &opts);
    cfg.validate()?;
    Ok(cfg)
}

fn set_policy(
    options: Options,
    yes: bool,
    dry_run: bool,
    json: bool,
    dir: &Path,
    out: &mut dyn Write,
) -> io::Result<i32> {
    let path = dir.join(POLICY_FILE);
    let before = changes::read(&path)?;
    refuse_link(&path, &before)?;
    let saved = match &before {
        Node::File(data) => serde_json::from_slice(data)?,
        _ => Config::default(),
    };
    let config = patch(saved, options)?;
    let after = Node::File(encode_config(&config)?);
    let apply = yes && !dry_run;
    let changed = before != after;
    if apply && changed {
        changes::commit(&[Change {
            path: path.clone(),
            before,
            after,
        }])?;
    }
    if json {
        let value = serde_json::json!({
            "action": "set",
            "applied": apply,
            "dry_run": !apply,
            "changed": changed,
            "path": path.display().to_string(),
            "config": &config,
            "restart_required": false,
            "message": "Confirmed changes apply live when online or at the next startup",
        });
        serde_json::to_writer(&mut *out, &value).map_err(io::Error::other)?;
        writeln!(out)?;
    } else {
        writeln!(out, "action: set")?;
        writeln!(out, "applied: {}", if apply { "yes" } else { "no" })?;
        if apply {
            writeln!(
                out,
                "result: {}",
                if changed {
                    "policy updated"
                } else {
                    "policy unchanged"
                }
            )?;
        } else {
            writeln!(out, "result: preview")?;
        }
        write_config_human(out, &config)?;
        writeln!(out, "policy file: {}", path.display())?;
        if !apply {
            writeln!(out, "preview only; rerun with --yes to apply")?;
        }
        writeln!(
            out,
            "A running daemon applies confirmed changes live. Offline changes take effect at startup."
        )?;
    }
    Ok(0)
}

fn reset_policy(
    yes: bool,
    dry_run: bool,
    json: bool,
    dir: &Path,
    out: &mut dyn Write,
) -> io::Result<i32> {
    let path = dir.join(POLICY_FILE);
    let before = changes::read(&path)?;
    refuse_link(&path, &before)?;
    let apply = yes && !dry_run;
    let had_policy = before != Node::Missing;
    if apply && had_policy {
        changes::commit(&[Change {
            path: path.clone(),
            before,
            after: Node::Missing,
        }])?;
    }
    let config = Config::default();
    if json {
        let value = serde_json::json!({
            "action": "reset",
            "applied": apply,
            "dry_run": !apply,
            "changed": had_policy,
            "path": path.display().to_string(),
            "config": &config,
            "restart_required": false,
            "message": "Confirmed reset applies live when online or at the next startup",
        });
        serde_json::to_writer(&mut *out, &value).map_err(io::Error::other)?;
        writeln!(out)?;
    } else {
        writeln!(out, "action: reset")?;
        writeln!(out, "applied: {}", if apply { "yes" } else { "no" })?;
        if apply {
            writeln!(
                out,
                "result: {}",
                if had_policy {
                    "policy removed; serial defaults restored"
                } else {
                    "already using serial defaults"
                }
            )?;
        } else {
            writeln!(out, "result: preview")?;
        }
        write_config_human(out, &config)?;
        writeln!(out, "policy file: {}", path.display())?;
        if !apply {
            writeln!(out, "preview only; rerun with --yes to apply")?;
        }
        writeln!(
            out,
            "A running daemon applies confirmed changes live. Offline changes take effect at startup."
        )?;
    }
    Ok(0)
}

fn run(cmd: Command, json: bool, dir: &Path, out: &mut dyn Write) -> io::Result<i32> {
    match cmd {
        Command::Reload { .. } => Err(invalid_input("reload requires a running daemon and --yes")),
        Command::Show { .. } => {
            let config = resolve(Options::default(), dir)?;
            if json {
                serde_json::to_writer(&mut *out, &config).map_err(io::Error::other)?;
                writeln!(out)?;
            } else {
                write_config_human(out, &config)?;
            }
            Ok(0)
        }
        Command::Set {
            options,
            yes,
            dry_run,
        } => set_policy(options, yes, dry_run, json, dir, out),
        Command::Reset { yes, dry_run } => reset_policy(yes, dry_run, json, dir, out),
    }
}

/// Execute one policy action and return the process exit code.
///
/// This function never creates the runtime directory for reads or previews.
pub fn execute(cmd: Command, json: bool, expected: Option<String>) -> io::Result<i32> {
    use crate::settings::{Command as Rpc, PolicyWrite, request};
    let dir = runtime_directory()?;
    let mut out = io::stdout().lock();
    let live = matches!(cmd, Command::Show { live: true } | Command::Reload { .. });
    let writing = matches!(
        cmd,
        Command::Set {
            yes: true,
            dry_run: false,
            ..
        } | Command::Reset {
            yes: true,
            dry_run: false
        }
    );
    if !writing && !live {
        if expected.is_some() {
            return Err(invalid_input("--if-revision requires a live change"));
        }
        return run(cmd, json, &dir, &mut out);
    }
    let s = match request(Rpc::Get) {
        Ok(s) => s,
        Err(e)
            if writing
                && expected.is_none()
                && matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
        {
            let dir = crate::runtime::directory()?;
            let _lock = crate::runtime::lock(&dir)?;
            let maintenance = std::fs::File::open(&dir)?;
            maintenance.try_lock_shared().map_err(io::Error::from)?;
            return run(cmd, json, &dir, &mut out);
        }
        Err(e) => return Err(e),
    };
    if expected.is_some_and(|r| r != s.revision) {
        return Err(invalid_input("Settings changed. Reload before editing."));
    }
    if matches!(cmd, Command::Show { .. }) {
        if json {
            writeln!(out, "{}", serde_json::to_string(&s)?)?;
        } else {
            write_config_human(&mut out, &s.values.policy)?;
            writeln!(
                out,
                "Active {} · draining {} · protected {} MiB · learning {:?} · prevention {:?}\nRevision {}",
                s.active,
                s.draining,
                s.margin_bytes >> 20,
                s.values.learning,
                s.values.prevention,
                s.revision
            )?;
        }
        return Ok(0);
    }
    let mut values = s.values.clone();
    let (action, op) = match cmd {
        Command::Set { options, .. } => {
            values.policy = patch(values.policy, options)?;
            ("set", s.apply(values, PolicyWrite::Persist))
        }
        Command::Reset { .. } => {
            values.policy = Config::default();
            ("reset", s.apply(values, PolicyWrite::Reset))
        }
        Command::Reload { yes: true } => (
            "reload",
            Rpc::Reload {
                host: s.host.clone(),
                revision: s.revision.clone(),
            },
        ),
        _ => return Err(invalid_input("confirm reload with --yes")),
    };
    let next = request(op)?;
    if json {
        writeln!(
            out,
            "{}",
            serde_json::json!({"action":action,"applied":true,"dry_run":false,"changed":next.values.policy!=s.values.policy,"config":next.values.policy,"restart_required":false,"live":next})
        )?;
    } else {
        writeln!(out, "Applied live · {} active jobs retained", next.active)?;
        write_config_human(&mut out, &next.values.policy)?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn run_at(cmd: Command, json: bool, dir: &Path) -> io::Result<(i32, String)> {
        let mut out = Vec::new();
        let code = run(cmd, json, dir, &mut out)?;
        Ok((code, String::from_utf8(out).unwrap()))
    }

    fn write_raw(dir: &Path, bytes: &[u8]) {
        let path = dir.join(POLICY_FILE);
        let before = changes::read(&path).unwrap();
        changes::commit(&[Change {
            path,
            before,
            after: Node::File(bytes.to_vec()),
        }])
        .unwrap();
    }

    fn adaptive_options() -> Options {
        Options {
            adaptive: true,
            ..Options::default()
        }
    }

    #[test]
    fn config_defaults_and_validation_bounds() {
        let default = Config::default();
        assert!(!default.adaptive);
        assert_eq!(default.max_active, 1);
        assert_eq!(default.cpu_high, 85);
        assert_eq!(default.cpu_low, 65);
        assert_eq!(default.backfill_mib, 256);
        assert_eq!(default.max_bypasses, 2);
        assert_eq!(default.fairness, None);
        assert_eq!(
            Fairness::default(),
            Fairness {
                max_passes: 2,
                aging_seconds: 30
            }
        );
        default.validate().unwrap();

        let encoded = serde_json::to_vec(&default).unwrap();
        assert_eq!(serde_json::from_slice::<Config>(&encoded).unwrap(), default);

        let mut invalid = default.clone();
        invalid.max_active = 0;
        assert!(invalid.validate().is_err());
        invalid.max_active = 2;
        assert!(invalid.validate().is_err());

        let mut adaptive = Config {
            adaptive: true,
            max_active: 8,
            ..default.clone()
        };
        adaptive.validate().unwrap();
        adaptive.max_active = 1;
        assert!(adaptive.validate().is_err());
        adaptive.max_active = 9;
        assert!(adaptive.validate().is_err());

        let mut thresholds = adaptive.clone();
        thresholds.max_active = 2;
        thresholds.cpu_low = 85;
        thresholds.cpu_high = 85;
        assert!(thresholds.validate().is_err());
        thresholds.cpu_low = 90;
        thresholds.cpu_high = 85;
        assert!(thresholds.validate().is_err());
        thresholds.cpu_low = 65;
        thresholds.cpu_high = 101;
        assert!(thresholds.validate().is_err());

        let mut bounds = adaptive;
        bounds.max_active = 2;
        bounds.max_bypasses = 8;
        bounds.backfill_mib = 1024;
        bounds.validate().unwrap();
        bounds.backfill_mib = 2048;
        bounds.validate().unwrap();
        bounds.backfill_mib = MAX_BACKFILL_MIB;
        bounds.validate().unwrap();
        bounds.max_bypasses = 9;
        assert!(bounds.validate().is_err());
        bounds.max_bypasses = 2;
        bounds.backfill_mib = MAX_BACKFILL_MIB + 1;
        assert!(bounds.validate().is_err());

        let mut fair = Config {
            fairness: Some(Fairness {
                max_passes: 8,
                aging_seconds: 600,
            }),
            ..Config::default()
        };
        fair.validate().unwrap();
        fair.fairness = Some(Fairness {
            max_passes: 0,
            aging_seconds: 1,
        });
        fair.validate().unwrap();
        fair.fairness = Some(Fairness {
            max_passes: 9,
            aging_seconds: 30,
        });
        assert!(fair.validate().is_err());
        fair.fairness = Some(Fairness {
            max_passes: 2,
            aging_seconds: 0,
        });
        assert!(fair.validate().is_err());
        fair.fairness = Some(Fairness {
            max_passes: 2,
            aging_seconds: 601,
        });
        assert!(fair.validate().is_err());
    }

    #[test]
    fn fairness_is_opt_in_and_preserves_legacy_json_when_disabled() {
        let default_json = serde_json::to_string(&Config::default()).unwrap();
        assert_eq!(
            default_json,
            "{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2}"
        );
        assert!(!default_json.contains("fairness"));

        let legacy = b"{\"adaptive\":true,\"max_active\":3,\"cpu_high\":90,\"cpu_low\":55,\"backfill_mib\":128,\"max_bypasses\":4}";
        let parsed: Config = serde_json::from_slice(legacy).unwrap();
        assert_eq!(parsed.fairness, None);
        assert_eq!(serde_json::to_vec(&parsed).unwrap(), legacy.to_vec());

        let enabled = Config {
            fairness: Some(Fairness::default()),
            ..Config::default()
        };
        let encoded = serde_json::to_string(&enabled).unwrap();
        assert!(encoded.ends_with(",\"fairness\":{\"max_passes\":2,\"aging_seconds\":30}}"));
        assert_eq!(serde_json::from_str::<Config>(&encoded).unwrap(), enabled);

        for bad in [
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":9,\"aging_seconds\":30}}".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":2,\"aging_seconds\":0}}".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":2,\"aging_seconds\":601}}".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":2,\"aging_seconds\":30,\"extra\":1}}".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":2}}".to_vec(),
        ] {
            let parsed: Result<Config, _> = serde_json::from_slice(&bad);
            assert!(parsed.is_err() || parsed.unwrap().validate().is_err());
        }
    }

    #[test]
    fn cli_parses_flags_ranges_and_actions() {
        #[derive(clap::Parser, Debug)]
        struct PolicyCli {
            #[command(subcommand)]
            command: Command,
        }
        use clap::Parser as _;

        let cli = PolicyCli::try_parse_from(["puffkip", "show"]).unwrap();
        assert!(matches!(cli.command, Command::Show { live: false }));

        let cli = PolicyCli::try_parse_from([
            "puffkip",
            "set",
            "--adaptive",
            "--max-active",
            "4",
            "--cpu-high",
            "90",
            "--cpu-low",
            "70",
            "--backfill-mib",
            "512",
            "--max-bypasses",
            "3",
            "--yes",
        ])
        .unwrap();
        let Command::Set {
            options,
            yes,
            dry_run,
        } = cli.command
        else {
            panic!("expected set");
        };
        assert!(options.adaptive);
        assert!(!options.serial);
        assert!(!options.fair);
        assert_eq!(options.max_active, Some(4));
        assert_eq!(options.cpu_high, Some(90));
        assert_eq!(options.cpu_low, Some(70));
        assert_eq!(options.backfill_mib, Some(512));
        assert_eq!(options.max_bypasses, Some(3));
        assert_eq!(options.max_passes, None);
        assert_eq!(options.aging_seconds, None);
        assert!(yes);
        assert!(!dry_run);

        let cli = PolicyCli::try_parse_from([
            "puffkip",
            "set",
            "--serial",
            "--fair",
            "--max-passes",
            "5",
            "--aging-seconds",
            "45",
            "--yes",
        ])
        .unwrap();
        let Command::Set { options, .. } = cli.command else {
            panic!("expected set");
        };
        assert!(!options.adaptive);
        assert!(options.serial);
        assert!(options.fair);
        assert_eq!(options.max_passes, Some(5));
        assert_eq!(options.aging_seconds, Some(45));

        let cli = PolicyCli::try_parse_from(["puffkip", "set", "--adaptive", "--fair"]).unwrap();
        let Command::Set { options, .. } = cli.command else {
            panic!("expected set");
        };
        assert!(options.fair);
        assert_eq!(options.max_passes, None);
        assert_eq!(options.aging_seconds, None);

        let cli = PolicyCli::try_parse_from(["puffkip", "reset", "--dry-run"]).unwrap();
        let Command::Reset { yes, dry_run } = cli.command else {
            panic!("expected reset");
        };
        assert!(!yes);
        assert!(dry_run);

        for args in [
            vec!["puffkip", "set", "--adaptive", "--serial"],
            vec!["puffkip", "set", "--max-active", "1"],
            vec!["puffkip", "set", "--max-active", "9"],
            vec!["puffkip", "set", "--max-active", "many"],
            vec!["puffkip", "set", "--cpu-high", "101"],
            vec!["puffkip", "set", "--backfill-mib", "4097"],
            vec!["puffkip", "set", "--max-bypasses", "9"],
            vec!["puffkip", "set", "--adaptive", "--max-passes", "2"],
            vec!["puffkip", "set", "--adaptive", "--aging-seconds", "30"],
            vec!["puffkip", "set", "--serial", "--aging-seconds", "30"],
            vec![
                "puffkip",
                "set",
                "--adaptive",
                "--fair",
                "--max-passes",
                "9",
            ],
            vec![
                "puffkip",
                "set",
                "--adaptive",
                "--fair",
                "--max-passes",
                "many",
            ],
            vec![
                "puffkip",
                "set",
                "--adaptive",
                "--fair",
                "--aging-seconds",
                "0",
            ],
            vec![
                "puffkip",
                "set",
                "--adaptive",
                "--fair",
                "--aging-seconds",
                "601",
            ],
            vec![
                "puffkip",
                "set",
                "--adaptive",
                "--fair",
                "--aging-seconds",
                "soon",
            ],
            vec!["puffkip", "set", "--adaptive", "--yes", "--dry-run"],
        ] {
            assert!(PolicyCli::try_parse_from(args).is_err());
        }

        #[derive(clap::Parser, Debug)]
        struct DaemonCli {
            #[command(flatten)]
            options: Options,
        }
        let parsed = DaemonCli::try_parse_from([
            "daemon",
            "--adaptive",
            "--cpu-high",
            "88",
            "--cpu-low",
            "60",
        ])
        .unwrap();
        assert!(parsed.options.adaptive);
        assert_eq!(parsed.options.cpu_high, Some(88));
        assert_eq!(parsed.options.cpu_low, Some(60));
        assert!(Options::default().is_empty());

        let parsed = DaemonCli::try_parse_from([
            "daemon",
            "--serial",
            "--fair",
            "--max-passes",
            "0",
            "--aging-seconds",
            "600",
        ])
        .unwrap();
        assert!(parsed.options.serial);
        assert!(parsed.options.fair);
        assert_eq!(parsed.options.max_passes, Some(0));
        assert_eq!(parsed.options.aging_seconds, Some(600));
        assert!(!parsed.options.is_empty());

        assert!(DaemonCli::try_parse_from(["daemon", "--adaptive", "--max-passes", "2"]).is_err());
        assert!(
            DaemonCli::try_parse_from(["daemon", "--adaptive", "--aging-seconds", "30"]).is_err()
        );
    }

    #[test]
    fn resolve_reads_policy_or_returns_serial_default_without_creating() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime");
        assert_eq!(
            resolve(Options::default(), &dir).unwrap(),
            Config::default()
        );
        assert!(!dir.exists());

        let adaptive = resolve(adaptive_options(), &dir).unwrap();
        assert_eq!(
            adaptive,
            Config {
                adaptive: true,
                max_active: 2,
                cpu_high: 85,
                cpu_low: 65,
                backfill_mib: 256,
                max_bypasses: 2,
                fairness: None,
            }
        );
        assert_eq!(resolve(adaptive_options(), &dir).unwrap(), adaptive);

        let custom = resolve(
            Options {
                adaptive: true,
                max_active: Some(8),
                cpu_high: Some(100),
                cpu_low: Some(0),
                backfill_mib: Some(4096),
                max_bypasses: Some(8),
                ..Options::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(custom.max_active, 8);
        assert_eq!(custom.cpu_high, 100);
        assert_eq!(custom.cpu_low, 0);
        assert_eq!(custom.backfill_mib, 4096);
        assert_eq!(custom.max_bypasses, 8);

        let serial = resolve(
            Options {
                serial: true,
                ..Options::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(serial, Config::default());
        assert!(!dir.exists());

        for invalid in [
            Options {
                adaptive: true,
                cpu_low: Some(85),
                cpu_high: Some(85),
                ..Options::default()
            },
            Options {
                adaptive: true,
                cpu_low: Some(90),
                cpu_high: Some(80),
                ..Options::default()
            },
            Options {
                adaptive: true,
                max_bypasses: Some(9),
                ..Options::default()
            },
            Options {
                adaptive: true,
                backfill_mib: Some(4097),
                ..Options::default()
            },
            Options {
                adaptive: true,
                max_active: Some(1),
                ..Options::default()
            },
            Options {
                max_active: Some(4),
                ..Options::default()
            },
            Options {
                adaptive: true,
                serial: true,
                ..Options::default()
            },
        ] {
            assert!(resolve(invalid, &dir).is_err());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn resolve_denies_malformed_invalid_and_foreign_values() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();

        for bytes in [
            b"{".to_vec(),
            b"null".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"extra\":1}".to_vec(),
            b"{\"adaptive\":false}".to_vec(),
        ] {
            write_raw(dir, &bytes);
            assert!(resolve(Options::default(), dir).is_err());
        }

        let invalid = Config {
            adaptive: true,
            max_active: 1,
            ..Config::default()
        };
        write_raw(dir, &serde_json::to_vec(&invalid).unwrap());
        assert!(resolve(Options::default(), dir).is_err());

        let valid = Config {
            adaptive: true,
            max_active: 3,
            cpu_high: 90,
            cpu_low: 55,
            backfill_mib: 128,
            max_bypasses: 4,
            fairness: None,
        };
        write_raw(dir, &serde_json::to_vec(&valid).unwrap());
        assert_eq!(resolve(Options::default(), dir).unwrap(), valid);
    }

    #[test]
    fn resolve_fairness_opt_in_defaults_overrides_and_rejections() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime");

        let adaptive = resolve(
            Options {
                adaptive: true,
                fair: true,
                ..Options::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(
            adaptive,
            Config {
                adaptive: true,
                max_active: 2,
                cpu_high: 85,
                cpu_low: 65,
                backfill_mib: 256,
                max_bypasses: 2,
                fairness: Some(Fairness {
                    max_passes: 2,
                    aging_seconds: 30
                }),
            }
        );

        let serial = resolve(
            Options {
                serial: true,
                fair: true,
                max_passes: Some(0),
                aging_seconds: Some(600),
                ..Options::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(
            serial,
            Config {
                fairness: Some(Fairness {
                    max_passes: 0,
                    aging_seconds: 600
                }),
                ..Config::default()
            }
        );

        let custom = resolve(
            Options {
                adaptive: true,
                fair: true,
                max_passes: Some(8),
                aging_seconds: Some(1),
                ..Options::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(
            custom.fairness,
            Some(Fairness {
                max_passes: 8,
                aging_seconds: 1
            })
        );

        for invalid in [
            Options {
                adaptive: true,
                max_passes: Some(2),
                ..Options::default()
            },
            Options {
                adaptive: true,
                aging_seconds: Some(30),
                ..Options::default()
            },
            Options {
                adaptive: true,
                fair: true,
                max_passes: Some(9),
                ..Options::default()
            },
            Options {
                adaptive: true,
                fair: true,
                aging_seconds: Some(0),
                ..Options::default()
            },
            Options {
                adaptive: true,
                fair: true,
                aging_seconds: Some(601),
                ..Options::default()
            },
            Options {
                fair: true,
                ..Options::default()
            },
        ] {
            assert!(resolve(invalid, &dir).is_err());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn fairness_persists_across_reloads_and_shows_in_preview_and_show() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime");
        let fair_options = || Options {
            adaptive: true,
            fair: true,
            max_passes: Some(3),
            aging_seconds: Some(45),
            ..Options::default()
        };
        let expected = Config {
            adaptive: true,
            max_active: 2,
            cpu_high: 85,
            cpu_low: 65,
            backfill_mib: 256,
            max_bypasses: 2,
            fairness: Some(Fairness {
                max_passes: 3,
                aging_seconds: 45,
            }),
        };

        let (code, out) = run_at(
            Command::Set {
                options: fair_options(),
                yes: false,
                dry_run: true,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("result: preview"));
        assert!(out.contains("fairness: enabled"));
        assert!(out.contains("max passes: 3"));
        assert!(out.contains("aging seconds: 45"));
        assert!(!dir.exists());

        let (code, out) = run_at(
            Command::Set {
                options: fair_options(),
                yes: true,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("fairness: enabled"));
        assert!(out.contains("max passes: 3"));
        assert!(out.contains("aging seconds: 45"));

        let path = dir.join(POLICY_FILE);
        let text = String::from_utf8(fs::read(&path).unwrap()).unwrap();
        assert!(text.contains("\"fairness\""));
        assert!(text.contains("\"max_passes\": 3"));
        assert!(text.contains("\"aging_seconds\": 45"));

        assert_eq!(resolve(Options::default(), &dir).unwrap(), expected);
        assert_eq!(resolve(Options::default(), &dir).unwrap(), expected);

        let (code, out) = run_at(Command::Show { live: false }, false, &dir).unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("fairness: enabled"));
        assert!(out.contains("max passes: 3"));
        assert!(out.contains("aging seconds: 45"));

        let (code, out) = run_at(Command::Show { live: false }, true, &dir).unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 7);
        assert_eq!(
            value["fairness"],
            serde_json::json!({"max_passes": 3, "aging_seconds": 45})
        );
        assert_eq!(serde_json::from_str::<Config>(&out).unwrap(), expected);

        let (code, _) = run_at(
            Command::Set {
                options: adaptive_options(),
                yes: true,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(load_persisted(&dir).unwrap(), expected);
        run_at(
            Command::Set {
                options: Options {
                    no_fair: true,
                    ..Default::default()
                },
                yes: true,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        let text = String::from_utf8(fs::read(&path).unwrap()).unwrap();
        assert!(!text.contains("fairness"));
        assert_eq!(
            resolve(Options::default(), &dir).unwrap(),
            Config {
                adaptive: true,
                max_active: 2,
                cpu_high: 85,
                cpu_low: 65,
                backfill_mib: 256,
                max_bypasses: 2,
                fairness: None,
            }
        );

        let (code, out) = run_at(Command::Show { live: false }, false, &dir).unwrap();
        assert_eq!(code, 0);
        assert!(!out.contains("fairness"));
    }

    #[test]
    fn resolve_denies_persisted_invalid_fairness() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for bytes in [
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":9,\"aging_seconds\":30}}".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":2,\"aging_seconds\":0}}".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":2,\"aging_seconds\":601}}".to_vec(),
            b"{\"adaptive\":false,\"max_active\":1,\"cpu_high\":85,\"cpu_low\":65,\"backfill_mib\":256,\"max_bypasses\":2,\"fairness\":{\"max_passes\":2,\"aging_seconds\":30,\"extra\":1}}".to_vec(),
        ] {
            write_raw(dir, &bytes);
            assert!(resolve(Options::default(), dir).is_err());
        }
    }

    #[test]
    fn show_is_read_only_even_when_runtime_is_absent() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("missing-runtime");
        let (code, out) = run_at(Command::Show { live: false }, false, &dir).unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("admission: serial"));
        assert!(out.contains("max active: 1"));
        assert!(!dir.exists());

        let (code, out) = run_at(Command::Show { live: false }, true, &dir).unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 6);
        assert_eq!(
            serde_json::from_str::<Config>(&out).unwrap(),
            Config::default()
        );
        assert!(!dir.exists());
    }

    #[test]
    fn set_previews_without_writing_then_persists_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime");
        let options = || Options {
            adaptive: true,
            max_active: Some(4),
            ..Options::default()
        };

        let (code, out) = run_at(
            Command::Set {
                options: options(),
                yes: false,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("result: preview"));
        assert!(out.contains("applies confirmed changes live"));
        assert!(!dir.exists());

        let (code, out) = run_at(
            Command::Set {
                options: options(),
                yes: false,
                dry_run: true,
            },
            true,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["applied"], false);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["restart_required"], false);
        assert!(!dir.exists());

        let (code, out) = run_at(
            Command::Set {
                options: options(),
                yes: true,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("applied: yes"));
        assert!(out.contains("applies confirmed changes live"));
        let path = dir.join(POLICY_FILE);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let expected = Config {
            adaptive: true,
            max_active: 4,
            cpu_high: 85,
            cpu_low: 65,
            backfill_mib: 256,
            max_bypasses: 2,
            fairness: None,
        };
        assert_eq!(
            serde_json::from_slice::<Config>(&fs::read(&path).unwrap()).unwrap(),
            expected
        );
        assert_eq!(resolve(Options::default(), &dir).unwrap(), expected);

        let (code, out) = run_at(Command::Show { live: false }, true, &dir).unwrap();
        assert_eq!(code, 0);
        assert_eq!(serde_json::from_str::<Config>(&out).unwrap(), expected);

        let before = fs::read(&path).unwrap();
        let (code, _) = run_at(
            Command::Set {
                options: options(),
                yes: false,
                dry_run: true,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn set_requires_mode_and_rejects_invalid_thresholds() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime");
        for options in [
            Options::default(),
            Options {
                max_active: Some(4),
                ..Options::default()
            },
            Options {
                adaptive: true,
                cpu_high: Some(70),
                cpu_low: Some(80),
                ..Options::default()
            },
            Options {
                adaptive: true,
                serial: true,
                ..Options::default()
            },
        ] {
            let result = run_at(
                Command::Set {
                    options,
                    yes: true,
                    dry_run: false,
                },
                false,
                &dir,
            );
            assert!(result.is_err());
            assert!(!dir.exists());
        }
    }

    #[test]
    fn reset_previews_removes_policy_and_restores_serial() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime");

        let (code, out) = run_at(
            Command::Reset {
                yes: false,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("result: preview"));
        assert!(!dir.exists());

        let (code, _) = run_at(
            Command::Set {
                options: adaptive_options(),
                yes: true,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        let path = dir.join(POLICY_FILE);
        let before = fs::read(&path).unwrap();
        assert!(resolve(Options::default(), &dir).unwrap().adaptive);

        let (code, out) = run_at(
            Command::Reset {
                yes: false,
                dry_run: true,
            },
            true,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["action"], "reset");
        assert_eq!(value["applied"], false);
        assert_eq!(value["changed"], true);
        assert_eq!(value["restart_required"], false);
        assert_eq!(fs::read(&path).unwrap(), before);

        let (code, out) = run_at(
            Command::Reset {
                yes: true,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("applied: yes"));
        assert!(out.contains("applies confirmed changes live"));
        assert_eq!(changes::read(&path).unwrap(), Node::Missing);
        assert_eq!(
            resolve(Options::default(), &dir).unwrap(),
            Config::default()
        );

        let (code, out) = run_at(
            Command::Reset {
                yes: true,
                dry_run: false,
            },
            true,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["changed"], false);

        write_raw(&dir, b"{broken");
        let (code, _) = run_at(
            Command::Reset {
                yes: true,
                dry_run: false,
            },
            false,
            &dir,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(changes::read(&path).unwrap(), Node::Missing);
    }

    #[test]
    fn symlinks_and_nonregular_policy_paths_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("runtime");
        fs::create_dir(&dir).unwrap();
        let target = temp.path().join("target.json");
        let bytes = serde_json::to_vec(&Config::default()).unwrap();
        fs::write(&target, &bytes).unwrap();
        let link = dir.join(POLICY_FILE);
        symlink(&target, &link).unwrap();

        assert_eq!(
            resolve(Options::default(), &dir).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(run_at(Command::Show { live: false }, false, &dir).is_err());
        assert!(
            run_at(
                Command::Set {
                    options: adaptive_options(),
                    yes: true,
                    dry_run: false,
                },
                false,
                &dir,
            )
            .is_err()
        );
        assert!(
            run_at(
                Command::Set {
                    options: adaptive_options(),
                    yes: false,
                    dry_run: true,
                },
                false,
                &dir,
            )
            .is_err()
        );
        assert!(
            run_at(
                Command::Reset {
                    yes: true,
                    dry_run: false,
                },
                false,
                &dir,
            )
            .is_err()
        );
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert_eq!(changes::read(&link).unwrap(), Node::Link(target));

        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        assert!(resolve(Options::default(), &dir).is_err());
        assert!(run_at(Command::Show { live: false }, false, &dir).is_err());

        let real = temp.path().join("real");
        fs::create_dir(&real).unwrap();
        let linked_runtime = temp.path().join("linked-runtime");
        symlink(&real, &linked_runtime).unwrap();
        assert!(resolve(Options::default(), &linked_runtime).is_err());
        assert!(run_at(Command::Show { live: false }, false, &linked_runtime).is_err());
    }
}
