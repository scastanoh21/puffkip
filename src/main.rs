use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use puffkip::{
    client::{self, ClientCommand},
    daemon, distribution, integrations,
    platform::{Monitor, Sampler},
    protocol::{self, offline},
    runtime, service, setup,
};
use std::{io, sync::atomic::AtomicBool};

/// Top-level `--help` families in display order. Every visible command is in
/// exactly one family. Names and aliases are unchanged, so existing scripts
/// keep working; only the help listing is grouped.
const FAMILIES: [(&str, &[&str]); 5] = [
    (
        "Core Queue",
        &[
            "run",
            "plan",
            "status",
            "why",
            "wait",
            "cancel",
            "recover",
            "drain",
            "resume",
            "dashboard",
        ],
    ),
    (
        "Diagnostics & History",
        &[
            "doctor",
            "timeline",
            "performance",
            "trend",
            "history",
            "stats",
            "incidents",
            "external",
            "origin",
            "alias",
        ],
    ),
    (
        "Policy & Tuning",
        &["policy", "learning", "prevention", "estimate"],
    ),
    (
        "Setup & Integrations",
        &[
            "onboard",
            "init",
            "integrations",
            "hook",
            "shims",
            "agent",
            "agents",
            "launcher",
            "herdr",
            "adapters",
            "adapt",
            "mcp",
        ],
    ),
    (
        "Service & Updates",
        &[
            "daemon",
            "service",
            "db",
            "update",
            "updates",
            "rollback",
            "uninstall",
        ],
    ),
];

/// The parser with grouped help and the R4 `estimate` command marked
/// deprecated. Parsing is identical to `Cli::command()`.
fn command() -> clap::Command {
    let cmd = Cli::command().mut_subcommand("estimate", |estimate| {
        estimate
            .about("Deprecated R4 shadow estimate; use `learning explain` or `plan`")
            .long_about(format!(
                "Deprecated. Compare a legacy R4 host estimate with the fixed reservation, \
                 without launching.\n\n{}",
                puffkip::calibration::DEPRECATION
            ))
    });
    let header = cmd.get_styles().get_header();
    let template = format!(
        "{{before-help}}{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{}\
         {header}Options:{header:#}\n{{options}}{{after-help}}",
        families(&cmd)
    );
    cmd.help_template(template)
}

fn families(cmd: &clap::Command) -> String {
    use std::fmt::Write as _;
    let styles = cmd.get_styles();
    let (header, literal) = (styles.get_header(), styles.get_literal());
    let groups: Vec<(&str, Vec<(String, String)>)> = FAMILIES
        .iter()
        .map(|(title, names)| {
            let rows = names
                .iter()
                .filter_map(|name| {
                    let sub = cmd.get_subcommands().find(|s| s.get_name() == *name)?;
                    let label = std::iter::once(*name)
                        .chain(sub.get_visible_aliases())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let about = sub.get_about().map(ToString::to_string);
                    Some((label, about.unwrap_or_default()))
                })
                .collect();
            (*title, rows)
        })
        .collect();
    let width = groups
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(label, _)| label.len()))
        .max()
        .unwrap_or_default();
    let mut text = String::new();
    for (title, rows) in groups {
        let _ = writeln!(text, "{header}{title}:{header:#}");
        for (label, about) in rows {
            let _ = writeln!(text, "  {literal}{label:<width$}{literal:#}  {about}");
        }
        text.push('\n');
    }
    text
}

