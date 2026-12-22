//! Managed Rust shims for expensive local toolchains.
//!
//! Opt-in filesystem links at `~/.local/share/puffkip/shims/<tool>` point at
//! the stable Puffkip executable. When invoked through one of those links the
//! process name identifies the tool and dispatch reuses the same adapter
//! classification and daemon flow as `puffkip adapt`. Resolution always skips
//! the exact managed shim directory and rejects other links to Puffkip itself
//! so mise shims, arguments and working directories stay untouched without
//! recursing.

use crate::adapters;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_PATH: &str = "/usr/bin:/bin";

/// Tools linked into the managed shim directory by default.
pub const STANDARD: &[&str] = &[
    "pnpm",
    "cargo",
    "tsc",
    "vite",
    "vitest",
    "docker",
    "docker-compose",
];

/// Full set of shimmed tools: [`STANDARD`] plus `node` and `rustc`.
pub const EXTENDED: &[&str] = &[
    "pnpm",
    "cargo",
    "tsc",
    "vite",
    "vitest",
    "docker",
    "docker-compose",
    "node",
    "rustc",
];

/// Optional shims for other package managers and Go. They are never required
/// for launcher validation.
pub const POLYGLOT: &[&str] = &["npm", "yarn", "bun", "go", "npx"];

/// Links created by the standard profile: [`STANDARD`] plus `npx`, which stays
/// optional so a host set up by an earlier release keeps validating.
pub const STANDARD_LINKS: &[&str] = &[
    "pnpm",
    "cargo",
    "tsc",
    "vite",
    "vitest",
    "docker",
    "docker-compose",
    "npx",
];

/// Every tool name a managed shim may carry: [`EXTENDED`] plus [`POLYGLOT`].
pub const MANAGED: &[&str] = &[
    "pnpm",
    "cargo",
    "tsc",
    "vite",
    "vitest",
    "docker",
    "docker-compose",
    "node",
    "rustc",
    "npm",
    "yarn",
    "bun",
    "go",
    "npx",
];

fn home_directory() -> io::Result<PathBuf> {
    let home = PathBuf::from(
        std::env::var_os("HOME")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing HOME"))?,
    );
    if !home.is_absolute() || home == Path::new("/") {
        return Err(io::Error::other("expected absolute user HOME"));
    }
    Ok(home)
}

fn directory_under(home: &Path) -> PathBuf {
    home.join(".local")
        .join("share")
        .join(crate::brand::SLUG)
        .join("shims")
}

/// Managed shim directory derived from the current `HOME`, if usable.
pub(crate) fn managed_directory() -> Option<PathBuf> {
    home_directory().ok().map(|home| directory_under(&home))
}

fn tool_name(argv0: &OsStr) -> Option<&'static str> {
    let name = Path::new(argv0).file_name()?;
    let bytes = name.as_bytes();
    MANAGED
        .iter()
        .copied()
        .find(|tool| tool.as_bytes() == bytes)
}

fn guard_explicit_invocation(
    argv0: &OsStr,
    tool: &str,
    managed_dir: Option<&Path>,
) -> io::Result<()> {
    if !argv0.as_bytes().contains(&b'/') {
        return Ok(());
    }
    let path = Path::new(argv0);
    if managed_dir.is_some_and(|managed| path.parent() == Some(managed)) {
        return Ok(());
    }
    let current = std::env::current_exe()?;
    if adapters::same_executable(path, &current) {
        return Err(recursive_error(tool));
    }
    Ok(())
}

/// Dispatch a process invoked through a managed shim link.
///
/// Returns `None` when `argv[0]` is not one of the shimmed tool names so the
/// normal Puffkip command line runs unchanged. Recognized invocations use the
/// same classification, direct execution and daemon flow as `puffkip adapt`.
pub fn dispatch() -> Option<io::Result<i32>> {
    let mut args = std::env::args_os();
    let argv0 = args.next()?;
    let tool = tool_name(&argv0)?;
    let managed = managed_directory();
    if let Err(error) = guard_explicit_invocation(&argv0, tool, managed.as_deref()) {
        return Some(Err(error));
    }
    Some(adapters::execute(tool, args.collect()))
}

