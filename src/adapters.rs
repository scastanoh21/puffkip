//! Opt-in shell adapters for expensive local toolchains.
//!
//! The generated functions preserve argv and skip existing aliases and functions.
use crate::calibration::Profile;
use crate::client::{self, ClientCommand};
use crate::wrappers::TRUSTED_TOOLS as TOOLS;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_PATH: &str = "/usr/bin:/bin";

/// Cargo subcommands that compile, with the built-in one-letter aliases
/// `b`, `t`, `c`, `r` and `d`. `run` and `r` stay gated for the lifetime of
/// the program they start, exactly as `cargo run` always was.
const CARGO_EXPENSIVE: &[&str] = &[
    "build", "test", "check", "clippy", "run", "bench", "doc", "rustc", "b", "t", "c", "r", "d",
];

/// `cargo nextest` subcommands that build the test binaries.
const NEXTEST_EXPENSIVE: &[&str] = &["run", "r", "list", "archive"];

/// Go subcommands that compile. `go run` is left alone: its reservation would
/// last as long as the program it starts.
const GO_EXPENSIVE: &[&str] = &["build", "test", "install", "vet"];

/// Docker management groups whose `build` is the classic image build.
const DOCKER_BUILD_GROUPS: &[&str] = &["image", "builder"];

const BUILDX_EXPENSIVE: &[&str] = &["build", "bake"];

const RUSTC_VALUE_OPTIONS: &[&str] = &[
    "-o",
    "--out-dir",
    "--crate-name",
    "--crate-type",
    "--edition",
    "--emit",
    "--extern",
    "-L",
    "-l",
    "-C",
    "-Z",
    "-A",
    "-W",
    "-D",
    "-F",
    "--cap-lints",
    "--cfg",
    "--target",
    "--sysroot",
    "--color",
    "--error-format",
    "--json",
    "--diagnostic-width",
    "--remap-path-prefix",
    "--crate-attr",
    "--force-warn",
    "--check-cfg",
    "--env-set",
    "--pretty",
    "--unpretty",
];

const DOCKER_GLOBAL_VALUE_OPTIONS: &[&str] = &[
    "--config",
    "-c",
    "--context",
    "--host",
    "-H",
    "--log-level",
    "-l",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];

const BUILDX_VALUE_OPTIONS: &[&str] = &["--builder", "--config", "--context"];

/// Generate opt-in functions for all supported tools.
pub fn script(shell: &str) -> io::Result<String> {
    crate::wrappers::script(shell, &TOOLS)
}

fn session_mib(value: Option<OsString>) -> io::Result<Option<u64>> {
    value
        .map(|s| {
            s.to_str()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&n| n > 0 && n <= u64::MAX >> 20)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "PUFFKIP_ADAPTER_MIB requires a positive whole MiB reservation",
                    )
                })
        })
        .transpose()
}

/// Dispatch one adapted tool invocation.
///
/// Recognized expensive compiler or Docker build commands go through the
/// local scheduler with the exact argument vector. Everything else replaces
/// this process with the direct `PATH` executable, refusing to recurse if
/// that executable resolves to Puffkip itself.
pub fn execute(tool: &str, args: Vec<OsString>) -> io::Result<i32> {
    if !TOOLS.contains(&tool) && !crate::shims::POLYGLOT.contains(&tool) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported adapter tool {tool:?}"),
        ));
    }
    let mut argv = adapter_argv(tool, args);
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from(DEFAULT_PATH));
    let executable = resolve_and_guard(tool, path.as_os_str(), &std::env::current_exe()?)?;
    if small(tool, &argv[1..]) {
        return direct_execute(tool, &argv, &executable);
    }
    if is_expensive(tool, &argv[1..]) {
        // Schedule the resolved executable so the gated child cannot re-enter
        // the managed shim directory for the same tool. Nested tools still
        // resolve through PATH shims and are verified by the daemon.
        argv[0] = executable.as_os_str().to_os_string();
        return client::execute(
            ClientCommand::Run {
                heavy: false,
                id: None,
                mode: None,
                mib: session_mib(std::env::var_os("PUFFKIP_ADAPTER_MIB"))?,
                scope: false,
                agent: true,
                argv,
            },
            false,
        );
    }
    direct_execute(tool, &argv, &executable)
}

