//! Local Herdr terminal integration for agent launch coverage.
//!
//! `herdr run` replaces itself with a local `hc run` invocation whose command
//! validates the Herdr child environment and then executes the agent with the
//! managed shims first on `PATH`. No remote transport or shell is involved and
//! arguments are carried as `OsString` values.

use crate::{adapters, brand, shims};
use clap::Subcommand;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command as ProcessCommand,
};

const DEFAULT_PATH: &str = "/usr/bin:/bin";
const AGENTS: [&str; 5] = ["claude", "opencode", "codex", "pi", "agy"];

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Launch an agent through a local Herdr run command.
    Run {
        /// Run the Herdr terminal in the background.
        #[arg(long)]
        bg: bool,
        /// Optional Herdr terminal name.
        #[arg(long)]
        name: Option<String>,
        /// Optional working directory for the Herdr terminal.
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
    /// Validate the Herdr child environment and exec an agent.
    Exec {
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
    /// Validate the Herdr child environment and report shim coverage.
    Check {
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
}

/// Execute one Herdr integration command.
pub fn execute(cmd: Command, json: bool) -> io::Result<i32> {
    match cmd {
        Command::Run {
            bg,
            name,
            cwd,
            argv,
        } => run_command(bg, name.as_deref(), cwd.as_deref(), &argv),
        Command::Exec { argv } => exec_command(argv),
        Command::Check { argv } => check_command(&argv, json),
    }
}

fn run_command(
    bg: bool,
    name: Option<&str>,
    cwd: Option<&Path>,
    argv: &[OsString],
) -> io::Result<i32> {
    validate_agent_args(argv)?;
    let current = current_executable()?;
    let home = env::var_os("HOME").map(PathBuf::from);
    let puffkip = preferred_puffkip(home.as_deref(), &current);
    let args = hc_argv(bg, name, cwd, &puffkip, argv);
    let path_env = env::var_os("PATH");
    let inherited = path_env.as_deref().unwrap_or(OsStr::new(DEFAULT_PATH));
    let hc = lookup_on_path(OsStr::new("hc"), inherited, None, &current)
        .map_err(|failure| lookup_error(failure, "local hc"))?;
    let mut command = ProcessCommand::new(hc);
    command.arg0("hc");
    command.args(args);
    Err(command.exec())
}

fn exec_command(argv: Vec<OsString>) -> io::Result<i32> {
    let current = current_executable()?;
    let managed = managed_directory()?;
    let path_env = env::var_os("PATH");
    let valid = validate_execution(&argv, &managed, path_env.as_deref(), &current)?;
    shims::agent(argv, valid.agent)
}

pub(crate) fn shim_path(json: bool) -> io::Result<i32> {
    let managed = managed_directory()?;
    validate_shims(&managed, &current_executable()?)?;
    let path = managed
        .to_str()
        .filter(|s| !s.contains(':') && !s.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("invalid shim path"))?;
    if json {
        println!("{}", serde_json::json!({"directory":path}));
    } else {
        println!("{path}");
    }
    Ok(0)
}

fn check_command(argv: &[OsString], json: bool) -> io::Result<i32> {
    let current = current_executable()?;
    let managed = managed_directory()?;
    let path_env = env::var_os("PATH");
    let report = check_in(argv, &managed, path_env.as_deref(), &current)?;
    let rendered = render_report(&report, json);
    let mut output = io::stdout().lock();
    output.write_all(rendered.as_bytes())?;
    output.flush()?;
    Ok(0)
}

fn current_executable() -> io::Result<PathBuf> {
    let current = env::current_exe()?;
    if current.is_absolute() {
        Ok(current)
    } else {
        Ok(env::current_dir()?.join(current))
    }
}

fn managed_directory() -> io::Result<PathBuf> {
    shims::managed_directory().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "HOME is required for managed shims",
        )
    })
}

fn preferred_puffkip(home: Option<&Path>, current: &Path) -> PathBuf {
    if let Some(home) = home
        && home.is_absolute()
        && home != Path::new("/")
    {
        let stable = home.join(".local").join("bin").join(brand::SLUG);
        if adapters::same_executable(&stable, current) {
            return stable;
        }
    }
    crate::onboard::brew_link(current).unwrap_or_else(|| current.to_path_buf())
}

