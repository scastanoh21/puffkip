//! Host-local project identity digests.
//!
//! A project is identified by a SHA-256 digest over a domain label, a
//! host-local salt and the canonical project root directory. Roots are found
//! through a bounded upward search without invoking Git or any shell command.
//! Errors never include filesystem paths.

use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const PROJECT_DOMAIN: &[u8] = b"puffkip.project.v1";
const MAX_UPWARD_DEPTH: usize = 64;

/// Digest the canonical project root containing `path`.
///
/// Precedence for the project root is the nearest `.git` directory or Git
/// worktree file, then the nearest `pnpm-workspace.yaml`, then the nearest
/// `Cargo.toml` or `package.json`, and finally the canonical directory itself.
/// The search inspects only a bounded number of ancestors and never follows
/// symlinked project markers.
pub(crate) fn digest(path: &Path, salt: &[u8; 32]) -> io::Result<[u8; 32]> {
    let canonical = fs::canonicalize(path).map_err(|error| sanitized(error.kind()))?;
    let metadata = fs::metadata(&canonical).map_err(|error| sanitized(error.kind()))?;
    let start = if metadata.is_dir() {
        canonical
    } else {
        canonical.parent().map(Path::to_path_buf).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "project path has no parent")
        })?
    };
    let root = project_root(&start);
    Ok(hash_root(&root, salt))
}

fn sanitized(kind: io::ErrorKind) -> io::Error {
    io::Error::new(kind, "project path is unavailable")
}

fn hash_root(root: &Path, salt: &[u8; 32]) -> [u8; 32] {
    let bytes = root.as_os_str().as_encoded_bytes();
    let mut hasher = Sha256::new();
    hasher.update(PROJECT_DOMAIN);
    hasher.update([0]);
    hasher.update(salt);
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
    hasher.finalize().into()
}

pub(crate) fn project_root(start: &Path) -> PathBuf {
    find_upward(start, has_git_marker)
        .or_else(|| find_upward(start, has_pnpm_workspace))
        .or_else(|| find_upward(start, has_manifest_marker))
        .unwrap_or_else(|| start.to_path_buf())
}

fn find_upward(start: &Path, matches: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut current = start;
    for _ in 0..MAX_UPWARD_DEPTH {
        if matches(current) {
            return Some(current.to_path_buf());
        }
        current = current.parent()?;
    }
    None
}

fn has_git_marker(dir: &Path) -> bool {
    match fs::symlink_metadata(dir.join(".git")) {
        Ok(metadata) => metadata.is_dir() || metadata.is_file(),
        Err(_) => false,
    }
}

fn has_pnpm_workspace(dir: &Path) -> bool {
    is_regular_file(&dir.join("pnpm-workspace.yaml"))
}