fn adapter_argv(tool: &str, args: Vec<OsString>) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(OsString::from(tool));
    argv.extend(args);
    argv
}

fn direct_execute(tool: &str, argv: &[OsString], executable: &Path) -> io::Result<i32> {
    let mut command = Command::new(executable);
    command.arg0(tool);
    if let Some((_, arguments)) = argv.split_first() {
        command.args(arguments);
    }
    Err(command.exec())
}

fn resolve_and_guard(tool: &str, path_env: &OsStr, current_exe: &Path) -> io::Result<PathBuf> {
    let managed = crate::shims::managed_directory();
    resolve_and_guard_in(tool, path_env, current_exe, managed.as_deref())
}

fn resolve_and_guard_in(
    tool: &str,
    path_env: &OsStr,
    current_exe: &Path,
    managed_dir: Option<&Path>,
) -> io::Result<PathBuf> {
    let candidate = resolve_on_path(tool, path_env, managed_dir)?;
    if same_executable(&candidate, current_exe) {
        return Err(io::Error::other(format!(
            "refusing recursive execution of puffkip through {tool}"
        )));
    }
    Ok(candidate)
}

fn resolve_on_path(
    tool: &str,
    path_env: &OsStr,
    managed_dir: Option<&Path>,
) -> io::Result<PathBuf> {
    let mut denied = false;
    for entry in path_env.as_bytes().split(|byte| *byte == b':') {
        let directory = if entry.is_empty() {
            Path::new(".")
        } else {
            Path::new(OsStr::from_bytes(entry))
        };
        if managed_dir.is_some_and(|managed| directory == managed) {
            continue;
        }
        let candidate = directory.join(tool);
        match fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => {
                if is_executable(&metadata) {
                    return Ok(candidate);
                }
                denied = true;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                denied = true;
            }
            Err(_) => {}
        }
    }
    if denied {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{tool} was found on PATH but is not executable"),
        ))
    } else if let Some(local) = std::env::current_dir()
        .ok()
        .and_then(|directory| project_binary(tool, &directory))
    {
        Ok(local)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{tool} was not found on PATH"),
        ))
    }
}

/// Tools that projects install for themselves instead of on `PATH`.
const PROJECT_TOOLS: &[&str] = &["tsc", "vite", "vitest"];

/// The nearest project copy of `tool`, as package managers resolve it. The
/// search never leaves the repository that contains `directory`.
pub(crate) fn project_binary(tool: &str, directory: &Path) -> Option<PathBuf> {
    if !PROJECT_TOOLS.contains(&tool) {
        return None;
    }
    let root = directory
        .ancestors()
        .find(|path| path.join(".git").symlink_metadata().is_ok())?;
    for path in directory.ancestors() {
        let candidate = path.join("node_modules/.bin").join(tool);
        if fs::metadata(&candidate).is_ok_and(|file| file.is_file() && is_executable(&file)) {
            return Some(candidate);
        }
        if path == root {
            break;
        }
    }
    None
}