#[derive(Parser)]
#[command(version, about = "Schedule memory-intensive commands on this host")]
struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Preview local installation ownership, migration and next steps.
    Onboard(puffkip::onboard::Options),
    /// Inspect queue delays, last blockers and cancellation by ticket.
    Timeline { ticket: u64 },
    /// Show local concurrency and wait statistics.
    Performance {
        #[arg(long,default_value_t=24,value_parser=clap::value_parser!(u32).range(1..=720))]
        hours: u32,
    },
    /// Compare queue health by day, or by version and policy.
    Trend {
        #[arg(long,default_value_t=14,value_parser=clap::value_parser!(u32).range(1..=90))]
        days: u32,
        #[arg(long, value_enum, default_value = "day")]
        by: puffkip::trend::By,
    },
    /// Inspect private origin evidence by ticket or preview the current context.
    Origin { ticket: Option<u64> },
    /// Name an identifier locally for all matching jobs. Preview unless --yes.
    Alias(puffkip::origin::Alias),
    #[command(flatten)]
    Reports(puffkip::reports::Command),
    /// Compact a stopped database or export an idle queue for a downgrade.
    #[command(subcommand)]
    Db(puffkip::database::Command),
    /// Detect available integrations and preview opt-in setup.
    #[command(visible_alias = "setup")]
    Init(setup::Options),
    /// Inspect or manage local client connections and optional guidance.
    #[command(subcommand)]
    Integrations(integrations::Command),
    /// Queue recognized builds from an agent's shell tool, or explain a command.
    #[command(subcommand)]
    Hook(puffkip::hooks::Command),
    /// Detect agent coverage and preview launcher setup or repair.
    #[command(subcommand)]
    Agents(puffkip::agents::Command),
    /// List confirmed local builds outside the queue.
    External {
        #[arg(long, default_value_t=24, value_parser=clap::value_parser!(u64).range(1..=720))]
        hours: u64,
    },
    /// Print a POSIX launcher for an IDE that accepts only an executable path.
    Launcher { agent: std::ffi::OsString },
    /// Execute an agent directly with verified shims, without a Herdr session.
    Agent {
        #[arg(last = true, required = true)]
        argv: Vec<std::ffi::OsString>,
    },
    /// Start a local agent with verified build shims in Herdr Core.
    #[command(subcommand)]
    Herdr(puffkip::herdr::Command),
    /// Manage PATH shims or run a command with them.
    #[command(subcommand)]
    Shims(integrations::ShimCommand),
    /// Manage a per-user launchd agent or systemd unit.
    Service {
        #[arg(value_enum)]
        action: service::Action,
        #[arg(long)]
        dry_run: bool,
    },
    /// Discover a stable release or verify a chosen archive before upgrading.
    Update(distribution::Update),
    /// Manage optional daily update checks or automatic updates.
    #[command(subcommand)]
    Updates(puffkip::schedule::Command),
    #[command(name = "__scheduled", hide = true)]
    Scheduled {
        #[arg(value_parser=["notify","apply"])]
        mode: String,
    },
    /// Restore the previous locally installed binary.
    Rollback {
        #[arg(long,default_value_t=45,value_parser=clap::value_parser!(u64).range(0..=600))]
        wait_seconds: u64,
    },
    /// Preview removal of managed files. Scheduler state is preserved.
    Uninstall {
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
    },
    #[command(name = "__install", hide = true)]
    Install { digest: String },
    /// Monitor the local queue and press s for live settings.
    #[command(visible_alias = "top")]
    Dashboard {
        /// Run a clearly labeled synthetic session with no daemon.
        #[arg(long)]
        demo: bool,
        /// Render a single demo frame as text, for example 80x24.
        #[arg(long, value_name = "WIDTHxHEIGHT")]
        snapshot: Option<String>,
    },
    /// Print opt-in shell functions for bash or zsh.
    Adapters { shell: String },
    /// Dispatch an invocation from an opt-in shell function.
    Adapt {
        tool: String,
        #[arg(last = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Serve read-only local queries over MCP stdio for one pinned host.
    Mcp {
        #[arg(long)]
        host: String,
    },
    /// Inspect, save or reload admission policy.
    Policy {
        #[arg(long, global = true)]
        if_revision: Option<String>,
        #[command(subcommand)]
        command: puffkip::adaptive::Command,
    },
    /// Serve this user's queue in the foreground.
    Daemon {
        #[command(flatten)]
        options: puffkip::adaptive::Options,
        #[arg(long, default_value_t = 2048)]
        margin_mib: u64,
        #[arg(long, default_value_t = 1024)]
        swap_floor_mib: u64,
        #[arg(long, hide = true)]
        handoff_fd: Option<i32>,
        #[arg(long, hide = true, requires = "handoff_fd")]
        handoff_recovery: bool,
        #[arg(
            long,
            hide = true,
            requires = "handoff_fd",
            conflicts_with = "handoff_recovery"
        )]
        handoff_check: bool,
    },
    #[command(flatten)]
    Client(ClientCommand),
}
fn run() -> io::Result<i32> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__handoff_version")) {
        println!("{}", daemon::HANDOFF_VERSION);
        return Ok(0);
    }
    if let Some(result) = puffkip::shims::dispatch() {
        return result;
    }
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|s| s == "__gate") {
        let fd = args
            .next()
            .and_then(|s| s.to_str()?.parse::<i32>().ok())
            .filter(|&fd| fd >= 3)
            .ok_or_else(|| io::Error::other("invalid gate"))?;
        // Verify this inherited descriptor is a connected local stream before
        // transferring ownership to the helper.
        use std::os::fd::FromRawFd;
        // SAFETY: dup only borrows a descriptor and returns a fresh owned one.
        let copy = unsafe { libc::dup(fd) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: copy belongs exclusively to this process.
        let socket = unsafe { std::os::unix::net::UnixStream::from_raw_fd(copy) };
        if puffkip::ipc::authenticate(&socket)? != unsafe { libc::getppid() } as u32 {
            return Err(io::Error::other("gate peer mismatch"));
        }
        // SAFETY: the original inherited descriptor is no longer needed.
        unsafe { libc::close(fd) };
        return match puffkip::runner::helper(socket, &args.collect::<Vec<_>>()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(127),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(126),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(125),
            result => result.map(|()| 0),
        };
    }
    let cli = Cli::from_arg_matches(&command().get_matches()).unwrap_or_else(|e| e.exit());
    // Keep diagnostics, demo, stop and removal available during transition.
    if matches!(
        &cli.command,
        Action::Daemon { .. }
            | Action::Init(_)
            | Action::Agents(
                puffkip::agents::Command::Setup { .. } | puffkip::agents::Command::Repair { .. }
            )
            | Action::Integrations(integrations::Command::Enable { .. })
            | Action::Shims(integrations::ShimCommand::Enable { .. })
            | Action::Install { .. }
            | Action::Update(_)
            | Action::Scheduled { .. }
            | Action::Rollback { .. }
            | Action::Service {
                action: service::Action::Start | service::Action::Restart,
                ..
            }
            | Action::Client(ClientCommand::Doctor { .. })
    ) {
        puffkip::legacy::check()?;
    }
    match cli.command {
        Action::Onboard(opts) => puffkip::onboard::execute(opts, cli.json),
        Action::Timeline { ticket } => puffkip::show_timeline(ticket, cli.json),
        Action::Performance { hours } => {
            let value = puffkip::performance::report(hours)?;
            if cli.json {
                println!("{value}");
            } else {
                for line in puffkip::performance::full_lines(&value) {
                    println!("{line}");
                }
            }
            Ok(0)
        }
        Action::Trend { days, by } => {
            let value = puffkip::trend::report(days, by)?;
            if cli.json {
                println!("{value}");
            } else {
                println!("{}", puffkip::trend::lines(&value).join("\n"));
            }
            Ok(0)
        }
        Action::Origin { ticket } => puffkip::origin::execute(ticket, cli.json),
        Action::Alias(args) => args.execute(cli.json),
        Action::Agents(cmd) => puffkip::agents::execute(cmd, cli.json),
        Action::External { hours } => puffkip::show_external(hours, cli.json),
        Action::Launcher { agent } => puffkip::herdr::launcher(agent, cli.json),
        Action::Agent { argv } => {
            puffkip::herdr::execute(puffkip::herdr::Command::Exec { argv }, cli.json)
        }
        Action::Herdr(command) => puffkip::herdr::execute(command, cli.json),
        Action::Install { digest } => distribution::install(&digest),
        Action::Update(opts) => distribution::update(opts, cli.json, false),
        Action::Updates(cmd) => puffkip::schedule::execute(cmd, cli.json),
        Action::Scheduled { mode } => distribution::scheduled(&mode),
        Action::Rollback { wait_seconds } => distribution::rollback(wait_seconds),
        Action::Uninstall { yes, .. } => distribution::uninstall(yes),
        Action::Init(options) if options.skill || options.shell.is_some() || options.mcp => {
            setup::execute(options, cli.json)
        }
        Action::Init(options) => integrations::wizard(options, cli.json),
        Action::Hook(cmd) => puffkip::hooks::execute(cmd, cli.json),
        Action::Integrations(cmd) => integrations::execute(cmd, cli.json),
        Action::Shims(cmd) => integrations::shim_command(cmd, cli.json),
        Action::Client(ClientCommand::Doctor { fix: true, yes, .. }) => {
            integrations::repair(yes, cli.json)
        }
        Action::Service { action, dry_run } => {
            if !dry_run
                && matches!(
                    action,
                    service::Action::Stop | service::Action::Restart | service::Action::Remove
                )
            {
                guard_service_change()?;
            }
            service::execute(action, dry_run, cli.json)
        }
        Action::Client(ClientCommand::Doctor { .. }) => doctor(cli.json),
        Action::Dashboard { demo, snapshot } => {
            if let Some(size) = snapshot {
                let (w, h) = size
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)))
                    .filter(|(w, h)| (1..=400).contains(w) && (1..=160).contains(h))
                    .ok_or_else(|| io::Error::other("expected WIDTHxHEIGHT up to 400x160"))?;
                use std::io::Write;
                write!(
                    io::stdout().lock(),
                    "{}",
                    puffkip::dashboard::snapshot(w, h)?
                )?;
            } else if demo {
                puffkip::dashboard::demo()?;
            } else {
                // Check the TTY before opening a socket or reading any host state.
                let mut query = DashboardQuery::default();
                puffkip::dashboard::run_with_scan(|request, fresh_scan| {
                    query.query(request, fresh_scan)
                })?;
            }
            Ok(0)
        }
        Action::Adapters { shell } => {
            use std::io::Write;
            let text = puffkip::adapters::script(&shell)?;
            let mut output = io::stdout().lock();
            output.write_all(text.as_bytes())?;
            output.flush()?;
            Ok(0)
        }
        Action::Adapt { tool, args } => puffkip::adapters::execute(&tool, args),
        Action::Mcp { host } => {
            use puffkip::{
                mcp,
                protocol::{DaemonError, Reply, Request, Response},
            };
            if host.len() != 32 || !host.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::other("expected host ID from status --json"));
            }
            let path = runtime::existing_directory()?.join("socket");
            mcp::serve(io::stdin().lock(), io::stdout().lock(), &host, |query| {
                if matches!(query, puffkip::integration::Query::Grouped { .. }) {
                    return puffkip::views::mcp(&host, query);
                }
                let status = matches!(query, puffkip::integration::Query::Status);
                let response = protocol::exchange(
                    &path,
                    &Request::Read {
                        host: host.clone(),
                        query,
                    },
                    protocol::EXCHANGE_TIMEOUT,
                )?;
                if response.host == host
                    && response.result.daemon_error() == Some(DaemonError::ExpiredCursor)
                {
                    return Err(io::Error::from(io::ErrorKind::InvalidInput));
                }
                if response.host == host
                    && let Reply::Read(mut value) = response.result
                {
                    if status {
                        let lines = match status_query(Request::Doctor) {
                            Ok(Response {
                                host: seen,
                                result: Reply::Doctor { diagnostics, .. },
                            }) if seen == host => diagnostics,
                            _ => vec![],
                        };
                        value["coverage"] = puffkip::observation::advice(&lines);
                    }
                    return Ok(value);
                }
                Err(io::Error::other("read unavailable"))
            })?;
            Ok(0)
        }
        Action::Reports(command) => puffkip::reports::execute(command, cli.json),
        Action::Db(command) => puffkip::database::execute(command, cli.json),
        Action::Policy {
            command,
            if_revision,
        } => puffkip::adaptive::execute(command, cli.json, if_revision),
        Action::Daemon {
            options,
            margin_mib,
            swap_floor_mib,
            handoff_fd,
            handoff_recovery,
            handoff_check,
        } => {
            // A daemon must be able to inspect the user's legacy service locations.
            if std::env::var_os("HOME").is_none() {
                return Err(io::Error::other(
                    "HOME is required to check for legacy services",
                ));
            }
            let bytes = |n: u64| {
                n.checked_mul(1 << 20)
                    .ok_or_else(|| io::Error::other("invalid MiB"))
            };
            let dir = runtime::directory()?;
            if let Some(fd) = handoff_fd {
                daemon::resume(
                    &dir,
                    fd,
                    handoff_recovery,
                    handoff_check,
                    <Monitor as Sampler>::new(bytes(swap_floor_mib)?),
                )?;
                return Ok(0);
            }
            daemon::serve_options(
                &dir,
                <Monitor as Sampler>::new(bytes(swap_floor_mib)?),
                bytes(margin_mib)?,
                &AtomicBool::new(false),
                options,
            )?;
            Ok(0)
        }
        Action::Client(command @ ClientCommand::Estimate { .. }) => {
            eprintln!(
                "{}: estimate is deprecated. {}",
                puffkip::brand::SLUG,
                puffkip::calibration::DEPRECATION
            );
            client::execute(command, cli.json)
        }
        Action::Client(command) => client::execute(command, cli.json),
    }
}
/// One local exchange. A doctor reply also gains the CLI version and the
/// client-side process scan, which needs the daemon's process roots.
fn status_query(request: protocol::Request) -> io::Result<protocol::Response> {
    let mut response = protocol::local(&request)?;
    if matches!(request, protocol::Request::Doctor)
        && let protocol::Reply::Doctor { diagnostics, .. } = &mut response.result
    {
        diagnostics.push(format!("cli_version={}", puffkip::brand::VERSION));
        let supported =
            protocol::Hello::from_doctor(diagnostics).supports(protocol::CAP_PROCESS_ROOTS);
        diagnostics.extend(puffkip::observation::report(|| {
            if !supported {
                return None;
            }
            let r = status_query(puffkip::protocol::Request::ProcessRoots).ok()?;
            if r.host != response.host {
                return None;
            }
            match r.result {
                puffkip::protocol::Reply::ProcessRoots(roots) => Some(roots),
                _ => None,
            }
        }));
    }
    Ok(response)
}