fn has_manifest_marker(dir: &Path) -> bool {
    is_regular_file(&dir.join("Cargo.toml")) || is_regular_file(&dir.join("package.json"))
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    const SALT_A: [u8; 32] = [0x11; 32];
    const SALT_B: [u8; 32] = [0x22; 32];

    fn make_dir(path: &Path) {
        fs::create_dir_all(path).expect("create fixture directory");
    }

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            make_dir(parent);
        }
        fs::write(path, contents).expect("write fixture file");
    }

    #[test]
    fn git_directory_root_covers_nested_directories() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("repo");
        let nested = root.join("crates").join("app").join("src");
        make_dir(&root.join(".git"));
        make_dir(&nested);
        assert_eq!(
            digest(&nested, &SALT_A).expect("nested digest"),
            digest(&root, &SALT_A).expect("root digest")
        );
    }

    #[test]
    fn nearest_git_root_takes_precedence_over_parent_repository() {
        let temp = tempdir().expect("tempdir");
        let outer = temp.path().join("outer");
        let inner = outer.join("packages").join("inner");
        let nested = inner.join("src");
        make_dir(&outer.join(".git"));
        make_dir(&inner.join(".git"));
        make_dir(&nested);
        assert_eq!(
            digest(&nested, &SALT_A).expect("nested digest"),
            digest(&inner, &SALT_A).expect("inner digest")
        );
        assert_ne!(
            digest(&nested, &SALT_A).expect("nested digest"),
            digest(&outer, &SALT_A).expect("outer digest")
        );
    }

    #[test]
    fn git_worktree_file_takes_precedence_over_other_markers() {
        let temp = tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let worktree = temp.path().join("worktree");
        let nested = worktree.join("crate");
        make_dir(&repo.join(".git"));
        make_dir(&nested);
        write_file(
            &worktree.join(".git"),
            "gitdir: ../repo/.git/worktrees/wt\n",
        );
        write_file(&worktree.join("package.json"), "{}\n");
        write_file(&worktree.join("pnpm-workspace.yaml"), "packages: []\n");
        assert_eq!(
            digest(&nested, &SALT_A).expect("nested digest"),
            digest(&worktree, &SALT_A).expect("worktree digest")
        );
        assert_ne!(
            digest(&nested, &SALT_A).expect("nested digest"),
            digest(&repo, &SALT_A).expect("repo digest")
        );
    }

    #[test]
    fn pnpm_workspace_root_wins_over_nested_package_manifest() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("workspace");
        let package = root.join("packages").join("web");
        let nested = package.join("src");
        write_file(
            &root.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        );
        write_file(&package.join("package.json"), "{}\n");
        make_dir(&nested);
        assert_eq!(
            digest(&nested, &SALT_A).expect("nested digest"),
            digest(&root, &SALT_A).expect("root digest")
        );
    }

    #[test]
    fn nearest_cargo_or_package_manifest_is_used_without_git() {
        let temp = tempdir().expect("tempdir");
        let cargo_root = temp.path().join("cargo-project");
        let cargo_nested = cargo_root.join("src").join("deep");
        write_file(
            &cargo_root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\n",
        );
        make_dir(&cargo_nested);
        assert_eq!(
            digest(&cargo_nested, &SALT_A).expect("cargo nested digest"),
            digest(&cargo_root, &SALT_A).expect("cargo root digest")
        );

        let package_root = temp.path().join("node-project");
        let package_app = package_root.join("apps").join("app");
        let package_nested = package_app.join("src");
        write_file(&package_root.join("package.json"), "{}\n");
        write_file(&package_app.join("package.json"), "{}\n");
        make_dir(&package_nested);
        assert_eq!(
            digest(&package_nested, &SALT_A).expect("package nested digest"),
            digest(&package_app, &SALT_A).expect("nearest package digest")
        );
        assert_ne!(
            digest(&package_nested, &SALT_A).expect("package nested digest"),
            digest(&package_root, &SALT_A).expect("outer package digest")
        );
    }

    #[test]
    fn unmarked_fixture_falls_back_to_its_canonical_directory() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("standalone");
        let child = root.join("child");
        make_dir(&child);
        let first = digest(&root, &SALT_A).expect("root digest");
        let second = digest(&root, &SALT_A).expect("root digest again");
        assert_eq!(first, second);
        assert_ne!(first, digest(&child, &SALT_A).expect("child digest"));
    }

    #[test]
    fn distinct_host_salts_produce_distinct_digests() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("repo");
        let nested = root.join("nested");
        make_dir(&root.join(".git"));
        make_dir(&nested);
        let host_a = digest(&nested, &SALT_A).expect("digest a");
        let host_b = digest(&nested, &SALT_B).expect("digest b");
        assert_ne!(host_a, host_b);
        assert_eq!(host_a, digest(&root, &SALT_A).expect("root digest a"));
        assert_eq!(host_b, digest(&root, &SALT_B).expect("root digest b"));
    }

    #[test]
    fn symlinked_paths_resolve_to_the_same_canonical_root() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("repo");
        let nested = root.join("nested");
        let links = temp.path().join("links");
        let alias = links.join("alias");
        make_dir(&root.join(".git"));
        make_dir(&nested);
        make_dir(&links);
        symlink(&nested, &alias).expect("create symlink");
        assert_eq!(
            digest(&alias, &SALT_A).expect("alias digest"),
            digest(&nested, &SALT_A).expect("nested digest")
        );
        assert_eq!(
            digest(&alias, &SALT_A).expect("alias digest"),
            digest(&root, &SALT_A).expect("root digest")
        );
    }

    #[test]
    fn symlinked_markers_are_ignored() {
        let temp = tempdir().expect("tempdir");
        let external = temp.path().join("external-git");
        let fixture = temp.path().join("fixture");
        let nested = fixture.join("nested");
        make_dir(&external);
        make_dir(&nested);
        symlink(&external, fixture.join(".git")).expect("create marker symlink");
        write_file(
            &external.join("Cargo.toml"),
            "[package]\nname = \"outside\"\n",
        );
        symlink(external.join("Cargo.toml"), fixture.join("Cargo.toml"))
            .expect("create manifest symlink");
        let fallback = digest(&fixture, &SALT_A).expect("fixture digest");
        assert_ne!(fallback, digest(&nested, &SALT_A).expect("nested digest"));
    }

    #[test]
    fn errors_are_sanitized_and_do_not_contain_paths() {
        let temp = tempdir().expect("tempdir");
        let secret = "private-fixture-name";
        let root = temp.path().join(secret);
        let missing = root.join("missing");
        make_dir(&root);

        let error = digest(&missing, &SALT_A).expect_err("missing path must fail");
        let temp_text = temp.path().to_string_lossy().into_owned();
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains(secret));
            assert!(!text.contains(&temp_text));
        }

        let broken = root.join("broken-link");
        symlink(root.join("absent"), &broken).expect("create broken symlink");
        let error = digest(&broken, &SALT_A).expect_err("broken symlink must fail");
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains(secret));
            assert!(!text.contains(&temp_text));
        }

        let loop_a = root.join("loop-a");
        let loop_b = root.join("loop-b");
        symlink(&loop_b, &loop_a).expect("create symlink a");
        symlink(&loop_a, &loop_b).expect("create symlink b");
        let error = digest(&loop_a, &SALT_A).expect_err("symlink loop must fail");
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains(secret));
            assert!(!text.contains(&temp_text));
        }
    }
}