pub(crate) fn is_executable(metadata: &fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

pub(crate) fn same_executable(candidate: &Path, current_exe: &Path) -> bool {
    if let (Ok(candidate_canonical), Ok(current_canonical)) =
        (fs::canonicalize(candidate), fs::canonicalize(current_exe))
        && candidate_canonical == current_canonical
    {
        return true;
    }
    match (fs::metadata(candidate), fs::metadata(current_exe)) {
        (Ok(candidate_metadata), Ok(current_metadata)) => {
            candidate_metadata.dev() == current_metadata.dev()
                && candidate_metadata.ino() == current_metadata.ino()
        }
        _ => false,
    }
}

fn is_expensive(tool: &str, args: &[OsString]) -> bool {
    profile_here(tool, args).is_some()
}

/// Classify a command observed elsewhere, whose terminal is unknown.
pub(crate) fn profile(tool: &str, args: &[OsString]) -> Option<Profile> {
    classify(tool, args, false)
}

/// Classify a command that inherits this process's standard input.
pub(crate) fn profile_here(tool: &str, args: &[OsString]) -> Option<Profile> {
    use std::io::IsTerminal;
    classify(tool, args, !io::stdin().is_terminal())
}

/// Classify a command an agent is about to run without a terminal.
pub(crate) fn profile_once(tool: &str, args: &[OsString]) -> Option<Profile> {
    classify(tool, args, true)
}

/// A Vitest call limited to one or two named test files. It is cheaper to run
/// than to queue, so shims, hooks and `run --agent` launch it directly.
pub(crate) fn small(tool: &str, args: &[OsString]) -> bool {
    crate::javascript::small(tool, args)
}

fn classify(tool: &str, args: &[OsString], once: bool) -> Option<Profile> {
    match tool {
        "cargo" => cargo_is_expensive(args).then_some(Profile::Cargo),
        "rustc" => rustc_is_expensive(args).then_some(Profile::Rustc),
        "docker" => docker_is_expensive(args).then_some(Profile::Docker),
        "docker-compose" => crate::compose::is_build(args).then_some(Profile::Docker),
        // No Go calibration profile exists yet; the generic build one is used.
        "go" => go_is_expensive(args).then_some(Profile::Build),
        _ => crate::javascript::classify(tool, args, once),
    }
}

fn arg_is(arg: &OsString, expected: &str) -> bool {
    arg.as_os_str().as_bytes() == expected.as_bytes()
}

fn arg_starts_with(arg: &OsString, prefix: &str) -> bool {
    arg.as_os_str().as_bytes().starts_with(prefix.as_bytes())
}

fn is_help_flag(arg: &OsString) -> bool {
    arg_is(arg, "--help") || arg_is(arg, "-h")
}

fn is_version_flag(arg: &OsString) -> bool {
    arg_is(arg, "--version") || arg_is(arg, "-V") || arg_is(arg, "-vV") || arg_is(arg, "-Vv")
}

fn has_help_or_version_before_separator(args: &[OsString]) -> bool {
    for arg in args {
        if arg_is(arg, "--") {
            break;
        }
        if is_help_flag(arg) || is_version_flag(arg) {
            return true;
        }
    }
    false
}

fn short_attached_value(arg: &OsString, flag: &str) -> bool {
    let bytes = arg.as_os_str().as_bytes();
    let flag = flag.as_bytes();
    bytes.len() > flag.len() && bytes.starts_with(flag)
}

fn cargo_is_expensive(args: &[OsString]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            return false;
        }
        if is_help_flag(arg) || is_version_flag(arg) {
            return false;
        }
        if arg_is(arg, "--color")
            || arg_is(arg, "--config")
            || arg_is(arg, "-C")
            || arg_is(arg, "-Z")
        {
            index += 2;
            continue;
        }
        if arg_starts_with(arg, "--color=")
            || arg_starts_with(arg, "--config=")
            || short_attached_value(arg, "-C")
            || short_attached_value(arg, "-Z")
        {
            index += 1;
            continue;
        }
        if arg_starts_with(arg, "+") || arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        if arg_is(arg, "nextest") {
            return subcommand_in(&args[index + 1..], NEXTEST_EXPENSIVE);
        }
        return CARGO_EXPENSIVE.iter().any(|command| arg_is(arg, command))
            && !has_help_or_version_before_separator(&args[index + 1..]);
    }
    false
}

/// Whether the first word after any leading flags is one of `expected` and no
/// help or version flag follows it.
fn subcommand_in(args: &[OsString], expected: &[&str]) -> bool {
    for (index, arg) in args.iter().enumerate() {
        if arg_is(arg, "--") || is_help_flag(arg) || is_version_flag(arg) {
            return false;
        }
        if arg_starts_with(arg, "-") {
            continue;
        }
        return expected.iter().any(|command| arg_is(arg, command))
            && !has_help_or_version_before_separator(&args[index + 1..]);
    }
    false
}

fn go_is_expensive(args: &[OsString]) -> bool {
    // `-C dir` is the only flag go accepts before its subcommand.
    let args = match args {
        [flag, _, rest @ ..] if arg_is(flag, "-C") => rest,
        [flag, rest @ ..] if arg_starts_with(flag, "-C=") || arg_starts_with(flag, "--C=") => rest,
        other => other,
    };
    let Some((command, rest)) = args.split_first() else {
        return false;
    };
    GO_EXPENSIVE
        .iter()
        .any(|expected| arg_is(command, expected))
        && !rest
            .iter()
            .take_while(|arg| !arg_is(arg, "--") && !arg_is(arg, "-args") && !arg_is(arg, "--args"))
            .any(|arg| is_help_flag(arg) || arg_is(arg, "-help"))
}

