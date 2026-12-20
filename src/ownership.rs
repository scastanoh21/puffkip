//! Read-only installation ownership inventory for release and Homebrew
//! installs. Only explicit paths are inspected and nothing is executed.

use crate::brand::SLUG;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize)]
pub(crate) struct Inventory {
    pub active: PathBuf,
    pub owner: Owner,
    pub release: Option<PathBuf>,
    pub brew: Option<PathBuf>,
    pub competitors: Vec<PathBuf>,
    pub conflict: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Owner {
    Release,
    Homebrew,
    Standalone,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    fn of(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

struct Installed {
    entry: PathBuf,
    canonical: PathBuf,
    identity: Identity,
}

/// Inventory the active executable, the managed release link, Homebrew
/// Cellar installs surfaced through `PATH` or the active path, and competing
/// executable `puffkip` entries on `PATH`. No files are changed.
pub(crate) fn inspect(home: &Path, executable: &Path, path: &OsStr) -> io::Result<Inventory> {
    let active = fs::canonicalize(executable)?;
    let active_metadata = fs::metadata(&active)?;
    let active_identity = Identity::of(&active_metadata);

    let release_entry = home.join(".local").join("bin").join(SLUG);
    let release_root = home.join(".local").join("opt").join(SLUG);
    let canonical_root = fs::canonicalize(home)
        .ok()
        .map(|home| home.join(".local").join("opt").join(SLUG));

    let mut conflict = false;
    let release = release_install(
        &release_entry,
        &release_root,
        canonical_root.as_deref(),
        &mut conflict,
    )?;

    let active_is_brew = homebrew_binary(&active)?;
    let release_owns_active = release
        .as_ref()
        .is_some_and(|installed| installed.canonical == active);
    let shares_release_identity = release
        .as_ref()
        .is_some_and(|installed| installed.identity == active_identity);
    if active_is_brew && release.is_some() {
        conflict = true;
    }
    if shares_release_identity && !release_owns_active {
        conflict = true;
    }

    let mut binaries = HashSet::new();
    binaries.insert(active_identity);
    if let Some(installed) = &release {
        binaries.insert(installed.identity);
    }

    let mut competitors = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(active_identity);
    let mut brew_entry = None;
    for directory in std::env::split_paths(path) {
        if path.is_empty() {
            break;
        }
        let candidate = if directory.is_absolute() {
            directory
        } else {
            std::env::current_dir()?.join(directory)
        }
        .join(SLUG);
        let link_metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let is_symlink = link_metadata.file_type().is_symlink();
        let metadata = match fs::metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) if is_symlink => {
                competitors.push(candidate);
                conflict = true;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
            continue;
        }
        let identity = Identity::of(&metadata);
        binaries.insert(identity);
        let canonical = fs::canonicalize(&candidate)?;
        if brew_entry.is_none() && homebrew_binary(&canonical)? {
            brew_entry = Some(candidate.clone());
        }
        if seen.insert(identity) {
            competitors.push(candidate);
        }
    }

    if brew_entry.is_none() && active_is_brew {
        brew_entry = Some(active.clone());
    }
    if binaries.len() > 1 {
        conflict = true;
    }
    if release_owns_active && brew_entry.is_some() {
        conflict = true;
    }

    let owner = if release_owns_active {
        Owner::Release
    } else if active_is_brew {
        Owner::Homebrew
    } else {
        Owner::Standalone
    };

    Ok(Inventory {
        active,
        owner,
        release: release.map(|installed| installed.entry),
        brew: brew_entry,
        competitors,
        conflict,
    })
}

fn release_install(
    entry: &Path,
    root: &Path,
    canonical_root: Option<&Path>,
    conflict: &mut bool,
) -> io::Result<Option<Installed>> {
    let metadata = match fs::symlink_metadata(entry) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_symlink() {
        *conflict = true;
        return Ok(None);
    }
    let target = match fs::read_link(entry) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            *conflict = true;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let parent = target.parent();
    if !target.is_absolute() || (parent != Some(root) && parent != canonical_root) {
        *conflict = true;
        return Ok(None);
    }
    let Some(identity) = verified_release_target(&target)? else {
        *conflict = true;
        return Ok(None);
    };
    let canonical = match fs::canonicalize(entry) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            *conflict = true;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    Ok(Some(Installed {
        entry: entry.to_path_buf(),
        canonical,
        identity,
    }))
}

fn verified_release_target(target: &Path) -> io::Result<Option<Identity>> {
    let Some(name) = target.file_name().and_then(OsStr::to_str) else {
        return Ok(None);
    };
    let Some(rest) = name
        .strip_prefix(SLUG)
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return Ok(None);
    };
    let Some((version, expected)) = rest.rsplit_once('-') else {
        return Ok(None);
    };
    if crate::latest::compare(version, version).is_err() || expected.len() != 64 {
        return Ok(None);
    }
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.mode() & 0o111 == 0 || metadata.len() > 512 * 1024 * 1024 {
        return Ok(None);
    }
    use std::io::Read;
    let mut sha = Sha256::new();
    let mut file = fs::File::open(target)?.take(metadata.len());
    let mut bytes = [0u8; 65536];
    loop {
        let n = file.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        sha.update(&bytes[..n]);
    }
    let actual = format!("{:x}", sha.finalize());
    if expected != actual {
        return Ok(None);
    }
    Ok(Some(Identity::of(&metadata)))
}

fn homebrew_binary(canonical: &Path) -> io::Result<bool> {
    if canonical.file_name() != Some(OsStr::new(SLUG)) {
        return Ok(false);
    }
    let Some(bin) = canonical.parent() else {
        return Ok(false);
    };
    if bin.file_name() != Some(OsStr::new("bin")) {
        return Ok(false);
    }
    let Some(version) = bin.parent() else {
        return Ok(false);
    };
    let Some(formula) = version.parent() else {
        return Ok(false);
    };
    if formula.file_name() != Some(OsStr::new(SLUG)) {
        return Ok(false);
    }
    let Some(cellar) = formula.parent() else {
        return Ok(false);
    };
    if cellar.file_name() != Some(OsStr::new("Cellar")) {
        return Ok(false);
    }
    let receipt = version.join("INSTALL_RECEIPT.json");
    match fs::symlink_metadata(&receipt) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::{
        ffi::OsString,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn write_executable(path: &Path, bytes: &[u8]) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, bytes)?;
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)
    }

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn release(home: &Path, bytes: &[u8]) -> io::Result<(PathBuf, PathBuf)> {
        let target = home
            .join(".local")
            .join("opt")
            .join(SLUG)
            .join(format!("{SLUG}-0.12.0-{}", digest(bytes)));
        write_executable(&target, bytes)?;
        let entry = home.join(".local").join("bin").join(SLUG);
        fs::create_dir_all(entry.parent().expect("release parent"))?;
        symlink(&target, &entry)?;
        Ok((entry, target))
    }

    fn homebrew(prefix: &Path, version: &str, bytes: &[u8]) -> io::Result<(PathBuf, PathBuf)> {
        let cellar = prefix.join("Cellar").join(SLUG).join(version);
        let target = cellar.join("bin").join(SLUG);
        write_executable(&target, bytes)?;
        fs::write(cellar.join("INSTALL_RECEIPT.json"), b"{}")?;
        let entry = prefix.join("bin").join(SLUG);
        fs::create_dir_all(entry.parent().expect("brew parent"))?;
        symlink(&target, &entry)?;
        Ok((entry, target))
    }

    fn path_value(directories: &[&Path]) -> OsString {
        std::env::join_paths(directories.iter().map(|directory| directory.as_os_str()))
            .expect("valid PATH")
    }

    fn home_with_space() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("puffkip home ")
            .tempdir()
            .expect("temp home")
    }

    fn standalone(root: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let path = root.join(name).join(SLUG);
        write_executable(&path, bytes)?;
        Ok(path)
    }

    #[test]
    fn standalone_active_without_path() -> io::Result<()> {
        let home = home_with_space();
        let active = standalone(home.path(), "standalone bin", b"standalone")?;
        let inventory = inspect(home.path(), &active, OsStr::new(""))?;
        assert_eq!(inventory.active, fs::canonicalize(&active)?);
        assert_eq!(inventory.owner, Owner::Standalone);
        assert_eq!(inventory.release, None);
        assert_eq!(inventory.brew, None);
        assert!(inventory.competitors.is_empty());
        assert!(!inventory.conflict);
        Ok(())
    }

    #[test]
    fn verified_release_is_owned_and_active_symlink_is_canonical() -> io::Result<()> {
        let home = home_with_space();
        let (entry, target) = release(home.path(), b"release binary")?;
        let bin = entry.parent().expect("bin");
        let path = path_value(&[bin, bin]);
        let inventory = inspect(home.path(), &entry, path.as_os_str())?;
        assert_eq!(inventory.active, fs::canonicalize(&target)?);
        assert_eq!(inventory.owner, Owner::Release);
        assert_eq!(inventory.release.as_deref(), Some(entry.as_path()));
        assert_eq!(inventory.brew, None);
        assert!(inventory.competitors.is_empty());
        assert!(!inventory.conflict);
        Ok(())
    }

    #[test]
    fn foreign_or_broken_release_entry_conflicts() -> io::Result<()> {
        let home = home_with_space();
        let active = standalone(home.path(), "other", b"other")?;
        let entry = home.path().join(".local").join("bin").join(SLUG);
        fs::create_dir_all(entry.parent().expect("bin"))?;
        fs::write(&entry, b"foreign")?;
        let inventory = inspect(home.path(), &active, OsStr::new(""))?;
        assert_eq!(inventory.release, None);
        assert!(inventory.conflict);
        fs::remove_file(&entry)?;
        symlink(home.path().join("missing-target"), &entry)?;
        let inventory = inspect(home.path(), &active, OsStr::new(""))?;
        assert_eq!(inventory.release, None);
        assert!(inventory.conflict);
        Ok(())
    }

    #[test]
    fn forged_release_digest_is_not_release() -> io::Result<()> {
        let home = home_with_space();
        let root = home.path().join(".local").join("opt").join(SLUG);
        let target = root.join(format!("{SLUG}-0.12.0-{}", "0".repeat(64)));
        write_executable(&target, b"real bytes")?;
        let entry = home.path().join(".local").join("bin").join(SLUG);
        fs::create_dir_all(entry.parent().expect("bin"))?;
        symlink(&target, &entry)?;
        let inventory = inspect(home.path(), &target, OsStr::new(""))?;
        assert_eq!(inventory.owner, Owner::Standalone);
        assert_eq!(inventory.release, None);
        assert!(inventory.conflict);
        Ok(())
    }

    #[test]
    fn installed_release_different_from_active_conflicts() -> io::Result<()> {
        let home = home_with_space();
        let (entry, _) = release(home.path(), b"release")?;
        let active = standalone(home.path(), "standalone", b"standalone")?;
        let inventory = inspect(home.path(), &active, OsStr::new(""))?;
        assert_eq!(inventory.owner, Owner::Standalone);
        assert_eq!(inventory.release.as_deref(), Some(entry.as_path()));
        assert!(inventory.competitors.is_empty());
        assert!(inventory.conflict);
        Ok(())
    }

    #[test]
    fn homebrew_requires_canonical_cellar_and_regular_receipt() -> io::Result<()> {
        let home = home_with_space();
        let prefix = home.path().join("brew prefix");
        let version = "1.2.3";
        let (entry, target) = homebrew(&prefix, version, b"brew binary")?;
        let bin = prefix.join("bin");
        let path = path_value(&[bin.as_path()]);
        let inventory = inspect(home.path(), &entry, path.as_os_str())?;
        assert_eq!(inventory.active, fs::canonicalize(&target)?);
        assert_eq!(inventory.owner, Owner::Homebrew);
        assert_eq!(inventory.release, None);
        assert_eq!(inventory.brew.as_deref(), Some(entry.as_path()));
        assert!(inventory.competitors.is_empty());
        assert!(!inventory.conflict);

        let inventory = inspect(home.path(), &target, OsStr::new(""))?;
        assert_eq!(inventory.owner, Owner::Homebrew);
        assert_eq!(inventory.brew.as_deref(), Some(inventory.active.as_path()));
        assert!(!inventory.conflict);

        fs::remove_file(
            prefix
                .join("Cellar")
                .join(SLUG)
                .join(version)
                .join("INSTALL_RECEIPT.json"),
        )?;
        let inventory = inspect(home.path(), &target, OsStr::new(""))?;
        assert_eq!(inventory.owner, Owner::Standalone);
        assert_eq!(inventory.brew, None);
        assert!(!inventory.conflict);
        Ok(())
    }

    #[test]
    fn homebrew_rejects_symlinked_receipt() -> io::Result<()> {
        let home = home_with_space();
        let prefix = home.path().join("brew prefix");
        let (entry, target) = homebrew(&prefix, "1.0.0", b"brew")?;
        let receipt = prefix
            .join("Cellar")
            .join(SLUG)
            .join("1.0.0")
            .join("INSTALL_RECEIPT.json");
        let real = home.path().join("receipt.json");
        fs::write(&real, b"{}")?;
        fs::remove_file(&receipt)?;
        symlink(&real, &receipt)?;
        let inventory = inspect(home.path(), &target, OsStr::new(""))?;
        assert_eq!(inventory.owner, Owner::Standalone);
        assert_eq!(inventory.brew, None);
        assert_eq!(inventory.release, None);
        assert!(!inventory.conflict);

        let active = standalone(home.path(), "active", b"active")?;
        let bin = prefix.join("bin");
        let path = path_value(&[bin.as_path()]);
        let inventory = inspect(home.path(), &active, path.as_os_str())?;
        assert_eq!(inventory.brew, None);
        assert_eq!(inventory.competitors, vec![entry]);
        assert!(inventory.conflict);
        Ok(())
    }

    #[test]
    fn path_competitors_are_distinct_and_preserve_symlinks() -> io::Result<()> {
        let home = home_with_space();
        let active = standalone(home.path(), "active", b"active")?;
        let other = standalone(home.path(), "other real dir", b"other")?;
        let third = standalone(home.path(), "third", b"third")?;
        let first_dir = home.path().join("path one");
        let second_dir = home.path().join("path two");
        let third_dir = home.path().join("path three");
        let active_link_dir = home.path().join("active link");
        let non_exec_dir = home.path().join("non exec");
        fs::create_dir_all(&first_dir)?;
        fs::create_dir_all(&second_dir)?;
        fs::create_dir_all(&third_dir)?;
        fs::create_dir_all(&active_link_dir)?;
        fs::create_dir_all(&non_exec_dir)?;
        let first_entry = first_dir.join(SLUG);
        symlink(&other, &first_entry)?;
        fs::hard_link(&other, second_dir.join(SLUG))?;
        symlink(&third, third_dir.join(SLUG))?;
        symlink(&active, active_link_dir.join(SLUG))?;
        let non_exec = non_exec_dir.join(SLUG);
        fs::write(&non_exec, b"not executable")?;
        let mut permissions = fs::metadata(&non_exec)?.permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&non_exec, permissions)?;
        let path = path_value(&[
            first_dir.as_path(),
            first_dir.as_path(),
            second_dir.as_path(),
            third_dir.as_path(),
            active_link_dir.as_path(),
            non_exec_dir.as_path(),
        ]);
        let inventory = inspect(home.path(), &active, path.as_os_str())?;
        assert_eq!(
            inventory.competitors,
            vec![first_entry, third_dir.join(SLUG)]
        );
        assert!(inventory.conflict);
        Ok(())
    }

    #[test]
    fn release_and_homebrew_are_conflicting_ownership() -> io::Result<()> {
        let home = home_with_space();
        let (release_entry, _) = release(home.path(), b"release")?;
        let prefix = home.path().join("homebrew prefix");
        let (brew_entry, _) = homebrew(&prefix, "2.0.0", b"homebrew")?;
        let brew_bin = prefix.join("bin");
        let path = path_value(&[brew_bin.as_path()]);
        let inventory = inspect(home.path(), &release_entry, path.as_os_str())?;
        assert_eq!(inventory.owner, Owner::Release);
        assert_eq!(inventory.release.as_deref(), Some(release_entry.as_path()));
        assert_eq!(inventory.brew.as_deref(), Some(brew_entry.as_path()));
        assert_eq!(inventory.competitors, vec![brew_entry]);
        assert!(inventory.conflict);
        Ok(())
    }

    #[test]
    fn broken_path_link_conflicts() -> io::Result<()> {
        let home = home_with_space();
        let active = standalone(home.path(), "active", b"active")?;
        let bin = home.path().join("broken bin");
        fs::create_dir_all(&bin)?;
        symlink(home.path().join("missing"), bin.join(SLUG))?;
        let path = path_value(&[bin.as_path()]);
        let inventory = inspect(home.path(), &active, path.as_os_str())?;
        assert_eq!(inventory.owner, Owner::Standalone);
        assert_eq!(inventory.competitors, vec![bin.join(SLUG)]);
        assert!(inventory.conflict);
        Ok(())
    }

    #[test]
    fn serializes_owner_lowercase() -> io::Result<()> {
        let home = home_with_space();
        let (entry, _) = release(home.path(), b"release")?;
        let inventory = inspect(home.path(), &entry, OsStr::new(""))?;
        let value = serde_json::to_value(&inventory).expect("json");
        assert_eq!(value["owner"], "release");
        Ok(())
    }
}
