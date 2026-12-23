//! Private dependency generation digests over salted keys and manifests.
//! Inputs reject symlinks, special, oversized, changing or unreadable files
//! with errors that contain no paths or contents.

use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const DOMAIN: &[u8] = b"puffkip.dependencies.v1";
const FAMILY_DOMAIN: &[u8] = b"puffkip.family.v1";
const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_TOTAL: u64 = 12 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const FILES: &str = "Cargo.toml Cargo.lock package.json package-lock.json pnpm-lock.yaml \
                     yarn.lock bun.lock bun.lockb npm-shrinkwrap.json";

/// Derive the dependency generation for `cwd`, preserving `stable` if no
/// dependency inputs exist.
pub(crate) fn generation(cwd: &Path, stable: [u8; 32]) -> io::Result<[u8; 32]> {
    let canonical = fs::canonicalize(cwd).map_err(|e| clean(e.kind()))?;
    let meta = fs::metadata(&canonical).map_err(|e| clean(e.kind()))?;
    meta.is_dir().then_some(()).ok_or_else(reject)?;
    let repo = crate::project::project_root(&canonical);
    let package = nearest_package(&canonical, &repo)?.unwrap_or_else(|| repo.clone());
    let mut dirs = vec![package, repo];
    dirs.dedup();
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hasher.update([0]);
    hasher.update(stable);
    let mut total = 0u64;
    let mut found = false;
    for (index, dir) in dirs.iter().enumerate() {
        let role: &[u8] = if index == 0 { b"package" } else { b"repo" };
        for name in FILES.split_whitespace() {
            if let Some(bytes) = read_input(&dir.join(name), &mut total)? {
                found = true;
                field(&mut hasher, role);
                field(&mut hasher, name.as_bytes());
                field(&mut hasher, &bytes);
            }
        }
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(if found { digest } else { stable })
}

/// Identity shared by all worktrees of one repository, per package and command.
///
/// Manifest contents are left out on purpose: a new branch or a dependency
/// bump keeps the evidence of its siblings until it has its own. Below the
/// package root a tool may cover less, so nothing is shared from there.
pub(crate) fn family(cwd: &Path, command: &str, salt: &[u8; 32]) -> Option<[u8; 32]> {
    let canonical = fs::canonicalize(cwd).ok()?;
    let repository = crate::origin_git::detect(&canonical, salt).project?;
    let root = crate::project::project_root(&canonical);
    let package = nearest_package(&canonical, &root).ok()?;
    let package = package.as_deref().unwrap_or(&root);
    if canonical != package {
        return None;
    }
    let relative = package.strip_prefix(&root).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(FAMILY_DOMAIN);
    hasher.update([0]);
    field(&mut hasher, repository.as_bytes());
    field(&mut hasher, relative.as_os_str().as_encoded_bytes());
    field(&mut hasher, command.as_bytes());
    Some(hasher.finalize().into())
}

fn nearest_package(start: &Path, root: &Path) -> io::Result<Option<PathBuf>> {
    for current in start.ancestors().take(MAX_DEPTH) {
        if probe(&current.join("Cargo.toml"))? || probe(&current.join("package.json"))? {
            return Ok(Some(current.to_path_buf()));
        }
        if current == root {
            break;
        }
    }
    Ok(None)
}

fn probe(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(clean(e.kind())),
    }
}

fn read_input(path: &Path, total: &mut u64) -> io::Result<Option<Vec<u8>>> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let file = match OpenOptions::new().read(true).custom_flags(flags).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(clean(e.kind())),
    };
    let before = file.metadata().map_err(|e| clean(e.kind()))?;
    (before.is_file() && before.len() <= MAX_FILE)
        .then_some(())
        .ok_or_else(reject)?;
    let next = total.checked_add(before.len()).ok_or_else(reject)?;
    (next <= MAX_TOTAL).then_some(()).ok_or_else(reject)?;
    let mut bytes = Vec::new();
    let limit = before.len().saturating_add(1);
    (&file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| clean(e.kind()))?;
    (bytes.len() as u64 == before.len())
        .then_some(())
        .ok_or_else(reject)?;
    let after = file.metadata().map_err(|e| clean(e.kind()))?;
    let entry = fs::symlink_metadata(path).map_err(|e| clean(e.kind()))?;
    let stable = same(&before, &after) && entry.is_file() && same(&before, &entry);
    stable.then_some(()).ok_or_else(reject)?;
    *total = next;
    Ok(Some(bytes))
}

fn same(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    (a.dev(), a.ino(), a.len(), a.mtime(), a.mtime_nsec())
        == (b.dev(), b.ino(), b.len(), b.mtime(), b.mtime_nsec())
}

fn field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn reject() -> io::Error {
    clean(io::ErrorKind::InvalidInput)
}