fn hc_argv(
    bg: bool,
    name: Option<&str>,
    cwd: Option<&Path>,
    puffkip: &Path,
    agent_args: &[OsString],
) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(agent_args.len() + 9);
    argv.push(OsString::from("run"));
    if bg {
        argv.push(OsString::from("--bg"));
    }
    if let Some(name) = name {
        argv.push(OsString::from("--name"));
        argv.push(OsString::from(name));
    }
    if let Some(cwd) = cwd {
        argv.push(OsString::from("--cwd"));
        argv.push(cwd.as_os_str().to_os_string());
    }
    argv.push(OsString::from("--"));
    argv.push(puffkip.as_os_str().to_os_string());
    argv.push(OsString::from("herdr"));
    argv.push(OsString::from("exec"));
    argv.push(OsString::from("--"));
    argv.extend(agent_args.iter().cloned());
    argv
}

fn unsupported_agent() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsupported herdr agent; expected claude, opencode, codex, pi, agy or an absolute path with the same name",
    )
}

fn agent_name(token: &OsStr) -> io::Result<&'static str> {
    let bytes = token.as_bytes();
    let name: &[u8] = if bytes.contains(&b'/') {
        let path = Path::new(token);
        if !path.is_absolute() {
            return Err(unsupported_agent());
        }
        path.file_name().map(|name| name.as_bytes()).unwrap_or(&[])
    } else {
        bytes
    };
    AGENTS
        .iter()
        .copied()
        .find(|agent| agent.as_bytes() == name)
        .ok_or_else(unsupported_agent)
}

fn validate_agent_args(argv: &[OsString]) -> io::Result<(&'static str, &OsStr)> {
    let Some(first) = argv.first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "herdr requires an agent after --",
        ));
    };
    let token = first.as_os_str();
    Ok((agent_name(token)?, token))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LookupFailure {
    Missing,
    NotExecutable,
    Recursive,
}

fn lookup_error(failure: LookupFailure, subject: &str) -> io::Error {
    match failure {
        LookupFailure::Missing => io::Error::new(
            io::ErrorKind::NotFound,
            format!("{subject} was not found on PATH"),
        ),
        LookupFailure::NotExecutable => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{subject} was found on PATH but is not executable"),
        ),
        LookupFailure::Recursive => io::Error::other(format!(
            "refusing recursive execution of puffkip through {subject}"
        )),
    }
}

