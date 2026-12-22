//! Local Herdr terminal integration for agent launch coverage.
//!
//! `herdr run` replaces itself with a local `hc run` invocation whose command
//! validates the Herdr child environment and then executes the agent with the
//! managed shims first on `PATH`. No remote transport or shell is involved and
//! arguments are carried as `OsString` values.

use crate::{adapters, brand, origin, shims};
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
        /// Also report every installed shim, the real tools behind them and
        /// the covered ratio. The default output keeps its original shape.
        #[arg(long)]
        tools: bool,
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
        Command::Check { tools, argv } => check_command(&argv, json, tools),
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

/// Resolve both programs now. GUI launchers may inherit a different PATH.
/// The agent subcommand verifies managed links again on each invocation.
pub fn launcher(token: OsString, json: bool) -> io::Result<i32> {
    let current = current_executable()?;
    let managed = managed_directory()?;
    validate_shims(&managed, &current)?;
    let name = agent_name(&token)?;
    let agent = validate_agent(
        name,
        &token,
        &managed,
        env::var_os("PATH").as_deref(),
        &current,
    )?;
    let cli = env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".local/bin/puffkip"))
        .filter(|p| p.is_absolute() && adapters::same_executable(p, &current))
        .unwrap_or(current);
    let quote = |path: &Path| {
        path.to_str()
            .filter(|s| path.is_absolute() && !s.chars().any(char::is_control))
            .map(|s| format!("'{}'", s.replace('\'', "'\\''")))
            .ok_or_else(|| io::Error::other("expected an absolute printable executable path"))
    };
    let script = format!(
        "#!/bin/sh\nexec {} agent -- {} \"$@\"\n",
        quote(&cli)?,
        quote(&agent)?
    );
    if json {
        println!("{}", serde_json::json!({"agent":name,"script":script}));
    } else {
        io::stdout().write_all(script.as_bytes())?;
    }
    Ok(0)
}

fn exec_command(argv: Vec<OsString>) -> io::Result<i32> {
    let current = current_executable()?;
    let managed = managed_directory()?;
    let path_env = env::var_os("PATH");
    let valid = validate_execution(&argv, &managed, path_env.as_deref(), &current)?;
    shims::agent(argv, &valid.agent)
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

fn check_command(argv: &[OsString], json: bool, tools: bool) -> io::Result<i32> {
    let current = current_executable()?;
    let managed = managed_directory()?;
    let path_env = env::var_os("PATH");
    let report = check_in(argv, &managed, path_env.as_deref(), &current)?;
    let rendered = render_report(&report, json, tools);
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
        format!(
            "unsupported herdr agent; expected {} or another plain executable name, or an absolute path to one",
            origin::AGENTS.join(", ")
        ),
    )
}

/// Category recorded for the launched agent: the executable basename.
///
/// Known agents come from [`origin::CATALOG`]. Any other safe basename is
/// accepted too, so new agent CLIs launch without a release. Relative paths,
/// names with unsafe characters, Puffkip itself and the shimmed tools are
/// refused, and the offending token is never echoed.
fn agent_name(token: &OsStr) -> io::Result<&str> {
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
    std::str::from_utf8(name)
        .ok()
        .filter(|name| {
            origin::safe_agent(name) && *name != brand::SLUG && !shims::MANAGED.contains(name)
        })
        .ok_or_else(unsupported_agent)
}

