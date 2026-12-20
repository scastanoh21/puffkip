//! Bounded, local-only Git provenance detection.
//!
//! Detection walks a bounded number of ancestors looking for a validated
//! `.git` marker, reads small regular files owned by the current user without
//! following symlinks and never invokes Git or any other command. Every
//! returned identifier is a host-salted digest; raw paths and branch names are
//! never returned.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const MAX_UPWARD_DEPTH: usize = 64;
const MAX_EVIDENCE_BYTES: usize = 4096;
const MAX_PATH_BYTES: usize = 4096;
const MAX_REF_BYTES: usize = 1024;

/// Provenance captured from a local Git checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Git {
    pub project: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
}

enum Marker {
    Directory,
    File,
}

enum Head {
    Branch(Vec<u8>),
    Detached,
}

/// Detect Git provenance for `cwd`, returning hashed identifiers only.
///
/// Missing, malformed, symlinked, foreign-owned or oversized evidence never
/// produces a partial result: detection returns [`Git::default`].
pub(crate) fn detect(cwd: &Path, salt: &[u8; 32]) -> Git {
    detect_inner(cwd, salt).unwrap_or_default()
}

fn detect_inner(cwd: &Path, salt: &[u8; 32]) -> Option<Git> {
    let root = fs::canonicalize(cwd).ok()?;
    let metadata = fs::symlink_metadata(&root).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return None;
    }
    let (checkout_root, marker) = find_marker(&root)?;
    require_owned_directory(&checkout_root)?;
    let git_dir = match marker {
        Marker::Directory => {
            let directory = checkout_root.join(".git");
            require_owned_directory(&directory)?;
            let canonical = fs::canonicalize(&directory).ok()?;
            require_owned_directory(&canonical)?;
            canonical
        }
        Marker::File => {
            let bytes = read_owned_file(&checkout_root.join(".git"), MAX_EVIDENCE_BYTES)?;
            let target = parse_gitdir_file(&bytes)?;
            resolve_owned_directory(&checkout_root, &target)?
        }
    };

    let head_bytes = read_owned_file(&git_dir.join("HEAD"), MAX_EVIDENCE_BYTES)?;
    let head = parse_head(&head_bytes)?;
    let common = resolve_common_directory(&git_dir)?;

    let project = crate::origin::digest(salt, "project", common.as_os_str().as_encoded_bytes());
    let worktree = crate::origin::digest(
        salt,
        "worktree",
        checkout_root.as_os_str().as_encoded_bytes(),
    );
    let (branch, detached) = match head {
        Head::Branch(reference) => (
            Some(crate::origin::digest(salt, "branch", &reference)),
            false,
        ),
        Head::Detached => (None, true),
    };
    Some(Git {
        project: Some(project),
        worktree: Some(worktree),
        branch,
        detached,
    })
}

/// Only for local display. Match the complete salted identity, even from a subdirectory.
pub(crate) fn local_name(id: &str) -> Option<String> {
    let cwd = fs::canonicalize(std::env::current_dir().ok()?).ok()?;
    let (root, _) = find_marker(&cwd)?;
    if crate::origin::digest(
        &crate::database::salt().ok()?,
        "worktree",
        root.as_os_str().as_encoded_bytes(),
    ) != id
    {
        return None;
    }
    Some(root.file_name()?.to_str()?.to_owned())
}

fn find_marker(start: &Path) -> Option<(PathBuf, Marker)> {
    let mut current = start;
    for _ in 0..MAX_UPWARD_DEPTH {
        let marker = current.join(".git");
        match fs::symlink_metadata(&marker) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || metadata.uid() != euid() {
                    return None;
                }
                if metadata.is_dir() {
                    return Some((current.to_path_buf(), Marker::Directory));
                }
                if metadata.is_file() {
                    return Some((current.to_path_buf(), Marker::File));
                }
                return None;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        current = current.parent()?;
    }
    None
}