fn lookup_on_path(
    program: &OsStr,
    path_env: &OsStr,
    skip_directory: Option<&Path>,
    current: &Path,
) -> Result<PathBuf, LookupFailure> {
    let mut denied = false;
    for entry in path_env.as_bytes().split(|byte| *byte == b':') {
        let directory = if entry.is_empty() {
            Path::new(".")
        } else {
            Path::new(OsStr::from_bytes(entry))
        };
        if skip_directory.is_some_and(|skip| directory == skip) {
            continue;
        }
        let candidate = directory.join(program);
        match fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => {
                if adapters::is_executable(&metadata) {
                    if adapters::same_executable(&candidate, current) {
                        return Err(LookupFailure::Recursive);
                    }
                    return Ok(candidate);
                }
                denied = true;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    if denied {
        Err(LookupFailure::NotExecutable)
    } else {
        Err(LookupFailure::Missing)
    }
}

fn effective_path(managed: &Path, path_env: Option<&OsStr>) -> io::Result<OsString> {
    let existing = path_env.unwrap_or(OsStr::new(DEFAULT_PATH));
    let mut entries = vec![managed.to_path_buf()];
    for entry in env::split_paths(existing) {
        if entry.as_path() != managed {
            entries.push(entry);
        }
    }
    env::join_paths(entries).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn validate_shims(managed: &Path, current: &Path) -> io::Result<()> {
    for &tool in shims::EXTENDED {
        let required = shims::STANDARD.contains(&tool);
        let link = managed.join(tool);
        let metadata = match fs::symlink_metadata(&link) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !required => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing managed shim link for {tool}"),
                ));
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("cannot inspect managed shim link for {tool}"),
                ));
            }
        };
        if !metadata.file_type().is_symlink() {
            return Err(io::Error::other(format!(
                "managed shim for {tool} is not a symlink"
            )));
        }
        match fs::metadata(&link) {
            Ok(target) => {
                if !target.is_file() || !adapters::is_executable(&target) {
                    return Err(io::Error::other(format!(
                        "managed shim for {tool} does not point to an executable file"
                    )));
                }
                if !adapters::same_executable(&link, current) {
                    return Err(io::Error::other(format!(
                        "managed shim for {tool} does not point to the current executable"
                    )));
                }
            }
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(io::Error::other(format!(
                    "self-referential managed shim link for {tool}"
                )));
            }
            Err(_) => {
                return Err(io::Error::other(format!(
                    "broken managed shim link for {tool}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_agent(
    agent: &'static str,
    token: &OsStr,
    managed: &Path,
    path_env: Option<&OsStr>,
    current: &Path,
) -> io::Result<PathBuf> {
    if token.as_bytes().contains(&b'/') {
        let path = Path::new(token);
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "agent executable was not found",
                ));
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    "agent executable could not be inspected",
                ));
            }
        };
        if !metadata.is_file() || !adapters::is_executable(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "agent executable is not executable",
            ));
        }
        if adapters::same_executable(path, current) {
            return Err(io::Error::other(
                "refusing recursive execution of puffkip through the agent executable",
            ));
        }
        Ok(path.to_path_buf())
    } else {
        let effective = effective_path(managed, path_env)?;
        lookup_on_path(OsStr::new(agent), effective.as_os_str(), None, current)
            .map_err(|failure| lookup_error(failure, "agent executable"))
    }
}

fn validate_pnpm(managed: &Path, path_env: Option<&OsStr>, current: &Path) -> io::Result<PathBuf> {
    let inherited = path_env.unwrap_or(OsStr::new(DEFAULT_PATH));
    lookup_on_path(OsStr::new("pnpm"), inherited, Some(managed), current)
        .map_err(|failure| lookup_error(failure, "real pnpm"))
}

#[derive(Debug)]
struct Validated {
    agent: &'static str,
}

fn validate_execution(
    argv: &[OsString],
    managed: &Path,
    path_env: Option<&OsStr>,
    current: &Path,
) -> io::Result<Validated> {
    let (agent, token) = validate_agent_args(argv)?;
    validate_shims(managed, current)?;
    validate_agent(agent, token, managed, path_env, current)?;
    validate_pnpm(managed, path_env, current)?;
    Ok(Validated { agent })
}

fn tool_covered(tool: &str, path_env: &OsStr, managed: &Path) -> bool {
    for entry in path_env.as_bytes().split(|byte| *byte == b':') {
        let directory = if entry.is_empty() {
            Path::new(".")
        } else {
            Path::new(OsStr::from_bytes(entry))
        };
        let candidate = directory.join(tool);
        match fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() && adapters::is_executable(&metadata) => {
                return directory == managed;
            }
            _ => {}
        }
    }
    false
}

fn covered_tools(path_env: &OsStr, managed: &Path) -> Vec<&'static str> {
    let mut covered = Vec::new();
    for &tool in shims::STANDARD {
        if tool_covered(tool, path_env, managed) {
            covered.push(tool);
        }
    }
    covered
}

#[derive(Debug, PartialEq, Eq)]
struct CheckReport {
    agent: &'static str,
    inherited: Vec<&'static str>,
    effective: Vec<&'static str>,
    pnpm: bool,
}

fn check_in(
    argv: &[OsString],
    managed: &Path,
    path_env: Option<&OsStr>,
    current: &Path,
) -> io::Result<CheckReport> {
    let validated = validate_execution(argv, managed, path_env, current)?;
    let inherited = path_env.unwrap_or(OsStr::new(DEFAULT_PATH));
    let inherited = covered_tools(inherited, managed);
    let effective = effective_path(managed, path_env)?;
    let effective = covered_tools(effective.as_os_str(), managed);
    Ok(CheckReport {
        agent: validated.agent,
        inherited,
        effective,
        pnpm: true,
    })
}

