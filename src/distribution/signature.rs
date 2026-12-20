//! Publisher authentication for release archives.
//!
//! A SHA-256 sidecar travels with the archive and only detects corruption.
//! Authenticity needs one of two independent proofs, both checked by the
//! embedded bootstrap before any downloaded byte runs:
//!
//! * a detached minisign signature verified against the key pinned in
//!   `install.sh`, or against an operator key file when no key is pinned;
//! * GitHub build provenance for the release workflow, verified by `gh`.
//!
//! An operator who starts `puffkip update` chooses the source and may accept an
//! unsigned archive. A timer has no operator, so unattended apply refuses to
//! install without a verified proof.
use super::invalid;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

/// Operator key file below HOME, in minisign public key format.
const KEY_FILE: &str = ".puffkip/release.pub";
const KEY_FILE_LIMIT: u64 = 4096;
const REFUSED: &str = "unattended apply refused. Cryptographic signature verification is required before a scheduled update can install a release";
const MANUAL: &str = "Review the release, then run puffkip update yourself";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Evidence {
    /// Checksum only. The publisher is not authenticated.
    Unsigned,
    Minisign,
    Attestation,
}

impl Evidence {
    /// Parse the marker written by the embedded bootstrap.
    pub(super) fn parse(marker: &str) -> io::Result<Self> {
        match marker {
            "none" => Ok(Self::Unsigned),
            "minisign" => Ok(Self::Minisign),
            "attestation" => Ok(Self::Attestation),
            _ => Err(invalid("unexpected signature evidence")),
        }
    }
}

/// What the bootstrap must prove for this invocation.
#[derive(Debug, Default)]
pub(super) struct Trust {
    pub(super) require: bool,
    pub(super) key: Option<String>,
    /// Replacement PATH for the bootstrap. Tests use it to stay hermetic.
    pub(super) path: Option<OsString>,
}

impl Trust {
    /// A timer runs this. Ignore ambient overrides and always require proof.
    pub(super) fn unattended(home: &Path) -> io::Result<Self> {
        Ok(Self {
            require: true,
            key: trusted_key(home)?,
            path: None,
        })
    }

    /// An operator runs this and may opt in to the same requirement.
    pub(super) fn operator(home: &Path) -> io::Result<Self> {
        let require = match env::var_os("PUFFKIP_REQUIRE_SIGNATURE") {
            None => false,
            Some(v) if v.is_empty() || v == "0" => false,
            Some(v) if v == "1" => true,
            Some(_) => return Err(invalid("PUFFKIP_REQUIRE_SIGNATURE must be 0 or 1")),
        };
        let key = match env::var("PUFFKIP_MINISIGN_PUBKEY") {
            Ok(key) if !key.is_empty() => {
                if !valid_key(&key) {
                    return Err(invalid("invalid PUFFKIP_MINISIGN_PUBKEY"));
                }
                Some(key)
            }
            Ok(_) | Err(env::VarError::NotPresent) => trusted_key(home)?,
            Err(_) => return Err(invalid("invalid PUFFKIP_MINISIGN_PUBKEY")),
        };
        Ok(Self {
            require,
            key,
            path: None,
        })
    }

    /// Fail before any download when no verifier could possibly succeed.
    pub(super) fn preflight(&self) -> io::Result<()> {
        if !self.require {
            return Ok(());
        }
        let path = self
            .path
            .clone()
            .or_else(|| env::var_os("PATH"))
            .unwrap_or_default();
        let minisign = self.key.is_some() && on_path("minisign", &path);
        if minisign || on_path("gh", &path) {
            return Ok(());
        }
        let missing = if self.key.is_some() {
            "minisign is not installed and gh is unavailable for build provenance"
        } else {
            "no release signing key is pinned or configured and gh is unavailable for build provenance"
        };
        Err(io::Error::other(format!("{REFUSED}: {missing}. {MANUAL}")))
    }
}