/// Dashboard-specific query helper. Daemon `Doctor` vitals are read fresh on
/// every tick; the client-side observation scan is cached per host and reused
/// unless the dashboard asks for a fresh scan. The general CLI `status_query`
/// stays fresh for every caller.
#[derive(Default)]
struct DashboardQuery {
    scan: Option<(String, Vec<String>)>,
}

impl DashboardQuery {
    fn query(
        &mut self,
        request: protocol::Request,
        fresh_scan: bool,
    ) -> io::Result<protocol::Response> {
        if !matches!(request, protocol::Request::Doctor) {
            return status_query(request);
        }
        let mut response = protocol::local(&request)?;
        let host = response.host.clone();
        if let protocol::Reply::Doctor { diagnostics, .. } = &mut response.result {
            diagnostics.push(format!("cli_version={}", puffkip::brand::VERSION));
            let cached = if fresh_scan {
                None
            } else {
                self.scan
                    .as_ref()
                    .filter(|(cached_host, _)| cached_host == &host)
                    .map(|(_, lines)| lines.clone())
            };
            let lines = match cached {
                Some(lines) => lines,
                None => {
                    let lines = dashboard_scan_lines(&host, diagnostics.as_slice());
                    self.scan = Some((host, lines.clone()));
                    lines
                }
            };
            diagnostics.extend(lines);
        }
        Ok(response)
    }
}