fn validate_agent_args(argv: &[OsString]) -> io::Result<(&str, &OsStr)> {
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

pub(crate) fn validate_shims(managed: &Path, current: &Path) -> io::Result<()> {
    for &tool in shims::MANAGED {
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
    agent: &str,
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

fn shim_linked(managed: &Path, tool: &str) -> bool {
    fs::symlink_metadata(managed.join(tool)).is_ok()
}

/// Linked shims whose real tool exists on the inherited `PATH`.
///
/// No single tool is mandatory: a Rust-only host passes with `cargo`, a
/// JavaScript host with `pnpm`. At least one linked shim must have a real
/// tool behind it, otherwise the launcher would cover nothing.
fn real_tools(
    managed: &Path,
    path_env: Option<&OsStr>,
    current: &Path,
) -> io::Result<Vec<&'static str>> {
    let inherited = path_env.unwrap_or(OsStr::new(DEFAULT_PATH));
    let mut real = Vec::new();
    let mut denied = false;
    for &tool in shims::MANAGED {
        if !shim_linked(managed, tool) {
            continue;
        }
        match lookup_on_path(OsStr::new(tool), inherited, Some(managed), current) {
            Ok(_) => real.push(tool),
            Err(LookupFailure::Recursive) => {
                return Err(lookup_error(
                    LookupFailure::Recursive,
                    &format!("real {tool}"),
                ));
            }
            Err(LookupFailure::NotExecutable) => denied = true,
            Err(LookupFailure::Missing) => {}
        }
    }
    if real.is_empty() {
        let failure = if denied {
            LookupFailure::NotExecutable
        } else {
            LookupFailure::Missing
        };
        return Err(lookup_error(
            failure,
            "a real tool behind the managed shims",
        ));
    }
    Ok(real)
}

#[derive(Debug)]
struct Validated {
    agent: String,
    real: Vec<&'static str>,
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
    let real = real_tools(managed, path_env, current)?;
    Ok(Validated {
        agent: agent.to_owned(),
        real,
    })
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

/// Coverage of one linked shim on both sides of the launcher.
#[derive(Debug, PartialEq, Eq)]
struct ToolState {
    tool: &'static str,
    /// A real copy exists on `PATH` behind the shim.
    real: bool,
    inherited: bool,
    effective: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct CheckReport {
    agent: String,
    inherited: Vec<&'static str>,
    effective: Vec<&'static str>,
    pnpm: bool,
    /// One row per linked shim, in catalog order.
    tools: Vec<ToolState>,
}

impl CheckReport {
    /// Covered and total counts over the linked shims with a real tool.
    fn measured(&self, effective: bool) -> (usize, usize) {
        let real = self.tools.iter().filter(|state| state.real);
        let total = real.clone().count();
        let covered = real
            .filter(|state| {
                if effective {
                    state.effective
                } else {
                    state.inherited
                }
            })
            .count();
        (covered, total)
    }
}

fn coverage_status((covered, total): (usize, usize)) -> &'static str {
    if covered == total {
        "covered"
    } else if covered == 0 {
        "missing"
    } else {
        "partial"
    }
}

fn check_in(
    argv: &[OsString],
    managed: &Path,
    path_env: Option<&OsStr>,
    current: &Path,
) -> io::Result<CheckReport> {
    let validated = validate_execution(argv, managed, path_env, current)?;
    let inherited = path_env.unwrap_or(OsStr::new(DEFAULT_PATH));
    let effective = effective_path(managed, path_env)?;
    let tools: Vec<ToolState> = shims::MANAGED
        .iter()
        .copied()
        .filter(|tool| shim_linked(managed, tool))
        .map(|tool| ToolState {
            tool,
            real: validated.real.contains(&tool),
            inherited: tool_covered(tool, inherited, managed),
            effective: tool_covered(tool, effective.as_os_str(), managed),
        })
        .collect();
    // The original `inherited` and `effective` arrays stay limited to the
    // seven standard tools even when an extended profile links more shims.
    // Per-tool `--tools` output still covers every linked managed shim.
    let covered = |effective: bool| {
        tools
            .iter()
            .filter(|state| shims::STANDARD.contains(&state.tool))
            .filter(|state| {
                if effective {
                    state.effective
                } else {
                    state.inherited
                }
            })
            .map(|state| state.tool)
            .collect()
    };
    Ok(CheckReport {
        inherited: covered(false),
        effective: covered(true),
        pnpm: validated.real.contains(&"pnpm"),
        agent: validated.agent,
        tools,
    })
}

/// Render the check report. Without `detailed` the output is exactly the
/// original agent, inherited, effective and pnpm fields, which existing
/// consumers compare verbatim. `detailed` appends the per-tool picture.
fn render_report(report: &CheckReport, json: bool, detailed: bool) -> String {
    let inherited = report.measured(false);
    let effective = report.measured(true);
    let real: Vec<&str> = report
        .tools
        .iter()
        .filter(|state| state.real)
        .map(|state| state.tool)
        .collect();
    if json {
        let tools: Vec<_> = report
            .tools
            .iter()
            .map(|state| {
                serde_json::json!({
                    "tool": state.tool,
                    "real": state.real,
                    "inherited": state.inherited,
                    "effective": state.effective,
                })
            })
            .collect();
        let mut value = serde_json::json!({
            "agent": report.agent,
            "inherited": &report.inherited,
            "effective": &report.effective,
            "pnpm": report.pnpm,
        });
        if detailed {
            value["shims"] = report.tools.len().into();
            value["real"] = real.into();
            value["tools"] = tools.into();
            value["coverage"] = serde_json::json!({
                "inherited": {
                    "covered": inherited.0,
                    "total": inherited.1,
                    "status": coverage_status(inherited),
                },
                "effective": {
                    "covered": effective.0,
                    "total": effective.1,
                    "status": coverage_status(effective),
                },
            });
        }
        format!("{value}\n")
    } else {
        let list = |tools: &[&str]| {
            if tools.is_empty() {
                "none".to_string()
            } else {
                tools.join(", ")
            }
        };
        let mut text = format!(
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
        );
        if detailed {
            text.push_str(&format!(
                "Real tools: {}/{} ({})\nInstalled tool coverage: inherited {}/{} ({}), effective {}/{} ({})\n",
                real.len(),
                report.tools.len(),
                list(real.as_slice()),
                inherited.0,
                inherited.1,
                coverage_status(inherited),
                effective.0,
                effective.1,
                coverage_status(effective),
            ));
        }
        text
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
            Command::Check { tools, argv } => {
                assert!(!tools);
                assert_eq!(argv, vec![OsString::from("/opt/bin/codex")]);
            }
            _ => panic!("expected check"),
        }

        match parse(&["puffkip", "check", "--tools", "--", "omp"]) {
            Command::Check { tools, argv } => {
                assert!(tools);
                assert_eq!(argv, vec![OsString::from("omp")]);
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
            ("omp", "omp"),
            ("/opt/tools/omp", "omp"),
            // The catalog is open: other plain executable names launch too.
            ("aider", "aider"),
            ("goose-cli", "goose-cli"),
            ("/opt/tools/my_agent.v2", "my_agent.v2"),
        ] {
            let argv = vec![OsString::from(token), OsString::from("arg")];
            let (agent, first) = validate_agent_args(&argv).expect("valid agent");
            assert_eq!(agent, expected);
            assert_eq!(first, OsStr::new(token));
        }

        for agent in origin::AGENTS {
            assert_eq!(agent_name(OsStr::new(agent)).expect("catalog agent"), agent);
        }

        let leaked = "/secret/place/not an agent";
        let long = "a".repeat(origin::MAX_AGENT_NAME + 1);
        for token in [
            "",
            "npm",
            "cargo",
            "/usr/bin/docker",
            "puffkip",
            "/opt/bin/puffkip",
            "foo/claude",
            "./claude",
            "../claude",
            "/opt/..",
            "/",
            "-claude",
            ".claude",
            "two words",
            "tab\tname",
            "line\nbreak",
            "unknown",
            long.as_str(),
            leaked,
        ] {
            let argv = vec![OsString::from(token)];
            let error = validate_agent_args(&argv).expect_err("unsupported agent");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            let message = error.to_string();
            assert!(message.contains("claude"));
            assert!(message.contains("omp"));
            assert!(!message.contains(leaked));
            if !token.is_empty() {
                assert!(!message.contains(token), "{token:?}");
            }
        }
        let raw = OsString::from_vec(b"agent\xff".to_vec());
        assert!(validate_agent_args(&[raw]).is_err());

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
        let error = run_command(false, None, None, &[OsString::from("../bin/sh")])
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
        assert!(pnpm.is_file());
        assert_eq!(
            real_tools(
                &fixture.managed,
                Some(inherited.as_os_str()),
                &fixture.current,
            )
            .expect("resolved real pnpm"),
            vec!["pnpm"]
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
        .expect_err("no real tool");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .contains("real tool behind the managed shims")
        );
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
        .expect_err("managed shims are not real tools");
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

        let json_output = render_report(&report, true, false);
        let value: serde_json::Value =
            serde_json::from_str(&json_output).expect("json check report");
        // Without --tools the report keeps exactly its original four keys.
        assert_eq!(value.as_object().expect("report object").len(), 4);
        assert_eq!(value["agent"], "claude");
        assert_eq!(value["inherited"], serde_json::json!([]));
        assert_eq!(value["effective"], serde_json::json!(shims::STANDARD));
        assert_eq!(value["pnpm"], serde_json::Value::Bool(true));
        assert!(!json_output.contains("secret-token"));
        assert!(!json_output.contains(&fixture.root.display().to_string()));
        assert!(!json_output.contains(&fixture.managed.display().to_string()));

        let text = render_report(&report, false, false);
        assert_eq!(
            text,
            format!(
                "Agent: claude\nInherited coverage: 0/7 (none)\nEffective coverage: 7/7 ({})\nReal pnpm: available\n",
                shims::STANDARD.join(", ")
            )
        );
        let text = render_report(&report, false, true);
        let value: serde_json::Value =
            serde_json::from_str(&render_report(&report, true, true)).expect("detailed report");
        assert_eq!(value["agent"], "claude");
        assert_eq!(value["pnpm"], serde_json::Value::Bool(true));
        assert!(text.contains("Inherited coverage: 0/7"));
        assert!(text.contains("Effective coverage: 7/7"));
        assert!(text.contains("Real pnpm: available"));
        assert!(text.contains("Real tools: 1/7 (pnpm)"));
        assert!(
            text.contains(
                "Installed tool coverage: inherited 0/1 (missing), effective 1/1 (covered)"
            )
        );
        assert_eq!(value["shims"], 7);
        assert_eq!(value["real"], serde_json::json!(["pnpm"]));
        assert_eq!(value["tools"].as_array().expect("tool rows").len(), 7);
        assert_eq!(
            value["tools"][0],
            serde_json::json!({"tool":"pnpm","real":true,"inherited":false,"effective":true})
        );
        assert_eq!(
            value["coverage"],
            serde_json::json!({
                "inherited": {"covered": 0, "total": 1, "status": "missing"},
                "effective": {"covered": 1, "total": 1, "status": "covered"},
            })
        );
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
        .expect_err("no real tool");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .contains("real tool behind the managed shims")
        );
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

    #[test]
    fn launches_on_a_rust_only_host_without_pnpm() {
        let fixture = Fixture::new();
        fixture.executable(&fixture.agent_dir, "omp");
        fixture.executable(&fixture.tools, "cargo");
        let inherited = path_env(&[fixture.agent_dir.as_path(), fixture.tools.as_path()]);
        let argv = vec![OsString::from("omp")];
        let validated = validate_execution(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect("cargo alone verifies the launcher");
        assert_eq!(validated.agent, "omp");
        assert_eq!(validated.real, vec!["cargo"]);

        let report = check_in(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect("check without pnpm");
        assert!(!report.pnpm);
        assert_eq!(report.measured(false), (0, 1));
        assert_eq!(report.measured(true), (1, 1));
        let text = render_report(&report, false, true);
        assert!(text.contains("Agent: omp"));
        assert!(text.contains("Real pnpm: unavailable"));
        assert!(text.contains("Real tools: 1/7 (cargo)"));
    }

    #[test]
    fn check_reports_mixed_per_tool_coverage_with_optional_shims() {
        let fixture = Fixture::new();
        for tool in ["go", "npm"] {
            symlink(&fixture.current, fixture.managed.join(tool)).expect("optional shim");
        }
        let early = fixture.root.join("early bin");
        fs::create_dir_all(&early).expect("synthetic directory");
        fixture.executable(&fixture.agent_dir, "aider");
        fixture.executable(&early, "docker");
        for tool in ["cargo", "go", "yarn"] {
            fixture.executable(&fixture.tools, tool);
        }
        // docker is reached before the shims, cargo and go after them. yarn
        // has no linked shim and npm has no real tool, so neither is measured.
        // The default arrays remain limited to standard even though go and
        // npm are linked managed shims.
        let inherited = path_env(&[
            early.as_path(),
            fixture.managed.as_path(),
            fixture.tools.as_path(),
            fixture.agent_dir.as_path(),
        ]);
        let report = check_in(
            &[OsString::from("aider")],
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect("mixed check");
        assert_eq!(report.agent, "aider");
        assert_eq!(report.tools.len(), 9);
        assert!(report.tools.iter().all(|state| state.tool != "yarn"));
        assert_eq!(report.measured(false), (2, 3));
        assert_eq!(report.measured(true), (3, 3));
        assert_eq!(coverage_status(report.measured(false)), "partial");
        let expected_inherited: Vec<&str> = shims::STANDARD
            .iter()
            .copied()
            .filter(|tool| *tool != "docker")
            .collect();
        assert_eq!(report.inherited, expected_inherited);
        assert_eq!(report.effective, shims::STANDARD.to_vec());
        assert!(!report.inherited.contains(&"go"));
        assert!(!report.inherited.contains(&"npm"));
        assert!(!report.effective.contains(&"go"));
        assert!(!report.effective.contains(&"npm"));
        assert!(report.effective.contains(&"docker"));

        let text = render_report(&report, false, true);
        assert!(text.contains("Inherited coverage: 6/7"));
        assert!(text.contains("Effective coverage: 7/7"));
        assert!(text.contains("Real tools: 3/9 (cargo, docker, go)"));
        assert!(
            text.contains(
                "Installed tool coverage: inherited 2/3 (partial), effective 3/3 (covered)"
            )
        );
        let value: serde_json::Value =
            serde_json::from_str(&render_report(&report, true, true)).expect("json check report");
        assert_eq!(value["inherited"], serde_json::json!(expected_inherited));
        assert_eq!(value["effective"], serde_json::json!(shims::STANDARD));
        assert_eq!(value["coverage"]["inherited"]["status"], "partial");
        assert_eq!(value["real"], serde_json::json!(["cargo", "docker", "go"]));
        assert!(!text.contains(&fixture.root.display().to_string()));

        // A self link in place of a real tool is still refused as recursion.
        fs::remove_file(fixture.tools.join("go")).expect("remove real go");
        symlink(&fixture.current, fixture.tools.join("go")).expect("self go link");
        let error = check_in(
            &[OsString::from("aider")],
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect_err("self go");
        assert!(error.to_string().contains("recursive"));
        assert!(error.to_string().contains("real go"));
    }

    #[test]
    fn default_check_arrays_stay_standard_with_extended_profile_while_tools_lists_managed() {
        let fixture = Fixture::new();
        for &tool in shims::MANAGED {
            if !shims::STANDARD.contains(&tool) {
                symlink(&fixture.current, fixture.managed.join(tool)).expect("extended shim");
            }
            fixture.executable(&fixture.tools, tool);
        }
        fixture.executable(&fixture.agent_dir, "omp");
        let argv = vec![OsString::from("omp")];

        let inherited = path_env(&[fixture.agent_dir.as_path(), fixture.tools.as_path()]);
        let report = check_in(
            &argv,
            &fixture.managed,
            Some(inherited.as_os_str()),
            &fixture.current,
        )
        .expect("extended check");
        assert_eq!(report.tools.len(), shims::MANAGED.len());
        assert_eq!(report.measured(false), (0, shims::MANAGED.len()));
        assert_eq!(
            report.measured(true),
            (shims::MANAGED.len(), shims::MANAGED.len())
        );
        assert!(report.inherited.is_empty());
        assert_eq!(report.effective, shims::STANDARD.to_vec());

        let json_output = render_report(&report, true, false);
        let value: serde_json::Value =
            serde_json::from_str(&json_output).expect("json check report");
        assert_eq!(value.as_object().expect("report object").len(), 4);
        assert_eq!(value["agent"], "omp");
        assert_eq!(value["inherited"], serde_json::json!([]));
        assert_eq!(value["effective"], serde_json::json!(shims::STANDARD));
        assert_eq!(value["pnpm"], serde_json::Value::Bool(true));

        let default_text = render_report(&report, false, false);
        assert_eq!(
            default_text,
            format!(
                "Agent: omp\nInherited coverage: 0/7 (none)\nEffective coverage: 7/7 ({})\nReal pnpm: available\n",
                shims::STANDARD.join(", ")
            )
        );

        let detailed: serde_json::Value =
            serde_json::from_str(&render_report(&report, true, true)).expect("detailed report");
        assert_eq!(detailed["agent"], "omp");
        assert_eq!(detailed["inherited"], serde_json::json!([]));
        assert_eq!(detailed["effective"], serde_json::json!(shims::STANDARD));
        assert_eq!(detailed["shims"], shims::MANAGED.len());
        assert_eq!(detailed["real"], serde_json::json!(shims::MANAGED));
        assert_eq!(
            detailed["tools"].as_array().expect("tool rows").len(),
            shims::MANAGED.len()
        );
        assert_eq!(
            detailed["tools"][shims::STANDARD.len()],
            serde_json::json!({"tool":"node","real":true,"inherited":false,"effective":true})
        );
        assert_eq!(
            detailed["coverage"],
            serde_json::json!({
                "inherited": {"covered": 0, "total": shims::MANAGED.len(), "status": "missing"},
                "effective": {"covered": shims::MANAGED.len(), "total": shims::MANAGED.len(), "status": "covered"},
            })
        );

        let detailed_text = render_report(&report, false, true);
        let n = shims::MANAGED.len();
        assert!(detailed_text.contains("Inherited coverage: 0/7"));
        assert!(detailed_text.contains("Effective coverage: 7/7"));
        assert!(detailed_text.contains(&format!(
            "Real tools: {n}/{n} ({})",
            shims::MANAGED.join(", ")
        )));
        assert!(detailed_text.contains(&format!(
            "Installed tool coverage: inherited 0/{n} (missing), effective {n}/{n} (covered)"
        )));

        // Even when every extended shim wins on inherited PATH, the legacy
        // arrays and default counts stay limited to the seven standard tools.
        let managed_first = path_env(&[
            fixture.managed.as_path(),
            fixture.tools.as_path(),
            fixture.agent_dir.as_path(),
        ]);
        let report = check_in(
            &argv,
            &fixture.managed,
            Some(managed_first.as_os_str()),
            &fixture.current,
        )
        .expect("managed-first extended check");
        assert_eq!(report.inherited, shims::STANDARD.to_vec());
        assert_eq!(report.effective, shims::STANDARD.to_vec());
        assert_eq!(
            report.measured(false),
            (shims::MANAGED.len(), shims::MANAGED.len())
        );
        let text = render_report(&report, false, true);
        assert_eq!(text.lines().next().expect("agent line"), "Agent: omp");
        assert!(text.contains(&format!(
            "Inherited coverage: 7/7 ({})",
            shims::STANDARD.join(", ")
        )));
        assert!(text.contains(&format!(
            "Effective coverage: 7/7 ({})",
            shims::STANDARD.join(", ")
        )));
        let detailed: serde_json::Value =
            serde_json::from_str(&render_report(&report, true, true)).expect("detailed report");
        assert_eq!(detailed["inherited"], serde_json::json!(shims::STANDARD));
        assert_eq!(detailed["effective"], serde_json::json!(shims::STANDARD));
        assert_eq!(
            detailed["coverage"]["inherited"],
            serde_json::json!({"covered": shims::MANAGED.len(), "total": shims::MANAGED.len(), "status": "covered"})
        );
    }
}