/// The final gate. A required proof must have been verified. Unattended
/// apply always requires one.
pub(super) fn gate(required: bool, evidence: Evidence) -> io::Result<()> {
    if required && evidence == Evidence::Unsigned {
        return Err(unverified(true));
    }
    Ok(())
}

/// The bootstrap rejected the publisher check, or no proof was obtained.
pub(super) fn unverified(required: bool) -> io::Error {
    if !required {
        return invalid("release signature does not match the trusted key, nothing installed");
    }
    io::Error::other(format!(
        "{REFUSED}: the release is unsigned or its signature could not be verified. {MANUAL}"
    ))
}

/// A minisign public key is 42 bytes: the `Ed` tag, a key ID and the key.
pub(super) fn valid_key(key: &str) -> bool {
    key.len() == 56
        && key.starts_with("RW")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
}

fn pin(script: &str) -> io::Result<Option<&str>> {
    let mut pins = script
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("PUFFKIP_PUBKEY="));
    let key = pins.next().ok_or_else(|| invalid("missing signing pin"))?;
    if pins.next().is_some() {
        return Err(invalid("ambiguous signing pin"));
    }
    match key.trim_end() {
        "" => Ok(None),
        key if valid_key(key) => Ok(Some(key)),
        _ => Err(invalid("invalid pinned signing key")),
    }
}

/// The key pinned in the embedded bootstrap, the one source for both paths.
pub(super) fn pinned_key() -> io::Result<Option<&'static str>> {
    pin(include_str!("../../install.sh"))
}

fn key_file(home: &Path) -> io::Result<Option<String>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(KEY_FILE))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid("cannot read the configured release key")),
    };
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(invalid(
            "refusing linked, foreign or writable release key file",
        ));
    }
    let mut text = String::new();
    file.by_ref()
        .take(KEY_FILE_LIMIT)
        .read_to_string(&mut text)?;
    let mut keys = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("untrusted comment:"));
    match (keys.next(), keys.next()) {
        (Some(key), None) if valid_key(key) => Ok(Some(key.to_owned())),
        _ => Err(invalid(
            "configured release key is not one minisign public key",
        )),
    }
}

/// The pinned key wins. A key file only fills an empty pin.
pub(super) fn trusted_key(home: &Path) -> io::Result<Option<String>> {
    match pinned_key()? {
        Some(key) => Ok(Some(key.to_owned())),
        None => key_file(home),
    }
}

