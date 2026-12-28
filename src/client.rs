//! Local CLI client for the Puffkip daemon.
//!
//! Only job metadata, never argv, environment or output, is sent to the
//! daemon. A scheduled command keeps one authenticated connection from
//! submission through the final `Finish` acknowledgement so that a grant can
//! never be executed twice.

use crate::calibration::{Mode, Observation, Profile};
use crate::identity::Identity;
use crate::ipc;
use crate::protocol::{Job, Phase, Reply, Request, Response};
use clap::Subcommand;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
#[cfg(test)]
const COMMAND_MIB: u64 = 5120;
#[cfg(test)]
const BUILD_MIB: u64 = 6144;
const SPAWN_FAILURE_CODE: i32 = 127;
const EX_TEMPFAIL: i32 = 75;
const MAX_ID_BYTES: usize = 64;
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const BIND_TIMEOUT: Duration = Duration::from_secs(2);
/// A live scheduler on a busy disk can take seconds to answer a burst of
/// submissions. Waiting costs less than running the build outside the queue.
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Client subcommands. The binary supplies the global `--json` flag and
/// flattens this enum into its top-level command.
#[derive(Debug, Subcommand)]
pub enum ClientCommand {
    /// Inspect or enable local pressure, external build and retry protection.
    #[command(subcommand)]
    Prevention(crate::prevention::Command),
    /// Inspect, control or clear private sampled tree history.
    #[command(subcommand)]
    Learning(crate::learning::Command),
    /// Compare a host estimate with the fixed reservation, without launching.
    Estimate {
        #[arg(value_enum)]
        profile: Profile,
        #[arg(long, value_enum)]
        mode: Mode,
    },
    /// Submit a command to the local scheduler.
    Run {
        /// Label a successful Cargo or rustc run for dry-run estimates.
        #[arg(long, value_enum)]
        mode: Option<Mode>,
        /// Optional job id (alphanumeric, dash or underscore, 1..64 bytes).
        #[arg(long, value_parser = parse_job_id)]
        id: Option<String>,
        /// Use the standard build estimate for an unrecognized command.
        #[arg(long, conflicts_with = "mib")]
        heavy: bool,
        /// Explicit reservation size in MiB instead of estimating from argv.
        #[arg(long)]
        mib: Option<u64>,
        /// Opt in to verified Linux systemd user scope limits; fail closed if unavailable.
        #[arg(long)]
        scope: bool,
        /// Run directly, with a notice, when the local scheduler cannot be reached.
        #[arg(long, conflicts_with_all = ["scope", "heavy"])]
        agent: bool,
        /// Command and arguments, supplied after `--`.
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
    /// Show the admission decision for a command without running it.
    Plan {
        #[arg(long, value_enum)]
        mode: Option<Mode>,
        /// Use the standard build estimate for an unrecognized command.
        #[arg(long, conflicts_with = "mib")]
        heavy: bool,
        /// Explicit reservation size in MiB instead of estimating from argv.
        #[arg(long)]
        mib: Option<u64>,
        /// Command and arguments, supplied after `--`.
        #[arg(last = true, required_unless_present = "mib")]
        argv: Vec<OsString>,
    },
    /// Report scheduler diagnostics and degraded measurement state.
    Doctor {
        /// Preview repairs to managed integrations.
        #[arg(long)]
        fix: bool,
        #[arg(long, requires = "fix", conflicts_with = "dry_run")]
        yes: bool,
        #[arg(long, requires = "fix")]
        dry_run: bool,
    },
    /// Explain the state and decision history of one job.
    Why {
        /// Request ID or ticket number.
        #[arg(value_parser = parse_job_id)]
        id: String,
    },
    /// Report queue, active jobs and drain state.
    Status(crate::views::Filters),
    /// Poll one job until it reaches a terminal phase.
    Wait {
        /// Request ID or ticket number.
        #[arg(value_parser = parse_job_id)]
        id: String,
    },
    /// Stop granting queued work while allowing active jobs to finish.
    Drain,
    /// Resume granting queued work.
    Resume,
    /// Request cancellation of one job.
    Cancel {
        /// Request ID or ticket number.
        #[arg(value_parser = parse_job_id)]
        id: String,
    },
    /// Recover an uncertain job after its process group was verified stopped.
    Recover {
        #[arg(value_parser = parse_job_id)]
        id: String,
        /// Stable ticket of the job being recovered.
        #[arg(long)]
        ticket: u64,
        /// Confirm that the job's processes were verified stopped.
        #[arg(long)]
        verified_stopped: bool,
    },
}

/// Execute one client subcommand and return the process exit status.
///
/// Control responses are written to stdout in human or JSON form with the
/// daemon host always included. `run` keeps stdout and stderr free of client
/// protocol frames. An optional duplicate advisory uses stderr before launch.
pub fn execute(mut command: ClientCommand, json: bool) -> io::Result<i32> {
    if let ClientCommand::Run { argv, .. } | ClientCommand::Plan { argv, .. } = &mut command {
        crate::shims::resolve_explicit(argv)?;
    }
    if let ClientCommand::Learning(crate::learning::Command::Explain {
        profile,
        project,
        family,
    }) = &mut command
    {
        let cwd = std::env::current_dir().ok();
        *project = cwd
            .as_deref()
            .and_then(|p| crate::dependencies::generation(p, crate::database::key(p).ok()?).ok());
        *family = cwd
            .as_deref()
            .zip(usual_command(*profile))
            .and_then(|(path, command)| family_key(path, command));
        *project = project.map(|id| profile.command_key(id, usual_command(*profile)));
    }
    let mode = match &command {
        ClientCommand::Run { mode, .. } | ClientCommand::Plan { mode, .. } => *mode,
        _ => None,
    };
    let explicit = matches!(&command, ClientCommand::Run { mib: Some(_), .. });
    execute_with(
        command,
        json,
        &SystemEnvironment(mode, explicit),
        launch_command,
        || Ok(crate::runtime::existing_directory()?.join("socket")),
    )
}

fn execute_with<E, F, S>(
    command: ClientCommand,
    json: bool,
    env: &E,
    launch: F,
    socket_path: S,
) -> io::Result<i32>
where
    E: ExecutionEnvironment + ?Sized,
    F: FnOnce(&[OsString]) -> io::Result<i32>,
    S: FnOnce() -> io::Result<PathBuf>,
{
    match command {
        ClientCommand::Prevention(cmd) => control(&socket_path()?, Request::Prevention(cmd), json),
        ClientCommand::Learning(cmd) => control(&socket_path()?, Request::Learning(cmd), json),
        ClientCommand::Estimate { profile, mode } => {
            control(&socket_path()?, Request::Estimate { profile, mode }, json)
        }
        ClientCommand::Run {
            heavy,
            mode: _,
            id,
            mib,
            scope,
            agent,
            argv,
        } => {
            if argv.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "run requires a command after --",
                ));
            }
            let id = match id {
                Some(id) => {
                    ensure_job_id(&id)?;
                    Some(id)
                }
                None => None,
            };
            if agent && mib.is_none() && is_small_run(&argv) {
                return launch(&argv);
            }
            let bytes = requested_bytes(mib, &argv, heavy)?;
            if bytes == 0 {
                if scope {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "run --scope requires a positive reservation size",
                    ));
                }
                // Ordinary commands bypass the scheduler before touching the
                // runtime directory, generating an id or opening a socket.
                return launch(&argv);
            }
            let id = match id {
                Some(id) => id,
                None => random_job_id()?,
            };
            let daemon_down = env.daemon_down();
            let socket = match socket_path() {
                Err(e) if bypass(&e, scope, agent, daemon_down.as_deref()) => {
                    return launch(&argv);
                }
                result => result?,
            };
            run_job(
                &socket,
                &id,
                bytes,
                &argv,
                Launch { scope, agent },
                env,
                launch,
            )
        }
        ClientCommand::Plan {
            heavy, mib, argv, ..
        } => {
            if mib.is_none() && argv.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "plan requires --mib N or a command after --",
                ));
            }
            let bytes = requested_bytes(mib, &argv, heavy)?;
            let socket = socket_path()?;
            let response = single(
                &socket,
                Request::Plan {
                    key: crate::prevention::key(&argv, env.mode()),
                    bytes,
                    hint: hint(&argv, env.mode(), mib.is_some()),
                },
            )?;
            print_response(&response, json)?;
            Ok(response_exit_code(&response.result))
        }
        ClientCommand::Doctor { .. } => control(&socket_path()?, Request::Doctor, json),
        ClientCommand::Status(f) if f == Default::default() => {
            control(&socket_path()?, Request::Status, json)
        }
        ClientCommand::Status(f) => crate::views::cli(f, None, json),
        ClientCommand::Drain => control(&socket_path()?, Request::Drain, json),
        ClientCommand::Resume => control(&socket_path()?, Request::Resume, json),
        ClientCommand::Why { id } => {
            ensure_job_id(&id)?;
            let socket = socket_path()?;
            let response = single(&socket, Request::Why { id: id.clone() })?;
            if let Reply::Job { job, .. } = &response.result {
                validate_named_job(job, &id)?;
            }
            print_response(&response, json)?;
            Ok(response_exit_code(&response.result))
        }
        ClientCommand::Cancel { id } => {
            ensure_job_id(&id)?;
            control(&socket_path()?, Request::Cancel { id }, json)
        }
        ClientCommand::Recover {
            id,
            ticket,
            verified_stopped,
        } => {
            ensure_job_id(&id)?;
            let socket = socket_path()?;
            let response = single(
                &socket,
                Request::Recover {
                    id: id.clone(),
                    ticket,
                    verified_stopped,
                },
            )?;
            if let Reply::Job { job, .. } = &response.result {
                validate_job_identity(job, &id)?;
            }
            print_response(&response, json)?;
            Ok(response_exit_code(&response.result))
        }
        ClientCommand::Wait { id } => {
            let socket = socket_path()?;
            let (response, code) = wait_for_terminal(&socket, &id)?;
            print_response(&response, json)?;
            Ok(code)
        }
    }
}

fn is_small_run(argv: &[OsString]) -> bool {
    let inner = crate::launchers::inner(argv);
    let Some((tool, args)) = inner.split_first() else {
        return false;
    };
    let Some(tool) = Path::new(tool).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    crate::adapters::small(tool, args)
}

fn parse_job_id(value: &str) -> Result<String, String> {
    if is_valid_job_id(value) {
        Ok(value.to_owned())
    } else {
        Err("job id must be 1..=64 characters of ASCII alphanumeric, dash or underscore".to_owned())
    }
}

fn is_valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn ensure_job_id(id: &str) -> io::Result<()> {
    if is_valid_job_id(id) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "job id must be 1..=64 characters of ASCII alphanumeric, dash or underscore",
        ))
    }
}

pub(crate) fn random_job_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    let mut random = std::fs::File::open("/dev/urandom")?;
    random.read_exact(&mut bytes)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(id)
}

fn hint(argv: &[OsString], mode: Option<Mode>, explicit: bool) -> Option<crate::learning::Hint> {
    let project = std::env::current_dir()
        .ok()
        .and_then(|p| crate::database::key(&p).ok());
    let Some(profile) = command_profile(argv) else {
        // Only an opt-in heavy run or an explicit size can submit unknown work.
        // Keep its estimate out of learned profiles. Explicit sizes remain strict.
        return Some(crate::learning::Hint {
            project,
            root: None,
            explicit,
            unclassified: true,
            family: None,
            bounded: false,
            work: crate::learning::Work::Build,
        });
    };
    let inner = crate::launchers::inner(argv);
    let script = crate::javascript::script_label(
        Path::new(inner.first()?).file_name()?.to_str()?,
        &inner[1..],
    );
    let mut hint = crate::learning::Hint::classify(profile, mode, script, explicit);
    hint.root = project;
    let cwd = std::env::current_dir().ok();
    let generation = project
        .zip(cwd.as_deref())
        .and_then(|(stable, path)| crate::dependencies::generation(path, stable).ok());
    let tool = Path::new(inner.first()?).file_name()?.to_str()?;
    let bounded = crate::javascript::bounded(tool, &inner[1..]);
    let command = standard_command(argv, bounded);
    let family = cwd
        .as_deref()
        .zip(command.as_deref())
        .and_then(|(path, command)| family_key(path, command));
    Some(hint.keyed(generation, family, command.as_deref(), bounded))
}

/// The name of this package's standard workload, when a command is one. It is
/// part of the shared key, so evidence only stands for the same command in
/// another worktree. Every argument has to be known: a filter, a target or an
/// option that changes the size keeps the run in its own project. An unknown
/// argument costs a discount, never memory.
fn standard_command(argv: &[OsString], bounded: bool) -> Option<String> {
    const SCRIPTS: [&str; 6] = ["build", "check", "lint", "test", "type-check", "typecheck"];
    // Cargo is left out: a warm target directory says nothing about a cold one.
    const TOOLS: [&[&str]; 4] = [
        &["next", "build"],
        &["tsc"],
        &["vite", "build"],
        &["vitest", "run"],
    ];
    const FLAGS: [&str; 13] = [
        "--",
        "--if-present",
        "--no-color",
        "--noEmit",
        "--passWithNoTests",
        "--pretty",
        "--quiet",
        "--reporter",
        "--run",
        "--silent",
        "--yes",
        "-s",
        "-y",
    ];
    // Their files and single worker are already verified, one by one.
    const BOUNDED: [&str; 4] = ["--bail", "--globals", "--maxWorkers", "--minWorkers"];
    let inner = crate::launchers::inner(argv);
    let (launcher, _) = argv.split_at(argv.len() - inner.len());
    // `timeout 300` and the like. The program's own path is not a target.
    let duration = |arg: &OsString| {
        arg.to_str().is_some_and(|text| {
            text.starts_with(|c: char| c.is_ascii_digit()) && !text.contains('/')
        })
    };
    if !launcher.iter().skip(1).all(duration) {
        return None;
    }
    if !bounded && let Some(name) = partial_vitest(inner) {
        return Some(name);
    }
    let (program, args) = inner.split_first()?;
    let mut words = vec![Path::new(program).file_name()?.to_str()?];
    for arg in args {
        let text = arg.to_str()?;
        if !text.starts_with('-') {
            words.push(text);
            continue;
        }
        let name = text.split('=').next()?;
        let known = FLAGS.contains(&name) || (bounded && BOUNDED.contains(&name));
        if !known {
            return None;
        }
    }
    if bounded {
        let climbs = |word: &&str| {
            Path::new(word)
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        };
        return (!words.iter().any(climbs)).then(|| "bounded vitest".to_owned());
    }
    let mut rest = words.as_slice();
    let runner = matches!(rest[0], "npm" | "npx" | "pnpm" | "yarn");
    if runner {
        rest = &rest[1..];
        if matches!(rest.first(), Some(&("exec" | "run" | "x"))) {
            rest = &rest[1..];
        }
    }
    let script = runner && rest.len() == 1 && SCRIPTS.contains(&rest[0]);
    (script || TOOLS.contains(&rest)).then(|| rest.join(" "))
}