fn dashboard_scan_lines(host: &str, diagnostics: &[String]) -> Vec<String> {
    let supported = protocol::Hello::from_doctor(diagnostics).supports(protocol::CAP_PROCESS_ROOTS);
    puffkip::observation::report(|| {
        if !supported {
            return None;
        }
        let r = status_query(puffkip::protocol::Request::ProcessRoots).ok()?;
        if r.host != host {
            return None;
        }
        match r.result {
            puffkip::protocol::Reply::ProcessRoots(roots) => Some(roots),
            _ => None,
        }
    })
}

fn guard_service_change() -> io::Result<()> {
    use puffkip::protocol::{Phase, Reply, Request};
    match status_query(Request::Status) {
        Err(e) if offline(&e) => Ok(()),
        Err(e) => Err(e),
        Ok(response) => match response.result {
            Reply::Status {
                draining: true,
                jobs,
                ..
            } if !jobs
                .iter()
                .any(|j| matches!(j.phase, Phase::Running | Phase::Queued | Phase::Uncertain)) =>
            {
                Ok(())
            }
            _ => Err(io::Error::other(
                "drain and resolve all jobs before changing the service",
            )),
        },
    }
}

fn doctor(json: bool) -> io::Result<i32> {
    use puffkip::protocol::Request;
    let mut coverage = integrations::diagnostics()
        .unwrap_or_else(|_| vec!["Integration check unavailable".to_owned()]);
    for line in &mut coverage {
        if line.contains('/') {
            *line = if line.contains("chmod go-w") {
                "Check directory permissions with integrations list before using chmod go-w".into()
            } else {
                "Integration path unavailable · inspect integrations list locally".into()
            };
        }
    }
    coverage.dedup();
    coverage.extend(distribution::notice());
    if std::env::var_os("PUFFKIP_NO_PROCESS_SCAN").is_none() {
        coverage.extend(puffkip::scope::diagnostics());
    } else {
        coverage.push("scope_capability=unknown".into());
    }
    match status_query(Request::Doctor) {
        Ok(mut response) => {
            if let protocol::Reply::Doctor { diagnostics, .. } = &mut response.result {
                diagnostics.extend(coverage);
            }
            // JSON gains a typed `health` object next to the unchanged reply.
            match protocol::Health::from_reply(&response.result).filter(|_| json) {
                Some(health) => {
                    let mut value = serde_json::to_value(&response)?;
                    value["health"] = serde_json::to_value(health)?;
                    println!("{value}");
                }
                None => client::print_response(&response, json)?,
            }
        }
        Err(e) if offline(&e) => {
            let home = distribution::home()?;
            let in_path = std::env::var_os("PATH").is_some_and(|paths| {
                std::env::split_paths(&paths).any(|p| p.join(puffkip::brand::SLUG).is_file())
            });
            let platform = std::env::consts::OS;
            let version = puffkip::brand::VERSION;
            let installed = home.join(".local/bin").join(puffkip::brand::SLUG).is_file();
            let hint = format!("Run {0} service start or {0} daemon", puffkip::brand::SLUG);
            if json {
                println!(
                    "{}",
                    serde_json::json!({"integrations":coverage,"daemon":"offline","host":null,"degraded":true,"platform":platform,"version":version,"installed":installed,"on_path":in_path,"hint":hint})
                );
            } else {
                println!(
                    "{} {version} · {platform}\nDaemon offline · host metrics unavailable\nInstalled: {installed} · On PATH: {in_path}\n{hint}",
                    puffkip::brand::NAME
                );
                println!("{}", coverage.join("\n"));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(0)
}

fn main() {
    std::process::exit(run().unwrap_or_else(|e| {
        eprintln!("{}: {e}", puffkip::brand::SLUG);
        1
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible(cmd: &clap::Command) -> Vec<String> {
        cmd.get_subcommands()
            .filter(|s| !s.is_hide_set())
            .map(|s| s.get_name().to_owned())
            .collect()
    }

    #[test]
    fn every_visible_command_is_in_exactly_one_family() {
        let cmd = command();
        cmd.clone().debug_assert();
        let mut listed: Vec<&str> = FAMILIES
            .iter()
            .flat_map(|(_, n)| n.iter().copied())
            .collect();
        let total = listed.len();
        listed.sort_unstable();
        listed.dedup();
        assert_eq!(listed.len(), total, "a command is listed twice");
        let mut names = visible(&cmd);
        names.sort_unstable();
        assert_eq!(listed, names);
        for sub in cmd.get_subcommands() {
            let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
            assert!(
                !about.contains(['{', '}']),
                "{} breaks the template",
                sub.get_name()
            );
        }
    }

    #[test]
    fn help_is_grouped_and_estimate_is_deprecated() {
        let help = command().render_help().to_string();
        let mut at = 0;
        for (title, names) in FAMILIES {
            let heading = help[at..]
                .find(&format!("{title}:"))
                .unwrap_or_else(|| panic!("missing {title}"));
            at += heading;
            for name in names {
                assert!(
                    help[at..].lines().any(|l| l.trim_start().starts_with(name)),
                    "{name} under {title}"
                );
            }
        }
        assert!(help.contains("Options:"));
        assert!(help.contains("--json"));
        assert!(help.contains("init, setup"));
        assert!(help.contains("dashboard, top"));
        assert!(
            help.lines()
                .any(|l| l.contains("estimate") && l.contains("Deprecated"))
        );
        assert!(!help.contains("__install") && !help.contains("__scheduled"));
        let estimate = command()
            .find_subcommand_mut("estimate")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(estimate.contains("learning explain"));
        assert!(estimate.contains(puffkip::calibration::DEPRECATION));
    }

    #[test]
    fn existing_names_and_aliases_still_parse() {
        for argv in [
            &["puffkip", "estimate", "cargo", "--mode", "cold", "--json"][..],
            &["puffkip", "setup", "--mcp"],
            &["puffkip", "top", "--demo"],
            &["puffkip", "history", "--since", "1d"],
            &["puffkip", "status"],
            &["puffkip", "learning", "explain", "typecheck"],
            &["puffkip", "service", "status", "--dry-run"],
            &["puffkip", "__scheduled", "notify"],
            &["puffkip", "help", "run"],
        ] {
            let parsed = command().try_get_matches_from(argv);
            match parsed {
                Ok(matches) => {
                    Cli::from_arg_matches(&matches).unwrap();
                }
                Err(e) => assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp, "{argv:?}"),
            }
        }
        let matches = command()
            .try_get_matches_from(["puffkip", "estimate", "rustc", "--mode", "incremental"])
            .unwrap();
        assert!(matches!(
            Cli::from_arg_matches(&matches).unwrap().command,
            Action::Client(ClientCommand::Estimate { .. })
        ));
    }
}