fn rustc_is_expensive(args: &[OsString]) -> bool {
    let mut index = 0;
    let mut has_input = false;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            has_input = has_input
                || args[index + 1..]
                    .iter()
                    .any(|remaining| !remaining.as_os_str().is_empty());
            break;
        }
        if is_help_flag(arg)
            || is_version_flag(arg)
            || arg_is(arg, "--print")
            || arg_starts_with(arg, "--print=")
            || arg_is(arg, "--explain")
            || arg_starts_with(arg, "--explain=")
            || arg_is(arg, "--list")
        {
            return false;
        }
        if RUSTC_VALUE_OPTIONS.iter().any(|option| arg_is(arg, option)) {
            index += 2;
            continue;
        }
        if arg_is(arg, "-") {
            has_input = true;
            index += 1;
            continue;
        }
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        has_input = true;
        index += 1;
    }
    has_input
}

/// Whether a Docker option before the subcommand is followed by its value.
pub(crate) fn docker_option_takes_value(arg: &OsString) -> bool {
    DOCKER_GLOBAL_VALUE_OPTIONS
        .iter()
        .any(|option| arg_is(arg, option))
}

pub(crate) fn docker_is_expensive(args: &[OsString]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            return false;
        }
        if is_help_flag(arg) || arg_is(arg, "--version") || arg_is(arg, "-v") {
            return false;
        }
        if docker_option_takes_value(arg) {
            index += 2;
            continue;
        }
        if docker_global_attached_value(arg) {
            index += 1;
            continue;
        }
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        if arg_is(arg, "build") {
            return !has_help_or_version_before_separator(&args[index + 1..]);
        }
        if arg_is(arg, "compose") {
            return crate::compose::is_build(&args[index + 1..]);
        }
        if arg_is(arg, "buildx") {
            return buildx_is_expensive(&args[index + 1..]);
        }
        if DOCKER_BUILD_GROUPS.iter().any(|group| arg_is(arg, group)) {
            return subcommand_in(&args[index + 1..], &["build"]);
        }
        return false;
    }
    false
}

fn docker_global_attached_value(arg: &OsString) -> bool {
    arg_starts_with(arg, "--config=")
        || arg_starts_with(arg, "--context=")
        || arg_starts_with(arg, "--host=")
        || arg_starts_with(arg, "--log-level=")
        || arg_starts_with(arg, "--tlscacert=")
        || arg_starts_with(arg, "--tlscert=")
        || arg_starts_with(arg, "--tlskey=")
        || short_attached_value(arg, "-c")
        || short_attached_value(arg, "-H")
        || short_attached_value(arg, "-l")
}