/// The shared name of a Vitest run limited to some paths, whichever they are.
///
/// Worktrees rarely repeat the same paths, so these runs share one series per
/// package and worker limit, apart from whole suites. Its largest peak protects
/// all of them. Every path has to narrow the run: one directory name such as
/// `packages` can match the whole suite. An option that might take the next
/// argument as its value would too, so only options with `=` or without a value
/// are accepted.
fn partial_vitest(inner: &[OsString]) -> Option<String> {
    let mut words = Vec::with_capacity(inner.len());
    for arg in inner {
        words.push(arg.to_str()?);
    }
    let (program, mut rest) = words.split_first()?;
    let tool = Path::new(program).file_name()?.to_str()?;
    if matches!(tool, "npx" | "pnpm" | "yarn") {
        if tool != "npx" && rest.first() == Some(&"exec") {
            rest = &rest[1..];
        }
        rest = rest.strip_prefix(&["vitest"])?;
    } else if tool != "vitest" {
        return None;
    }
    let mut workers = Vec::new();
    let mut paths = 0;
    for &arg in rest.strip_prefix(&["run"])? {
        if !arg.starts_with('-') {
            if !narrows(arg) {
                return None;
            }
            paths += 1;
            continue;
        }
        match arg.split_once('=') {
            Some(("--maxWorkers" | "--minWorkers", value)) => {
                let digits = value.strip_suffix('%').unwrap_or(value);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                workers.push(arg);
            }
            Some(("--bail" | "--globals" | "--passWithNoTests" | "--reporter", _)) => {}
            None if matches!(
                arg,
                "--globals" | "--no-color" | "--passWithNoTests" | "--run"
            ) => {}
            _ => return None,
        }
    }
    workers.sort_unstable();
    workers.insert(0, "partial vitest");
    (paths > 0).then(|| workers.join(" "))
}

/// Whether a Vitest filter is a test file or lies below a second directory
/// level of this package.
fn narrows(filter: &str) -> bool {
    use std::path::Component;
    if filter.contains(['*', '?', '[', '{', '!']) {
        return false;
    }
    let mut depth = 0;
    for part in Path::new(filter).components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return false,
        }
    }
    // `.test.` alone matches every test file.
    let named = [".test.", ".spec."]
        .iter()
        .any(|mark| filter.find(mark).is_some_and(|at| at > 0));
    depth >= 2 || (depth == 1 && named && !filter.starts_with("./."))
}

fn family_key(path: &Path, command: &str) -> Option<[u8; 32]> {
    crate::dependencies::family(path, command, &crate::database::salt().ok()?)
}

/// The command `learning explain` describes for a workload.
const fn usual_command(work: crate::learning::Work) -> Option<&'static str> {
    use crate::learning::Work;
    match work {
        Work::Typecheck => Some("typecheck"),
        Work::Lint => Some("lint"),
        Work::Test => Some("test"),
        Work::Build => Some("build"),
        Work::Vite => Some("vite build"),
        Work::Vitest => Some("vitest run"),
        Work::Cargo | Work::CargoCold | Work::CargoIncremental | Work::Rustc | Work::Docker => None,
    }
}

fn command_profile(argv: &[OsString]) -> Option<Profile> {
    let argv = crate::launchers::inner(argv);
    let name = Path::new(argv.first()?).file_name()?.to_str()?;
    // Preserve explicit R6 run/plan reservations for custom Rust subcommands.
    match name {
        "cargo" => Some(Profile::Cargo),
        "rustc" => Some(Profile::Rustc),
        _ => crate::adapters::profile_here(name, &argv[1..]),
    }
}

fn is_external_build(argv: &[OsString]) -> bool {
    command_profile(argv) == Some(Profile::Docker)
}

fn estimate_bytes(argv: &[OsString]) -> u64 {
    let Some(profile) = command_profile(argv) else {
        return 0;
    };
    let fixed = crate::calibration::fixed_bytes(profile);
    if profile == Profile::Docker {
        crate::docker_vm::reservation(&crate::launchers::inner(argv)[1..], fixed)
    } else {
        fixed
    }
}

fn requested_bytes(mib: Option<u64>, argv: &[OsString], heavy: bool) -> io::Result<u64> {
    match mib {
        Some(value) => value.checked_mul(MIB).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested MiB value overflows bytes",
            )
        }),
        None => match estimate_bytes(argv) {
            0 if heavy => Ok(crate::calibration::fixed_bytes(Profile::Build)),
            bytes => Ok(bytes),
        },
    }
}

fn max_wait_from(value: Option<OsString>) -> io::Result<Option<Duration>> {
    value
        .map(|v| {
            v.to_str()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_secs)
                .ok_or_else(|| io::Error::other("PUFFKIP_MAX_WAIT_SECS requires whole seconds"))
        })
        .transpose()
}

fn single(path: &Path, request: Request) -> io::Result<Response> {
    ipc::exchange_timeout(path, &request, Duration::from_secs(5))
}

fn control(path: &Path, request: Request, json: bool) -> io::Result<i32> {
    let response = single(path, request)?;
    print_response(&response, json)?;
    Ok(response_exit_code(&response.result))
}

fn response_exit_code(reply: &Reply) -> i32 {
    match reply {
        Reply::Error(_) => 1,
        _ => 0,
    }
}

fn is_terminal(phase: &Phase) -> bool {
    matches!(
        phase,
        Phase::Finished(_) | Phase::Cancelled | Phase::Rejected
    )
}

fn phase_exit_code(phase: &Phase) -> i32 {
    match phase {
        Phase::Finished(code) => *code,
        Phase::Queued | Phase::Running | Phase::Uncertain | Phase::Cancelled | Phase::Rejected => 1,
    }
}

fn wait_for_terminal(path: &Path, id: &str) -> io::Result<(Response, i32)> {
    wait_until_terminal(path, id, WAIT_POLL_INTERVAL)
}

fn wait_until_terminal(
    path: &Path,
    id: &str,
    poll_interval: Duration,
) -> io::Result<(Response, i32)> {
    ensure_job_id(id)?;
    let mut host = None;
    // A ticket is resolved once. Later polls follow the request it named.
    let mut id = id.to_owned();
    loop {
        let response = single(path, Request::Why { id: id.clone() })?;
        record_host(&mut host, &response.host)?;
        let terminal_code = match &response.result {
            Reply::Job { job, .. } => {
                validate_named_job(job, &id)?;
                id.clone_from(&job.id);
                if is_terminal(&job.phase) {
                    Some(phase_exit_code(&job.phase))
                } else {
                    None
                }
            }
            Reply::Error(_) => Some(1),
            _ => return Err(protocol_error("expected Job or Error in response to Why")),
        };
        if let Some(code) = terminal_code {
            return Ok((response, code));
        }
        thread::sleep(poll_interval);
    }
}

fn validate_job_identity(job: &Job, expected_id: &str) -> io::Result<()> {
    if job.id == expected_id {
        Ok(())
    } else {
        Err(protocol_error(format!(
            "job id {} does not match expected {expected_id}",
            job.id
        )))
    }
}

/// Accept the request named by `name`, which is an ID or a ticket.
fn validate_named_job(job: &Job, name: &str) -> io::Result<()> {
    if name.parse() == Ok(job.ticket) {
        Ok(())
    } else {
        validate_job_identity(job, name)
    }
}

fn validate_run_job(
    job: &Job,
    expected_id: &str,
    expected_bytes: u64,
    expected_phase: &Phase,
) -> io::Result<()> {
    validate_job_identity(job, expected_id)?;
    if job.bytes != expected_bytes {
        return Err(protocol_error(format!(
            "job {} reported {} bytes, expected {expected_bytes}",
            job.id, job.bytes
        )));
    }
    if &job.phase != expected_phase {
        return Err(protocol_error(format!(
            "job {} reported phase {:?}, expected {expected_phase:?}",
            job.id, job.phase
        )));
    }
    Ok(())
}

fn terminal_job_code(job: &Job, expected_id: &str) -> io::Result<i32> {
    validate_job_identity(job, expected_id)?;
    Ok(phase_exit_code(&job.phase))
}

fn finish_job(connection: &mut Connection, id: &str, ticket: u64, code: i32) -> io::Result<()> {
    let response = connection.exchange(Request::Finish {
        id: id.to_owned(),
        ticket,
        code,
    })?;
    match response.result {
        Reply::Ok => Ok(()),
        Reply::Error(message) => Err(io::Error::other(message)),
        _ => Err(protocol_error("expected Ok in response to Finish")),
    }
}

trait GatedChild {
    fn pid(&self) -> u32;
    fn start(self: Box<Self>) -> io::Result<Box<dyn RunningChild>>;
}

trait RunningChild {
    fn peak_bytes(&self) -> Option<u64> {
        None
    }
    fn wait_main(&mut self) -> io::Result<i32>;
}

trait ScopeHandle {
    fn oom_killed(&self) -> io::Result<bool>;
    fn populated(&self) -> io::Result<bool>;
}

trait ExecutionEnvironment {
    fn explicit(&self) -> bool {
        true
    }
    fn mode(&self) -> Option<Mode> {
        None
    }
    fn attribution(&self) -> Option<crate::integration::Attribution> {
        None
    }
    fn daemon_down(&self) -> Option<String> {
        None
    }
    fn max_wait(&self) -> io::Result<Option<Duration>> {
        Ok(None)
    }
    fn prepare(&self, argv: &[OsString]) -> io::Result<Box<dyn GatedChild>>;
    fn inspect(&self, pid: u32) -> io::Result<Option<Identity>>;
    fn attach_scope(&self, pid: u32, bytes: u64) -> io::Result<Box<dyn ScopeHandle>>;
    fn group_alive(&self, identity: &Identity) -> io::Result<bool>;
    fn sleep(&self, duration: Duration);
}

struct SystemEnvironment(Option<Mode>, bool);

struct SystemGated(Option<crate::runner::Gated>);

impl GatedChild for SystemGated {
    fn pid(&self) -> u32 {
        self.0.as_ref().map_or(0, |gated| gated.pid())
    }

    fn start(self: Box<Self>) -> io::Result<Box<dyn RunningChild>> {
        let mut this = self;
        let gated = this
            .0
            .take()
            .ok_or_else(|| io::Error::other("gated child already started"))?;
        Ok(Box::new(SystemRunning(gated.start()?)))
    }
}

struct SystemRunning(crate::runner::Running);

impl RunningChild for SystemRunning {
    fn peak_bytes(&self) -> Option<u64> {
        self.0.peak_bytes()
    }
    fn wait_main(&mut self) -> io::Result<i32> {
        self.0.wait_main()
    }
}

struct SystemScope(crate::scope::Scope);

impl ScopeHandle for SystemScope {
    fn oom_killed(&self) -> io::Result<bool> {
        self.0.oom_killed()
    }

    fn populated(&self) -> io::Result<bool> {
        self.0.populated()
    }
}

impl ExecutionEnvironment for SystemEnvironment {
    fn explicit(&self) -> bool {
        self.1
    }
    fn mode(&self) -> Option<Mode> {
        self.0
    }
    fn daemon_down(&self) -> Option<String> {
        std::env::var("PUFFKIP_ON_DAEMON_DOWN").ok()
    }
    fn max_wait(&self) -> io::Result<Option<Duration>> {
        max_wait_from(std::env::var_os("PUFFKIP_MAX_WAIT_SECS"))
    }
    fn attribution(&self) -> Option<crate::integration::Attribution> {
        let captured = crate::origin::capture();
        if let Some(o) = &captured.origin {
            let _ = crate::checkout_names::remember(o.worktree.text());
        }
        Some(captured)
    }
    fn prepare(&self, argv: &[OsString]) -> io::Result<Box<dyn GatedChild>> {
        Ok(Box::new(SystemGated(Some(crate::runner::prepare(argv)?))))
    }

    fn inspect(&self, pid: u32) -> io::Result<Option<Identity>> {
        crate::identity::inspect(pid)
    }

    fn attach_scope(&self, pid: u32, bytes: u64) -> io::Result<Box<dyn ScopeHandle>> {
        Ok(Box::new(SystemScope(crate::scope::attach(pid, bytes)?)))
    }

    fn group_alive(&self, identity: &Identity) -> io::Result<bool> {
        crate::identity::group_alive(identity)
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

fn validate_reuse(
    parent: &Job,
    requested_bytes: u64,
    argv: &[OsString],
    scope_requested: bool,
) -> io::Result<()> {
    ensure_job_id(&parent.id)?;
    if parent.phase != Phase::Running {
        return Err(protocol_error(format!(
            "reused parent {} is not running",
            parent.id
        )));
    }
    if parent.bytes < requested_bytes {
        return Err(protocol_error(format!(
            "reused parent {} reserves {} bytes, less than requested {requested_bytes}",
            parent.id, parent.bytes
        )));
    }
    if is_external_build(argv) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "external Docker builds cannot reuse a nested reservation",
        ));
    }
    if scope_requested {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "nested reuse cannot upgrade to a verified scope",
        ));
    }
    Ok(())
}

fn bind_child(
    connection: &mut Connection,
    id: &str,
    ticket: u64,
    pid: u32,
    external: bool,
    scoped: bool,
) -> io::Result<()> {
    connection.stream.set_read_timeout(Some(BIND_TIMEOUT))?;
    let started = std::time::Instant::now();
    let response = match connection.exchange(Request::Bind {
        id: id.to_owned(),
        ticket,
        pid,
        external,
        scoped,
        scope_unit: scoped.then(|| crate::scope::unit_for(pid)).flatten(),
    }) {
        Ok(response) => {
            connection.stream.set_read_timeout(None)?;
            response
        }
        Err(error) => {
            let _ = connection.stream.set_read_timeout(None);
            return Err(error);
        }
    };
    if started.elapsed() > BIND_TIMEOUT {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Bind reply exceeded two seconds",
        ));
    }
    match response.result {
        Reply::Ok => {}
        Reply::Error(message) => return Err(io::Error::other(message)),
        _ => return Err(protocol_error("expected Ok in response to Bind")),
    }
    if !ipc::connected(&connection.stream)? {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "daemon disconnected before child start",
        ));
    }
    Ok(())
}

/// What became of a granted run.
enum Permitted {
    Ended(i32),
    /// A sandbox hides the child, so it was never started. The slot is free.
    Confined(io::Error),
}