fn clean(kind: io::ErrorKind) -> io::Error {
    io::Error::new(kind, "dependency input is unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    const KEY: [u8; 32] = [0x3c; 32];
    const OTHER: [u8; 32] = [0x4d; 32];

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(path, bytes).expect("write");
    }

    #[test]
    fn changes_restore_keys_and_no_markers() {
        let temp = tempdir().expect("tempdir");
        assert_eq!(generation(temp.path(), KEY).expect("empty a"), KEY);
        assert_eq!(generation(temp.path(), OTHER).expect("empty b"), OTHER);
        let root = temp.path().join("repo");
        write(&root.join("Cargo.toml"), b"[package]\n");
        write(&root.join("Cargo.lock"), b"lock 1\n");
        write(&root.join("package.json"), b"{}\n");
        let first = generation(&root, KEY).expect("first");
        assert_ne!(first, KEY);
        assert_ne!(first, generation(&root, OTHER).expect("other"));
        write(&root.join("package.json"), b"{\"x\":1}\n");
        let changed = generation(&root, KEY).expect("changed");
        assert_ne!(first, changed);
        write(&root.join("Cargo.lock"), b"lock 2\n");
        assert_ne!(changed, generation(&root, KEY).expect("lock"));
        write(&root.join("package.json"), b"{}\n");
        write(&root.join("Cargo.lock"), b"lock 1\n");
        assert_eq!(generation(&root, KEY).expect("restored"), first);
    }

    #[test]
    fn family_is_shared_by_worktrees_and_separates_packages() {
        let temp = tempdir().expect("tempdir");
        let main = temp.path().join("main");
        let linked = temp.path().join("linked");
        write(&main.join(".git/HEAD"), b"ref: refs/heads/main\n");
        write(
            &main.join(".git/worktrees/linked/HEAD"),
            b"ref: refs/heads/next\n",
        );
        write(&main.join(".git/worktrees/linked/commondir"), b"../..\n");
        let gitdir = format!("gitdir: {}\n", main.join(".git/worktrees/linked").display());
        write(&linked.join(".git"), gitdir.as_bytes());
        for root in [&main, &linked] {
            write(&root.join("package.json"), b"{}\n");
            write(&root.join("packages/web/package.json"), b"{}\n");
        }
        let id = |path: &Path| family(path, "test", &KEY);
        let shared = id(&main).expect("family");
        assert_eq!(id(&linked), Some(shared));
        // A dependency change starts a new generation, not a new family.
        write(&linked.join("package.json"), b"{\"x\":1}\n");
        assert_eq!(id(&linked), Some(shared));
        assert_ne!(
            generation(&main, KEY).expect("main"),
            generation(&linked, KEY).expect("linked")
        );
        let web = id(&main.join("packages/web")).expect("package");
        assert_ne!(web, shared);
        assert_eq!(id(&linked.join("packages/web")), Some(web));
        assert_ne!(family(&main, "test", &OTHER), Some(shared));
        // Another command, or a directory below the package, never mixes in.
        assert_ne!(family(&main, "build", &KEY), Some(shared));
        fs::create_dir_all(main.join("src")).expect("src");
        assert_eq!(id(&main.join("src")), None);
        // Without a repository nothing is shared.
        let plain = temp.path().join("plain");
        write(&plain.join("package.json"), b"{}\n");
        assert_eq!(id(&plain), None);
    }

    #[test]
    fn nested_project_uses_package_and_repository_roots_only() {
        let temp = tempdir().expect("tempdir");
        write(&temp.path().join("Cargo.toml"), b"[package]\n");
        write(&temp.path().join("Cargo.lock"), b"parent 1\n");
        let repo = temp.path().join("repo");
        let package = repo.join("packages").join("web");
        let nested = package.join("src");
        fs::create_dir_all(repo.join(".git")).expect("git");
        write(&repo.join("Cargo.toml"), b"[workspace]\n");
        write(&repo.join("Cargo.lock"), b"root 1\n");
        write(&package.join("package.json"), b"{}\n");
        write(&package.join("pnpm-lock.yaml"), b"inner 1\n");
        fs::create_dir_all(&nested).expect("nested");
        let base = generation(&nested, KEY).expect("base");
        write(&package.join("pnpm-lock.yaml"), b"inner 2\n");
        assert_ne!(generation(&nested, KEY).expect("inner"), base);
        write(&package.join("pnpm-lock.yaml"), b"inner 1\n");
        write(&repo.join("Cargo.lock"), b"root 2\n");
        let outer = generation(&nested, KEY).expect("outer");
        assert_ne!(outer, base);
        write(&temp.path().join("Cargo.lock"), b"parent 2\n");
        assert_eq!(generation(&nested, KEY).expect("ignored parent"), outer);
        let bare = temp.path().join("bare");
        fs::create_dir_all(bare.join(".git")).expect("bare git");
        write(&bare.join("Cargo.lock"), b"bare\n");
        fs::create_dir_all(bare.join("src")).expect("bare src");
        let bare_root = generation(&bare, KEY).expect("bare");
        assert_ne!(bare_root, KEY);
        write(&temp.path().join("Cargo.lock"), b"parent 3\n");
        assert_eq!(generation(&bare.join("src"), KEY).expect("sub"), bare_root);
    }

    #[test]
    fn symlinks_and_special_files_fail_without_leaks() {
        let temp = tempdir().expect("tempdir");
        let secret = "secret-directory-name";
        let root = temp.path().join(secret);
        write(&root.join("Cargo.toml"), b"[package]\n");
        let outside = temp.path().join("outside");
        write(&outside, b"secret-outside-contents");
        symlink(&outside, root.join("Cargo.lock")).expect("symlink");
        let error = generation(&root, KEY).expect_err("symlink");
        let text = format!("{error} {error:?}");
        assert!(!text.contains(secret) && !text.contains("secret-outside-contents"));
        assert!(!text.contains(&temp.path().to_string_lossy().into_owned()));
        let special = temp.path().join("special");
        fs::create_dir_all(special.join("Cargo.toml")).expect("dir marker");
        assert!(generation(&special, KEY).is_err());
    }

    #[test]
    fn oversized_files_and_totals_are_rejected() {
        let temp = tempdir().expect("tempdir");
        let single = temp.path().join("single");
        let huge = vec![0u8; MAX_FILE as usize + 1];
        write(&single.join("Cargo.toml"), &huge);
        assert!(generation(&single, KEY).is_err());
        let many = temp.path().join("many");
        let cap = vec![0u8; MAX_FILE as usize];
        for name in "Cargo.toml Cargo.lock package.json package-lock.json".split_whitespace() {
            write(&many.join(name), &cap);
        }
        assert!(generation(&many, KEY).is_err());
    }
}