fn missing_command() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "shims exec requires a command after --",
    )
}

fn recursive_error(tool: &str) -> io::Error {
    io::Error::other(format!(
        "refusing recursive execution of puffkip through {tool}"
    ))
}

fn prepend_shim_path(directory: &Path, path_env: Option<&OsStr>) -> io::Result<OsString> {
    let existing = path_env.unwrap_or(OsStr::new(DEFAULT_PATH));
    let mut entries = vec![directory.to_path_buf()];
    for entry in std::env::split_paths(existing) {
        if entry.as_path() != directory {
            entries.push(entry);
        }
    }
    std::env::join_paths(entries)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn resolve_command(program: &OsStr, path_env: &OsStr) -> io::Result<PathBuf> {
    if program.as_bytes().contains(&b'/') {
        return Ok(PathBuf::from(program));
    }
    let mut denied = false;
    for entry in path_env.as_bytes().split(|byte| *byte == b':') {
        let directory = if entry.is_empty() {
            Path::new(".")
        } else {
            Path::new(OsStr::from_bytes(entry))
        };
        let candidate = directory.join(program);
        match fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => {
                if adapters::is_executable(&metadata) {
                    return Ok(candidate);
                }
                denied = true;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    let name = program.to_string_lossy();
    if denied {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{name} was found on PATH but is not executable"),
        ))
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} was not found on PATH"),
        ))
    }
}

fn prepare_exec(
    argv: &[OsString],
    directory: &Path,
    path_env: Option<&OsStr>,
) -> io::Result<Command> {
    let Some((program, arguments)) = argv.split_first() else {
        return Err(missing_command());
    };
    let path = prepend_shim_path(directory, path_env)?;
    let executable = resolve_command(program.as_os_str(), &path)?;
    let mut command = Command::new(executable);
    command.arg0(program.as_os_str());
    command.args(arguments);
    command.env("PATH", path);
    Ok(command)
}

/// Execute a noninteractive command with the managed shim directory first on
/// `PATH`, so nested tool invocations keep flowing through the adapters.
pub fn exec(argv: Vec<OsString>) -> io::Result<i32> {
    run(argv, None)
}
pub(crate) fn agent(argv: Vec<OsString>, name: &str) -> io::Result<i32> {
    run(argv, Some(name))
}
fn run(argv: Vec<OsString>, agent: Option<&str>) -> io::Result<i32> {
    if argv.is_empty() {
        return Err(missing_command());
    }
    let home = home_directory()?;
    let directory = directory_under(&home);
    let path = std::env::var_os("PATH");
    let mut command = prepare_exec(&argv, &directory, path.as_deref())?;
    if let Some(name) = agent {
        command.env("PUFFKIP_LAUNCHED_AGENT", name);
    }
    Err(command.exec())
}

fn resolve_shim(
    tool: &str,
    path_env: &OsStr,
    managed_dir: Option<&Path>,
    current_exe: &Path,
    explicit: bool,
) -> io::Result<Option<PathBuf>> {
    let mut intercepted = explicit;
    let mut denied = false;
    for entry in path_env.as_bytes().split(|byte| *byte == b':') {
        let directory = if entry.is_empty() {
            Path::new(".")
        } else {
            Path::new(OsStr::from_bytes(entry))
        };
        if managed_dir.is_some_and(|managed| directory == managed) {
            let candidate = directory.join(tool);
            if let Ok(metadata) = fs::metadata(&candidate)
                && metadata.is_file()
                && adapters::is_executable(&metadata)
            {
                intercepted = true;
            }
            continue;
        }
        let candidate = directory.join(tool);
        match fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => {
                if adapters::is_executable(&metadata) {
                    if adapters::same_executable(&candidate, current_exe) {
                        return Err(recursive_error(tool));
                    }
                    return Ok(intercepted.then_some(candidate));
                }
                denied = true;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    if !intercepted {
        return Ok(None);
    }
    if denied {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{tool} was found on PATH but is not executable"),
        ))
    } else if let Some(local) = std::env::current_dir()
        .ok()
        .and_then(|directory| adapters::project_binary(tool, &directory))
    {
        Ok(Some(local))
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{tool} was not found on PATH outside the managed shim directory"),
        ))
    }
}