fn run_permitted<E>(
    connection: &mut Connection,
    id: &str,
    ticket: u64,
    bytes: u64,
    argv: &[OsString],
    mode: Launch,
    env: &E,
) -> io::Result<Permitted>
where
    E: ExecutionEnvironment + ?Sized,
{
    let gated = match env.prepare(argv) {
        Ok(gated) => gated,
        Err(error) => {
            finish_job(connection, id, ticket, SPAWN_FAILURE_CODE)?;
            return Err(error);
        }
    };
    let pid = gated.pid();
    let identity = match env.inspect(pid) {
        Ok(Some(identity)) if identity.pid == pid && identity.group == pid => identity,
        Ok(Some(identity)) => {
            drop(gated);
            let error = protocol_error(format!(
                "prepared child pid {pid} has identity pid {} and group {}",
                identity.pid, identity.group
            ));
            finish_job(connection, id, ticket, SPAWN_FAILURE_CODE)?;
            return Err(error);
        }
        Ok(None) => {
            drop(gated);
            let error = io::Error::other("prepared child identity is unavailable");
            finish_job(connection, id, ticket, SPAWN_FAILURE_CODE)?;
            return Err(error);
        }
        Err(error) => {
            drop(gated);
            finish_job(connection, id, ticket, SPAWN_FAILURE_CODE)?;
            if mode.agent && error.kind() == io::ErrorKind::PermissionDenied {
                return Ok(Permitted::Confined(error));
            }
            return Err(error);
        }
    };

    let scope = if mode.scope {
        match env.attach_scope(pid, bytes) {
            Ok(scope) => Some(scope),
            Err(error) => {
                drop(gated);
                finish_job(connection, id, ticket, SPAWN_FAILURE_CODE)?;
                return Err(error);
            }
        }
    } else {
        None
    };

    let external = is_external_build(argv);
    let scoped = scope.is_some();
    if let Err(error) = bind_child(connection, id, ticket, pid, external, scoped) {
        // The child is still held at its gate, so the command never started.
        drop(gated);
        if mode.agent && connection_lost(&error) {
            let _ = writeln!(io::stderr(), "{}", scheduler_gone_notice(ticket));
            return Ok(Permitted::Ended(EX_TEMPFAIL));
        }
        return Err(error);
    }

    let started = std::time::Instant::now();
    let mut running = gated.start()?;
    let code = running.wait_main()?;
    let observation = env.mode().and_then(|mode| {
        let profile = command_profile(argv).filter(|p| *p != Profile::Docker)?;
        Some(Observation {
            profile,
            mode,
            peak_bytes: running.peak_bytes()?,
            duration_ms: started.elapsed().as_millis().try_into().ok()?,
        })
    });
    let oom = match &scope {
        Some(scope) => scope.oom_killed().ok(),
        None => None,
    };
    let main_exit = connection.exchange(Request::MainExit {
        observation,
        id: id.to_owned(),
        ticket,
        code,
        oom,
    });
    if !matches!(
        main_exit,
        Ok(Response {
            result: Reply::Ok,
            ..
        })
    ) {
        let _ = writeln!(
            io::stderr(),
            "puffkip: MainExit unconfirmed for ticket #{ticket}, child exited {code}"
        );
        return Ok(Permitted::Ended(code));
    }
    // A group member can be exiting while the platform enumerates it.
    // Retry only the read, after MainExit. Keep the reservation until a
    // fresh probe confirms the group is gone or hand off to reconciliation.
    let mut retries = 3;
    // The build already has a result. Leave the reservation to the daemon,
    // which releases it after its own verified check.
    let unverified = |error: &io::Error| {
        let _ = writeln!(
            io::stderr(),
            "puffkip: could not verify that ticket #{ticket} released its processes ({error}), child exited {code}"
        );
        Ok(Permitted::Ended(code))
    };
    loop {
        let group_alive = match env.group_alive(&identity) {
            Err(e) if retries > 0 && e.kind() == io::ErrorKind::PermissionDenied => {
                retries -= 1;
                env.sleep(WAIT_POLL_INTERVAL);
                continue;
            }
            Ok(alive) => alive,
            Err(error) => return unverified(&error),
        };
        if !group_alive {
            let populated = match &scope {
                Some(scope) => match scope.populated() {
                    Ok(populated) => Some(populated),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return unverified(&error),
                },
                None => None,
            };
            if populated != Some(true) {
                break;
            }
        }
        env.sleep(WAIT_POLL_INTERVAL);
    }

    if finish_job(connection, id, ticket, code).is_err() {
        let _ = writeln!(
            io::stderr(),
            "puffkip: Finish unconfirmed for ticket #{ticket}, child exited {code}"
        );
    }
    Ok(Permitted::Ended(code))
}

fn bypass(error: &io::Error, scoped: bool, agent: bool, policy: Option<&str>) -> bool {
    if scoped || (agent && policy == Some("fail")) {
        return false;
    }
    if agent {
        let _ = writeln!(io::stderr(), "{}", unreachable_notice(error));
        return true;
    }
    if policy == Some("bypass")
        && matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        )
    {
        let _ = writeln!(
            io::stderr(),
            "puffkip: daemon unavailable, bypassing admission by request"
        );
        return true;
    }
    false
}

fn unreachable_notice(error: &io::Error) -> String {
    format!(
        "puffkip: scheduler unreachable ({}), running without the queue",
        short_reason(error)
    )
}

fn short_reason(error: &io::Error) -> String {
    let reason = match error.kind() {
        io::ErrorKind::UnexpectedEof => "connection closed".to_owned(),
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::NotConnected => "connection lost".to_owned(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timed out".to_owned(),
        _ => error.to_string(),
    };
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        format!("{:?}", error.kind())
    } else {
        reason
    }
}

fn max_wait_notice(ticket: u64, id: &str) -> String {
    format!(
        "puffkip: ticket #{ticket} did not start before PUFFKIP_MAX_WAIT_SECS; the command can be run again. Check puffkip why {id}"
    )
}

fn scheduler_gone_notice(ticket: u64) -> String {
    format!("puffkip: ticket #{ticket} not started, the scheduler went away. Run the command again")
}

fn max_wait_expired(error: &io::Error, deadline: Option<Instant>) -> bool {
    deadline.is_some() && error.kind() == io::ErrorKind::TimedOut
}

fn connection_lost(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::WriteZero
            | io::ErrorKind::Interrupted
    )
}

enum WaitOutcome {
    Permit(Job),
    Cancelled(Job),
    Expired,
    Gone(io::Error),
}

fn wait_for_permit(
    connection: &mut Connection,
    id: &str,
    ticket: u64,
    bytes: u64,
    deadline: Option<Instant>,
    notice: Instant,
) -> io::Result<WaitOutcome> {
    let readable = match ipc::readable(
        &connection.stream,
        deadline.map_or(notice, |d| d.min(notice)),
    ) {
        Ok(readable) => readable,
        Err(error) if connection_lost(&error) => return Ok(WaitOutcome::Gone(error)),
        Err(error) => return Err(error),
    };
    if !readable {
        let _ = writeln!(
            io::stderr(),
            "puffkip: ticket #{ticket} queued (waiting for slot/budget)"
        );
    }
    loop {
        let offered_response = match connection.receive_until(deadline) {
            Ok(response) => response,
            Err(error) if max_wait_expired(&error, deadline) => return Ok(WaitOutcome::Expired),
            Err(error) if connection_lost(&error) => return Ok(WaitOutcome::Gone(error)),
            Err(error) => return Err(error),
        };
        let offered = match offered_response.result {
            Reply::Offer(job) => job,
            Reply::Job { job, .. } => return Ok(WaitOutcome::Cancelled(job)),
            Reply::Error(message) => return Err(io::Error::other(message)),
            _ => return Err(protocol_error("expected Offer, Job or Error after Queued")),
        };
        validate_run_job(&offered, id, bytes, &Phase::Queued)?;
        if offered.ticket != ticket {
            return Err(protocol_error(
                "offer ticket does not match the queued ticket",
            ));
        }

        if let Err(error) = ipc::send(
            &mut connection.stream,
            &Request::Confirm {
                id: offered.id.clone(),
                ticket,
            },
        ) {
            if connection_lost(&error) {
                return Ok(WaitOutcome::Gone(error));
            }
            return Err(error);
        }
        let confirmed = match connection
            .receive_until(deadline.or_else(|| Some(Instant::now() + Duration::from_secs(5))))
        {
            Ok(response) => response,
            Err(error) if max_wait_expired(&error, deadline) => return Ok(WaitOutcome::Expired),
            Err(error) if connection_lost(&error) => return Ok(WaitOutcome::Gone(error)),
            Err(error) => return Err(error),
        };
        match confirmed.result {
            Reply::Permit(job) => return Ok(WaitOutcome::Permit(job)),
            // The slot closed or our answer was late. The ticket keeps its place.
            Reply::Queued(job) => {
                validate_run_job(&job, id, bytes, &Phase::Queued)?;
                if job.ticket != ticket {
                    return Err(protocol_error("requeued ticket does not match"));
                }
            }
            Reply::Job { job, .. } => return Ok(WaitOutcome::Cancelled(job)),
            Reply::Error(message) => return Err(io::Error::other(message)),
            _ => {
                return Err(protocol_error(
                    "expected Permit, Queued, Job or Error in response to Confirm",
                ));
            }
        }
    }
}

/// How one run may start.
#[derive(Clone, Copy, Default)]
struct Launch {
    scope: bool,
    agent: bool,
}

fn run_job<E, F>(
    path: &Path,
    id: &str,
    bytes: u64,
    argv: &[OsString],
    mode: Launch,
    env: &E,
    launch: F,
) -> io::Result<i32>
where
    E: ExecutionEnvironment + ?Sized,
    F: FnOnce(&[OsString]) -> io::Result<i32>,
{
    let Launch {
        scope: scope_requested,
        agent,
    } = mode;
    ensure_job_id(id)?;
    let attribution = env.attribution();
    let max_wait = env.max_wait()?;
    let mut hint = hint(argv, env.mode(), env.explicit());
    // A scope turns the reservation into a hard kernel limit. It must not come
    // from what another worktree measured.
    if let Some(hint) = hint.as_mut().filter(|_| scope_requested) {
        hint.family = None;
    }
    // Validate the daemon's grant against the class-specific hard floor.
    let sized = hint.filter(|h| h.project.is_some() && !h.explicit && !h.unclassified);
    let automatic = sized.is_some();
    let minimum = match sized.map(|h| h.work) {
        Some(work) => crate::learning::minimum_automatic_bytes(work, bytes),
        None => bytes,
    };
    let warn_duplicates = std::env::var_os("PUFFKIP_DUPLICATE_WARNINGS").as_deref()
        != Some(std::ffi::OsStr::new("0"))
        && crate::launchers::inner(argv)
            .split_first()
            .and_then(|(tool, args)| {
                crate::adapters::profile_here(Path::new(tool).file_name()?.to_str()?, args)
            })
            .is_some();
    let daemon_down = env.daemon_down();
    let mut connection = match UnixStream::connect(path) {
        Err(error) if bypass(&error, scope_requested, agent, daemon_down.as_deref()) => {
            return launch(argv);
        }
        Err(error) => return Err(error),
        Ok(stream) => match Connection::open(stream) {
            Ok(connection) => connection,
            Err(error) if bypass(&error, scope_requested, agent, daemon_down.as_deref()) => {
                return launch(argv);
            }
            Err(error) => return Err(error),
        },
    };
    let submit = Request::Submit {
        warn_duplicates,
        key: crate::prevention::key(argv, env.mode()),
        hint,
        attribution,
        id: id.to_owned(),
        bytes,
    };
    let submitted = match connection.exchange_within(submit, SUBMIT_TIMEOUT) {
        Ok(response) => response,
        Err(error) if bypass(&error, scope_requested, agent, daemon_down.as_deref()) => {
            return launch(argv);
        }
        Err(error) => return Err(error),
    };
    let queued = match submitted.result {
        Reply::Reuse { parent } => {
            // The scheduler already compared automatic sizes. Only it knows what
            // the outer run would reserve without its learned reduction.
            let needed = if automatic { 0 } else { bytes };
            validate_reuse(&parent, needed, argv, scope_requested)?;
            drop(connection);
            return launch(argv);
        }
        Reply::Queued(job) => job,
        Reply::Job { job, .. } => return terminal_job_code(&job, id),
        Reply::Error(message) => return Err(io::Error::other(message)),
        _ => {
            return Err(protocol_error(
                "expected Queued, Reuse, Job or Error in response to Submit",
            ));
        }
    };
    let bytes = if hint.is_some_and(|h| !h.explicit) {
        minimum.max(queued.bytes)
    } else {
        bytes
    };
    validate_run_job(&queued, id, bytes, &Phase::Queued)?;
    let ticket = queued.ticket;
    if warn_duplicates && let Some(other) = queued.duplicate_of.filter(|t| *t > 0 && *t < ticket) {
        // A closed diagnostic pipe must never prevent this independent launch.
        let _ = writeln!(
            io::stderr().lock(),
            "Possible duplicate of ticket #{other}. Files or environment may differ. Ticket #{ticket} will proceed independently."
        );
    }

    let now = Instant::now();
    let deadline = max_wait
        .map(|d| now.checked_add(d).ok_or(io::ErrorKind::InvalidInput))
        .transpose()?;
    let notice = now + Duration::from_millis(150);
    let permit = match wait_for_permit(&mut connection, id, ticket, bytes, deadline, notice)? {
        WaitOutcome::Permit(permit) => permit,
        WaitOutcome::Cancelled(job) => {
            let _ = writeln!(
                io::stderr(),
                "puffkip: ticket #{ticket} ended as {} before it started. The command did not run. Check puffkip timeline {ticket}",
                phase_label(&job.phase)
            );
            return terminal_job_code(&job, id);
        }
        WaitOutcome::Expired => {
            let _ = ipc::exchange_timeout(
                path,
                &Request::Cancel { id: id.to_owned() },
                Duration::from_millis(250),
            );
            let _ = writeln!(io::stderr(), "{}", max_wait_notice(ticket, id));
            return Ok(EX_TEMPFAIL);
        }
        WaitOutcome::Gone(_) if agent => {
            let _ = writeln!(io::stderr(), "{}", scheduler_gone_notice(ticket));
            return Ok(EX_TEMPFAIL);
        }
        WaitOutcome::Gone(error) => return Err(error),
    };
    validate_run_job(&permit, id, bytes, &Phase::Running)?;
    if permit.ticket != ticket {
        return Err(protocol_error(
            "permit ticket does not match the offered ticket",
        ));
    }

    match run_permitted(&mut connection, id, ticket, bytes, argv, mode, env)? {
        Permitted::Ended(code) => Ok(code),
        Permitted::Confined(error) if daemon_down.as_deref() == Some("fail") => Err(error),
        Permitted::Confined(error) => {
            let _ = writeln!(
                io::stderr(),
                "puffkip: this sandbox hides the command from Puffkip ({}), running without the queue",
                short_reason(&error)
            );
            launch(argv)
        }
    }
}

fn launch_command(argv: &[OsString]) -> io::Result<i32> {
    let Some((program, arguments)) = argv.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing command after --",
        ));
    };
    // Become the command so signals, exit status and job control reach it
    // directly. A waiting parent here could die and leave it running.
    Err(Command::new(program).args(arguments).exec())
}

fn protocol_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn record_host(expected: &mut Option<String>, host: &str) -> io::Result<()> {
    match expected {
        Some(existing) if existing.as_str() != host => Err(protocol_error(format!(
            "host changed from {existing} to {host}"
        ))),
        Some(_) => Ok(()),
        None => {
            *expected = Some(host.to_owned());
            Ok(())
        }
    }
}

struct Connection {
    stream: UnixStream,
    host: Option<String>,
}

impl Connection {
    fn open(stream: UnixStream) -> io::Result<Self> {
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        ipc::authenticate_daemon(&stream)?;
        Ok(Self { stream, host: None })
    }

    fn exchange(&mut self, request: Request) -> io::Result<Response> {
        let timeout = self.stream.read_timeout()?;
        self.exchange_within(request, timeout.unwrap_or(Duration::from_secs(5)))
    }

    fn exchange_within(&mut self, request: Request, timeout: Duration) -> io::Result<Response> {
        ipc::send(&mut self.stream, &request)?;
        self.receive_until(Some(Instant::now() + timeout))
    }

    fn receive_until(&mut self, deadline: Option<Instant>) -> io::Result<Response> {
        let response: Response = match deadline {
            Some(d) => ipc::receive_with_deadline(&mut self.stream, d)?,
            None => ipc::receive(&mut self.stream)?,
        };
        record_host(&mut self.host, &response.host)?;
        Ok(response)
    }
}

pub fn print_response(response: &Response, json: bool) -> io::Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    write_response(&mut output, response, json)?;
    output.flush()
}