fn buildx_is_expensive(args: &[OsString]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            return false;
        }
        if is_help_flag(arg) || arg_is(arg, "--version") {
            return false;
        }
        if BUILDX_VALUE_OPTIONS
            .iter()
            .any(|option| arg_is(arg, option))
        {
            index += 2;
            continue;
        }
        if arg_starts_with(arg, "--builder=")
            || arg_starts_with(arg, "--config=")
            || arg_starts_with(arg, "--context=")
        {
            index += 1;
            continue;
        }
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        if BUILDX_EXPENSIVE.iter().any(|command| arg_is(arg, command)) {
            return !has_help_or_version_before_separator(&args[index + 1..]);
        }
        return false;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(|item| OsString::from(*item)).collect()
    }

    fn expensive(tool: &str, items: &[&str]) -> bool {
        is_expensive(tool, &args(items))
    }

    fn fake_executable(path: &Path) {
        fs::write(path, b"synthetic executable").expect("write synthetic executable");
        let mut permissions = fs::metadata(path)
            .expect("synthetic metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("synthetic permissions");
    }

    #[test]
    fn classifies_cargo_subcommands_without_rewriting_arguments() {
        for command in CARGO_EXPENSIVE.iter().copied() {
            assert!(expensive("cargo", &[command]), "cargo {command}");
        }
        for command in [
            "--version",
            "-V",
            "--help",
            "-h",
            "metadata",
            "fmt",
            "help",
            "install",
            "version",
            "--list",
        ] {
            assert!(!expensive("cargo", &[command]), "cargo {command}");
        }
        assert!(!expensive("cargo", &["help", "build"]));
        assert!(!expensive("cargo", &[]));
    }

    #[test]
    fn classifies_cargo_aliases_and_nextest() {
        for alias in ["b", "t", "c", "r", "d"] {
            assert!(expensive("cargo", &[alias]), "cargo {alias}");
            assert!(expensive("cargo", &["+nightly", "-q", alias, "--release"]));
            assert!(!expensive("cargo", &[alias, "--help"]), "cargo {alias}");
            assert_eq!(profile("cargo", &args(&[alias])), Some(Profile::Cargo));
        }
        assert!(expensive("cargo", &["t", "--", "--version"]));
        assert!(expensive("cargo", &["nextest", "run"]));
        assert!(expensive("cargo", &["nextest", "r", "--workspace"]));
        assert!(expensive("cargo", &["nextest", "list"]));
        assert!(expensive(
            "cargo",
            &["nextest", "archive", "--archive-file", "a"]
        ));
        assert!(expensive(
            "cargo",
            &["--locked", "nextest", "--color", "run"]
        ));
        assert!(expensive("cargo", &["nextest", "run", "--", "--help"]));
        for items in [
            &["nextest"][..],
            &["nextest", "--help"],
            &["nextest", "--version"],
            &["nextest", "help", "run"],
            &["nextest", "show-config", "version"],
            &["nextest", "self", "update"],
            &["nextest", "run", "--help"],
            &["nextest", "--", "run"],
            &["bb"],
            &["tt"],
            &["B"],
        ] {
            assert!(!expensive("cargo", items), "cargo {items:?}");
        }
    }

    #[test]
    fn classifies_go_compiling_subcommands_only() {
        for command in GO_EXPENSIVE.iter().copied() {
            assert!(expensive("go", &[command, "./..."]), "go {command}");
            assert_eq!(profile("go", &args(&[command])), Some(Profile::Build));
        }
        assert!(expensive("go", &["-C", "service", "build", "./..."]));
        assert!(expensive("go", &["test", "-race", "-v", "./..."]));
        assert!(expensive("go", &["test", "./...", "-args", "-h"]));
        for items in [
            &[][..],
            &["version"],
            &["env"],
            &["run", "."],
            &["fmt", "./..."],
            &["mod", "tidy"],
            &["help", "build"],
            &["build", "-h"],
            &["test", "--help"],
            &["test", "-help"],
            &["-C"],
            &["-C", "service"],
            &["-C", "service", "version"],
        ] {
            assert!(!expensive("go", items), "go {items:?}");
        }
    }

    #[test]
    fn small_vitest_runs_delegate_to_the_javascript_classifier() {
        assert!(small("vitest", &args(&["run", "a.test.ts"])));
        assert!(small(
            "/opt/tools/vitest",
            &args(&["run", "src/a.spec.tsx"])
        ));
        assert!(small("npx", &args(&["vitest", "run", "a.test.js"])));
        assert!(!small("vitest", &args(&["run", "*.test.ts"])));
        assert!(!small("vitest", &args(&["run", "a.test.ts", "--coverage"])));
        assert!(!small("pnpm", &args(&["test", "--", "a.test.ts"])));
    }

    #[test]
    fn classifies_other_package_managers_through_the_shared_table() {
        for tool in ["npm", "yarn", "bun"] {
            assert_eq!(
                profile(tool, &args(&["run", "build"])),
                Some(Profile::Build),
                "{tool}"
            );
            assert_eq!(profile(tool, &args(&["install"])), None, "{tool}");
        }
        assert_eq!(profile("npm", &args(&["test"])), Some(Profile::Vitest));
        assert_eq!(profile("yarn", &args(&["typecheck"])), Some(Profile::Tsc));
    }

    #[test]
    fn classifies_cargo_flags_before_and_after_subcommand() {
        assert!(expensive("cargo", &["+nightly", "build", "--release"]));
        assert!(expensive("cargo", &["--color", "always", "test"]));
        assert!(expensive("cargo", &["--color=never", "check"]));
        assert!(expensive("cargo", &["-q", "clippy", "--all-targets"]));
        assert!(expensive("cargo", &["-Z", "unstable-options", "run"]));
        assert!(expensive("cargo", &["-Zunstable-options", "bench"]));
        assert!(expensive("cargo", &["--config", "net.offline=true", "doc"]));
        assert!(expensive(
            "cargo",
            &[
                "--config=net.offline=true",
                "rustc",
                "--",
                "-C",
                "opt-level=3"
            ]
        ));
        assert!(expensive("cargo", &["-C", "subdir", "build"]));
        assert!(expensive("cargo", &["-Csubdir", "build"]));
        assert!(expensive("cargo", &["--locked", "build"]));
        assert!(expensive("cargo", &["run", "--", "--help"]));
        assert!(expensive("cargo", &["test", "--", "--version"]));
        assert!(!expensive("cargo", &["build", "--help"]));
        assert!(!expensive("cargo", &["check", "-h"]));
        assert!(!expensive("cargo", &["--help", "build"]));
        assert!(!expensive("cargo", &["--version", "build"]));
        assert!(!expensive("cargo", &["--color", "always", "metadata"]));
        assert!(!expensive("cargo", &["fmt", "--check"]));
    }

    #[test]
    fn classifies_rustc_compilation_and_informational_invocations() {
        assert!(expensive("rustc", &["src/main.rs"]));
        assert!(expensive(
            "rustc",
            &["--edition", "2021", "-o", "target/app", "src/main.rs"]
        ));
        assert!(expensive(
            "rustc",
            &["-C", "opt-level=3", "-o", "out", "src/lib.rs"]
        ));
        assert!(expensive("rustc", &["-Copt-level=3", "foo.rs"]));
        assert!(expensive("rustc", &["-"]));
        assert!(expensive(
            "rustc",
            &["--crate-name", "demo", "--crate-type", "lib", "src/lib.rs"]
        ));
        assert!(expensive("rustc", &["@args.rsp"]));
        assert!(!expensive("rustc", &[]));
        assert!(!expensive("rustc", &["--version"]));
        assert!(!expensive("rustc", &["-V"]));
        assert!(!expensive("rustc", &["-vV"]));
        assert!(!expensive("rustc", &["--version", "--verbose"]));
        assert!(!expensive("rustc", &["--help"]));
        assert!(!expensive("rustc", &["-h"]));
        assert!(!expensive("rustc", &["--print", "cfg"]));
        assert!(!expensive("rustc", &["--print=sysroot"]));
        assert!(!expensive("rustc", &["--explain", "E0001"]));
        assert!(!expensive("rustc", &["src/main.rs", "--help"]));
    }

    #[test]
    fn classifies_docker_builds_and_passthrough_calls() {
        assert!(expensive("docker", &["build", "."]));
        assert!(expensive(
            "docker",
            &["--host", "unix:///tmp/docker.sock", "build", "."]
        ));
        assert!(expensive(
            "docker",
            &["-Hunix:///tmp/docker.sock", "build", "."]
        ));
        assert!(expensive("docker", &["--context=remote", "build", "."]));
        assert!(expensive("docker", &["-D", "build", "."]));
        assert!(expensive(
            "docker",
            &["--config", "/tmp/config", "build", "."]
        ));
        assert!(expensive("docker", &["buildx", "build", "."]));
        assert!(expensive(
            "docker",
            &["buildx", "--builder", "default", "build", "."]
        ));
        assert!(expensive(
            "docker",
            &[
                "buildx",
                "--builder=default",
                "build",
                "--progress=plain",
                "."
            ]
        ));
        assert!(!expensive("docker", &["ps"]));
        assert!(!expensive("docker", &["version"]));
        assert!(!expensive("docker", &["--version"]));
        assert!(!expensive("docker", &["-v"]));
        assert!(!expensive("docker", &["--help"]));
        assert!(!expensive("docker", &["build", "--help"]));
        assert!(!expensive("docker", &["buildx", "version"]));
        assert!(!expensive("docker", &["buildx", "ls"]));
        assert!(!expensive("docker", &["buildx", "--help"]));
        assert!(!expensive("docker", &["buildx", "build", "--help"]));
        assert!(expensive("docker", &["compose", "build"]));
        assert!(expensive("docker", &["image", "build", "."]));
        assert!(expensive("docker", &["builder", "build", "-t", "app", "."]));
        assert!(expensive(
            "docker",
            &["--context=remote", "image", "build", "."]
        ));
        assert!(expensive("docker", &["buildx", "bake"]));
        assert!(expensive(
            "docker",
            &["buildx", "--builder", "default", "bake", "--push", "app"]
        ));
        for items in [
            &["image", "ls"][..],
            &["image", "build", "--help"],
            &["image", "--help", "build"],
            &["image"],
            &["builder", "prune"],
            &["builder", "build", "-h"],
            &["buildx", "bake", "--help"],
            &["images"],
        ] {
            assert!(!expensive("docker", items), "docker {items:?}");
        }
        assert!(!expensive("docker", &[]));
    }

    #[test]
    fn preserves_non_utf8_arguments_during_classification_and_argv_building() {
        let build = OsString::from_vec(b"build\xff".to_vec());
        assert!(!is_expensive("cargo", std::slice::from_ref(&build)));
        let source = OsString::from_vec(b"src\xff.rs".to_vec());
        assert!(is_expensive("rustc", std::slice::from_ref(&source)));

        let original = vec![OsString::from_vec(vec![0x66, 0x80]), OsString::from("-v")];
        let argv = adapter_argv("cargo", original.clone());
        assert_eq!(argv[0], OsString::from("cargo"));
        assert_eq!(argv[1], original[0]);
        assert_eq!(argv[2], original[1]);
    }

    #[test]
    fn generates_opt_in_bash_and_zsh_scripts_with_cleanup() {
        let bash = script("bash").expect("bash script");
        let zsh = script("zsh").expect("zsh script");
        for text in [&bash, &zsh] {
            for tool in TOOLS {
                let expected = format!("command puffkip adapt {tool} -- \"$@\"");
                assert!(text.contains(&expected), "missing {expected}");
            }
            assert!(text.contains("puffkip_adapters_cleanup"));
            assert!(!text.contains("eval"));
            assert!(!text.contains("PROMPT_COMMAND"));
            assert!(!text.contains("precmd"));
            assert!(!text.contains("trap "));
        }
        assert!(bash.contains("alias cargo"));
        assert!(bash.contains("declare -F cargo"));
        assert!(bash.contains("function cargo {"));
        assert!(zsh.contains("${+aliases[cargo]}"));
        assert!(zsh.contains("${+functions[cargo]}"));
        assert!(zsh.contains("function cargo {"));
        assert_ne!(bash, zsh);
    }

    #[test]
    fn rejects_unsupported_shells_and_tools_before_execution() {
        for shell in ["sh", "fish", "BASH", "", "bash\n"] {
            let error = script(shell).expect_err("unsupported shell");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        for tool in ["", "puffkip", "cargo ", "CARGO", "sh", "pnpx", "deno"] {
            let error = execute(tool, args(&["--version"])).expect_err("unsupported tool");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn resolves_direct_tool_in_path_order_preserving_shims() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let missing = dir.path().join("missing");
        let shims = dir.path().join("shims");
        let system = dir.path().join("system");
        fs::create_dir(&shims).expect("synthetic shim directory");
        fs::create_dir(&system).expect("synthetic system directory");
        let shim_cargo = shims.join("cargo");
        let system_cargo = system.join("cargo");
        let puffkip = dir.path().join("puffkip");
        fake_executable(&shim_cargo);
        fake_executable(&system_cargo);
        fake_executable(&puffkip);
        let path_env = std::env::join_paths([missing.as_path(), shims.as_path(), system.as_path()])
            .expect("synthetic PATH");
        let resolved = resolve_and_guard("cargo", path_env.as_os_str(), &puffkip)
            .expect("shim earlier on PATH must win");
        assert_eq!(resolved, shim_cargo);
        assert_ne!(resolved, system_cargo);
    }

    #[test]
    fn skips_exact_managed_shim_directory_and_preserves_mise_order() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("temporary directory");
        let managed = dir.path().join("home/.local/share/puffkip/shims");
        let mise = dir.path().join("mise shims");
        let system = dir.path().join("system");
        for path in [&managed, &mise, &system] {
            fs::create_dir_all(path).expect("synthetic directory");
        }
        let puffkip = dir.path().join("puffkip");
        fake_executable(&puffkip);
        symlink(&puffkip, managed.join("cargo")).expect("synthetic managed shim");
        let mise_cargo = mise.join("cargo");
        let system_cargo = system.join("cargo");
        fake_executable(&mise_cargo);
        fake_executable(&system_cargo);

        let path_env = std::env::join_paths([managed.as_path(), mise.as_path(), system.as_path()])
            .expect("synthetic PATH");
        let resolved = resolve_and_guard_in(
            "cargo",
            path_env.as_os_str(),
            &puffkip,
            Some(managed.as_path()),
        )
        .expect("managed shim directory skipped in favor of mise shim");
        assert_eq!(resolved, mise_cargo);
        assert_ne!(resolved, system_cargo);

        // Only the exact managed directory is skipped. A different directory
        // named shims containing a link to Puffkip is rejected as recursion.
        let foreign = dir.path().join("foreign shims");
        fs::create_dir_all(&foreign).expect("synthetic foreign directory");
        symlink(&puffkip, foreign.join("cargo")).expect("synthetic foreign shim");
        let foreign_path =
            std::env::join_paths([foreign.as_path(), system.as_path()]).expect("synthetic PATH");
        let error = resolve_and_guard_in(
            "cargo",
            foreign_path.as_os_str(),
            &puffkip,
            Some(managed.as_path()),
        )
        .expect_err("foreign self symlink must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("recursive"));

        // Non-shim tools still resolve after the managed directory.
        let rustc = mise.join("rustc");
        fake_executable(&rustc);
        let resolved = resolve_and_guard_in(
            "rustc",
            path_env.as_os_str(),
            &puffkip,
            Some(managed.as_path()),
        )
        .expect("mise rustc resolved");
        assert_eq!(resolved, rustc);
    }

    #[test]
    fn rejects_symlink_and_hardlink_to_puffkip_but_allows_distinct_tool() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let puffkip = dir.path().join("puffkip");
        fake_executable(&puffkip);

        let symlink_dir = dir.path().join("symlink");
        fs::create_dir(&symlink_dir).expect("synthetic symlink directory");
        let cargo_link = symlink_dir.join("cargo");
        std::os::unix::fs::symlink(&puffkip, &cargo_link).expect("synthetic symlink");
        let symlink_path = std::env::join_paths([symlink_dir.as_path()]).expect("synthetic PATH");
        let error = resolve_and_guard("cargo", symlink_path.as_os_str(), &puffkip)
            .expect_err("symlink to puffkip must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("recursive"));

        let hardlink_dir = dir.path().join("hardlink");
        fs::create_dir(&hardlink_dir).expect("synthetic hardlink directory");
        let cargo_hard = hardlink_dir.join("cargo");
        fs::hard_link(&puffkip, &cargo_hard).expect("synthetic hardlink");
        let hardlink_path = std::env::join_paths([hardlink_dir.as_path()]).expect("synthetic PATH");
        let error = resolve_and_guard("cargo", hardlink_path.as_os_str(), &puffkip)
            .expect_err("hardlink to puffkip must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::Other);

        let distinct_dir = dir.path().join("distinct");
        fs::create_dir(&distinct_dir).expect("synthetic distinct directory");
        let cargo = distinct_dir.join("cargo");
        fake_executable(&cargo);
        let distinct_path = std::env::join_paths([distinct_dir.as_path()]).expect("synthetic PATH");
        let resolved = resolve_and_guard("cargo", distinct_path.as_os_str(), &puffkip)
            .expect("distinct cargo binary must be allowed");
        assert_eq!(resolved, cargo);
    }

    #[test]
    fn reports_missing_and_non_executable_path_candidates() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).expect("synthetic bin directory");
        let puffkip = dir.path().join("puffkip");
        fake_executable(&puffkip);
        let path_env = std::env::join_paths([bin.as_path()]).expect("synthetic PATH");

        let error = resolve_and_guard("rustc", path_env.as_os_str(), &puffkip)
            .expect_err("missing tool must fail");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);

        let cargo = bin.join("cargo");
        fs::write(&cargo, b"synthetic non-executable").expect("write synthetic file");
        let mut permissions = fs::metadata(&cargo)
            .expect("synthetic metadata")
            .permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&cargo, permissions).expect("synthetic permissions");
        let error = resolve_and_guard("cargo", path_env.as_os_str(), &puffkip)
            .expect_err("non-executable tool must fail");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