fn resolve_common_directory(git_dir: &Path) -> Option<PathBuf> {
    let marker = git_dir.join("commondir");
    match fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(git_dir.to_path_buf()),
        Err(_) => None,
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.uid() != euid()
            {
                return None;
            }
            let bytes = read_owned_file(&marker, MAX_EVIDENCE_BYTES)?;
            let target = parse_commondir_file(&bytes)?;
            resolve_owned_directory(git_dir, &target)
        }
    }
}

fn parse_gitdir_file(bytes: &[u8]) -> Option<String> {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if contains_control(body) {
        return None;
    }
    let target = body.strip_prefix(b"gitdir: ")?;
    validate_evidence_path(target)
}

fn parse_commondir_file(bytes: &[u8]) -> Option<String> {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    validate_evidence_path(body)
}

fn validate_evidence_path(raw: &[u8]) -> Option<String> {
    if raw.is_empty()
        || raw.len() > MAX_PATH_BYTES
        || raw.first() == Some(&b' ')
        || raw.last() == Some(&b' ')
        || contains_control(raw)
    {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    Some(text.to_owned())
}

fn parse_head(bytes: &[u8]) -> Option<Head> {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if body.is_empty() || contains_control(body) {
        return None;
    }
    if let Some(reference) = body.strip_prefix(b"ref: ") {
        if !valid_branch_ref(reference) {
            return None;
        }
        return Some(Head::Branch(reference.to_vec()));
    }
    if (body.len() == 40 || body.len() == 64) && body.iter().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(Head::Detached);
    }
    None
}

fn valid_branch_ref(reference: &[u8]) -> bool {
    const PREFIX: &[u8] = b"refs/heads/";
    if !reference.starts_with(PREFIX) || reference.len() > MAX_REF_BYTES {
        return false;
    }
    if reference.ends_with(b"/") || reference.ends_with(b".") {
        return false;
    }
    if reference.iter().any(|byte| {
        *byte < 0x20
            || *byte == 0x7f
            || *byte == b' '
            || matches!(*byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    }) {
        return false;
    }
    if reference
        .windows(2)
        .any(|window| window == b".." || window == b"@{")
    {
        return false;
    }
    for component in reference[PREFIX.len()..].split(|byte| *byte == b'/') {
        if component.is_empty()
            || component.first() == Some(&b'.')
            || component.ends_with(b".lock")
            || component.ends_with(b".")
        {
            return false;
        }
    }
    let branch = &reference[PREFIX.len()..];
    !branch.is_empty()
}

fn contains_control(bytes: &[u8]) -> bool {
    bytes.iter().any(|byte| *byte < 0x20 || *byte == 0x7f)
}

fn require_owned_directory(path: &Path) -> Option<()> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() || metadata.uid() != euid() {
        return None;
    }
    Some(())
}

fn resolve_owned_directory(base: &Path, raw: &str) -> Option<PathBuf> {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    require_owned_directory(&joined)?;
    let canonical = fs::canonicalize(&joined).ok()?;
    require_owned_directory(&canonical)?;
    Some(canonical)
}