fn on_path(tool: &str, path: &OsStr) -> bool {
    env::split_paths(path).any(|dir| {
        dir.is_absolute()
            && dir
                .join(tool)
                .metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::super::{Update, digest, fetch};
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

    fn key() -> String {
        format!("RW{}", "A".repeat(54))
    }

    fn executable(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn target() -> Option<&'static str> {
        match (env::consts::OS, env::consts::ARCH) {
            ("macos", "aarch64") => Some("aarch64-apple-darwin"),
            ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
            ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
            _ => None,
        }
    }

    /// A synthetic release whose "binary" records that it was executed.
    struct Fixture {
        dir: tempfile::TempDir,
        archive: PathBuf,
        tools: PathBuf,
    }

    impl Fixture {
        fn new() -> Option<Self> {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let name = format!("puffkip-9.9.9-{}", target()?);
            fs::create_dir_all(root.join(&name).join("bin")).unwrap();
            executable(
                &root.join(&name).join("bin/puffkip"),
                &format!(
                    "echo ran >> '{}'\necho 'puffkip 9.9.9'",
                    root.join("ran").display()
                ),
            );
            let archive = root.join(format!("{name}.tar.gz"));
            let packed = Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(&root)
                .arg(format!("{name}/bin/puffkip"))
                .status()
                .unwrap();
            assert!(packed.success());
            let line = format!("{}  {name}.tar.gz\n", digest(&fs::read(&archive).unwrap()));
            fs::write(format!("{}.sha256", archive.display()), line).unwrap();
            let tools = root.join("tools");
            fs::create_dir(&tools).unwrap();
            Some(Self {
                dir,
                archive,
                tools,
            })
        }

        fn sign(&self) {
            fs::write(format!("{}.minisig", self.archive.display()), "synthetic").unwrap();
        }

        fn tool(&self, name: &str, body: &str) {
            executable(&self.tools.join(name), body);
        }

        fn ran(&self) -> bool {
            self.dir.path().join("ran").exists()
        }

        fn fetch(&self, require: bool, key: Option<String>) -> io::Result<(String, Evidence)> {
            let stage = tempfile::tempdir().unwrap();
            let mut path = self.tools.clone().into_os_string();
            path.push(":/usr/bin:/bin");
            let opts = Update {
                from: Some(self.archive.clone()),
                ..Update::default()
            };
            let trust = Trust {
                require,
                key,
                path: Some(path),
            };
            let result = fetch(&opts, stage.path(), &trust)?;
            assert!(stage.path().join("binary").is_file());
            Ok(result)
        }
    }

    #[test]
    fn unattended_gate_refuses_unsigned_and_names_the_requirement() {
        let error = gate(true, Evidence::Unsigned).unwrap_err().to_string();
        assert!(error.contains("unattended apply refused"), "{error}");
        assert!(
            error.contains("Cryptographic signature verification is required"),
            "{error}"
        );
        assert!(error.contains("puffkip update"), "{error}");
        gate(true, Evidence::Minisign).unwrap();
        gate(true, Evidence::Attestation).unwrap();
        // Operator-initiated updates keep working with a checksum alone.
        gate(false, Evidence::Unsigned).unwrap();
        gate(false, Evidence::Minisign).unwrap();
    }

    #[test]
    fn evidence_markers_are_exact() {
        assert_eq!(Evidence::parse("none").unwrap(), Evidence::Unsigned);
        assert_eq!(Evidence::parse("minisign").unwrap(), Evidence::Minisign);
        assert_eq!(
            Evidence::parse("attestation").unwrap(),
            Evidence::Attestation
        );
        for bad in ["", "minisign\n", "signed", "NONE"] {
            assert!(Evidence::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn key_format_and_pin_are_strict() {
        assert!(valid_key(&key()));
        for bad in [
            "",
            "RW",
            &key()[1..],
            &format!("{}=", &key()[..55]),
            &format!("XX{}", "A".repeat(54)),
        ] {
            assert!(!valid_key(bad), "{bad:?}");
        }
        assert_eq!(pin("PUFFKIP_PUBKEY=\n").unwrap(), None);
        assert_eq!(
            pin(&format!("x=1\n  PUFFKIP_PUBKEY={}\n", key())).unwrap(),
            Some(key().as_str())
        );
        assert!(pin("PUFFKIP_PUBKEY=short\n").is_err());
        assert!(pin("PUFFKIP_VERSION=1.2.3\n").is_err());
        assert!(pin("PUFFKIP_PUBKEY=\nPUFFKIP_PUBKEY=\n").is_err());
        // The shipped bootstrap carries exactly one pin, empty or well formed.
        pinned_key().unwrap();
    }

    #[test]
    fn key_file_must_be_private_regular_and_single() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".puffkip");
        fs::create_dir(&state).unwrap();
        let path = state.join("release.pub");
        assert_eq!(key_file(home.path()).unwrap(), None);
        fs::write(&path, format!("untrusted comment: synthetic\n{}\n", key())).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(key_file(home.path()).unwrap(), Some(key()));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o622)).unwrap();
        assert!(key_file(home.path()).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, format!("{}\n{}\n", key(), key())).unwrap();
        assert!(key_file(home.path()).is_err());
        fs::write(&path, "not a key\n").unwrap();
        assert!(key_file(home.path()).is_err());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(state.join("elsewhere"), &path).unwrap();
        assert!(key_file(home.path()).is_err());
    }

    #[test]
    fn preflight_needs_a_usable_verifier() {
        let tools = tempfile::tempdir().unwrap();
        let path = Some(tools.path().as_os_str().to_owned());
        let trust = |require, key| Trust {
            require,
            key,
            path: path.clone(),
        };
        trust(false, None).preflight().unwrap();
        let error = trust(true, None).preflight().unwrap_err().to_string();
        assert!(
            error.contains("signature verification is required"),
            "{error}"
        );
        assert!(error.contains("no release signing key"), "{error}");
        let error = trust(true, Some(key()))
            .preflight()
            .unwrap_err()
            .to_string();
        assert!(error.contains("minisign is not installed"), "{error}");
        // A minisign binary without a key proves nothing.
        executable(&tools.path().join("minisign"), "exit 0");
        assert!(trust(true, None).preflight().is_err());
        trust(true, Some(key())).preflight().unwrap();
        fs::remove_file(tools.path().join("minisign")).unwrap();
        executable(&tools.path().join("gh"), "exit 0");
        trust(true, None).preflight().unwrap();
        // A non-executable file is not a tool.
        fs::set_permissions(tools.path().join("gh"), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(trust(true, None).preflight().is_err());
    }

    #[test]
    fn operator_update_accepts_a_checksum_only_archive() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let (version, evidence) = fixture.fetch(false, None).unwrap();
        assert_eq!((version.as_str(), evidence), ("9.9.9", Evidence::Unsigned));
        assert!(gate(false, evidence).is_ok() && gate(true, evidence).is_err());
    }

    #[test]
    fn required_signature_fails_before_the_binary_runs() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        // No verifier at all, then a signature without a matching key holder.
        let error = fixture.fetch(true, None).unwrap_err().to_string();
        assert!(
            error.contains("Cryptographic signature verification is required"),
            "{error}"
        );
        fixture.sign();
        assert!(fixture.fetch(true, Some(key())).is_err());
        fixture.tool("gh", "exit 1");
        assert!(fixture.fetch(true, Some(key())).is_err());
        assert!(!fixture.ran());
    }

    #[test]
    fn minisign_signature_is_verified_against_the_trusted_key() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.sign();
        let log = fixture.dir.path().join("minisign.log");
        fixture.tool(
            "minisign",
            &format!("printf '%s\\n' \"$*\" > '{}'", log.display()),
        );
        let (_, evidence) = fixture.fetch(true, Some(key())).unwrap();
        assert_eq!(evidence, Evidence::Minisign);
        let call = fs::read_to_string(log).unwrap();
        assert!(call.starts_with(&format!("-Vq -P {} -x ", key())), "{call}");
        assert!(
            call.contains("/minisig -m ") && call.trim_end().ends_with("/archive"),
            "{call}"
        );
        assert!(fixture.ran());
    }

    #[test]
    fn bad_minisign_signature_always_fails_even_for_an_operator() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fixture.sign();
        fixture.tool("minisign", "exit 1");
        // A passing attestation must not rescue a signature that fails.
        fixture.tool("gh", "exit 0");
        let error = fixture.fetch(false, Some(key())).unwrap_err().to_string();
        assert!(error.contains("does not match the trusted key"), "{error}");
        assert!(fixture.fetch(true, Some(key())).is_err());
        assert!(!fixture.ran());
    }

    #[test]
    fn build_provenance_satisfies_the_requirement_without_a_key() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let log = fixture.dir.path().join("gh.log");
        fixture.tool(
            "gh",
            &format!("printf '%s\\n' \"$*\" > '{}'", log.display()),
        );
        // Not required: the operator path never spends a network lookup.
        let (_, evidence) = fixture.fetch(false, None).unwrap();
        assert_eq!(evidence, Evidence::Unsigned);
        assert!(!log.exists());
        let (_, evidence) = fixture.fetch(true, None).unwrap();
        assert_eq!(evidence, Evidence::Attestation);
        let call = fs::read_to_string(log).unwrap();
        assert!(call.starts_with("attestation verify "), "{call}");
        assert!(
            call.trim_end().ends_with(
                "--repo scastanoh21/puffkip --signer-workflow scastanoh21/puffkip/.github/workflows/packages.yml"
            ),
            "{call}"
        );
    }
}