fn write_response(out: &mut impl Write, response: &Response, json: bool) -> io::Result<()> {
    if matches!(response.result, Reply::ProcessRoots(_)) {
        return Err(io::Error::other("unexpected private response"));
    }
    if json {
        serde_json::to_writer(&mut *out, response).map_err(io::Error::other)?;
        writeln!(out)?;
        return Ok(());
    }
    writeln!(out, "host: {}", response.host)?;
    match &response.result {
        Reply::Reuse { parent } => {
            write!(out, "reuse ")?;
            write_job(out, parent)?;
            writeln!(out)?;
        }
        Reply::Queued(job) => {
            write!(out, "queued ")?;
            write_job(out, job)?;
            writeln!(out)?;
        }
        Reply::Offer(job) => {
            write!(out, "offer ")?;
            write_job(out, job)?;
            writeln!(out)?;
        }
        Reply::Permit(job) => {
            write!(out, "permit ")?;
            write_job(out, job)?;
            writeln!(out)?;
        }
        Reply::Job { job, decision } => {
            write_job(out, job)?;
            writeln!(out)?;
            if let Some(decision) = decision {
                write_decision(out, decision)?;
            }
        }
        Reply::Status {
            draining,
            jobs,
            total,
        } => {
            writeln!(out, "draining: {draining}")?;
            writeln!(out, "total: {total}")?;
            for job in jobs {
                write!(out, "  ")?;
                write_job(out, job)?;
                writeln!(out)?;
            }
        }
        Reply::Doctor {
            degraded,
            diagnostics,
            available,
        } => {
            writeln!(out, "degraded: {degraded}")?;
            match available {
                Some(bytes) => writeln!(out, "available: {bytes}")?,
                None => writeln!(out, "available: unknown")?,
            }
            if diagnostics.is_empty() {
                writeln!(out, "diagnostics: none")?;
            } else {
                writeln!(out, "diagnostics: {}", diagnostics.join(", "))?;
            }
        }
        Reply::Plan(decision) => write_decision(out, decision)?,
        Reply::Ok => writeln!(out, "ok")?,
        Reply::ProcessRoots(_) => return Err(io::Error::other("unexpected private response")),
        Reply::Read(v) if v.get("automatic_bytes").is_some() => {
            let mib = |n: &serde_json::Value| {
                n.as_u64()
                    .map_or_else(|| "unknown".into(), |x| format!("{} MiB", x.div_ceil(MIB)))
            };
            let r = &v["report"];
            writeln!(
                out,
                "{} · {} · confidence {}",
                v["profile"], v["mode"], r["confidence"]
            )?;
            writeln!(
                out,
                "Tree samples {} trusted / {} retained · P90 {} · max {}",
                r["trusted"],
                r["samples"],
                mib(&r["p90_bytes"]),
                mib(&r["max_bytes"])
            )?;
            writeln!(
                out,
                "Empirical P90 + 25% (informational)  {}",
                mib(&v["empirical_bytes"])
            )?;
            writeln!(
                out,
                "Fixed baseline {} · guarded recommendation {} · automatic reservation {}",
                mib(&v["fixed_bytes"]),
                mib(&r["recommended_bytes"]),
                mib(&v["automatic_bytes"])
            )?;
            if let Some(reason) = v["reason"].as_str() {
                if v["bootstrap"] == true {
                    writeln!(
                        out,
                        "Cold start · hardware baseline {} · effective {}",
                        mib(&v["hardware_bytes"]),
                        mib(&v["automatic_bytes"])
                    )?;
                }
                writeln!(
                    out,
                    "Scope {} · {} · clean streak {} · project candidate {}",
                    v["scope"],
                    reason,
                    v["advice"]["streak"],
                    mib(&v["advice"]["bytes"])
                )?;
            }
            writeln!(
                out,
                "Use --json for individual peaks, durations and coverage."
            )?;
        }
        Reply::Read(value) => writeln!(out, "{value}")?,
        Reply::Error(message) => writeln!(out, "error: {message}")?,
    }
    Ok(())
}

fn write_job(out: &mut impl Write, job: &Job) -> io::Result<()> {
    write!(
        out,
        "job {} ticket {} bytes {} phase {}",
        job.id,
        job.ticket,
        job.bytes,
        phase_label(&job.phase)
    )?;
    if let Some(t) = job.duplicate_of {
        write!(
            out,
            " · Possible duplicate of ticket #{t}. Inputs may differ."
        )?
    }
    Ok(())
}

fn phase_label(phase: &Phase) -> String {
    match phase {
        Phase::Queued => "queued".to_owned(),
        Phase::Running => "running".to_owned(),
        Phase::Uncertain => "uncertain".to_owned(),
        Phase::Cancelled => "cancelled".to_owned(),
        Phase::Rejected => "rejected".to_owned(),
        Phase::Finished(code) => format!("finished({code})"),
    }
}