fn read_owned_file(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.uid() != euid()
        || metadata.len() > limit as u64
    {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.uid() != euid() || opened.len() > limit as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > limit {
        return None;
    }
    Some(bytes)
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and only reads the process credential.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    const SALT: [u8; 32] = [0x5a; 32];
    const OTHER_SALT: [u8; 32] = [0x6b; 32];

    fn write_bytes(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(path, bytes).expect("write fixture file");
    }

    fn make_main_checkout(root: &Path, branch: &str) {
        write_bytes(
            &root.join(".git").join("HEAD"),
            format!("ref: refs/heads/{branch}\n").as_bytes(),
        );
    }

    fn make_linked_checkout(main: &Path, linked: &Path, name: &str, branch: &str) {
        let git_dir = main.join(".git").join("worktrees").join(name);
        write_bytes(
            &git_dir.join("HEAD"),
            format!("ref: refs/heads/{branch}\n").as_bytes(),
        );
        write_bytes(&git_dir.join("commondir"), b"../..\n");
        write_bytes(
            &linked.join(".git"),
            format!("gitdir: ../main/.git/worktrees/{name}\n").as_bytes(),
        );
    }

    fn expected_digest(salt: &[u8; 32], kind: &str, input: &[u8]) -> String {
        crate::origin::digest(salt, kind, input)
    }

    #[test]
    fn main_checkout_and_subdirectories_resolve_to_the_checkout_root() {
        let temp = tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        make_main_checkout(&repo, "main");
        let nested = repo.join("crates").join("app").join("src");
        fs::create_dir_all(&nested).expect("nested directory");

        let root = fs::canonicalize(&repo).expect("canonical root");
        let common = fs::canonicalize(repo.join(".git")).expect("canonical git dir");
        let from_root = detect(&root, &SALT);
        assert_eq!(
            from_root.project,
            Some(expected_digest(
                &SALT,
                "project",
                common.as_os_str().as_encoded_bytes()
            ))
        );
        assert_eq!(
            from_root.worktree,
            Some(expected_digest(
                &SALT,
                "worktree",
                root.as_os_str().as_encoded_bytes()
            ))
        );
        assert_eq!(
            from_root.branch,
            Some(expected_digest(&SALT, "branch", b"refs/heads/main"))
        );
        assert!(!from_root.detached);

        let from_nested = detect(&nested, &SALT);
        assert_eq!(from_nested, from_root);
    }

    #[test]
    fn linked_checkout_shares_project_and_keeps_its_own_worktree_and_branch() {
        let temp = tempdir().expect("tempdir");
        let main = temp.path().join("main");
        let linked = temp.path().join("linked");
        make_main_checkout(&main, "main");
        make_linked_checkout(&main, &linked, "feature", "feature/linked");
        let nested = linked.join("deep").join("subdir");
        fs::create_dir_all(&nested).expect("nested linked directory");

        let main_canonical = fs::canonicalize(&main).expect("canonical main");
        let linked_canonical = fs::canonicalize(&linked).expect("canonical linked");
        let common = fs::canonicalize(main.join(".git")).expect("canonical common");

        let main_git = detect(&main_canonical, &SALT);
        let linked_git = detect(&linked_canonical, &SALT);

        assert_eq!(
            main_git.project,
            Some(expected_digest(
                &SALT,
                "project",
                common.as_os_str().as_encoded_bytes()
            ))
        );
        assert_eq!(linked_git.project, main_git.project);
        assert_eq!(
            linked_git.worktree,
            Some(expected_digest(
                &SALT,
                "worktree",
                linked_canonical.as_os_str().as_encoded_bytes()
            ))
        );
        assert_ne!(linked_git.worktree, main_git.worktree);
        assert_eq!(
            linked_git.branch,
            Some(expected_digest(
                &SALT,
                "branch",
                b"refs/heads/feature/linked"
            ))
        );
        assert_ne!(linked_git.branch, main_git.branch);
        assert!(!linked_git.detached);
        assert_eq!(detect(&nested, &SALT), linked_git);
    }

    #[test]
    fn gitdir_file_without_commondir_uses_its_own_git_directory() {
        let temp = tempdir().expect("tempdir");
        let checkout = temp.path().join("submodule");
        let git_dir = temp.path().join("modules").join("sub");
        write_bytes(&git_dir.join("HEAD"), b"ref: refs/heads/module\n");
        write_bytes(
            &checkout.join(".git"),
            format!("gitdir: {}\n", git_dir.display()).as_bytes(),
        );

        let canonical_checkout = fs::canonicalize(&checkout).expect("canonical checkout");
        let canonical_git_dir = fs::canonicalize(&git_dir).expect("canonical git dir");
        let git = detect(&checkout, &SALT);
        assert_eq!(
            git.project,
            Some(expected_digest(
                &SALT,
                "project",
                canonical_git_dir.as_os_str().as_encoded_bytes()
            ))
        );
        assert_eq!(
            git.worktree,
            Some(expected_digest(
                &SALT,
                "worktree",
                canonical_checkout.as_os_str().as_encoded_bytes()
            ))
        );
        assert_eq!(
            git.branch,
            Some(expected_digest(&SALT, "branch", b"refs/heads/module"))
        );
        assert!(!git.detached);
    }

    #[test]
    fn branch_switch_changes_only_the_branch_and_detached_head_is_distinct() {
        let temp = tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        make_main_checkout(&repo, "main");

        let captured = detect(&repo, &SALT);
        assert!(captured.branch.is_some());
        assert!(!captured.detached);

        write_bytes(
            &repo.join(".git").join("HEAD"),
            b"ref: refs/heads/release/v2\n",
        );
        let switched = detect(&repo, &SALT);
        assert_eq!(switched.project, captured.project);
        assert_eq!(switched.worktree, captured.worktree);
        assert_ne!(switched.branch, captured.branch);
        assert_eq!(
            switched.branch,
            Some(expected_digest(&SALT, "branch", b"refs/heads/release/v2"))
        );
        assert!(!switched.detached);
        assert_eq!(
            captured.branch,
            Some(expected_digest(&SALT, "branch", b"refs/heads/main"))
        );

        write_bytes(
            &repo.join(".git").join("HEAD"),
            b"0123456789abcdef0123456789abcdef01234567\n",
        );
        let detached = detect(&repo, &SALT);
        assert_eq!(detached.project, captured.project);
        assert_eq!(detached.worktree, captured.worktree);
        assert_eq!(detached.branch, None);
        assert!(detached.detached);

        write_bytes(&repo.join(".git/HEAD"), b"ref: refs/heads/main");
        assert_eq!(detect(&repo, &SALT), captured);
        let mut sha256 = [b'a'; 65];
        sha256[64] = b'\n';
        write_bytes(&repo.join(".git").join("HEAD"), &sha256);
        let sha256_detached = detect(&repo, &SALT);
        assert_eq!(sha256_detached.branch, None);
        assert!(sha256_detached.detached);

        write_bytes(&repo.join(".git").join("HEAD"), b"ref: refs/heads/main\n");
        let restored = detect(&repo, &SALT);
        assert_eq!(restored, captured);
    }

    #[test]
    fn returns_only_salted_digests_without_raw_paths_or_branch_names() {
        let temp = tempdir().expect("tempdir");
        let canary_path = "canary-project-secret";
        let canary_branch = "canary-branch-secret";
        let repo = temp.path().join(canary_path);
        make_main_checkout(&repo, canary_branch);

        let git = detect(&repo, &SALT);
        let project = git.project.clone().expect("project digest");
        let worktree = git.worktree.clone().expect("worktree digest");
        let branch = git.branch.clone().expect("branch digest");
        let debug = format!("{git:?}");
        for value in [&project, &worktree, &branch, &debug] {
            assert!(!value.contains(canary_path));
            assert!(!value.contains(canary_branch));
            assert!(!value.contains("refs/heads"));
        }
        assert_ne!(project, worktree);
        assert_ne!(branch, project);

        let other = detect(&repo, &OTHER_SALT);
        assert_ne!(other.project, git.project);
        assert_ne!(other.worktree, git.worktree);
        assert_ne!(other.branch, git.branch);
        assert_eq!(other.detached, git.detached);
    }

    fn assert_rejected(path: &Path) {
        assert_eq!(detect(path, &SALT), Git::default());
    }

    #[test]
    fn non_git_directories_and_unavailable_paths_are_rejected() {
        let temp = tempdir().expect("tempdir");
        let plain = temp.path().join("plain");
        write_bytes(&plain.join("Cargo.toml"), b"[package]\nname = \"x\"\n");
        write_bytes(&plain.join("package.json"), b"{}\n");
        assert_rejected(&plain);
        assert_rejected(&temp.path().join("missing"));
        let file = temp.path().join("file.txt");
        write_bytes(&file, b"text\n");
        assert_rejected(&file);
    }

    #[test]
    fn symlinked_markers_and_evidence_files_are_rejected() {
        let temp = tempdir().expect("tempdir");

        let real_git = temp.path().join("real-git");
        write_bytes(&real_git.join("HEAD"), b"ref: refs/heads/main\n");
        let symlink_marker = temp.path().join("symlink-marker");
        fs::create_dir_all(&symlink_marker).expect("symlink marker dir");
        symlink(&real_git, symlink_marker.join(".git")).expect("symlink .git");
        assert_rejected(&symlink_marker);

        let head_symlink = temp.path().join("head-symlink");
        write_bytes(
            &head_symlink.join(".git").join("real-head"),
            b"ref: refs/heads/main\n",
        );
        symlink(
            head_symlink.join(".git").join("real-head"),
            head_symlink.join(".git").join("HEAD"),
        )
        .expect("symlink HEAD");
        assert_rejected(&head_symlink);

        let commondir_symlink = temp.path().join("commondir-symlink");
        let main = temp.path().join("main");
        make_main_checkout(&main, "main");
        write_bytes(
            &commondir_symlink.join(".git").join("HEAD"),
            b"ref: refs/heads/main\n",
        );
        write_bytes(&temp.path().join("real-commondir"), b"../..\n");
        symlink(
            temp.path().join("real-commondir"),
            commondir_symlink.join(".git").join("commondir"),
        )
        .expect("symlink commondir");
        assert_rejected(&commondir_symlink);

        let gitdir_symlink = temp.path().join("gitdir-symlink");
        let target = main.join(".git").join("worktrees").join("linked");
        write_bytes(&target.join("HEAD"), b"ref: refs/heads/linked\n");
        write_bytes(&target.join("commondir"), b"../..\n");
        let link = temp.path().join("linked-gitdir-link");
        symlink(&target, &link).expect("symlink gitdir");
        write_bytes(
            &gitdir_symlink.join(".git"),
            format!("gitdir: {}\n", link.display()).as_bytes(),
        );
        assert_rejected(&gitdir_symlink);
    }

    #[test]
    fn malformed_or_oversized_gitdir_files_are_rejected() {
        let temp = tempdir().expect("tempdir");
        let valid_target = temp.path().join("target");
        write_bytes(&valid_target.join("HEAD"), b"ref: refs/heads/main\n");

        let oversized_path = format!("gitdir: {}\n", "a".repeat(MAX_PATH_BYTES + 1));
        assert!(oversized_path.len() > MAX_EVIDENCE_BYTES);
        let cases = vec![
            String::new(),
            "not-a-gitdir\n".to_owned(),
            "gitdir:\n".to_owned(),
            "gitdir: \n".to_owned(),
            "gitdir: relative/../target\n".to_owned(),
            format!("gitdir: {}\r\n", valid_target.display()),
            format!("gitdir: {}\n\n", valid_target.display()),
            format!("gitdir: {}\x01\n", valid_target.display()),
            oversized_path,
            format!("gitdir: {}\n", "a".repeat(MAX_EVIDENCE_BYTES + 1)),
        ];
        for (index, contents) in cases.into_iter().enumerate() {
            let repo = temp.path().join(format!("bad-gitdir-{index}"));
            write_bytes(&repo.join(".git"), contents.as_bytes());
            assert_eq!(
                detect(&repo, &SALT),
                Git::default(),
                "case {index}: {contents:?}"
            );
        }
    }

    #[test]
    fn malformed_oversized_or_symlinked_head_is_rejected() {
        let temp = tempdir().expect("tempdir");
        let long_branch = format!("ref: refs/heads/{}\n", "a".repeat(MAX_REF_BYTES + 1));
        let oversized_head = format!("ref: refs/heads/{}\n", "a".repeat(MAX_EVIDENCE_BYTES + 1));
        let cases = vec![
            Vec::new(),
            b"\n".to_vec(),
            b"main\n".to_vec(),
            b"ref: main\n".to_vec(),
            b"ref: refs/heads/\n".to_vec(),
            b"ref: refs/heads/main\n\n".to_vec(),
            b"ref: refs/heads/main\nextra\n".to_vec(),
            b"ref: refs/heads/main\r\n".to_vec(),
            b"ref: refs/heads/control\x01\n".to_vec(),
            b"ref: refs/heads/control\x7f\n".to_vec(),
            b"ref: refs/heads/a..b\n".to_vec(),
            b"ref: refs/heads/a@{b\n".to_vec(),
            b"ref: refs/heads/.hidden\n".to_vec(),
            b"ref: refs/heads/branch.lock\n".to_vec(),
            b"ref: refs/heads/branch.\n".to_vec(),
            b"ref: refs/heads/a//b\n".to_vec(),
            b"ref: refs/heads/a b\n".to_vec(),
            b"ref: refs/heads/a:b\n".to_vec(),
            b"ref: refs/heads/a\\b\n".to_vec(),
            b"0123456789abcdef0123456789abcdef0123456\n".to_vec(),
            b"0123456789abcdef0123456789abcdef0123456g\n".to_vec(),
            long_branch.into_bytes(),
            oversized_head.into_bytes(),
        ];
        for (index, contents) in cases.into_iter().enumerate() {
            let repo = temp.path().join(format!("bad-head-{index}"));
            write_bytes(&repo.join(".git").join("HEAD"), &contents);
            assert_eq!(
                detect(&repo, &SALT),
                Git::default(),
                "case {index}: {:?}",
                String::from_utf8_lossy(&contents)
            );
        }

        let oversize_file = temp.path().join("oversize-head-file");
        let oversized_contents = vec![b'x'; MAX_EVIDENCE_BYTES + 1];
        write_bytes(
            &oversize_file.join(".git").join("HEAD"),
            &oversized_contents,
        );
        assert_rejected(&oversize_file);
    }

    #[test]
    fn malformed_oversized_or_missing_commondir_targets_are_rejected() {
        let temp = tempdir().expect("tempdir");
        let main = temp.path().join("main");
        make_main_checkout(&main, "main");

        let cases = vec![
            Vec::new(),
            b"\n".to_vec(),
            b"../..\nextra\n".to_vec(),
            b"../..\r\n".to_vec(),
            b"../..\x01\n".to_vec(),
            b"../missing\n".to_vec(),
            b" ../..\n".to_vec(),
            b"../.. \n".to_vec(),
            vec![b'a'; MAX_EVIDENCE_BYTES + 1],
        ];
        for (index, contents) in cases.into_iter().enumerate() {
            let linked = temp.path().join(format!("bad-commondir-{index}"));
            let git_dir = main
                .join(".git")
                .join("worktrees")
                .join(format!("bad-{index}"));
            write_bytes(&git_dir.join("HEAD"), b"ref: refs/heads/main\n");
            write_bytes(&git_dir.join("commondir"), &contents);
            write_bytes(
                &linked.join(".git"),
                format!("gitdir: ../main/.git/worktrees/bad-{index}\n").as_bytes(),
            );
            assert_eq!(
                detect(&linked, &SALT),
                Git::default(),
                "case {index}: {:?}",
                String::from_utf8_lossy(&contents)
            );
        }
    }

    #[test]
    fn missing_head_and_special_marker_shapes_are_rejected() {
        let temp = tempdir().expect("tempdir");
        let no_head = temp.path().join("no-head");
        fs::create_dir_all(no_head.join(".git")).expect("empty .git");
        assert_rejected(&no_head);

        let directory_marker = temp.path().join("directory-marker");
        write_bytes(
            &directory_marker.join(".git").join("HEAD"),
            b"ref: refs/heads/main\n",
        );
        let weird = temp.path().join("weird-marker");
        fs::create_dir_all(&weird).expect("weird marker dir");
        fs::create_dir(weird.join(".git")).expect("placeholder");
        fs::remove_dir(weird.join(".git")).expect("remove placeholder");
        std::os::unix::fs::symlink(directory_marker.join(".git"), weird.join(".git"))
            .expect("symlink marker");
        assert_rejected(&weird);
    }
}