fn resolve_explicit_in(
    argv: &mut [OsString],
    path_env: &OsStr,
    managed_dir: Option<&Path>,
    current_exe: &Path,
) -> io::Result<()> {
    let Some(tool) = argv.first().and_then(|first| tool_name(first)) else {
        return Ok(());
    };
    let first = argv[0].clone();
    let first_path = Path::new(&first);
    if first.as_bytes().contains(&b'/') {
        if managed_dir.is_some_and(|managed| first_path.parent() == Some(managed)) {
            if let Some(executable) = resolve_shim(tool, path_env, managed_dir, current_exe, true)?
            {
                argv[0] = executable.into_os_string();
            }
            return Ok(());
        }
        if adapters::same_executable(first_path, current_exe) {
            return Err(recursive_error(tool));
        }
        return Ok(());
    }
    if let Some(executable) = resolve_shim(tool, path_env, managed_dir, current_exe, false)? {
        argv[0] = executable.into_os_string();
    }
    Ok(())
}

/// Resolve `argv[0]` before an explicit `puffkip run` when a managed shim on
/// `PATH` would otherwise intercept the scheduled command and reserve twice.
///
/// Arbitrary non-shim programs and paths are left byte-for-byte unchanged.
/// Links outside the exact managed shim directory that resolve to Puffkip
/// itself are rejected as recursion rather than executed.
pub fn resolve_explicit(argv: &mut [OsString]) -> io::Result<()> {
    if argv.first().and_then(|first| tool_name(first)).is_none() {
        return Ok(());
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from(DEFAULT_PATH));
    let managed = managed_directory();
    let current = std::env::current_exe()?;
    resolve_explicit_in(argv, path.as_os_str(), managed.as_deref(), &current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fake_executable(path: &Path) {
        fs::write(path, b"synthetic executable").expect("write synthetic executable");
        let mut permissions = fs::metadata(path)
            .expect("synthetic metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("synthetic permissions");
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn path_value(entries: &[&Path]) -> OsString {
        std::env::join_paths(entries).expect("synthetic PATH")
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        managed: PathBuf,
        mise: PathBuf,
        system: PathBuf,
        puffkip: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temporary directory");
            let home = dir.path().join("home");
            let managed = directory_under(&home);
            let mise = dir.path().join("mise shims");
            let system = dir.path().join("system bin");
            for path in [&managed, &mise, &system] {
                fs::create_dir_all(path).expect("synthetic directory");
            }
            let puffkip = dir.path().join("puffkip");
            fake_executable(&puffkip);
            let fixture = Self {
                _dir: dir,
                home,
                managed,
                mise,
                system,
                puffkip,
            };
            fixture.link_shim("cargo");
            fixture
        }

        fn link_shim(&self, tool: &str) -> PathBuf {
            let link = self.managed.join(tool);
            symlink(&self.puffkip, &link).expect("synthetic managed shim");
            link
        }

        fn mise_tool(&self, tool: &str) -> PathBuf {
            let path = self.mise.join(tool);
            fake_executable(&path);
            path
        }

        fn system_tool(&self, tool: &str) -> PathBuf {
            let path = self.system.join(tool);
            fake_executable(&path);
            path
        }
    }

    #[test]
    fn exposes_expected_standard_and_extended_tool_lists() {
        assert_eq!(
            STANDARD,
            &[
                "pnpm",
                "cargo",
                "tsc",
                "vite",
                "vitest",
                "docker",
                "docker-compose"
            ]
        );
        assert_eq!(
            EXTENDED,
            &[
                "pnpm",
                "cargo",
                "tsc",
                "vite",
                "vitest",
                "docker",
                "docker-compose",
                "node",
                "rustc"
            ]
        );
        for tool in STANDARD {
            assert!(EXTENDED.contains(tool), "{tool}");
        }
        assert_eq!(EXTENDED.len(), STANDARD.len() + 2);
        assert_eq!(POLYGLOT, &["npm", "yarn", "bun", "go", "npx"]);
        assert_eq!(&STANDARD_LINKS[..STANDARD.len()], STANDARD);
        assert_eq!(&STANDARD_LINKS[STANDARD.len()..], &["npx"]);
        assert_eq!(MANAGED.len(), EXTENDED.len() + POLYGLOT.len());
        assert_eq!(&MANAGED[..EXTENDED.len()], EXTENDED);
        assert_eq!(&MANAGED[EXTENDED.len()..], POLYGLOT);
        for tool in POLYGLOT {
            assert!(!EXTENDED.contains(tool), "{tool}");
        }
    }

    #[test]
    fn recognizes_tool_names_only_by_basename() {
        for tool in MANAGED {
            assert_eq!(tool_name(OsStr::new(tool)), Some(*tool));
            let path = Path::new("/opt/tools").join(tool);
            assert_eq!(tool_name(path.as_os_str()), Some(*tool));
        }
        for name in ["puffkip", "pnpx", "sh", "", "cargo.exe", "CARGO"] {
            assert_eq!(tool_name(OsStr::new(name)), None, "{name}");
        }
        assert_eq!(tool_name(OsStr::new("cargo\nextra")), None);
    }

    #[test]
    fn non_shim_process_names_do_not_dispatch() {
        assert!(dispatch().is_none());
    }

    #[test]
    fn rejects_explicit_invocation_through_self_link_outside_managed_directory() {
        let fixture = Fixture::new();
        let outside = fixture._dir.path().join("outside");
        fs::create_dir_all(&outside).expect("synthetic outside directory");
        let link = outside.join("cargo");
        symlink(std::env::current_exe().unwrap(), &link).expect("synthetic outside link");
        let error =
            guard_explicit_invocation(link.as_os_str(), "cargo", Some(fixture.managed.as_path()))
                .expect_err("outside explicit self link must be rejected");
        assert!(error.to_string().contains("recursive"));
        let managed = fixture.managed.join("cargo");
        guard_explicit_invocation(
            managed.as_os_str(),
            "cargo",
            Some(fixture.managed.as_path()),
        )
        .expect("managed shim path is dispatched");
        guard_explicit_invocation(
            OsStr::new("cargo"),
            "cargo",
            Some(fixture.managed.as_path()),
        )
        .expect("bare tool name is dispatched through PATH");
    }

    #[test]
    fn resolves_bare_shim_to_next_real_tool_preserving_mise_and_arguments() {
        let fixture = Fixture::new();
        let mise_cargo = fixture.mise_tool("cargo");
        let system_cargo = fixture.system_tool("cargo");
        let path = path_value(&[&fixture.managed, &fixture.mise, &fixture.system]);
        let weird = OsString::from_vec(b"arg\xff".to_vec());
        let mut argv = vec![
            OsString::from("cargo"),
            OsString::from("build"),
            OsString::from("two words"),
            weird.clone(),
        ];
        resolve_explicit_in(
            &mut argv,
            path.as_os_str(),
            Some(&fixture.managed),
            &fixture.puffkip,
        )
        .expect("resolve shim");
        assert_eq!(argv[0], mise_cargo.into_os_string());
        assert_eq!(argv[1], OsString::from("build"));
        assert_eq!(argv[2], OsString::from("two words"));
        assert_eq!(argv[3], weird);
        assert_ne!(argv[0], system_cargo.into_os_string());
    }

    #[test]
    fn skips_only_the_exact_managed_directory_and_rejects_other_self_links() {
        let fixture = Fixture::new();
        let other = fixture._dir.path().join("other shims");
        fs::create_dir_all(&other).expect("synthetic other shims");
        symlink(&fixture.puffkip, other.join("cargo")).expect("synthetic foreign shim");
        fixture.system_tool("cargo");
        let path = path_value(&[&fixture.managed, &other, &fixture.system]);
        let mut argv = os_args(&["cargo", "build"]);
        let error = resolve_explicit_in(
            &mut argv,
            path.as_os_str(),
            Some(&fixture.managed),
            &fixture.puffkip,
        )
        .expect_err("self link outside managed directory must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("recursive"));
        assert_eq!(argv, os_args(&["cargo", "build"]));

        // The same rejection applies to an explicit path outside the managed directory.
        let outside = other.join("cargo");
        let mut argv = vec![outside.clone().into_os_string(), OsString::from("build")];
        let error = resolve_explicit_in(
            &mut argv,
            path.as_os_str(),
            Some(&fixture.managed),
            &fixture.puffkip,
        )
        .expect_err("explicit self link outside managed directory must be rejected");
        assert!(error.to_string().contains("recursive"));
        assert_eq!(argv[0], outside.into_os_string());
    }

    #[test]
    fn leaves_non_shim_inputs_and_unintercepted_commands_unchanged() {
        let fixture = Fixture::new();
        fixture.system_tool("cargo");
        let path = path_value(&[&fixture.system, &fixture.managed]);
        let original = os_args(&["cargo", "build"]);
        let mut argv = original.clone();
        resolve_explicit_in(
            &mut argv,
            path.as_os_str(),
            Some(&fixture.managed),
            &fixture.puffkip,
        )
        .expect("real tool before shims stays unchanged");
        assert_eq!(argv, original);
        assert_eq!(argv[0], OsString::from("cargo"));

        // No shim entry for this tool: resolution does not rewrite or fail.
        let path = path_value(&[&fixture.managed, &fixture.system]);
        for command in [
            os_args(&["./local-script", "--flag"]),
            os_args(&["/usr/bin/env", "cargo"]),
            os_args(&["echo", "two words"]),
            os_args(&["npx", "tsc"]),
            // npm is shimmed but absent from PATH and the managed dir.
            os_args(&["npm", "run", "build"]),
            // rustc is shimmed but absent from PATH and the managed dir.
            os_args(&["rustc", "src/lib.rs"]),
        ] {
            let mut argv = command.clone();
            resolve_explicit_in(
                &mut argv,
                path.as_os_str(),
                Some(&fixture.managed),
                &fixture.puffkip,
            )
            .expect("non-intercepted input unchanged");
            assert_eq!(argv, command);
        }
    }

    #[test]
    fn resolves_explicit_shim_path_and_errors_when_no_real_tool_exists() {
        let fixture = Fixture::new();
        let real_cargo = fixture.system_tool("cargo");
        let path = path_value(&[&fixture.mise, &fixture.system]);
        let mut argv = vec![
            fixture.managed.join("cargo").into_os_string(),
            OsString::from("build"),
        ];
        resolve_explicit_in(
            &mut argv,
            path.as_os_str(),
            Some(&fixture.managed),
            &fixture.puffkip,
        )
        .expect("explicit managed path resolves");
        assert_eq!(argv[0], real_cargo.into_os_string());

        let only_managed = path_value(&[&fixture.managed]);
        let mut argv = os_args(&["cargo", "build"]);
        let error = resolve_explicit_in(
            &mut argv,
            only_managed.as_os_str(),
            Some(&fixture.managed),
            &fixture.puffkip,
        )
        .expect_err("missing real tool behind shim must fail");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(argv, os_args(&["cargo", "build"]));
    }

    #[test]
    fn reports_non_executable_real_tool_behind_shim() {
        let fixture = Fixture::new();
        let cargo = fixture.mise.join("cargo");
        fs::write(&cargo, b"synthetic non-executable").expect("write non-executable");
        let mut permissions = fs::metadata(&cargo)
            .expect("synthetic metadata")
            .permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&cargo, permissions).expect("synthetic permissions");
        let path = path_value(&[&fixture.managed, &fixture.mise]);
        let mut argv = os_args(&["cargo", "build"]);
        let error = resolve_explicit_in(
            &mut argv,
            path.as_os_str(),
            Some(&fixture.managed),
            &fixture.puffkip,
        )
        .expect_err("non-executable tool must fail");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(argv, os_args(&["cargo", "build"]));
    }

    #[test]
    fn exec_prepends_managed_directory_and_preserves_argv_identity() {
        let fixture = Fixture::new();
        let real = fixture.system_tool("tool");
        let existing = path_value(&[&fixture.system, &fixture.managed]);
        let command = prepare_exec(
            &os_args(&["tool", "two words", "", "--flag"]),
            &fixture.managed,
            Some(existing.as_os_str()),
        )
        .expect("prepared command");
        assert_eq!(command.get_program(), real.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("two words"),
                OsStr::new(""),
                OsStr::new("--flag")
            ]
        );
        let expected_path = path_value(&[&fixture.managed, &fixture.system]);
        let configured = command
            .get_envs()
            .find(|(name, _)| *name == OsStr::new("PATH"))
            .and_then(|(_, value)| value)
            .expect("PATH configured");
        assert_eq!(configured, expected_path.as_os_str());

        // Re-running with the managed directory already present still prepends it once.
        let command = prepare_exec(
            &os_args(&["tool"]),
            &fixture.managed,
            Some(expected_path.as_os_str()),
        )
        .expect("prepared command");
        let configured = command
            .get_envs()
            .find(|(name, _)| *name == OsStr::new("PATH"))
            .and_then(|(_, value)| value)
            .expect("PATH configured");
        assert_eq!(configured, expected_path.as_os_str());

        // Absolute or relative path commands are not PATH-searched.
        let command = prepare_exec(
            &os_args(&["/bin/sh", "-c", "true"]),
            &fixture.managed,
            Some(expected_path.as_os_str()),
        )
        .expect("absolute command");
        assert_eq!(command.get_program(), OsStr::new("/bin/sh"));

        // Unset PATH falls back to the default system path after the managed directory.
        let command = prepare_exec(&os_args(&["sh"]), &fixture.managed, None)
            .expect("default PATH resolves sh");
        let configured = command
            .get_envs()
            .find(|(name, _)| *name == OsStr::new("PATH"))
            .and_then(|(_, value)| value)
            .expect("PATH configured");
        let expected = path_value(&[
            fixture.managed.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ]);
        assert_eq!(configured, expected.as_os_str());
    }

    #[test]
    fn exec_rejects_empty_and_missing_commands() {
        let fixture = Fixture::new();
        let error = prepare_exec(&[], &fixture.managed, None).expect_err("missing command");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let error = exec(Vec::new()).expect_err("missing command");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let empty = fixture._dir.path().join("empty");
        fs::create_dir_all(&empty).expect("synthetic empty directory");
        let path = path_value(&[&empty]);
        let error = prepare_exec(
            &os_args(&["does-not-exist"]),
            &fixture.managed,
            Some(path.as_os_str()),
        )
        .expect_err("missing command");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn exec_uses_synthetic_path_entries_with_spaces_and_non_utf8() {
        let fixture = Fixture::new();
        let prefix = fixture._dir.path().join("prefix");
        fs::create_dir_all(&prefix).expect("synthetic prefix directory");
        let only_temp = path_value(&[&prefix]);
        let path =
            prepend_shim_path(&fixture.managed, Some(only_temp.as_os_str())).expect("prepend path");
        let entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(entries, vec![fixture.managed.clone(), prefix]);

        // The managed directory follows HOME even when it contains spaces.
        let spaced_home = fixture._dir.path().join("home with spaces");
        let spaced_managed = directory_under(&spaced_home);
        assert!(spaced_managed.ends_with("shims"));
        assert_eq!(fixture.managed, directory_under(&fixture.home));
        assert_eq!(tool_name(OsStr::new("node")), Some("node"));
    }
}