fn write_decision(out: &mut impl Write, decision: &crate::policy::Decision) -> io::Result<()> {
    writeln!(out, "outcome: {:?}", decision.outcome)?;
    if decision.reasons.is_empty() {
        writeln!(out, "reasons: none")?;
    } else {
        write!(out, "reasons:")?;
        for reason in &decision.reasons {
            write!(out, " {reason:?}")?;
        }
        writeln!(out)?;
    }
    if let Some(e) = &decision.evidence {
        if let Some(f) = &e.forecast {
            writeln!(out, "{}", f.summary())?;
        }
        if let Some(ceiling) = e.configured_limit {
            writeln!(
                out,
                "effective slots {} of {ceiling} · {}",
                e.limit,
                e.slot_reason.as_deref().unwrap_or("unknown")
            )?;
        }
        if let Some(reason) = &e.prevention {
            writeln!(
                out,
                "prevention={reason} cooldown_ms={} · Inspect puffkip prevention status. Do not retry while queued.",
                e.cooldown_ms.unwrap_or_default()
            )?;
        }
        if let Some(f) = &e.fairness {
            writeln!(
                out,
                "fairness passes={}/{} wait_ms={} aging_ms={} protected={} selected={}",
                f.passes,
                f.max_passes,
                f.wait_ms,
                f.aging_ms,
                f.protected,
                f.selected.map_or_else(|| "none".into(), |t| t.to_string())
            )?;
        }
        if e.adaptive || e.uncertain {
            writeln!(
                out,
                "adaptive={} cpu_blocked={} uncertain={} credited_bytes={} backfill={} bypasses={}/{}",
                e.adaptive,
                e.cpu_blocked,
                e.uncertain,
                e.credited_bytes,
                e.backfill,
                e.bypasses,
                e.bypass_limit
            )?;
        }
        let value = |v: Option<u64>| v.map_or_else(|| "unknown".into(), |x| x.to_string());
        writeln!(
            out,
            "requested={} available={} margin={} ancestor_free={} active={}/{} head={} sample_age_ms={} cpu_bp={} pressure_reason={}",
            e.requested,
            value(e.available),
            e.margin,
            value(e.ancestor_free),
            e.active,
            e.limit,
            e.head,
            value(e.age_ms),
            value(e.cpu_bp),
            e.pressure.as_deref().unwrap_or("unknown")
        )?;
    }
    writeln!(out, "pending_growth: {}", decision.pending_growth)?;
    writeln!(out, "budget: {}", decision.budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Instant;

    const TEST_HOST: &str = "synthetic-host";

    #[derive(Debug, Parser)]
    struct TestCli {
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: ClientCommand,
    }

    fn parse(args: &[&str]) -> ClientCommand {
        let cli = TestCli::try_parse_from(args.iter().copied()).expect("synthetic CLI parse");
        assert!(!cli.json);
        cli.command
    }

    fn synthetic_job(id: &str, ticket: u64, bytes: u64, phase: Phase) -> Job {
        Job {
            duplicate_of: None,
            id: id.to_owned(),
            ticket,
            bytes,
            phase,
        }
    }

    fn test_listener() -> (tempfile::TempDir, PathBuf, UnixListener) {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(&path).expect("bind synthetic socket");
        (dir, path, listener)
    }

    fn synthetic_stream(listener: &UnixListener) -> UnixStream {
        let (stream, _) = listener.accept().expect("accept synthetic client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set synthetic read timeout");
        ipc::authenticate(&stream).expect("authenticate synthetic client");
        stream
    }

    fn send_reply(stream: &mut UnixStream, result: Reply) {
        ipc::send(
            stream,
            &Response {
                host: TEST_HOST.to_owned(),
                result,
            },
        )
        .expect("send synthetic reply");
    }

    fn send_reply_from(stream: &mut UnixStream, host: &str, result: Reply) {
        ipc::send(
            stream,
            &Response {
                host: host.to_owned(),
                result,
            },
        )
        .expect("send synthetic reply");
    }

    fn grant_permit(stream: &mut UnixStream, id: &str, bytes: u64, ticket: u64) {
        match ipc::receive::<Request>(stream).expect("receive Submit") {
            Request::Submit {
                id: request_id,
                bytes: request_bytes,
                ..
            } => {
                assert_eq!(request_id, id);
                assert_eq!(request_bytes, bytes);
            }
            other => panic!("expected Submit, got {other:?}"),
        }
        let queued = synthetic_job(id, ticket, bytes, Phase::Queued);
        send_reply(stream, Reply::Queued(queued.clone()));
        send_reply(stream, Reply::Offer(queued));
        match ipc::receive::<Request>(stream).expect("receive Confirm") {
            Request::Confirm {
                id: request_id,
                ticket: request_ticket,
            } => {
                assert_eq!(request_id, id);
                assert_eq!(request_ticket, ticket);
            }
            other => panic!("expected Confirm, got {other:?}"),
        }
        send_reply(
            stream,
            Reply::Permit(synthetic_job(id, ticket, bytes, Phase::Running)),
        );
    }

    fn expect_bind_request(
        stream: &mut UnixStream,
        expected_id: &str,
        expected_ticket: u64,
        expected_pid: u32,
        expected_external: bool,
        expected_scoped: bool,
    ) {
        match ipc::receive::<Request>(stream).expect("receive Bind") {
            Request::Bind {
                id,
                ticket,
                pid,
                external,
                scoped,
                ..
            } => {
                assert_eq!(id, expected_id);
                assert_eq!(ticket, expected_ticket);
                assert_eq!(pid, expected_pid);
                assert_eq!(external, expected_external);
                assert_eq!(scoped, expected_scoped);
            }
            other => panic!("expected Bind, got {other:?}"),
        }
    }

    fn expect_main_exit(
        stream: &mut UnixStream,
        expected_id: &str,
        expected_ticket: u64,
        expected_code: i32,
        expected_oom: Option<bool>,
    ) {
        match ipc::receive::<Request>(stream).expect("receive MainExit") {
            Request::MainExit {
                id,
                ticket,
                code,
                oom,
                ..
            } => {
                assert_eq!(id, expected_id);
                assert_eq!(ticket, expected_ticket);
                assert_eq!(code, expected_code);
                assert_eq!(oom, expected_oom);
            }
            other => panic!("expected MainExit, got {other:?}"),
        }
    }

    fn expect_finish_ok(
        stream: &mut UnixStream,
        expected_id: &str,
        expected_ticket: u64,
        expected_code: i32,
    ) {
        match ipc::receive::<Request>(stream).expect("receive Finish") {
            Request::Finish { id, ticket, code } => {
                assert_eq!(id, expected_id);
                assert_eq!(ticket, expected_ticket);
                assert_eq!(code, expected_code);
            }
            other => panic!("expected Finish, got {other:?}"),
        }
        send_reply(stream, Reply::Ok);
    }

    fn expect_disconnect(stream: &mut UnixStream) {
        match ipc::receive::<Request>(stream) {
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof),
            Ok(request) => panic!("expected disconnect, got {request:?}"),
        }
    }

    fn permit_then(
        listener: UnixListener,
        id: &'static str,
        bytes: u64,
        ticket: u64,
        after: impl FnOnce(&mut UnixStream) + Send + 'static,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            grant_permit(&mut stream, id, bytes, ticket);
            after(&mut stream);
        })
    }

    fn permit_and_bind_server(
        listener: UnixListener,
        id: &'static str,
        bytes: u64,
        ticket: u64,
        pid: u32,
        flags: (bool, bool),
        after_bind: impl FnOnce(&mut UnixStream) + Send + 'static,
    ) -> thread::JoinHandle<()> {
        let (external, scoped) = flags;
        permit_then(listener, id, bytes, ticket, move |stream| {
            expect_bind_request(stream, id, ticket, pid, external, scoped);
            send_reply(stream, Reply::Ok);
            after_bind(stream);
        })
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MockInspect {
        Normal,
        Missing,
        Error(io::ErrorKind),
    }

    struct MockState {
        daemon_down: Option<String>,
        max_wait: Option<Duration>,
        prepare_error: Option<io::ErrorKind>,
        pid: u32,
        prepare_calls: usize,
        inspect_result: MockInspect,
        identity_group: Option<u32>,
        inspect_calls: usize,
        scope_error: Option<io::ErrorKind>,
        scope_calls: usize,
        scope_requests: Vec<(u32, u64)>,
        start_error: Option<io::ErrorKind>,
        start_calls: usize,
        gated_dropped: usize,
        wait_code: i32,
        wait_error: Option<io::ErrorKind>,
        wait_calls: usize,
        oom_result: Result<bool, io::ErrorKind>,
        oom_calls: usize,
        group_alive_results: VecDeque<Result<bool, io::ErrorKind>>,
        group_checks: usize,
        populated_results: VecDeque<Result<bool, io::ErrorKind>>,
        populated_checks: usize,
        sleeps: Vec<Duration>,
    }

    struct MockEnvironment {
        state: Rc<RefCell<MockState>>,
    }

    impl MockEnvironment {
        fn new() -> Self {
            Self {
                state: Rc::new(RefCell::new(MockState {
                    daemon_down: None,
                    max_wait: None,
                    prepare_error: None,
                    pid: 4242,
                    prepare_calls: 0,
                    inspect_result: MockInspect::Normal,
                    identity_group: None,
                    inspect_calls: 0,
                    scope_error: None,
                    scope_calls: 0,
                    scope_requests: Vec::new(),
                    start_error: None,
                    start_calls: 0,
                    gated_dropped: 0,
                    wait_code: 0,
                    wait_error: None,
                    wait_calls: 0,
                    oom_result: Ok(false),
                    oom_calls: 0,
                    group_alive_results: VecDeque::new(),
                    group_checks: 0,
                    populated_results: VecDeque::new(),
                    populated_checks: 0,
                    sleeps: Vec::new(),
                })),
            }
        }
    }

    struct MockGated {
        state: Rc<RefCell<MockState>>,
        pid: u32,
    }

    impl GatedChild for MockGated {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn start(self: Box<Self>) -> io::Result<Box<dyn RunningChild>> {
            let outcome = {
                let mut state = self.state.borrow_mut();
                state.start_calls += 1;
                match state.start_error {
                    Some(kind) => Err(io::Error::from(kind)),
                    None => Ok(()),
                }
            };
            match outcome {
                Ok(()) => Ok(Box::new(MockRunning {
                    state: self.state.clone(),
                })),
                Err(error) => Err(error),
            }
        }
    }

    impl Drop for MockGated {
        fn drop(&mut self) {
            self.state.borrow_mut().gated_dropped += 1;
        }
    }

    struct MockRunning {
        state: Rc<RefCell<MockState>>,
    }

    impl RunningChild for MockRunning {
        fn wait_main(&mut self) -> io::Result<i32> {
            let mut state = self.state.borrow_mut();
            state.wait_calls += 1;
            if let Some(kind) = state.wait_error {
                return Err(io::Error::from(kind));
            }
            Ok(state.wait_code)
        }
    }

    struct MockScope {
        state: Rc<RefCell<MockState>>,
    }

    impl ScopeHandle for MockScope {
        fn oom_killed(&self) -> io::Result<bool> {
            let mut state = self.state.borrow_mut();
            state.oom_calls += 1;
            match state.oom_result {
                Ok(value) => Ok(value),
                Err(kind) => Err(io::Error::from(kind)),
            }
        }

        fn populated(&self) -> io::Result<bool> {
            let mut state = self.state.borrow_mut();
            state.populated_checks += 1;
            let next = state.populated_results.pop_front().unwrap_or(Ok(false));
            next.map_err(io::Error::from)
        }
    }

    impl ExecutionEnvironment for MockEnvironment {
        fn daemon_down(&self) -> Option<String> {
            self.state.borrow().daemon_down.clone()
        }

        fn max_wait(&self) -> io::Result<Option<Duration>> {
            Ok(self.state.borrow().max_wait)
        }

        fn prepare(&self, _argv: &[OsString]) -> io::Result<Box<dyn GatedChild>> {
            let mut state = self.state.borrow_mut();
            state.prepare_calls += 1;
            if let Some(kind) = state.prepare_error {
                return Err(io::Error::from(kind));
            }
            let pid = state.pid;
            drop(state);
            Ok(Box::new(MockGated {
                state: self.state.clone(),
                pid,
            }))
        }

        fn inspect(&self, pid: u32) -> io::Result<Option<Identity>> {
            let mut state = self.state.borrow_mut();
            state.inspect_calls += 1;
            match state.inspect_result {
                MockInspect::Normal => {
                    let group = state.identity_group.unwrap_or(pid);
                    Ok(Some(Identity {
                        pid,
                        boot: "synthetic-boot".to_owned(),
                        started: 100,
                        group,
                        parent: 1,
                    }))
                }
                MockInspect::Missing => Ok(None),
                MockInspect::Error(kind) => Err(io::Error::from(kind)),
            }
        }

        fn attach_scope(&self, pid: u32, bytes: u64) -> io::Result<Box<dyn ScopeHandle>> {
            let mut state = self.state.borrow_mut();
            state.scope_calls += 1;
            state.scope_requests.push((pid, bytes));
            if let Some(kind) = state.scope_error {
                return Err(io::Error::from(kind));
            }
            drop(state);
            Ok(Box::new(MockScope {
                state: self.state.clone(),
            }))
        }

        fn group_alive(&self, _identity: &Identity) -> io::Result<bool> {
            let mut state = self.state.borrow_mut();
            state.group_checks += 1;
            let next = state.group_alive_results.pop_front().unwrap_or(Ok(false));
            next.map_err(io::Error::from)
        }

        fn sleep(&self, duration: Duration) {
            self.state.borrow_mut().sleeps.push(duration);
        }
    }

    fn run_job_rejected_with_fixture(
        id: &'static str,
        bytes: u64,
        queued: Job,
        offer: Job,
        permit: Job,
    ) {
        let confirm_id = offer.id.clone();
        let confirm_ticket = offer.ticket;
        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).unwrap() {
                Request::Submit {
                    id: request_id,
                    bytes: request_bytes,
                    ..
                } => {
                    assert_eq!(request_id, id);
                    assert_eq!(request_bytes, bytes);
                }
                other => panic!("expected Submit, got {other:?}"),
            }
            let _ = ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Queued(queued),
                },
            );
            let _ = ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Offer(offer),
                },
            );
            if let Ok(Request::Confirm {
                id: request_id,
                ticket,
            }) = ipc::receive::<Request>(&mut stream)
            {
                assert_eq!(request_id, confirm_id);
                assert_eq!(ticket, confirm_ticket);
                let _ = ipc::send(
                    &mut stream,
                    &Response {
                        host: TEST_HOST.to_owned(),
                        result: Reply::Permit(permit),
                    },
                );
            }
        });
        let argv = vec![OsString::from("cargo")];
        let env = MockEnvironment::new();
        let mut launches = 0usize;
        let error = run_job(&path, id, bytes, &argv, Launch::default(), &env, |_| {
            launches += 1;
            Ok(0)
        })
        .expect_err("invalid run sequence must fail before launch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(launches, 0);
        assert_eq!(env.state.borrow().prepare_calls, 0);
        server.join().expect("synthetic server");
    }

    #[test]
    fn ordinary_run_zero_bytes_bypasses_before_directory_id_generation_or_ipc() {
        let env = MockEnvironment::new();
        let argv = vec![
            OsString::from("synthetic-tool"),
            OsString::from("--flag"),
            OsString::from("argument"),
        ];
        let mut launched = None;
        let code = execute_with(
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id: None,
                mib: None,
                scope: false,
                agent: false,
                argv: argv.clone(),
            },
            false,
            &env,
            |received| {
                launched = Some(received.to_vec());
                Ok(9)
            },
            || -> io::Result<PathBuf> { panic!("socket path must not be resolved for bypass") },
        )
        .expect("synthetic bypass");
        assert_eq!(code, 9);
        assert_eq!(launched, Some(argv));

        let mut explicit_zero_launched = None;
        let code = execute_with(
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id: Some("ignored-for-bypass".to_owned()),
                mib: Some(0),
                scope: false,
                agent: false,
                argv: vec![OsString::from("cargo"), OsString::from("build")],
            },
            false,
            &env,
            |received| {
                explicit_zero_launched = Some(received.to_vec());
                Ok(4)
            },
            || -> io::Result<PathBuf> { panic!("socket path must not be resolved for --mib 0") },
        )
        .expect("synthetic zero mib bypass");
        assert_eq!(code, 4);
        assert_eq!(
            explicit_zero_launched,
            Some(vec![OsString::from("cargo"), OsString::from("build")])
        );

        let mut invalid_launched = false;
        let error = execute_with(
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id: Some("bad id".to_owned()),
                mib: None,
                scope: false,
                agent: false,
                argv: vec![OsString::from("synthetic-tool")],
            },
            false,
            &env,
            |_| {
                invalid_launched = true;
                Ok(0)
            },
            || -> io::Result<PathBuf> { panic!("socket path must not be resolved for invalid id") },
        )
        .expect_err("invalid id must fail before bypass");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!invalid_launched);

        let mut scoped_launched = false;
        let error = execute_with(
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id: None,
                mib: None,
                scope: true,
                agent: false,
                argv: vec![OsString::from("synthetic-tool")],
            },
            false,
            &env,
            |_| {
                scoped_launched = true;
                Ok(0)
            },
            || -> io::Result<PathBuf> {
                panic!("socket path must not be resolved for invalid scoped bypass")
            },
        )
        .expect_err("scope cannot bypass without a reservation");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!scoped_launched);

        let mut scheduled_launched = false;
        let error = execute_with(
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id: Some("job-1".to_owned()),
                mib: Some(1),
                scope: false,
                agent: false,
                argv: vec![OsString::from("cargo"), OsString::from("build")],
            },
            false,
            &env,
            |_| {
                scheduled_launched = true;
                Ok(0)
            },
            || Err(io::Error::other("synthetic socket unavailable")),
        )
        .expect_err("scheduled run needs the daemon socket");
        assert_eq!(error.to_string(), "synthetic socket unavailable");
        assert!(!scheduled_launched);
    }

    #[test]
    fn run_rejects_queued_and_offer_bytes_phases_and_tickets_before_launch() {
        let id = "fixture-queued";
        let bytes = 2 * MIB;

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 5, bytes, Phase::Running),
            synthetic_job(id, 5, bytes, Phase::Queued),
            synthetic_job(id, 5, bytes, Phase::Running),
        );

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 5, bytes + 1, Phase::Queued),
            synthetic_job(id, 5, bytes, Phase::Queued),
            synthetic_job(id, 5, bytes, Phase::Running),
        );

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 5, bytes, Phase::Queued),
            synthetic_job(id, 5, bytes, Phase::Running),
            synthetic_job(id, 5, bytes, Phase::Running),
        );

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 5, bytes, Phase::Queued),
            synthetic_job(id, 5, bytes + 1, Phase::Queued),
            synthetic_job(id, 5, bytes, Phase::Running),
        );

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 5, bytes, Phase::Queued),
            synthetic_job(id, 6, bytes, Phase::Queued),
            synthetic_job(id, 5, bytes, Phase::Running),
        );
    }

    #[test]
    fn run_rejects_permitted_bytes_phase_and_ticket_mismatches_before_launch() {
        let id = "fixture-permitted";
        let bytes = 2 * MIB;

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 7, bytes, Phase::Queued),
            synthetic_job(id, 7, bytes, Phase::Queued),
            synthetic_job(id, 7, bytes, Phase::Queued),
        );

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 7, bytes, Phase::Queued),
            synthetic_job(id, 7, bytes, Phase::Queued),
            synthetic_job(id, 7, bytes + 1, Phase::Running),
        );

        run_job_rejected_with_fixture(
            id,
            bytes,
            synthetic_job(id, 7, bytes, Phase::Queued),
            synthetic_job(id, 7, bytes, Phase::Queued),
            synthetic_job(id, 8, bytes, Phase::Running),
        );
    }

    #[test]
    fn opaque_scripts_require_opt_in_and_keep_explicit_sizes_strict() {
        let argv = vec![OsString::from("bash"), OsString::from("check.sh")];
        assert_eq!(requested_bytes(None, &argv, false).unwrap(), 0);
        assert_eq!(
            requested_bytes(None, &argv, true).unwrap(),
            COMMAND_MIB * MIB
        );
        assert_eq!(requested_bytes(Some(88), &argv, false).unwrap(), 88 * MIB);
        assert!(matches!(
            parse(&["puffkip", "run", "--heavy", "--", "bash", "check.sh"]),
            ClientCommand::Run { heavy: true, .. }
        ));
        assert!(matches!(
            parse(&["puffkip", "plan", "--heavy", "--", "bash", "check.sh"]),
            ClientCommand::Plan { heavy: true, .. }
        ));
        assert!(
            TestCli::try_parse_from(["puffkip", "run", "--heavy", "--mib", "0", "--", "bash"])
                .is_err()
        );
        assert!(
            TestCli::try_parse_from(["puffkip", "run", "--agent", "--heavy", "--", "bash"])
                .is_err()
        );
        for explicit in [false, true] {
            let h = hint(&argv, None, explicit).unwrap();
            assert_eq!(h.explicit, explicit);
            assert!(h.unclassified);
        }
    }

    #[test]
    fn parser_accepts_run_and_plan_argv_after_double_dash() {
        match parse(&["puffkip", "run", "--", "cargo", "build"]) {
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id,
                mib,
                scope,
                agent: false,
                argv,
            } => {
                assert!(id.is_none());
                assert!(mib.is_none());
                assert!(!scope);
                assert_eq!(argv, [OsString::from("cargo"), OsString::from("build")]);
            }
            other => panic!("unexpected command {other:?}"),
        }

        match parse(&[
            "puffkip", "run", "--id", "build_1", "--mib", "42", "--scope", "--", "cargo", "test",
        ]) {
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id,
                mib,
                scope,
                agent: false,
                argv,
            } => {
                assert_eq!(id.as_deref(), Some("build_1"));
                assert_eq!(mib, Some(42));
                assert!(scope);
                assert_eq!(argv, [OsString::from("cargo"), OsString::from("test")]);
            }
            other => panic!("unexpected command {other:?}"),
        }

        match parse(&["puffkip", "plan", "--mib", "7"]) {
            ClientCommand::Plan { mib, argv, .. } => {
                assert_eq!(mib, Some(7));
                assert!(argv.is_empty());
            }
            other => panic!("unexpected command {other:?}"),
        }

        match parse(&["puffkip", "plan", "--", "docker", "buildx", "build", "."]) {
            ClientCommand::Plan { mib, argv, .. } => {
                assert!(mib.is_none());
                assert_eq!(
                    argv,
                    [
                        OsString::from("docker"),
                        OsString::from("buildx"),
                        OsString::from("build"),
                        OsString::from(".")
                    ]
                );
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn parser_accepts_control_commands_and_global_json() {
        let cli = TestCli::try_parse_from(["puffkip", "--json", "status"]).unwrap();
        assert!(cli.json);
        assert!(matches!(cli.command, ClientCommand::Status(_)));
        assert!(matches!(
            parse(&["puffkip", "doctor"]),
            ClientCommand::Doctor { .. }
        ));
        assert!(matches!(parse(&["puffkip", "drain"]), ClientCommand::Drain));
        assert!(matches!(
            parse(&["puffkip", "resume"]),
            ClientCommand::Resume
        ));
        match parse(&["puffkip", "why", "job-1"]) {
            ClientCommand::Why { id } => assert_eq!(id, "job-1"),
            other => panic!("unexpected command {other:?}"),
        }
        match parse(&["puffkip", "wait", "job_2"]) {
            ClientCommand::Wait { id } => assert_eq!(id, "job_2"),
            other => panic!("unexpected command {other:?}"),
        }
        match parse(&["puffkip", "cancel", "J3"]) {
            ClientCommand::Cancel { id } => assert_eq!(id, "J3"),
            other => panic!("unexpected command {other:?}"),
        }
        match parse(&[
            "puffkip",
            "recover",
            "job-4",
            "--ticket",
            "12",
            "--verified-stopped",
        ]) {
            ClientCommand::Recover {
                id,
                ticket,
                verified_stopped,
            } => {
                assert_eq!(id, "job-4");
                assert_eq!(ticket, 12);
                assert!(verified_stopped);
            }
            other => panic!("unexpected command {other:?}"),
        }
        match parse(&["puffkip", "recover", "job-5", "--ticket", "3"]) {
            ClientCommand::Recover {
                id,
                ticket,
                verified_stopped,
            } => {
                assert_eq!(id, "job-5");
                assert_eq!(ticket, 3);
                assert!(!verified_stopped);
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn parser_preserves_non_utf8_argv_os_strings() {
        let raw = OsString::from_vec(vec![b'e', b'c', 0xff]);
        let args = vec![
            OsString::from("puffkip"),
            OsString::from("run"),
            OsString::from("--"),
            OsString::from("tool"),
            raw.clone(),
        ];
        let cli = TestCli::try_parse_from(args).expect("non-UTF-8 argv");
        match cli.command {
            ClientCommand::Run { argv, .. } => {
                assert_eq!(argv, [OsString::from("tool"), raw]);
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn parser_rejects_invalid_job_ids_and_missing_run_argv() {
        assert!(TestCli::try_parse_from(["puffkip", "run"]).is_err());
        assert!(TestCli::try_parse_from(["puffkip", "plan"]).is_err());
        assert!(TestCli::try_parse_from(["puffkip", "run", "--id", "", "--", "true"]).is_err());
        assert!(
            TestCli::try_parse_from(["puffkip", "run", "--id", "bad id", "--", "true"]).is_err()
        );
        assert!(
            TestCli::try_parse_from(["puffkip", "run", "--id", "bad/id", "--", "true"]).is_err()
        );
        let too_long = "a".repeat(MAX_ID_BYTES + 1);
        assert!(
            TestCli::try_parse_from(["puffkip", "run", "--id", too_long.as_str(), "--", "true"])
                .is_err()
        );
        assert!(TestCli::try_parse_from(["puffkip", "why", "bad id"]).is_err());
        assert!(TestCli::try_parse_from(["puffkip", "wait", ""]).is_err());
        assert!(TestCli::try_parse_from(["puffkip", "cancel", "bad/id"]).is_err());
        assert!(TestCli::try_parse_from(["puffkip", "run", "--mib", "12", "cargo"]).is_err());
        assert!(TestCli::try_parse_from(["puffkip", "recover", "job-1"]).is_err());
        assert!(
            TestCli::try_parse_from(["puffkip", "recover", "bad id", "--ticket", "1"]).is_err()
        );
        assert!(TestCli::try_parse_from(["puffkip", "recover", "job-1", "--ticket", "x"]).is_err());
    }

    #[test]
    fn only_standard_commands_share_evidence() {
        let name = |line: &str| {
            let argv: Vec<OsString> = line.split(' ').map(Into::into).collect();
            let inner = crate::launchers::inner(&argv);
            let tool = Path::new(&inner[0]).file_name().unwrap().to_str().unwrap();
            standard_command(&argv, crate::javascript::bounded(tool, &inner[1..]))
        };
        for (line, expected) in [
            ("pnpm typecheck", "typecheck"),
            ("pnpm test", "test"),
            ("npm run build --if-present", "build"),
            ("timeout 300 pnpm test", "test"),
            ("../../node_modules/.bin/tsc --noEmit", "tsc"),
            ("pnpm exec vitest run --reporter=dot", "vitest run"),
            ("npx next build", "next build"),
            (
                "vitest run --maxWorkers=1 src/a.test.ts b.test.ts",
                "bounded vitest",
            ),
            (
                "pnpm exec vitest run --maxWorkers 1 --bail=1 src/a.test.ts",
                "bounded vitest",
            ),
        ] {
            assert_eq!(name(line).as_deref(), Some(expected), "{line}");
        }
        for line in [
            // Another directory or package.
            "env -C ../b vitest run",
            "env --chdir=../b tsc",
            "pnpm --dir ../b typecheck",
            "pnpm -C../b typecheck",
            "pnpm --filter web build",
            "pnpm --filter-prod web build",
            "pnpm -r build",
            "pnpm recursive build",
            "yarn workspace web build",
            "yarn workspaces run build",
            "npm test --workspaces",
            "vitest run -r b",
            "vitest run --maxWorkers=1 ../b/a.test.ts",
            "vite build web",
            "tsc -b packages/ui/tsconfig.json",
            "cargo test",
            "cargo test -p core",
            "cargo test --manifest-path=../b/Cargo.toml",
            // Part of the suite, or another size.
            "vitest run a.test.ts --maxWorkers=1 --silent",
            "vitest run --maxWorkers=1",
            "vitest run login",
            "vitest run build",
            "vitest run -t login",
            "pnpm test build",
            "pnpm test:unit",
            "cargo test build",
            "cargo build --release",
            "pnpm build --some-future-option",
        ] {
            assert_eq!(name(line), None, "{line}");
        }
    }

    #[test]
    fn partial_vitest_runs_share_one_series_per_worker_limit() {
        let name = |line: &str| {
            let argv: Vec<OsString> = line.split(' ').map(Into::into).collect();
            let inner = crate::launchers::inner(&argv);
            let tool = Path::new(&inner[0]).file_name().unwrap().to_str().unwrap();
            standard_command(&argv, crate::javascript::bounded(tool, &inner[1..]))
        };
        for (line, expected) in [
            ("vitest run packages/core", "partial vitest"),
            (
                "timeout 600 node_modules/.bin/vitest run packages/core jobs/tests/a.test.ts",
                "partial vitest",
            ),
            ("vitest run a.test.ts b.test.ts c.test.ts", "partial vitest"),
            (
                "pnpm exec vitest run ./packages/core --reporter=dot",
                "partial vitest",
            ),
            (
                "npx vitest run --passWithNoTests=false --maxWorkers=2 packages/core/a.test.ts",
                "partial vitest --maxWorkers=2",
            ),
        ] {
            assert_eq!(name(line).as_deref(), Some(expected), "{line}");
        }
        // The whole suite keeps its own series.
        assert_eq!(name("vitest run").as_deref(), Some("vitest run"));
        for line in [
            // Could still be the whole suite.
            "vitest run .",
            "vitest run ./",
            "vitest run packages",
            "vitest run packages/",
            "vitest run .test.",
            "vitest run ./.test.ts",
            "vitest run packages/*",
            "vitest run --maxWorkers=all packages/core",
            "vitest run --maxWorkers=2",
            "vitest run --reporter packages/core",
            "vitest run --silent packages/core",
            "vitest run -- packages/core",
            // Another package, size or mode.
            "vitest run ../b/packages/core",
            "vitest run /srv/b/packages/core",
            "vitest run --coverage packages/core",
            "vitest run --root=../b packages/core",
            "vitest packages/core",
            "vitest watch packages/core",
            "npm exec vitest run packages/core",
            "pnpm --filter web exec vitest run packages/core",
            "env -C ../b vitest run packages/core",
        ] {
            assert_eq!(name(line), None, "{line}");
        }
    }

    #[test]
    fn job_identity_rules_and_random_ids_are_synthetic_safe() {
        assert!(is_valid_job_id("a"));
        assert!(is_valid_job_id("A0-_z"));
        assert!(is_valid_job_id(&"x".repeat(MAX_ID_BYTES)));
        assert!(!is_valid_job_id(""));
        assert!(!is_valid_job_id(&"x".repeat(MAX_ID_BYTES + 1)));
        assert!(!is_valid_job_id("with space"));
        assert!(!is_valid_job_id("slash/id"));
        assert!(!is_valid_job_id("unicode\u{00e9}"));
        assert_eq!(
            ensure_job_id("bad id").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let id = random_job_id().expect("read synthetic random id");
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(is_valid_job_id(&id));
    }

    #[test]
    fn estimator_matches_supported_commands_and_bypasses_others() {
        let argv = |parts: &[&str]| parts.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            estimate_bytes(&argv(&["/usr/bin/cargo", "build"])),
            COMMAND_MIB * MIB
        );
        assert_eq!(
            estimate_bytes(&argv(&["rustc", "src/main.rs"])),
            COMMAND_MIB * MIB
        );
        // The amount depends on the engine of the host that runs the test.
        for command in [
            &["/usr/bin/docker", "build", "."][..],
            &["docker", "buildx", "build", "."],
            &["env", "DOCKER_BUILDKIT=1", "docker", "build", "."],
        ] {
            let bytes = estimate_bytes(&argv(command));
            assert!((512 * MIB..=BUILD_MIB * MIB).contains(&bytes), "{bytes}");
            assert!(is_external_build(&argv(command)));
        }
        assert_eq!(
            estimate_bytes(&argv(&["timeout", "600", "npx", "tsc", "-b"])),
            crate::calibration::fixed_bytes(Profile::Tsc)
        );
        assert_eq!(estimate_bytes(&argv(&["echo", "hello"])), 0);
        assert_eq!(estimate_bytes(&argv(&["docker", "run", "image"])), 0);
        assert_eq!(estimate_bytes(&[]), 0);
    }

    #[test]
    fn explicit_mib_overrides_estimate_and_overflow_is_rejected() {
        let argv = vec![OsString::from("cargo"), OsString::from("build")];
        assert_eq!(requested_bytes(Some(3), &argv, false).unwrap(), 3 * MIB);
        assert_eq!(
            requested_bytes(None, &argv, false).unwrap(),
            COMMAND_MIB * MIB
        );
        assert_eq!(
            requested_bytes(Some(u64::MAX), &argv, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn phases_classify_terminal_states_without_treating_uncertain_as_terminal() {
        assert!(!is_terminal(&Phase::Queued));
        assert!(!is_terminal(&Phase::Running));
        assert!(!is_terminal(&Phase::Uncertain));
        assert!(is_terminal(&Phase::Cancelled));
        assert!(is_terminal(&Phase::Rejected));
        assert!(is_terminal(&Phase::Finished(0)));
        assert_eq!(phase_exit_code(&Phase::Finished(9)), 9);
        assert_eq!(phase_exit_code(&Phase::Cancelled), 1);
    }

    #[test]
    fn run_executes_once_after_matching_permit_and_finishes_on_same_connection() {
        let (_dir, path, listener) = test_listener();
        let id = "job-1";
        let bytes = 3 * MIB;
        let pid = 4242;
        let server =
            permit_and_bind_server(listener, id, bytes, 7, pid, (false, false), move |stream| {
                expect_main_exit(stream, id, 7, 42, None);
                send_reply(stream, Reply::Ok);
                expect_finish_ok(stream, id, 7, 42);
                expect_disconnect(stream);
            });
        let argv = vec![
            OsString::from("cargo"),
            OsString::from("build"),
            OsString::from("--secret-marker"),
        ];
        let env = MockEnvironment::new();
        {
            let mut state = env.state.borrow_mut();
            state.pid = pid;
            state.wait_code = 42;
            state.group_alive_results =
                VecDeque::from([Ok(true), Err(io::ErrorKind::PermissionDenied), Ok(false)]);
        }
        let code = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect("synthetic scheduled run");
        assert_eq!(code, 42);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 1);
        assert_eq!(state.inspect_calls, 1);
        assert_eq!(state.scope_calls, 0);
        assert_eq!(state.start_calls, 1);
        assert_eq!(state.wait_calls, 1);
        assert_eq!(state.oom_calls, 0);
        assert_eq!(state.populated_checks, 0);
        assert_eq!(state.group_checks, 3);
        assert_eq!(state.sleeps, vec![WAIT_POLL_INTERVAL; 2]);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn run_sends_finish_and_never_retries_when_spawn_fails() {
        let (_dir, path, listener) = test_listener();
        let id = "spawn-fail";
        let bytes = 2 * MIB;
        let server = permit_then(listener, id, bytes, 9, move |stream| {
            expect_finish_ok(stream, id, 9, SPAWN_FAILURE_CODE);
            expect_disconnect(stream);
        });
        let argv = vec![OsString::from("missing")];
        let env = MockEnvironment::new();
        env.state.borrow_mut().prepare_error = Some(io::ErrorKind::NotFound);
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("spawn failure");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 1);
        assert_eq!(state.inspect_calls, 0);
        assert_eq!(state.start_calls, 0);
        assert_eq!(state.gated_dropped, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn preparation_failures_before_bind_finish_127_and_abort_unstarted() {
        let bytes = 2 * MIB;
        let argv = vec![OsString::from("cargo")];

        let (_dir, path, listener) = test_listener();
        let id = "inspect-denied";
        let server = permit_then(listener, id, bytes, 9, move |stream| {
            expect_finish_ok(stream, id, 9, SPAWN_FAILURE_CODE);
            expect_disconnect(stream);
        });
        let env = MockEnvironment::new();
        env.state.borrow_mut().inspect_result = MockInspect::Error(io::ErrorKind::PermissionDenied);
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("identity permission failure");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 1);
        assert_eq!(state.inspect_calls, 1);
        assert_eq!(state.start_calls, 0);
        assert_eq!(state.gated_dropped, 1);
        drop(state);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let id = "scope-fail";
        let server = permit_then(listener, id, bytes, 10, move |stream| {
            expect_finish_ok(stream, id, 10, SPAWN_FAILURE_CODE);
            expect_disconnect(stream);
        });
        let env = MockEnvironment::new();
        env.state.borrow_mut().scope_error = Some(io::ErrorKind::Unsupported);
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch {
                scope: true,
                agent: false,
            },
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("scope failure");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 1);
        assert_eq!(state.inspect_calls, 1);
        assert_eq!(state.scope_calls, 1);
        assert_eq!(state.scope_requests, vec![(state.pid, bytes)]);
        assert_eq!(state.start_calls, 0);
        assert_eq!(state.gated_dropped, 1);
        drop(state);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let id = "inspect-missing";
        let server = permit_then(listener, id, bytes, 11, move |stream| {
            expect_finish_ok(stream, id, 11, SPAWN_FAILURE_CODE);
            expect_disconnect(stream);
        });
        let env = MockEnvironment::new();
        env.state.borrow_mut().inspect_result = MockInspect::Missing;
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("missing identity");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        let state = env.state.borrow();
        assert_eq!(state.gated_dropped, 1);
        assert_eq!(state.start_calls, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn reused_nested_member_runs_directly_without_protocol_followup() {
        let (_dir, path, listener) = test_listener();
        let child_id = "nested-1";
        let bytes = 2 * MIB;
        let parent = synthetic_job("parent-1", 5, 4 * MIB, Phase::Running);
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit {
                    id,
                    bytes: request_bytes,
                    ..
                } => {
                    assert_eq!(id, child_id);
                    assert_eq!(request_bytes, bytes);
                }
                other => panic!("expected Submit, got {other:?}"),
            }
            send_reply(&mut stream, Reply::Reuse { parent });
            expect_disconnect(&mut stream);
        });
        let argv = vec![OsString::from("cargo"), OsString::from("check")];
        let env = MockEnvironment::new();
        let mut launched = None;
        let code = run_job(
            &path,
            child_id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |received| {
                launched = Some(received.to_vec());
                Ok(17)
            },
        )
        .expect("nested reuse");
        assert_eq!(code, 17);
        assert_eq!(launched, Some(argv));
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 0);
        assert_eq!(state.inspect_calls, 0);
        assert_eq!(state.start_calls, 0);
        assert_eq!(state.gated_dropped, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    fn assert_reuse_rejected(
        parent: Job,
        bytes: u64,
        argv: Vec<OsString>,
        scope_requested: bool,
        expected_kind: io::ErrorKind,
    ) {
        let child_id = "nested-reject";
        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit {
                    id,
                    bytes: request_bytes,
                    ..
                } => {
                    assert_eq!(id, child_id);
                    assert_eq!(request_bytes, bytes);
                }
                other => panic!("expected Submit, got {other:?}"),
            }
            send_reply(&mut stream, Reply::Reuse { parent });
            expect_disconnect(&mut stream);
        });
        let env = MockEnvironment::new();
        let mut launches = 0usize;
        let error = run_job(
            &path,
            child_id,
            bytes,
            &argv,
            Launch {
                scope: scope_requested,
                agent: false,
            },
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
        )
        .expect_err("reuse must be rejected");
        assert_eq!(error.kind(), expected_kind);
        assert_eq!(launches, 0);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 0);
        assert_eq!(state.inspect_calls, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn nested_reuse_rejects_non_running_insufficient_bytes_external_builds_and_scope_upgrades() {
        let bytes = 2 * MIB;
        let argv = vec![OsString::from("cargo"), OsString::from("check")];
        assert_reuse_rejected(
            synthetic_job("parent", 1, 4 * MIB, Phase::Queued),
            bytes,
            argv.clone(),
            false,
            io::ErrorKind::InvalidData,
        );
        assert_reuse_rejected(
            synthetic_job("parent", 1, bytes - 1, Phase::Running),
            bytes,
            argv.clone(),
            false,
            io::ErrorKind::InvalidData,
        );
        assert_reuse_rejected(
            synthetic_job("parent", 1, 4 * MIB, Phase::Running),
            bytes,
            vec![
                OsString::from("docker"),
                OsString::from("build"),
                OsString::from("."),
            ],
            false,
            io::ErrorKind::InvalidInput,
        );
        assert_reuse_rejected(
            synthetic_job("parent", 1, 4 * MIB, Phase::Running),
            bytes,
            vec![
                OsString::from("docker"),
                OsString::from("buildx"),
                OsString::from("build"),
                OsString::from("."),
            ],
            false,
            io::ErrorKind::InvalidInput,
        );
        assert_reuse_rejected(
            synthetic_job("parent", 1, 4 * MIB, Phase::Running),
            bytes,
            argv,
            true,
            io::ErrorKind::InvalidInput,
        );
    }

    #[test]
    fn bind_host_mismatch_or_error_aborts_unstarted_and_never_finishes() {
        let bytes = 2 * MIB;
        let argv = vec![OsString::from("cargo")];
        let pid = 4242;

        let (_dir, path, listener) = test_listener();
        let id = "bind-host";
        let server = permit_then(listener, id, bytes, 21, move |stream| {
            expect_bind_request(stream, id, 21, pid, false, false);
            send_reply_from(stream, "other-host", Reply::Ok);
            expect_disconnect(stream);
        });
        let env = MockEnvironment::new();
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("bind host mismatch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 1);
        assert_eq!(state.inspect_calls, 1);
        assert_eq!(state.start_calls, 0);
        assert_eq!(state.wait_calls, 0);
        assert_eq!(state.gated_dropped, 1);
        drop(state);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let id = "bind-error";
        let server = permit_then(listener, id, bytes, 22, move |stream| {
            expect_bind_request(stream, id, 22, pid, false, false);
            send_reply(stream, Reply::Error("bind rejected".to_owned()));
            expect_disconnect(stream);
        });
        let env = MockEnvironment::new();
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("bind error");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        let state = env.state.borrow();
        assert_eq!(state.start_calls, 0);
        assert_eq!(state.gated_dropped, 1);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn bind_reply_timeout_aborts_unstarted_without_finish() {
        let (_dir, path, listener) = test_listener();
        let id = "bind-timeout";
        let bytes = 2 * MIB;
        let pid = 4242;
        let server = permit_then(listener, id, bytes, 23, move |stream| {
            expect_bind_request(stream, id, 23, pid, false, false);
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("extend synthetic server timeout");
            expect_disconnect(stream);
        });
        let argv = vec![OsString::from("cargo")];
        let env = MockEnvironment::new();
        let started = Instant::now();
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("bind timeout");
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "unexpected timeout error kind: {:?}",
            error.kind()
        );
        assert!(started.elapsed() >= BIND_TIMEOUT - Duration::from_millis(100));
        let state = env.state.borrow();
        assert_eq!(state.start_calls, 0);
        assert_eq!(state.gated_dropped, 1);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn scoped_run_binds_flags_reports_oom_and_waits_for_group_and_scope_empty() {
        let (_dir, path, listener) = test_listener();
        let id = "scoped-1";
        let bytes = BUILD_MIB * MIB;
        let ticket = 30;
        let pid = 5151;
        let argv = vec![
            OsString::from("docker"),
            OsString::from("build"),
            OsString::from("."),
        ];
        let server = permit_and_bind_server(
            listener,
            id,
            bytes,
            ticket,
            pid,
            (true, true),
            move |stream| {
                expect_main_exit(stream, id, ticket, 77, Some(true));
                send_reply(stream, Reply::Ok);
                expect_finish_ok(stream, id, ticket, 77);
                expect_disconnect(stream);
            },
        );
        let env = MockEnvironment::new();
        {
            let mut state = env.state.borrow_mut();
            state.pid = pid;
            state.wait_code = 77;
            state.oom_result = Ok(true);
            state.group_alive_results =
                VecDeque::from([Ok::<bool, io::ErrorKind>(true), Ok(false), Ok(false)]);
            state.populated_results = VecDeque::from([Ok::<bool, io::ErrorKind>(true), Ok(false)]);
        }
        let code = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch {
                scope: true,
                agent: false,
            },
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect("scoped run");
        assert_eq!(code, 77);
        let state = env.state.borrow();
        assert_eq!(state.scope_calls, 1);
        assert_eq!(state.scope_requests, vec![(pid, bytes)]);
        assert_eq!(state.oom_calls, 1);
        assert_eq!(state.group_checks, 3);
        assert_eq!(state.populated_checks, 2);
        assert_eq!(state.sleeps, vec![WAIT_POLL_INTERVAL, WAIT_POLL_INTERVAL]);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn scoped_run_allows_not_found_scope_removal_after_group_dead_and_unknown_oom() {
        let (_dir, path, listener) = test_listener();
        let id = "scoped-removed";
        let bytes = 2 * MIB;
        let ticket = 31;
        let pid = 6161;
        let argv = vec![OsString::from("cargo"), OsString::from("check")];
        let server = permit_and_bind_server(
            listener,
            id,
            bytes,
            ticket,
            pid,
            (false, true),
            move |stream| {
                expect_main_exit(stream, id, ticket, 5, None);
                send_reply(stream, Reply::Ok);
                expect_finish_ok(stream, id, ticket, 5);
                expect_disconnect(stream);
            },
        );
        let env = MockEnvironment::new();
        {
            let mut state = env.state.borrow_mut();
            state.pid = pid;
            state.wait_code = 5;
            state.oom_result = Err(io::ErrorKind::InvalidData);
            state.group_alive_results = VecDeque::from([Ok::<bool, io::ErrorKind>(false)]);
            state.populated_results =
                VecDeque::from([Err::<bool, io::ErrorKind>(io::ErrorKind::NotFound)]);
        }
        let code = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch {
                scope: true,
                agent: false,
            },
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect("scoped run with removed scope");
        assert_eq!(code, 5);
        let state = env.state.borrow();
        assert_eq!(state.oom_calls, 1);
        assert_eq!(state.group_checks, 1);
        assert_eq!(state.populated_checks, 1);
        assert!(state.sleeps.is_empty());
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn lost_finish_ack_preserves_child_failure() {
        let (_dir, path, listener) = test_listener();
        let id = "finish-disconnect";
        let server =
            permit_and_bind_server(listener, id, MIB, 7, 4242, (false, false), move |stream| {
                expect_main_exit(stream, id, 7, 23, None);
                send_reply(stream, Reply::Ok);
                assert!(matches!(
                    ipc::receive::<Request>(stream),
                    Ok(Request::Finish { code: 23, .. })
                ));
            });
        let env = MockEnvironment::new();
        env.state.borrow_mut().wait_code = 23;
        assert_eq!(
            run_job(
                &path,
                id,
                MIB,
                &[OsString::from("cargo")],
                Launch::default(),
                &env,
                |_| panic!("unexpected direct execution")
            )
            .unwrap(),
            23
        );
        server.join().unwrap();
    }

    #[test]
    fn errors_after_start_disconnect_without_finish_or_replay() {
        let bytes = 2 * MIB;
        let pid = 4242;
        let argv = vec![OsString::from("cargo")];

        let (_dir, path, listener) = test_listener();
        let id = "wait-error";
        let server = permit_and_bind_server(
            listener,
            id,
            bytes,
            40,
            pid,
            (false, false),
            expect_disconnect,
        );
        let env = MockEnvironment::new();
        env.state.borrow_mut().wait_error = Some(io::ErrorKind::BrokenPipe);
        let error = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect_err("wait_main error");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        let state = env.state.borrow();
        assert_eq!(state.start_calls, 1);
        assert_eq!(state.wait_calls, 1);
        assert_eq!(state.group_checks, 0);
        drop(state);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let id = "main-exit-error";
        let server = permit_and_bind_server(
            listener,
            id,
            bytes,
            41,
            pid,
            (false, false),
            move |stream| {
                expect_main_exit(stream, id, 41, 0, None);
                send_reply(stream, Reply::Error("main exit rejected".to_owned()));
                expect_disconnect(stream);
            },
        );
        let env = MockEnvironment::new();
        let code = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .unwrap();
        assert_eq!(code, 0);
        let state = env.state.borrow();
        assert_eq!(state.wait_calls, 1);
        assert_eq!(state.group_checks, 0);
        drop(state);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let id = "group-error";
        let server = permit_and_bind_server(
            listener,
            id,
            bytes,
            42,
            pid,
            (false, false),
            move |stream| {
                expect_main_exit(stream, id, 42, 0, None);
                send_reply(stream, Reply::Ok);
                expect_disconnect(stream);
            },
        );
        let env = MockEnvironment::new();
        env.state.borrow_mut().group_alive_results =
            VecDeque::from([Err::<bool, io::ErrorKind>(io::ErrorKind::PermissionDenied); 4]);
        // The command already finished, so its own code is what the caller needs.
        let code = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch::default(),
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect("the command's own exit code survives a group probe failure");
        assert_eq!(code, 0);
        let state = env.state.borrow();
        assert_eq!(state.group_checks, 4);
        assert_eq!(state.sleeps, vec![WAIT_POLL_INTERVAL; 3]);
        drop(state);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let id = "scope-read-error";
        let server =
            permit_and_bind_server(listener, id, bytes, 43, pid, (false, true), move |stream| {
                expect_main_exit(stream, id, 43, 0, Some(false));
                send_reply(stream, Reply::Ok);
                expect_disconnect(stream);
            });
        let env = MockEnvironment::new();
        {
            let mut state = env.state.borrow_mut();
            state.group_alive_results = VecDeque::from([Ok::<bool, io::ErrorKind>(false)]);
            state.populated_results =
                VecDeque::from([Err::<bool, io::ErrorKind>(io::ErrorKind::PermissionDenied)]);
        }
        let code = run_job(
            &path,
            id,
            bytes,
            &argv,
            Launch {
                scope: true,
                agent: false,
            },
            &env,
            |_| -> io::Result<i32> { panic!("scheduled child must not use direct launcher") },
        )
        .expect("the command's own exit code survives a scope probe failure");
        assert_eq!(code, 0);
        let state = env.state.borrow();
        assert_eq!(state.populated_checks, 1);
        assert_eq!(state.group_checks, 1);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn run_does_not_launch_when_permit_ticket_mismatches_offer() {
        let (_dir, path, listener) = test_listener();
        let id = "ticket-mismatch";
        let bytes = MIB;
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).unwrap() {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Queued(synthetic_job(id, 3, bytes, Phase::Queued)),
                },
            )
            .unwrap();
            ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Offer(synthetic_job(id, 3, bytes, Phase::Queued)),
                },
            )
            .unwrap();
            match ipc::receive::<Request>(&mut stream).unwrap() {
                Request::Confirm { ticket, .. } => assert_eq!(ticket, 3),
                other => panic!("expected Confirm, got {other:?}"),
            }
            ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Permit(synthetic_job(id, 4, bytes, Phase::Running)),
                },
            )
            .unwrap();
        });

        let argv = vec![OsString::from("cargo")];
        let env = MockEnvironment::new();
        let mut launches = 0usize;
        let error = run_job(&path, id, bytes, &argv, Launch::default(), &env, |_| {
            launches += 1;
            Ok(0)
        })
        .expect_err("mismatched permit must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(launches, 0);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn run_stops_when_host_changes_or_job_identity_mismatches() {
        let (_dir, path, listener) = test_listener();
        let id = "host-check";
        let bytes = MIB;
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).unwrap() {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            ipc::send(
                &mut stream,
                &Response {
                    host: "host-a".to_owned(),
                    result: Reply::Queued(synthetic_job(id, 1, bytes, Phase::Queued)),
                },
            )
            .unwrap();
            ipc::send(
                &mut stream,
                &Response {
                    host: "host-b".to_owned(),
                    result: Reply::Offer(synthetic_job(id, 1, bytes, Phase::Queued)),
                },
            )
            .unwrap();
        });
        let argv = vec![OsString::from("cargo")];
        let env = MockEnvironment::new();
        let error = run_job(&path, id, bytes, &argv, Launch::default(), &env, |_| Ok(0))
            .expect_err("host change must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).unwrap() {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Queued(synthetic_job(id, 1, bytes, Phase::Queued)),
                },
            )
            .unwrap();
            ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Offer(synthetic_job("other-job", 1, bytes, Phase::Queued)),
                },
            )
            .unwrap();
        });
        let env = MockEnvironment::new();
        let mut launches = 0usize;
        let error = run_job(&path, id, bytes, &argv, Launch::default(), &env, |_| {
            launches += 1;
            Ok(0)
        })
        .expect_err("offered identity mismatch must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(launches, 0);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn run_returns_terminal_job_code_without_launching() {
        let (_dir, path, listener) = test_listener();
        let id = "terminal";
        let bytes = MIB;
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).unwrap() {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Job {
                        job: synthetic_job(id, 0, bytes, Phase::Finished(9)),
                        decision: None,
                    },
                },
            )
            .unwrap();
        });
        let argv = vec![OsString::from("cargo")];
        let env = MockEnvironment::new();
        let mut launches = 0usize;
        let code = run_job(&path, id, bytes, &argv, Launch::default(), &env, |_| {
            launches += 1;
            Ok(0)
        })
        .expect("terminal job response");
        assert_eq!(code, 9);
        assert_eq!(launches, 0);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn recover_command_sends_ticket_and_verified_stopped_flag() {
        let (_dir, path, listener) = test_listener();
        let socket_path = path.clone();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Recover") {
                Request::Recover {
                    id,
                    ticket,
                    verified_stopped,
                } => {
                    assert_eq!(id, "job-9");
                    assert_eq!(ticket, 12);
                    assert!(verified_stopped);
                }
                other => panic!("expected Recover, got {other:?}"),
            }
            send_reply(&mut stream, Reply::Ok);
        });
        let env = MockEnvironment::new();
        let code = execute_with(
            ClientCommand::Recover {
                id: "job-9".to_owned(),
                ticket: 12,
                verified_stopped: true,
            },
            false,
            &env,
            |_| -> io::Result<i32> { panic!("recover must not launch") },
            || Ok(socket_path.clone()),
        )
        .expect("recover command");
        assert_eq!(code, 0);
        server.join().expect("synthetic server");
    }

    #[test]
    fn human_output_renders_reused_parent() {
        let response = Response {
            host: TEST_HOST.to_owned(),
            result: Reply::Reuse {
                parent: synthetic_job("parent", 3, 2 * MIB, Phase::Running),
            },
        };
        let mut output = Vec::new();
        write_response(&mut output, &response, false).expect("write reuse response");
        let text = String::from_utf8(output).expect("UTF-8 human output");
        assert!(text.contains("reuse job parent"));
        assert!(text.contains("running"));
    }

    #[test]
    fn wait_polls_uncertain_until_terminal_and_checks_host() {
        let (_dir, path, listener) = test_listener();
        let id = "wait-1";
        let server = thread::spawn(move || {
            for phase in [Phase::Uncertain, Phase::Finished(5)] {
                let mut stream = synthetic_stream(&listener);
                match ipc::receive::<Request>(&mut stream).unwrap() {
                    Request::Why { id: request_id } => assert_eq!(request_id, id),
                    other => panic!("expected Why, got {other:?}"),
                }
                ipc::send(
                    &mut stream,
                    &Response {
                        host: "wait-host".to_owned(),
                        result: Reply::Job {
                            job: synthetic_job(id, 2, 1, phase),
                            decision: None,
                        },
                    },
                )
                .unwrap();
            }
        });
        let (response, code) =
            wait_until_terminal(&path, id, Duration::ZERO).expect("wait to terminal");
        assert_eq!(code, 5);
        match response.result {
            Reply::Job { job, .. } => assert_eq!(job.phase, Phase::Finished(5)),
            other => panic!("unexpected reply {other:?}"),
        }
        server.join().expect("synthetic server");
    }

    #[test]
    fn wait_rejects_host_changes_between_polls() {
        let (_dir, path, listener) = test_listener();
        let id = "wait-host";
        let server = thread::spawn(move || {
            for (host, phase) in [("host-a", Phase::Running), ("host-b", Phase::Finished(0))] {
                let mut stream = synthetic_stream(&listener);
                match ipc::receive::<Request>(&mut stream).unwrap() {
                    Request::Why { .. } => {}
                    other => panic!("expected Why, got {other:?}"),
                }
                ipc::send(
                    &mut stream,
                    &Response {
                        host: host.to_owned(),
                        result: Reply::Job {
                            job: synthetic_job(id, 1, 1, phase),
                            decision: None,
                        },
                    },
                )
                .unwrap();
            }
        });
        let error =
            wait_until_terminal(&path, id, Duration::ZERO).expect_err("host change must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        server.join().expect("synthetic server");
    }

    #[test]
    fn control_exchange_is_single_request_and_json_includes_host() {
        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).unwrap() {
                Request::Status => {}
                other => panic!("expected Status, got {other:?}"),
            }
            ipc::send(
                &mut stream,
                &Response {
                    host: TEST_HOST.to_owned(),
                    result: Reply::Status {
                        draining: true,
                        jobs: vec![synthetic_job("job-7", 4, 2 * MIB, Phase::Running)],
                        total: 1,
                    },
                },
            )
            .unwrap();
        });
        let response = single(&path, Request::Status).expect("single status exchange");
        assert_eq!(response.host, TEST_HOST);
        match &response.result {
            Reply::Status {
                draining, total, ..
            } => {
                assert!(*draining);
                assert_eq!(*total, 1);
            }
            other => panic!("unexpected reply {other:?}"),
        }
        server.join().expect("synthetic server");

        let mut json_output = Vec::new();
        write_response(&mut json_output, &response, true).expect("write JSON response");
        let text = String::from_utf8(json_output).expect("UTF-8 JSON output");
        assert!(text.ends_with('\n'));
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON response");
        assert_eq!(value.get("host").and_then(|v| v.as_str()), Some(TEST_HOST));
        assert!(value.get("result").is_some());

        let mut human_output = Vec::new();
        write_response(&mut human_output, &response, false).expect("write human response");
        let text = String::from_utf8(human_output).expect("UTF-8 human output");
        assert!(text.contains(TEST_HOST));
        assert!(text.contains("draining: true"));
    }

    fn agent_run_command(id: &str, agent: bool, argv: Vec<OsString>) -> ClientCommand {
        ClientCommand::Run {
            heavy: false,
            mode: None,
            id: Some(id.to_owned()),
            mib: Some(1),
            scope: false,
            agent,
            argv,
        }
    }

    fn assert_agent_fallback<S>(label: &str, socket_path: S)
    where
        S: FnOnce() -> io::Result<PathBuf>,
    {
        let env = MockEnvironment::new();
        let argv = vec![OsString::from("cargo"), OsString::from("build")];
        let mut launches = 0usize;
        let code = execute_with(
            agent_run_command("agent-fallback", true, argv.clone()),
            false,
            &env,
            |received| {
                launches += 1;
                assert_eq!(received, argv.as_slice(), "{label}");
                Ok(13)
            },
            socket_path,
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(code, 13, "{label}");
        assert_eq!(launches, 1, "{label}");
    }

    #[test]
    fn agent_run_falls_back_for_every_unusable_socket_or_state_reason() {
        assert_agent_fallback("missing state directory", || {
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert_agent_fallback("permission denied state", || {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Operation not permitted (os error 1)",
            ))
        });
        assert_agent_fallback("wrong owner state", || {
            Err(io::Error::other(
                "expected private user-owned directory (0700)",
            ))
        });
        assert_agent_fallback("peer not identified", || {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "peer process is not visible from this PID namespace",
            ))
        });

        assert_agent_fallback("missing socket path", || {
            let dir = tempfile::tempdir().expect("temporary directory");
            Ok(dir.path().join("missing/socket"))
        });

        assert_agent_fallback("refused socket", || {
            let dir = tempfile::tempdir().expect("temporary directory");
            let path = dir.path().join("socket");
            let listener = UnixListener::bind(&path).expect("bind synthetic socket");
            drop(listener);
            Ok(path)
        });

        assert_agent_fallback("socket file with mode 000", || {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().expect("temporary directory");
            let path = dir.path().join("socket");
            let _listener = UnixListener::bind(&path).expect("bind synthetic socket");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
                .expect("chmod synthetic socket");
            Ok(path)
        });

        assert_agent_fallback("directory in place of socket", || {
            let dir = tempfile::tempdir().expect("temporary directory");
            let path = dir.path().join("socket");
            std::fs::create_dir(&path).expect("synthetic socket directory");
            Ok(path)
        });
    }

    #[test]
    fn agent_run_falls_back_when_first_exchange_closes_before_queued() {
        let env = MockEnvironment::new();
        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit { id, .. } => assert_eq!(id, "agent-before-queued"),
                other => panic!("expected Submit, got {other:?}"),
            }
        });
        let argv = vec![OsString::from("cargo"), OsString::from("build")];
        let mut launches = 0usize;
        let code = execute_with(
            agent_run_command("agent-before-queued", true, argv.clone()),
            false,
            &env,
            |received| {
                launches += 1;
                assert_eq!(received, argv.as_slice());
                Ok(23)
            },
            || Ok(path.clone()),
        )
        .expect("agent fallback after closed exchange");
        assert_eq!(code, 23);
        assert_eq!(launches, 1);
        server.join().expect("synthetic server");
    }

    #[test]
    fn agent_run_fail_policy_disables_direct_fallback_for_agent_and_closed_exchange() {
        let env = MockEnvironment::new();
        env.state.borrow_mut().daemon_down = Some("fail".to_owned());
        let mut launches = 0usize;
        let error = execute_with(
            agent_run_command("agent-fail", true, vec![OsString::from("cargo")]),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Err(io::Error::from(io::ErrorKind::NotFound)),
        )
        .expect_err("fail policy must keep the scheduler error");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(launches, 0);

        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
        });
        let mut launches = 0usize;
        let error = execute_with(
            agent_run_command("agent-fail-closed", true, vec![OsString::from("cargo")]),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Ok(path.clone()),
        )
        .expect_err("fail policy must keep exchange errors");
        assert!(matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
        ));
        assert_eq!(launches, 0);
        server.join().expect("synthetic server");
    }

    #[test]
    fn plain_run_requires_bypass_policy_and_agent_does_not_fall_back_after_queued() {
        let argv = vec![OsString::from("cargo"), OsString::from("build")];
        let mut launches = 0usize;
        let env = MockEnvironment::new();
        env.state.borrow_mut().daemon_down = Some("bypass".to_owned());
        let code = execute_with(
            agent_run_command("plain-bypass", false, argv.clone()),
            false,
            &env,
            |received| {
                launches += 1;
                assert_eq!(received, argv.as_slice());
                Ok(5)
            },
            || Err(io::Error::from(io::ErrorKind::NotFound)),
        )
        .expect("plain bypass");
        assert_eq!(code, 5);
        assert_eq!(launches, 1);

        let env = MockEnvironment::new();
        let mut launches = 0usize;
        let error = execute_with(
            agent_run_command("plain-no-bypass", false, argv.clone()),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Err(io::Error::from(io::ErrorKind::NotFound)),
        )
        .expect_err("plain run fails without bypass");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(launches, 0);

        let (_dir, path, listener) = test_listener();
        let id = "plain-gone";
        let bytes = MIB;
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            send_reply(
                &mut stream,
                Reply::Queued(synthetic_job(id, 7, bytes, Phase::Queued)),
            );
        });
        let mut launches = 0usize;
        let env = MockEnvironment::new();
        let error = execute_with(
            agent_run_command(id, false, argv),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Ok(path.clone()),
        )
        .expect_err("plain run keeps failing when the daemon disappears");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(launches, 0);
        server.join().expect("synthetic server");
    }

    #[test]
    fn agent_run_starts_directly_when_a_sandbox_hides_the_child() {
        for policy in [None, Some("fail")] {
            let env = MockEnvironment::new();
            env.state.borrow_mut().daemon_down = policy.map(str::to_owned);
            env.state.borrow_mut().inspect_result =
                MockInspect::Error(io::ErrorKind::PermissionDenied);
            let id = "agent-confined";
            let (_dir, path, listener) = test_listener();
            let server = thread::spawn(move || {
                let mut stream = synthetic_stream(&listener);
                grant_permit(&mut stream, id, MIB, 7);
                expect_finish_ok(&mut stream, id, 7, SPAWN_FAILURE_CODE);
            });
            let mut launches = 0usize;
            let result = execute_with(
                agent_run_command(id, true, vec![OsString::from("cargo")]),
                false,
                &env,
                |_| {
                    launches += 1;
                    Ok(23)
                },
                || Ok(path.clone()),
            );
            if policy.is_none() {
                assert_eq!(result.expect("direct run"), 23);
                assert_eq!(launches, 1);
            } else {
                assert_eq!(
                    result.expect_err("fail policy").kind(),
                    io::ErrorKind::PermissionDenied
                );
                assert_eq!(launches, 0);
            }
            assert_eq!(env.state.borrow().start_calls, 0);
            server.join().expect("synthetic server");
        }
    }

    #[test]
    fn agent_run_connection_loss_before_binding_exits_75_without_starting() {
        let env = MockEnvironment::new();
        let id = "agent-unbound";
        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            grant_permit(&mut stream, id, MIB, 7);
            match ipc::receive::<Request>(&mut stream).expect("receive Bind") {
                Request::Bind { .. } => {}
                other => panic!("expected Bind, got {other:?}"),
            }
        });
        let argv = vec![OsString::from("cargo"), OsString::from("build")];
        let code = execute_with(
            agent_run_command(id, true, argv),
            false,
            &env,
            |_| -> io::Result<i32> { panic!("a granted run must not launch directly") },
            || Ok(path.clone()),
        )
        .expect("agent loss before binding");
        assert_eq!(code, 75);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 1);
        assert_eq!(state.start_calls, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn agent_run_connection_loss_after_queued_exits_75_without_launching() {
        let env = MockEnvironment::new();
        let id = "agent-gone";
        let bytes = MIB;
        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            send_reply(
                &mut stream,
                Reply::Queued(synthetic_job(id, 7, bytes, Phase::Queued)),
            );
        });
        let argv = vec![OsString::from("cargo"), OsString::from("build")];
        let mut launches = 0usize;
        let code = execute_with(
            agent_run_command(id, true, argv),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Ok(path.clone()),
        )
        .expect("agent queued loss");
        assert_eq!(code, 75);
        assert_eq!(launches, 0);
        let state = env.state.borrow();
        assert_eq!(state.prepare_calls, 0);
        assert_eq!(state.start_calls, 0);
        drop(state);
        server.join().expect("synthetic server");
    }

    #[test]
    fn agent_run_keeps_live_daemon_refusals_without_falling_back() {
        let argv = vec![OsString::from("cargo"), OsString::from("build")];

        let (_dir, path, listener) = test_listener();
        let env = MockEnvironment::new();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            send_reply(&mut stream, Reply::Error("refused by daemon".to_owned()));
        });
        let mut launches = 0usize;
        let error = execute_with(
            agent_run_command("agent-refused", true, argv.clone()),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Ok(path.clone()),
        )
        .expect_err("daemon refusal is not unreachable");
        assert_eq!(error.to_string(), "refused by daemon");
        assert_eq!(launches, 0);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            send_reply(
                &mut stream,
                Reply::Job {
                    job: synthetic_job("agent-terminal", 0, MIB, Phase::Finished(9)),
                    decision: None,
                },
            );
        });
        let mut launches = 0usize;
        let code = execute_with(
            agent_run_command("agent-terminal", true, argv.clone()),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Ok(path.clone()),
        )
        .expect("terminal job keeps its exit code");
        assert_eq!(code, 9);
        assert_eq!(launches, 0);
        server.join().expect("synthetic server");

        let (_dir, path, listener) = test_listener();
        let server = thread::spawn(move || {
            let mut stream = synthetic_stream(&listener);
            match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                Request::Submit { .. } => {}
                other => panic!("expected Submit, got {other:?}"),
            }
            send_reply(
                &mut stream,
                Reply::Reuse {
                    parent: synthetic_job("parent-1", 1, 4 * MIB, Phase::Queued),
                },
            );
        });
        let mut launches = 0usize;
        let error = execute_with(
            agent_run_command("agent-reuse", true, argv),
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Ok(path.clone()),
        )
        .expect_err("refused nested reservation is not unreachable");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(launches, 0);
        server.join().expect("synthetic server");
    }

    #[test]
    fn max_wait_expires_with_exit_75_for_plain_and_agent_runs() {
        let notice = max_wait_notice(12, "deadline-job");
        assert!(notice.contains("ticket #12"), "{notice}");
        assert!(notice.contains("did not start"), "{notice}");
        assert!(notice.contains("can be run again"), "{notice}");
        assert!(notice.contains("puffkip why deadline-job"), "{notice}");
        assert!(notice.contains("PUFFKIP_MAX_WAIT_SECS"), "{notice}");
        assert_eq!(
            scheduler_gone_notice(12),
            "puffkip: ticket #12 not started, the scheduler went away. Run the command again"
        );
        let unreachable = unreachable_notice(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Operation not\n permitted",
        ));
        assert_eq!(unreachable.lines().count(), 1);
        assert_eq!(
            unreachable,
            "puffkip: scheduler unreachable (Operation not permitted), running without the queue"
        );

        for agent in [false, true] {
            let (_dir, path, listener) = test_listener();
            let id = "deadline-job";
            let bytes = MIB;
            let ticket = 9;
            let server = thread::spawn(move || {
                let mut stream = synthetic_stream(&listener);
                match ipc::receive::<Request>(&mut stream).expect("receive Submit") {
                    Request::Submit { .. } => {}
                    other => panic!("expected Submit, got {other:?}"),
                }
                send_reply(
                    &mut stream,
                    Reply::Queued(synthetic_job(id, ticket, bytes, Phase::Queued)),
                );
                let mut cancel = synthetic_stream(&listener);
                match ipc::receive::<Request>(&mut cancel).expect("receive Cancel") {
                    Request::Cancel { id: cancel_id } => assert_eq!(cancel_id, id),
                    other => panic!("expected Cancel, got {other:?}"),
                }
                send_reply(&mut cancel, Reply::Ok);
            });
            let env = MockEnvironment::new();
            env.state.borrow_mut().max_wait = Some(Duration::from_millis(50));
            let argv = vec![OsString::from("cargo"), OsString::from("build")];
            let mut launches = 0usize;
            let code = run_job(
                &path,
                id,
                bytes,
                &argv,
                Launch {
                    scope: false,
                    agent,
                },
                &env,
                |_| {
                    launches += 1;
                    Ok(0)
                },
            )
            .expect("max wait returns 75 without error");
            assert_eq!(code, 75, "agent={agent}");
            assert_eq!(launches, 0, "agent={agent}");
            let state = env.state.borrow();
            assert_eq!(state.prepare_calls, 0, "agent={agent}");
            drop(state);
            server.join().expect("synthetic server");
        }
    }

    #[test]
    fn agent_small_vitest_run_launches_before_touching_socket_and_wrappers_survive() {
        let env = MockEnvironment::new();
        for argv in [
            vec![
                OsString::from("vitest"),
                OsString::from("run"),
                OsString::from("a.test.ts"),
            ],
            vec![
                OsString::from("env"),
                OsString::from("CI=1"),
                OsString::from("npx"),
                OsString::from("vitest"),
                OsString::from("run"),
                OsString::from("src/a.test.ts"),
                OsString::from("src/b.spec.tsx"),
            ],
        ] {
            let mut launches = 0usize;
            let code = execute_with(
                ClientCommand::Run {
                    heavy: false,
                    mode: None,
                    id: None,
                    mib: None,
                    scope: false,
                    agent: true,
                    argv: argv.clone(),
                },
                false,
                &env,
                |received| {
                    launches += 1;
                    assert_eq!(received, argv.as_slice());
                    Ok(4)
                },
                || -> io::Result<PathBuf> {
                    panic!("small vitest run must not resolve the socket")
                },
            )
            .expect("small agent run");
            assert_eq!(code, 4);
            assert_eq!(launches, 1);
        }

        let argv = vec![
            OsString::from("vitest"),
            OsString::from("run"),
            OsString::from("a.test.ts"),
        ];
        let mut launches = 0usize;
        let error = execute_with(
            ClientCommand::Run {
                heavy: false,
                mode: None,
                id: None,
                mib: None,
                scope: false,
                agent: false,
                argv: argv.clone(),
            },
            false,
            &env,
            |_| {
                launches += 1;
                Ok(0)
            },
            || Err(io::Error::other("plain run must queue")),
        )
        .expect_err("plain run still queues");
        assert_eq!(error.to_string(), "plain run must queue");
        assert_eq!(launches, 0);
    }
}