fn render_report(report: &CheckReport, json: bool) -> String {
    if json {
        let value = serde_json::json!({
            "agent": report.agent,
            "inherited": &report.inherited,
            "effective": &report.effective,
            "pnpm": report.pnpm,
        });
        format!("{value}\n")
    } else {
        let list = |tools: &[&str]| {
            if tools.is_empty() {
                "none".to_string()
            } else {
                tools.join(", ")
            }
        };
        format!(
            "Agent: {}\nInherited coverage: {}/{} ({})\nEffective coverage: {}/{} ({})\nReal pnpm: {}\n",
            report.agent,
            report.inherited.len(),
            shims::STANDARD.len(),
            list(report.inherited.as_slice()),
            report.effective.len(),
            shims::STANDARD.len(),
            list(report.effective.as_slice()),
            if report.pnpm {
                "available"
            } else {
                "unavailable"
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: Command,
    }

    fn parse(args: &[&'static str]) -> Command {
        TestCli::try_parse_from(args.iter().copied())
            .expect("synthetic command parse")
            .command
    }

    fn set_mode(path: &Path, mode: u32) {
        let mut permissions = fs::metadata(path)
            .expect("synthetic metadata")
            .permissions();
        permissions.set_mode(mode);
        fs::set_permissions(path, permissions).expect("synthetic permissions");
    }

    fn fake_executable(path: &Path) {
        fs::write(path, b"synthetic executable").expect("write synthetic executable");
        set_mode(path, 0o755);
    }

    fn path_env(entries: &[&Path]) -> OsString {
        env::join_paths(entries).expect("synthetic PATH")
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        managed: PathBuf,
        tools: PathBuf,
        agent_dir: PathBuf,
        current: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temporary directory");
            let root = dir.path().to_path_buf();
            let managed = root.join("home/.local/share/puffkip/shims");
            let tools = root.join("tools bin");
            let agent_dir = root.join("agent bin");
            for path in [&managed, &tools, &agent_dir] {
                fs::create_dir_all(path).expect("synthetic directory");
            }
            let current = root.join("puffkip");
            fake_executable(&current);
            let fixture = Self {
                _dir: dir,
                root,
                managed,
                tools,
                agent_dir,
                current,
            };
            fixture.link_shims(&fixture.current);
            fixture
        }

        fn link_shims(&self, target: &Path) {
            for &tool in shims::STANDARD {
                symlink(target, self.managed.join(tool)).expect("synthetic managed shim");
            }
        }

        fn executable(&self, directory: &Path, name: &str) -> PathBuf {
            let path = directory.join(name);
            fake_executable(&path);
            path
        }
    }

    #[test]
    fn parses_run_exec_and_check_with_exact_os_string_argv() {
        let weird = OsString::from_vec(b"raw\xff".to_vec());
        let cli = TestCli::try_parse_from(vec![
            OsString::from("puffkip"),
            OsString::from("run"),
            OsString::from("--bg"),
            OsString::from("--name"),
            OsString::from("my build"),
            OsString::from("--cwd"),
            OsString::from("/tmp/work"),
            OsString::from("--"),
            OsString::from("claude"),
            OsString::from("two words"),
            OsString::from(""),
            weird.clone(),
        ])
        .expect("parse run");
        match cli.command {
            Command::Run {
                bg,
                name,
                cwd,
                argv,
            } => {
                assert!(bg);
                assert_eq!(name.as_deref(), Some("my build"));
                assert_eq!(cwd.as_deref(), Some(Path::new("/tmp/work")));
                assert_eq!(
                    argv,
                    vec![
                        OsString::from("claude"),
                        OsString::from("two words"),
                        OsString::from(""),
                        weird,
                    ]
                );
            }
            _ => panic!("expected run"),
        }

        match parse(&["puffkip", "exec", "--", "claude", "--model", "x"]) {
            Command::Exec { argv } => assert_eq!(
                argv,
                vec![
                    OsString::from("claude"),
                    OsString::from("--model"),
                    OsString::from("x"),
                ]
            ),
            _ => panic!("expected exec"),
        }

        match parse(&["puffkip", "check", "--", "/opt/bin/codex"]) {
            Command::Check { argv } => {
                assert_eq!(argv, vec![OsString::from("/opt/bin/codex")]);
            }
            _ => panic!("expected check"),
        }

        assert!(TestCli::try_parse_from(["puffkip", "exec", "--"]).is_err());
        assert!(TestCli::try_parse_from(["puffkip", "check"]).is_err());
    }

    #[test]
    fn accepts_supported_agents_and_rejects_other_tokens_without_leaking() {
        for (token, expected) in [
            ("claude", "claude"),
            ("opencode", "opencode"),
            ("codex", "codex"),
            ("pi", "pi"),
            ("/opt/tools/claude", "claude"),
            ("/usr/local/bin/opencode", "opencode"),
            ("/bin/codex", "codex"),
            ("/bin/pi", "pi"),
            ("agy", "agy"),
            ("/opt/tools/agy", "agy"),
        ] {
            let argv = vec![OsString::from(token), OsString::from("arg")];
            let (agent, first) = validate_agent_args(&argv).expect("valid agent");
            assert_eq!(agent, expected);
            assert_eq!(first, OsStr::new(token));
        }

        let leaked = "/secret/place/not-an-agent";
        for token in [
            "",
            "npm",
            "CLAUDE",
            "foo/claude",
            "./claude",
            "/opt/other",
            "/",
            leaked,
        ] {
            let argv = vec![OsString::from(token)];
            let error = validate_agent_args(&argv).expect_err("unsupported agent");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            let message = error.to_string();
            assert!(message.contains("claude"));
            assert!(!message.contains(leaked));
            if !token.is_empty() {
                assert!(!message.contains(token));
            }
        }

        let error = validate_agent_args(&[]).expect_err("missing agent");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn prefers_stable_installation_only_when_inode_matches() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path();
        let home = root.join("home");
        fs::create_dir_all(home.join(".local/bin")).expect("synthetic home");
        let current = root.join("versioned");
        fake_executable(&current);
        let stable = home.join(".local/bin/puffkip");

        assert_eq!(preferred_puffkip(Some(&home), &current), current);

        let other = root.join("other");
        fake_executable(&other);
        symlink(&other, &stable).expect("mismatched stable link");
        assert_eq!(preferred_puffkip(Some(&home), &current), current);

        fs::remove_file(&stable).expect("remove mismatched link");
        symlink(&current, &stable).expect("matching stable link");
        assert_eq!(preferred_puffkip(Some(&home), &current), stable);

        assert_eq!(
            preferred_puffkip(Some(Path::new("relative")), &current),
            current
        );
        assert_eq!(preferred_puffkip(None, &current), current);
    }

    #[test]
    fn builds_local_hc_run_invocation_without_shell_or_remote() {
        let weird = OsString::from_vec(b"arg\xff".to_vec());
        let args = vec![
            OsString::from("claude"),
            OsString::from("two words"),
            OsString::from(""),
            weird.clone(),
        ];
        let puffkip = Path::new("/home/user/.local/bin/puffkip");
        let argv = hc_argv(
            true,
            Some("build name"),
            Some(Path::new("/work dir")),
            puffkip,
            &args,
        );
        let expected = vec![
            OsString::from("run"),
            OsString::from("--bg"),
            OsString::from("--name"),
            OsString::from("build name"),
            OsString::from("--cwd"),
            OsString::from("/work dir"),
            OsString::from("--"),
            OsString::from("/home/user/.local/bin/puffkip"),
            OsString::from("herdr"),
            OsString::from("exec"),
            OsString::from("--"),
            OsString::from("claude"),
            OsString::from("two words"),
            OsString::from(""),
            weird,
        ];
        assert_eq!(argv, expected);

        let minimal = hc_argv(false, None, None, puffkip, &args[..1]);
        assert_eq!(
            minimal,
            vec![
                OsString::from("run"),
                OsString::from("--"),
                OsString::from("/home/user/.local/bin/puffkip"),
                OsString::from("herdr"),
                OsString::from("exec"),
                OsString::from("--"),
                OsString::from("claude"),
            ]
        );
        for item in &argv {
            assert_ne!(item, &OsString::from("sh"));
            assert_ne!(item, &OsString::from("ssh"));
        }
    }

    #[test]
    fn run_rejects_unsupported_agent_before_launching() {
        let error = run_command(false, None, None, &[OsString::from("/bin/sh")])
            .expect_err("unsupported agent");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!error.to_string().contains("/bin/sh"));
    }

    #[test]
    fn resolves_local_hc_and_rejects_missing_non_executable_and_self() {
        let fixture = Fixture::new();
        let hc = fixture.executable(&fixture.agent_dir, "hc");
        let path = path_env(&[fixture.agent_dir.as_path()]);
        assert_eq!(
            lookup_on_path(OsStr::new("hc"), path.as_os_str(), None, &fixture.current)
                .expect("resolved local hc"),
            hc
        );

        let missing = lookup_on_path(
            OsStr::new("absent"),
            path.as_os_str(),
            None,
            &fixture.current,
        )
        .expect_err("missing local hc");
        assert_eq!(missing, LookupFailure::Missing);
        assert_eq!(
            lookup_error(missing, "local hc").kind(),
            io::ErrorKind::NotFound
        );

        fs::remove_file(&hc).expect("remove synthetic hc");
        symlink(&fixture.current, &hc).expect("self hc link");
        let recursive = lookup_on_path(OsStr::new("hc"), path.as_os_str(), None, &fixture.current)
            .expect_err("self local hc");
        assert_eq!(recursive, LookupFailure::Recursive);
        let message = lookup_error(recursive, "local hc").to_string();
        assert!(message.contains("recursive"));
        assert!(!message.contains(&fixture.root.display().to_string()));

        fs::remove_file(&hc).expect("remove self hc link");
        fs::write(&hc, b"synthetic non-executable").expect("write non-executable");
        set_mode(&hc, 0o644);
        let denied = lookup_on_path(OsStr::new("hc"), path.as_os_str(), None, &fixture.current)
            .expect_err("non-executable local hc");
        assert_eq!(denied, LookupFailure::NotExecutable);
        assert_eq!(
            lookup_error(denied, "local hc").kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn validates_standard_shim_symlinks_and_reports_missing_broken_and_self() {
        let fixture = Fixture::new();
        validate_shims(&fixture.managed, &fixture.current).expect("valid shims");
        let link = fixture.managed.join("docker");
        let root = fixture.root.display().to_string();

        fs::remove_file(&link).expect("remove docker shim");
        let error = validate_shims(&fixture.managed, &fixture.current).expect_err("missing shim");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let message = error.to_string();
        assert!(message.contains("missing managed shim link for docker"));
        assert!(!message.contains(&root));

        symlink(fixture.root.join("absent"), &link).expect("broken shim link");
        let error = validate_shims(&fixture.managed, &fixture.current).expect_err("broken shim");
        let message = error.to_string();
        assert!(message.contains("broken managed shim link for docker"));
        assert!(!message.contains(&root));

        fs::remove_file(&link).expect("remove broken link");
        symlink("docker", &link).expect("self loop shim link");
        let error = validate_shims(&fixture.managed, &fixture.current).expect_err("self loop shim");
        let message = error.to_string();
        assert!(message.contains("self-referential managed shim link for docker"));
        assert!(!message.contains(&root));

        fs::remove_file(&link).expect("remove self loop link");
        let other = fixture.executable(&fixture.tools, "other-puffkip");
        symlink(&other, &link).expect("wrong target shim link");
        let error = validate_shims(&fixture.managed, &fixture.current).expect_err("wrong target");
        let message = error.to_string();
        assert!(message.contains("does not point to the current executable"));
        assert!(message.contains("docker"));
        assert!(!message.contains(&root));

        fs::remove_file(&link).expect("remove wrong target link");
        fake_executable(&link);
        let error = validate_shims(&fixture.managed, &fixture.current).expect_err("regular file");
        let message = error.to_string();
        assert!(message.contains("not a symlink"));
        assert!(message.contains("docker"));
        assert!(!message.contains(&root));
    }

    #[test]
    fn validates_agent_and_real_pnpm_behind_path() {
        let fixture = Fixture::new();
        let claude = fixture.executable(&fixture.agent_dir, "claude");
        let pnpm = fixture.executable(&fixture.tools, "pnpm");
        let inherited = path_env(&[fixture.agent_dir.as_path(), fixture.tools.as_path()]);
        let argv = vec![OsString::from("claude"), OsString::from("--flag")];

        let validated = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect("valid execution");
        assert_eq!(validated.agent, "claude");

        let absolute = vec![
            claude.as_os_str().to_os_string(),
            OsString::from("two words"),
        ];
        let validated = validate_execution(
            &absolute,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect("absolute agent execution");
        assert_eq!(validated.agent, "claude");

        assert_eq!(
            validate_agent(
                "claude",
                OsStr::new("claude"),
                &fixture.managed,
                Some(inherited.as_os_str()),
                &fixture.current,
            )
            .expect("resolved bare agent"),
            claude
        );
        assert_eq!(
            validate_pnpm(
                &fixture.managed,
                Some(inherited.as_os_str()),
                &fixture.current,
            )
            .expect("resolved real pnpm"),
            pnpm
        );

        let claude_path = fixture.agent_dir.join("claude");
        fs::remove_file(&claude_path).expect("remove synthetic agent");
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("missing agent");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("agent executable"));
        assert!(
            !error
                .to_string()
                .contains(&fixture.root.display().to_string())
        );

        fs::write(&claude_path, b"synthetic non-executable").expect("write non-executable agent");
        set_mode(&claude_path, 0o644);
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("non-executable agent");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("not executable"));

        fs::remove_file(&claude_path).expect("remove non-executable agent");
        symlink(&fixture.current, &claude_path).expect("self agent link");
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("self agent");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("recursive"));

        fs::remove_file(&claude_path).expect("remove self agent link");
        fake_executable(&claude_path);

        let pnpm_path = fixture.tools.join("pnpm");
        fs::remove_file(&pnpm_path).expect("remove synthetic pnpm");
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("missing pnpm");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("real pnpm"));
        assert!(
            !error
                .to_string()
                .contains(&fixture.root.display().to_string())
        );

        let managed_only = path_env(&[fixture.managed.as_path(), fixture.agent_dir.as_path()]);
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(managed_only.as_os_str()),
            &fixture.current,
        )
        .expect_err("managed shim is not real pnpm");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);

        fs::write(&pnpm_path, b"synthetic non-executable").expect("write non-executable pnpm");
        set_mode(&pnpm_path, 0o644);
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("non-executable pnpm");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("not executable"));

        fs::remove_file(&pnpm_path).expect("remove non-executable pnpm");
        symlink(&fixture.current, &pnpm_path).expect("self pnpm link");
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("self pnpm");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("recursive"));
    }

    #[test]
    fn rejects_missing_non_executable_and_self_absolute_agents() {
        let fixture = Fixture::new();
        let inherited = path_env(&[fixture.tools.as_path()]);
        fixture.executable(&fixture.tools, "pnpm");
        let missing = fixture.root.join("missing/claude");
        let argv = vec![missing.clone().into_os_string()];
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("missing absolute agent");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            !error
                .to_string()
                .contains(&fixture.root.display().to_string())
        );

        let agent = fixture.agent_dir.join("claude");
        fs::write(&agent, b"synthetic non-executable").expect("write non-executable agent");
        set_mode(&agent, 0o644);
        let argv = vec![agent.clone().into_os_string()];
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("non-executable absolute agent");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            !error
                .to_string()
                .contains(&fixture.root.display().to_string())
        );

        fs::remove_file(&agent).expect("remove non-executable agent");
        symlink(&fixture.current, &agent).expect("self absolute agent");
        let error = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("self absolute agent");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        let message = error.to_string();
        assert!(message.contains("recursive"));
        assert!(!message.contains(&fixture.root.display().to_string()));
    }

    #[test]
    fn check_reports_inherited_effective_coverage_and_pnpm_without_leaks() {
        let fixture = Fixture::new();
        fixture.executable(&fixture.agent_dir, "claude");
        fixture.executable(&fixture.tools, "pnpm");
        let absolute_agent = fixture.agent_dir.join("claude");

        let inherited_path = path_env(&[fixture.agent_dir.as_path(), fixture.tools.as_path()]);
        let argv = vec![
            absolute_agent.clone().into_os_string(),
            OsString::from("--secret-token"),
        ];
        let report = check_in(
            &argv,
            &fixture.managed,
            Some(inherited_path.as_os_str()),
            &fixture.current,
        )
        .expect("check report");
        assert_eq!(report.agent, "claude");
        assert!(report.inherited.is_empty());
        assert_eq!(report.effective, shims::STANDARD.to_vec());
        assert!(report.pnpm);

        let json_output = render_report(&report, true);
        let value: serde_json::Value =
            serde_json::from_str(&json_output).expect("json check report");
        assert_eq!(value["agent"], "claude");
        assert_eq!(value["inherited"], serde_json::json!([]));
        assert_eq!(value["effective"], serde_json::json!(shims::STANDARD));
        assert_eq!(value["pnpm"], serde_json::Value::Bool(true));
        assert!(!json_output.contains("secret-token"));
        assert!(!json_output.contains(&fixture.root.display().to_string()));
        assert!(!json_output.contains(&fixture.managed.display().to_string()));

        let text = render_report(&report, false);
        assert!(text.contains("Inherited coverage: 0/7"));
        assert!(text.contains("Effective coverage: 7/7"));
        assert!(text.contains("Real pnpm: available"));
        assert!(!text.contains("secret-token"));
        assert!(!text.contains(&fixture.root.display().to_string()));

        let agent_only = vec![absolute_agent.clone().into_os_string()];
        let with_managed = path_env(&[
            fixture.managed.as_path(),
            fixture.tools.as_path(),
            fixture.agent_dir.as_path(),
        ]);
        let report = check_in(
            &agent_only,
            &fixture.managed,
            Some(with_managed.as_os_str()),
            &fixture.current,
        )
        .expect("check inherited coverage");
        assert_eq!(report.inherited, shims::STANDARD.to_vec());
        assert_eq!(report.effective, shims::STANDARD.to_vec());

        let real_tool_first = path_env(&[
            fixture.tools.as_path(),
            fixture.managed.as_path(),
            fixture.agent_dir.as_path(),
        ]);
        let report = check_in(
            &agent_only,
            &fixture.managed,
            Some(real_tool_first.as_os_str()),
            &fixture.current,
        )
        .expect("check partial coverage");
        assert!(!report.inherited.contains(&"pnpm"));
        assert!(report.inherited.contains(&"cargo"));
        assert_eq!(report.inherited.len(), shims::STANDARD.len() - 1);
        assert_eq!(report.effective, shims::STANDARD.to_vec());
    }

    #[test]
    fn check_validates_the_same_failures_without_launching() {
        let fixture = Fixture::new();
        fixture.executable(&fixture.agent_dir, "claude");
        let managed_and_agent = path_env(&[fixture.managed.as_path(), fixture.agent_dir.as_path()]);
        let argv = vec![OsString::from("claude")];

        let error = check_in(
            &argv,
            &fixture.managed,
            Some(managed_and_agent.as_os_str()),
            &fixture.current,
        )
        .expect_err("missing real pnpm");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("real pnpm"));
        assert!(
            !error
                .to_string()
                .contains(&fixture.root.display().to_string())
        );

        fs::remove_file(fixture.managed.join("tsc")).expect("remove tsc shim");
        let error = check_in(
            &argv,
            &fixture.managed,
            Some(managed_and_agent.as_os_str()),
            &fixture.current,
        )
        .expect_err("missing shim");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .contains("missing managed shim link for tsc")
        );
        assert!(
            !error
                .to_string()
                .contains(&fixture.root.display().to_string())
        );
    }
}
