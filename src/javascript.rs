//! Pure classification of JavaScript toolchain commands into calibration profiles.
//!
//! Matching inspects raw `OsStr` bytes only: no filesystem reads, no lossy
//! conversion and no argv rewriting. Wrapper commands delegate with a bounded
//! recursion depth.
//!
//! This module owns the tables every caller shares: the value-taking options
//! of each package manager, the script names that count as heavy work and the
//! [`MANAGERS`] rows that drive `pnpm`, `npm`, `yarn` and `bun` through one
//! walker. Process observation reads the same tables and adds only its own
//! wrapper bookkeeping.

use crate::calibration::Profile;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

const MAX_DEPTH: u8 = 4;

const VITE_VALUE_OPTIONS: &[&str] = &[
    "--config",
    "-c",
    "--mode",
    "-m",
    "--logLevel",
    "-l",
    "--filter",
    "-f",
    "--base",
    "--root",
    "--outDir",
    "-d",
    "--assetsDir",
    "--host",
    "--port",
    "--open",
    "-o",
    "--configLoader",
    "--envDir",
    "--publicDir",
    "--cacheDir",
];

const VITEST_VALUE_OPTIONS: &[&str] = &[
    "--config",
    "-c",
    "--root",
    "-r",
    "--dir",
    "--mode",
    "--project",
    "--reporter",
    "--outputFile",
    "--pool",
    "--environment",
    "--bail",
    "--testNamePattern",
    "-t",
    "--include",
    "--exclude",
    "--shard",
    "--maxWorkers",
    "--minWorkers",
    "--maxConcurrency",
    "--sequence.seed",
    "--seed",
    "--workspace",
    "--filter",
    "-f",
    "--configLoader",
];

pub(crate) const PNPM_VALUE_OPTIONS: &[&str] = &[
    "--filter",
    "--filter-prod",
    "--package",
    "-F",
    "-C",
    "--dir",
    "--workspace-concurrency",
    "--reporter",
    "--loglevel",
    "--registry",
    "--store-dir",
    "--virtual-store-dir",
    "--state-dir",
    "--modules-dir",
    "--config",
    "--config-dir",
    "--sort",
    "--use-node-version",
    "--npmrc-file",
    "--resolution-mode",
    "--test-pattern",
    "--changed-files-ignore-pattern",
    "--package-import-method",
    "--child-concurrency",
];

pub(crate) const NODE_VALUE_OPTIONS: &[&str] = &[
    "-r",
    "--require",
    "--import",
    "--loader",
    "--experimental-loader",
    "--conditions",
    "-C",
    "--env-file",
    "--env-file-if-exists",
    "--input-type",
    "--max-old-space-size",
    "--max-semi-space-size",
    "--stack-size",
    "--title",
    "--disable-warning",
    "--cpu-prof-dir",
    "--heap-prof-dir",
    "--diagnostic-dir",
    "--redirect-warnings",
    "--trace-event-file-pattern",
    "--trace-event-categories",
    "--icu-data-dir",
    "--openssl-config",
    "--tls-cipher-list",
    "--report-dir",
    "--report-directory",
    "--dns-result-order",
    "--network-family-autoselection-attempt-timeout",
    "--max-http-header-size",
    "--experimental-default-type",
    "--heapsnapshot-signal",
    "--secure-heap",
    "--secure-heap-min",
    "--allow-fs-read",
    "--allow-fs-write",
    "--cpu-prof-name",
    "--heap-prof-name",
    "--cpu-prof-interval",
    "--heap-prof-interval",
    "--experimental-policy",
    "--policy-integrity",
    "--inspect-port",
    "--debug-port",
    "--diagnostic-report-dir",
];

pub(crate) const NPM_VALUE_OPTIONS: &[&str] = &[
    "--prefix",
    "-C",
    "--workspace",
    "-w",
    "--userconfig",
    "--globalconfig",
    "--cache",
    "--registry",
    "--loglevel",
    "--tag",
    "--otp",
    "--before",
    "--omit",
    "--include",
    "--install-strategy",
    "--location",
    "--scope",
    "--fetch-retries",
    "--fetch-timeout",
];

pub(crate) const YARN_VALUE_OPTIONS: &[&str] = &[
    "--cwd",
    "--cache-folder",
    "--modules-folder",
    "--registry",
    "--proxy",
    "--https-proxy",
    "--network-timeout",
    "--network-concurrency",
    "--mutex",
    "--preferred-cache-folder",
    "--use-yarnrc",
    "--ignore-path",
    "--otp",
    "--global-folder",
];

pub(crate) const BUN_VALUE_OPTIONS: &[&str] = &[
    "--cwd",
    "--config",
    "-c",
    "--env-file",
    "--conditions",
    "--filter",
    "--elide-lines",
    "--preload",
    "-r",
    "--require",
    "--loader",
    "--import",
    "--inspect-port",
    "--origin",
];

/// Options of `npx`, `pnpm dlx`, `npm exec` and similar package runners.
pub(crate) const RUNNER_VALUE_OPTIONS: &[&str] = &[
    "--package",
    "-p",
    "--node-options",
    "--registry",
    "--cache",
    "--prefix",
    "--workspace",
    "-w",
    "--userconfig",
];

/// One family of package scripts treated as heavy work.
struct ScriptRule {
    /// Exact script names of the family.
    names: &'static [&'static str],
    profile: Profile,
    /// Family label reported to learning, when it refines the profile.
    label: Option<&'static str>,
    /// Whether `name:variant` scripts such as `build:prod` also match.
    variants: bool,
}

const SCRIPT_RULES: &[ScriptRule] = &[
    ScriptRule {
        names: &["typecheck", "type-check"],
        profile: Profile::Tsc,
        label: None,
        variants: true,
    },
    ScriptRule {
        names: &["build"],
        profile: Profile::Build,
        label: None,
        variants: true,
    },
    ScriptRule {
        names: &["lint"],
        profile: Profile::Build,
        label: Some("lint"),
        variants: true,
    },
    ScriptRule {
        names: &["test"],
        profile: Profile::Vitest,
        label: Some("test"),
        variants: true,
    },
    ScriptRule {
        names: &["check"],
        profile: Profile::Tsc,
        label: None,
        variants: false,
    },
];

/// Variant segments that mark a script as long-running rather than a build.
const LONG_RUNNING_VARIANTS: &[&str] = &["watch", "dev", "serve", "start", "preview"];

/// Local binaries a package manager runs when named without `exec`.
const BARE_BINARIES: &[&str] = &["tsc", "vite", "vitest", "eslint"];

/// Commands that fetch or find a package binary and run it.
const PACKAGE_RUNNERS: &[&str] = &["npx", "pnpx", "bunx"];

const ESLINT_VALUE_OPTIONS: &[&str] = &[
    "-c",
    "--config",
    "--env",
    "--ext",
    "--global",
    "--parser",
    "--parser-options",
    "--resolve-plugins-relative-to",
    "--plugin",
    "--rule",
    "--rulesdir",
    "--fix-type",
    "--ignore-path",
    "--ignore-pattern",
    "--max-warnings",
    "-o",
    "--output-file",
    "-f",
    "--format",
    "--cache-file",
    "--cache-location",
    "--cache-strategy",
    "--flag",
    "--concurrency",
];

/// A subcommand of a package manager that is heavy work by itself.
struct Builtin {
    word: &'static str,
    profile: Profile,
    label: Option<&'static str>,
}

/// One package manager row. The same walker handles every row.
struct Manager {
    name: &'static str,
    value_options: &'static [&'static str],
    /// Subcommands followed by one value before the real command.
    scopes: &'static [&'static str],
    /// Subcommands that run a named package script.
    run: &'static [&'static str],
    /// Subcommands that run a local binary.
    exec: &'static [&'static str],
    builtins: &'static [Builtin],
    /// Whether a bare word runs a package script or local binary.
    bare: bool,
    /// Whether a bare path is executed the way `node` would run it.
    runtime: bool,
    /// Whether `-w` after the script name asks for watch mode. For npm it is
    /// the workspace option until `--` hands the rest to the script.
    short_watch: bool,
}

const MANAGERS: &[Manager] = &[
    Manager {
        name: "pnpm",
        value_options: PNPM_VALUE_OPTIONS,
        scopes: &[],
        run: &["run", "run-script"],
        exec: &["exec", "dlx"],
        builtins: &[],
        bare: true,
        runtime: false,
        short_watch: true,
    },
    Manager {
        name: "npm",
        value_options: NPM_VALUE_OPTIONS,
        scopes: &[],
        run: &["run", "run-script"],
        exec: &["exec", "x"],
        builtins: &[
            Builtin {
                word: "test",
                profile: Profile::Vitest,
                label: Some("test"),
            },
            Builtin {
                word: "t",
                profile: Profile::Vitest,
                label: Some("test"),
            },
            Builtin {
                word: "tst",
                profile: Profile::Vitest,
                label: Some("test"),
            },
        ],
        bare: false,
        runtime: false,
        short_watch: false,
    },
    Manager {
        name: "yarn",
        value_options: YARN_VALUE_OPTIONS,
        scopes: &["workspace"],
        run: &["run"],
        exec: &["exec", "dlx"],
        builtins: &[],
        bare: true,
        runtime: false,
        short_watch: true,
    },
    Manager {
        name: "bun",
        value_options: BUN_VALUE_OPTIONS,
        scopes: &[],
        run: &["run"],
        exec: &["x"],
        builtins: &[
            Builtin {
                word: "build",
                profile: Profile::Build,
                label: None,
            },
            Builtin {
                word: "test",
                profile: Profile::Vitest,
                label: Some("test"),
            },
        ],
        bare: true,
        runtime: true,
        short_watch: true,
    },
];

/// `once` tells whether Vitest without an explicit mode runs once and exits,
/// which it does when its standard input is not a terminal.
pub(crate) fn classify(tool: &str, args: &[OsString], once: bool) -> Option<Profile> {
    resolve_at(tool, args, At { depth: 0, once }).map(|resolved| resolved.profile)
}

/// Family label of the work a package manager or runner starts.
pub(crate) fn script_label(tool: &str, args: &[OsString]) -> Option<&'static str> {
    resolve_at(
        tool,
        args,
        At {
            depth: 0,
            once: true,
        },
    )
    .and_then(|resolved| resolved.script)
}

/// Bounded position in nested wrappers.
#[derive(Clone, Copy)]
struct At {
    depth: u8,
    /// Whether Vitest without an explicit mode runs once.
    once: bool,
}

impl At {
    fn deeper(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }
}

/// Profile of a package script run by any script runner, or `None` when the
/// name is not heavy work or its arguments ask for help or watch mode.
pub(crate) fn script_profile(script: &OsStr, tail: &[OsString]) -> Option<Profile> {
    let resolved = script_rule(script)?;
    tail_ok(tail, true).then_some(resolved.profile)
}

/// Whether a command is a one-shot Vitest run of one or two named test files.
pub(crate) fn small(tool: &str, args: &[OsString]) -> bool {
    if args.iter().any(small_forbidden) {
        return false;
    }
    let Some(resolved) = resolve_at(
        tool,
        args,
        At {
            depth: 0,
            once: true,
        },
    ) else {
        return false;
    };
    resolved.profile == Profile::Vitest && resolved.vitest_args.is_some_and(small_vitest_args)
}

/// Whether a command is a one-shot Vitest run of named test files in a single
/// worker. The number of files does not matter: they run one after another.
pub(crate) fn bounded(tool: &str, args: &[OsString]) -> bool {
    if args.iter().any(small_forbidden) {
        return false;
    }
    let at = At {
        depth: 0,
        once: true,
    };
    let Some(vitest) = resolve_at(tool, args, at).and_then(|found| {
        (found.profile == Profile::Vitest)
            .then_some(found.vitest_args)
            .flatten()
    }) else {
        return false;
    };
    plain_launch(tool, args, vitest)
        && single_worker(vitest)
        && vitest.iter().all(known_vitest_option)
        && named_test_files(vitest).is_some_and(|files| {
            !files.is_empty() && files.iter().all(|arg| is_small_test_file(arg))
        })
}

/// Whether what precedes Vitest's own arguments only launches it once, here, and
/// hands them over untouched. Without a separator, npm keeps options for itself.
fn plain_launch(tool: &str, args: &[OsString], vitest: &[OsString]) -> bool {
    let Some(launch) = args.strip_suffix(vitest) else {
        return false;
    };
    let vitest_file = |arg: &OsString| {
        Path::new(arg)
            .file_name()
            .is_some_and(|name| name == "vitest" || name == "vitest.mjs")
    };
    let npm = Path::new(tool)
        .file_name()
        .is_some_and(|name| name == "npm");
    launch.iter().all(|arg| {
        matches!(arg_bytes(arg), b"exec" | b"x" | b"--" | b"-y" | b"--yes") || vitest_file(arg)
    }) && (!npm || launch.iter().any(|arg| arg_is(arg, "--")))
}

/// Options whose use of the next argument is certain. An unknown one could take
/// a file name as its value and run the whole suite. So does a bare `--`: Vitest
/// ignores the file filters that follow it.
fn known_vitest_option(arg: &OsString) -> bool {
    let bytes = arg_bytes(arg);
    !bytes.starts_with(b"-")
        || bytes.contains(&b'=')
        || bytes.starts_with(b"--no-")
        || matches!(bytes, b"--run" | b"--passWithNoTests" | b"--globals")
        || VITEST_VALUE_OPTIONS.iter().any(|name| arg_is(arg, name))
}

/// Every worker limit given is exactly one, and at least one is given.
fn single_worker(args: &[OsString]) -> bool {
    let mut limits = args.iter().enumerate().filter_map(|(index, arg)| {
        let bytes = arg_bytes(arg);
        if bytes == b"--maxWorkers" {
            return Some(args.get(index + 1).is_some_and(|next| arg_is(next, "1")));
        }
        bytes
            .strip_prefix(b"--maxWorkers=")
            .map(|value| value == b"1")
    });
    limits
        .next()
        .is_some_and(|first| first && limits.all(|one| one))
}

fn small_forbidden(arg: &OsString) -> bool {
    let bytes = arg_bytes(arg);
    if bytes.starts_with(b"--coverage") && bytes != b"--coverage=false" {
        return true;
    }
    if bytes.starts_with(b"--browser")
        || bytes.starts_with(b"--workspace")
        || bytes.starts_with(b"--watch")
        || bytes.starts_with(b"--ui")
    {
        return true;
    }
    if bytes == b"related" || bytes == b"workspace" {
        return true;
    }
    const LONG_FLAGS: &[&str] = &[
        "--project",
        "--recursive",
        "--filter",
        "--filter-prod",
        "--parallel",
        "--standalone",
    ];
    if LONG_FLAGS.iter().any(|flag| long_flag_bytes(bytes, flag)) {
        return true;
    }
    bytes.starts_with(b"-r") || bytes.starts_with(b"-F") || bytes == b"-w" || bytes == b"-ws"
}

fn small_vitest_args(args: &[OsString]) -> bool {
    args.iter().all(known_vitest_option)
        && named_test_files(args).is_some_and(|files| {
            (1..=2).contains(&files.len()) && files.iter().all(|arg| is_small_test_file(arg))
        })
}

/// Positional file filters of a Vitest call, or `None` when it is unclear.
fn named_test_files(args: &[OsString]) -> Option<Vec<&OsString>> {
    let mut positionals: Vec<&OsString> = Vec::new();
    let mut index = 0;
    let mut operands_only = false;
    while index < args.len() {
        let arg = &args[index];
        if !operands_only {
            if arg_is(arg, "--") {
                operands_only = true;
                index += 1;
                continue;
            }
            if arg_is(arg, "--run") {
                index += 1;
                continue;
            }
            if arg_starts_with(arg, "--run") {
                return None;
            }
            match value_option_step(args, index, VITEST_VALUE_OPTIONS, true) {
                Err(()) => return None,
                Ok(Some(step)) => {
                    index += step;
                    continue;
                }
                Ok(None) => {}
            }
            if arg_starts_with(arg, "-") {
                index += 1;
                continue;
            }
        }
        positionals.push(arg);
        index += 1;
    }
    if positionals
        .first()
        .is_some_and(|first| arg_is(first, "run"))
    {
        positionals.remove(0);
    }
    Some(positionals)
}

fn is_small_test_file(arg: &OsString) -> bool {
    let bytes = arg_bytes(arg);
    if bytes
        .iter()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b']' | b'{' | b'}' | b'$' | b'`'))
    {
        return false;
    }
    let Some(name) = Path::new(arg).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    if !["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"].contains(&extension) {
        return false;
    }
    let Some(prefix) = stem
        .strip_suffix(".test")
        .or_else(|| stem.strip_suffix(".spec"))
    else {
        return false;
    };
    !prefix.is_empty()
}

struct Resolved<'a> {
    profile: Profile,
    script: Option<&'static str>,
    /// Arguments of a Vitest invocation when resolution ended at Vitest
    /// itself rather than a package script or builtin.
    vitest_args: Option<&'a [OsString]>,
}

impl<'a> Resolved<'a> {
    fn plain(profile: Profile) -> Self {
        Self {
            profile,
            script: None,
            vitest_args: None,
        }
    }

    fn vitest(args: &'a [OsString]) -> Self {
        Self {
            profile: Profile::Vitest,
            script: None,
            vitest_args: Some(args),
        }
    }
}

fn resolve_at<'a>(tool: &str, args: &'a [OsString], at: At) -> Option<Resolved<'a>> {
    if at.depth >= MAX_DEPTH {
        return None;
    }
    let name = Path::new(tool).file_name()?.to_str()?;
    match name {
        "tsc" => classify_tsc(args).map(Resolved::plain),
        "vite" => classify_vite(args).map(Resolved::plain),
        "vitest" => classify_vitest(args, at.once).map(|_| Resolved::vitest(args)),
        "eslint" => lints_a_project(args).then_some(Resolved {
            profile: Profile::Build,
            script: Some("lint"),
            vitest_args: None,
        }),
        "node" => classify_node(args, at.once),
        _ if PACKAGE_RUNNERS.contains(&name) => manager_exec(args, at),
        _ => MANAGERS
            .iter()
            .find(|manager| manager.name == name)
            .and_then(|manager| resolve_manager(manager, args, at)),
    }
}

fn classify_tsc(args: &[OsString]) -> Option<Profile> {
    for arg in args {
        if arg_is(arg, "--") {
            break;
        }
        if is_informational_flag(arg)
            || is_watch_flag(arg)
            || arg_is(arg, "--init")
            || arg_is(arg, "--listFilesOnly")
            || long_flag(arg, "--clean")
            || arg_is(arg, "--all")
        {
            return None;
        }
    }
    Some(Profile::Tsc)
}

fn classify_vite(args: &[OsString]) -> Option<Profile> {
    if has_forbidden_before_separator(args) {
        return None;
    }
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            return None;
        }
        match value_option_step(args, index, VITE_VALUE_OPTIONS, true) {
            Err(()) => return None,
            Ok(Some(step)) => {
                index += step;
                continue;
            }
            Ok(None) => {}
        }
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        return arg_is(arg, "build").then_some(Profile::Vite);
    }
    None
}

/// Whether ESLint is asked for a whole project instead of named files, which
/// editors and hooks lint one at a time.
fn lints_a_project(args: &[OsString]) -> bool {
    let mut index = 0;
    let mut operands = 0usize;
    let mut broad = false;
    let mut only_operands = false;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        if !only_operands {
            if arg_is(arg, "--") {
                only_operands = true;
                continue;
            }
            if is_informational_flag(arg)
                || ["--init", "--env-info", "--print-config", "--stdin"]
                    .iter()
                    .any(|flag| long_flag(arg, flag))
            {
                return false;
            }
            match value_option_step(args, index - 1, ESLINT_VALUE_OPTIONS, false) {
                Err(()) => return false,
                Ok(Some(step)) => {
                    index += step - 1;
                    continue;
                }
                Ok(None) => {}
            }
            if arg_starts_with(arg, "-") {
                continue;
            }
        }
        operands += 1;
        broad |= arg_bytes(arg).contains(&b'*') || Path::new(arg).extension().is_none();
    }
    operands == 0 || broad
}

/// `once` states that a call without an explicit mode runs once.
fn classify_vitest(args: &[OsString], once: bool) -> Option<Profile> {
    if has_forbidden_before_separator(args) {
        return None;
    }
    let mut index = 0;
    let mut run_flag = false;
    let mut command = None;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            break;
        }
        if arg_is(arg, "--run") {
            run_flag = true;
            index += 1;
            continue;
        }
        if long_flag(arg, "--ui") || long_flag(arg, "--standalone") {
            return None;
        }
        match value_option_step(args, index, VITEST_VALUE_OPTIONS, true) {
            Err(()) => return None,
            Ok(Some(step)) => {
                index += step;
                continue;
            }
            Ok(None) => {}
        }
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        if command.is_none() {
            command = Some(arg);
        }
        index += 1;
    }
    if let Some(command) = command {
        if arg_is(command, "run") {
            return Some(Profile::Vitest);
        }
        if is_vitest_other_command(command) {
            return None;
        }
    }
    (run_flag || once).then_some(Profile::Vitest)
}

fn is_vitest_other_command(arg: &OsString) -> bool {
    ["watch", "dev", "bench", "list", "related", "init", "ui"]
        .iter()
        .any(|command| arg_is(arg, command))
}

fn resolve_manager<'a>(manager: &Manager, args: &'a [OsString], at: At) -> Option<Resolved<'a>> {
    for arg in args {
        if is_informational_flag(arg) || long_flag(arg, "--watch") {
            return None;
        }
    }
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            return None;
        }
        match value_option_step(args, index, manager.value_options, true) {
            Err(()) => return None,
            Ok(Some(step)) => {
                index += step;
                continue;
            }
            Ok(None) => {}
        }
        // A leading -w is pnpm's workspace switch, not a watch request.
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        if manager.scopes.iter().any(|scope| arg_is(arg, scope)) {
            index += 2;
            continue;
        }
        let rest = &args[index + 1..];
        if let Some(builtin) = manager.builtins.iter().find(|b| arg_is(arg, b.word)) {
            return tail_ok(rest, manager.short_watch).then_some(Resolved {
                profile: builtin.profile,
                script: builtin.label,
                vitest_args: None,
            });
        }
        if manager.run.iter().any(|command| arg_is(arg, command)) {
            let script = run_script_index(manager, args, index + 1)?;
            if let Some(resolved) = script_rule(args[script].as_os_str()) {
                return tail_ok(&args[script + 1..], manager.short_watch).then_some(resolved);
            }
            return runtime_entry(manager, &args[script..], at.once);
        }
        if manager.exec.iter().any(|command| arg_is(arg, command)) {
            return manager_exec(rest, at);
        }
        if !manager.bare {
            return None;
        }
        if let Some(resolved) = script_rule(arg.as_os_str()) {
            return tail_ok(rest, manager.short_watch).then_some(resolved);
        }
        if BARE_BINARIES.iter().any(|binary| arg_is(arg, binary)) {
            return resolve_at(arg.to_str()?, rest, at.deeper());
        }
        return runtime_entry(manager, &args[index..], at.once);
    }
    None
}

fn runtime_entry<'a>(manager: &Manager, args: &'a [OsString], once: bool) -> Option<Resolved<'a>> {
    if manager.runtime {
        classify_node(args, once)
    } else {
        None
    }
}

fn script_rule<'a>(script: &OsStr) -> Option<Resolved<'a>> {
    let bytes = script.as_bytes();
    let (family, variant) = match bytes.iter().position(|byte| *byte == b':') {
        Some(colon) => (&bytes[..colon], Some(&bytes[colon + 1..])),
        None => (bytes, None),
    };
    let rule = SCRIPT_RULES
        .iter()
        .find(|rule| rule.names.iter().any(|name| name.as_bytes() == family))?;
    if let Some(variant) = variant {
        let long_running = variant.split(|byte| *byte == b':').any(|segment| {
            LONG_RUNNING_VARIANTS
                .iter()
                .any(|word| word.as_bytes() == segment)
        });
        if !rule.variants || variant.is_empty() || long_running {
            return None;
        }
    }
    Some(Resolved {
        profile: rule.profile,
        script: rule.label,
        vitest_args: None,
    })
}

fn run_script_index(manager: &Manager, args: &[OsString], start: usize) -> Option<usize> {
    let mut index = start;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            index += 1;
            continue;
        }
        match value_option_step(args, index, manager.value_options, true) {
            Err(()) => return None,
            Ok(Some(step)) => {
                index += step;
                continue;
            }
            Ok(None) => {}
        }
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        return Some(index);
    }
    None
}

fn manager_exec<'a>(args: &'a [OsString], at: At) -> Option<Resolved<'a>> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            index += 1;
            continue;
        }
        if arg_is(arg, "-c") || long_flag(arg, "--call") || long_flag(arg, "--shell-mode") {
            return None;
        }
        match value_option_step(args, index, RUNNER_VALUE_OPTIONS, true) {
            Err(()) => return None,
            Ok(Some(step)) => {
                index += step;
                continue;
            }
            Ok(None) => {}
        }
        if arg_starts_with(arg, "-") {
            index += 1;
            continue;
        }
        break;
    }
    let tool = args.get(index)?.to_str()?;
    // Runners accept a version, as in `npx vitest@3 run`.
    let tool = tool.split_once('@').map_or(tool, |(name, _)| name);
    resolve_at(tool, &args[index + 1..], at.deeper())
}

fn classify_node<'a>(args: &'a [OsString], once: bool) -> Option<Resolved<'a>> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg_is(arg, "--") {
            index += 1;
            break;
        }
        if !arg_starts_with(arg, "-") || arg_is(arg, "-") {
            break;
        }
        if is_informational_flag(arg)
            || is_watch_flag(arg)
            || arg_starts_with(arg, "--watch-")
            || arg_starts_with(arg, "--test")
            || long_flag(arg, "--check")
            || arg_is(arg, "-c")
            || arg_is(arg, "--interactive")
            || arg_is(arg, "-i")
            || arg_is(arg, "--run")
            || arg_is(arg, "--v8-options")
            || is_eval_flag(arg)
        {
            return None;
        }
        match value_option_step(args, index, NODE_VALUE_OPTIONS, true) {
            Err(()) => return None,
            Ok(Some(step)) => {
                index += step;
                continue;
            }
            Ok(None) => {}
        }
        index += 1;
    }
    let entry = args.get(index)?.as_os_str();
    let rest = &args[index + 1..];
    match node_entry(entry)? {
        NodeEntry::Tsc => classify_tsc(rest).map(Resolved::plain),
        NodeEntry::Vite => classify_vite(rest).map(Resolved::plain),
        NodeEntry::Vitest => classify_vitest(rest, once).map(|_| Resolved::vitest(rest)),
        NodeEntry::Build => script_tail_ok(rest)
            .then_some(Profile::Build)
            .map(Resolved::plain),
        NodeEntry::Typecheck => script_tail_ok(rest)
            .then_some(Profile::Tsc)
            .map(Resolved::plain),
    }
}

enum NodeEntry {
    Tsc,
    Vite,
    Vitest,
    Build,
    Typecheck,
}

fn node_entry(entry: &OsStr) -> Option<NodeEntry> {
    let parts = path_parts(entry);
    if ends_with(&parts, &[".bin", "tsc"])
        || ends_with(&parts, &["typescript", "bin", "tsc"])
        || ends_with(&parts, &["typescript", "lib", "tsc.js"])
    {
        return Some(NodeEntry::Tsc);
    }
    if ends_with(&parts, &[".bin", "vite"]) || ends_with(&parts, &["vite", "bin", "vite.js"]) {
        return Some(NodeEntry::Vite);
    }
    if ends_with(&parts, &[".bin", "vitest"]) || ends_with(&parts, &["vitest", "vitest.mjs"]) {
        return Some(NodeEntry::Vitest);
    }
    if ends_with(&parts, &["scripts", "build.js"])
        || ends_with(&parts, &["scripts", "build.mjs"])
        || ends_with(&parts, &["scripts", "build.cjs"])
    {
        return Some(NodeEntry::Build);
    }
    if parts.len() >= 2
        && parts[parts.len() - 2] == b"scripts"
        && is_typecheck_filename(parts[parts.len() - 1])
    {
        return Some(NodeEntry::Typecheck);
    }
    None
}

pub(crate) fn path_parts(value: &OsStr) -> Vec<&[u8]> {
    Path::new(value)
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.as_bytes()),
            _ => None,
        })
        .collect()
}

pub(crate) fn ends_with(parts: &[&[u8]], suffix: &[&str]) -> bool {
    parts.len() >= suffix.len()
        && parts[parts.len() - suffix.len()..]
            .iter()
            .zip(suffix)
            .all(|(part, expected)| *part == expected.as_bytes())
}

fn is_typecheck_filename(name: &[u8]) -> bool {
    match name.strip_prefix(b"typecheck.") {
        Some(extension) => ["js", "mjs", "cjs", "ts", "mts", "cts"]
            .iter()
            .any(|candidate| extension == candidate.as_bytes()),
        None => false,
    }
}

fn script_tail_ok(args: &[OsString]) -> bool {
    tail_ok(args, true)
}

/// Whether the arguments after a script name leave it a one-shot run. With
/// `short_watch` unset, `-w` only counts as watch mode after `--`.
fn tail_ok(args: &[OsString], short_watch: bool) -> bool {
    let mut forwarded = short_watch;
    for arg in args {
        if arg_is(arg, "--") {
            forwarded = true;
        } else if is_informational_flag(arg)
            || long_flag(arg, "--watch")
            || (forwarded && arg_is(arg, "-w"))
        {
            return false;
        }
    }
    true
}

fn has_forbidden_before_separator(args: &[OsString]) -> bool {
    for arg in args {
        if arg_is(arg, "--") {
            break;
        }
        if is_informational_flag(arg) || is_watch_flag(arg) {
            return true;
        }
    }
    false
}

fn is_eval_flag(arg: &OsString) -> bool {
    if arg_is(arg, "-e")
        || long_flag(arg, "--eval")
        || arg_is(arg, "-p")
        || long_flag(arg, "--print")
    {
        return true;
    }
    let bytes = arg_bytes(arg);
    (bytes.starts_with(b"-e") || bytes.starts_with(b"-p")) && !bytes.starts_with(b"--")
}

pub(crate) fn is_informational_flag(arg: &OsString) -> bool {
    arg_is(arg, "-h")
        || arg_is(arg, "-v")
        || arg_is(arg, "-V")
        || long_flag(arg, "--help")
        || long_flag(arg, "--version")
        || long_flag(arg, "--showConfig")
        || long_flag(arg, "--dry")
        || long_flag(arg, "--dry-run")
        || long_flag(arg, "--dryRun")
}

fn is_watch_flag(arg: &OsString) -> bool {
    arg_is(arg, "-w") || long_flag(arg, "--watch")
}

fn value_option_step(
    args: &[OsString],
    index: usize,
    options: &[&str],
    short_attached: bool,
) -> Result<Option<usize>, ()> {
    let bytes = arg_bytes(&args[index]);
    for option in options {
        let name = option.as_bytes();
        let attached = (option.starts_with("--")
            && bytes.len() > name.len()
            && bytes.starts_with(name)
            && bytes[name.len()] == b'=')
            || (short_attached
                && !option.starts_with("--")
                && bytes.len() > name.len()
                && bytes.starts_with(name));
        if attached {
            return Ok(Some(1));
        }
        if bytes == name {
            if index + 1 >= args.len() {
                return Err(());
            }
            return Ok(Some(2));
        }
    }
    Ok(None)
}

fn arg_bytes(arg: &OsString) -> &[u8] {
    arg.as_os_str().as_bytes()
}

fn os_is(arg: &OsStr, expected: &str) -> bool {
    arg.as_bytes() == expected.as_bytes()
}

fn arg_is(arg: &OsString, expected: &str) -> bool {
    os_is(arg.as_os_str(), expected)
}

fn arg_starts_with(arg: &OsString, prefix: &str) -> bool {
    arg_bytes(arg).starts_with(prefix.as_bytes())
}

fn long_flag(arg: &OsString, flag: &str) -> bool {
    long_flag_bytes(arg_bytes(arg), flag)
}

/// Whether `bytes` is `flag` alone or `flag=value`.
pub(crate) fn long_flag_bytes(bytes: &[u8], flag: &str) -> bool {
    let name = flag.as_bytes();
    bytes == name
        || (bytes.len() > name.len() && bytes.starts_with(name) && bytes[name.len()] == b'=')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(|item| OsString::from(*item)).collect()
    }

    fn check(tool: &str, items: &[&str]) -> Option<Profile> {
        classify(tool, &args(items), false)
    }

    #[test]
    fn classifies_direct_tsc_compilation_and_exclusions() {
        assert_eq!(check("tsc", &[]), Some(Profile::Tsc));
        assert_eq!(check("tsc", &["-p", "tsconfig.json"]), Some(Profile::Tsc));
        assert_eq!(check("tsc", &["-b"]), Some(Profile::Tsc));
        assert_eq!(check("tsc", &["-b", "project"]), Some(Profile::Tsc));
        assert_eq!(
            check("tsc", &["--build", "tsconfig.json"]),
            Some(Profile::Tsc)
        );
        assert_eq!(check("tsc", &["--noEmit"]), Some(Profile::Tsc));
        assert_eq!(
            check("tsc", &["--project=tsconfig.app.json"]),
            Some(Profile::Tsc)
        );
        assert_eq!(check("tsc", &["src/index.ts"]), Some(Profile::Tsc));
        for items in [
            &["--help"][..],
            &["-h"],
            &["--version"],
            &["-v"],
            &["--showConfig"],
            &["-b", "--dry"],
            &["--watch"],
            &["-w", "-p", "tsconfig.json"],
            &["--init"],
            &["--build", "--clean"],
            &["--listFilesOnly"],
            &["--all"],
        ] {
            assert_eq!(check("tsc", items), None, "tsc {items:?}");
        }
    }

    #[test]
    fn classifies_vite_build_and_rejects_servers_and_lightweight_commands() {
        assert_eq!(check("vite", &["build"]), Some(Profile::Vite));
        assert_eq!(
            check("vite", &["build", "--mode", "production"]),
            Some(Profile::Vite)
        );
        assert_eq!(
            check("vite", &["--config", "vite.config.ts", "build"]),
            Some(Profile::Vite)
        );
        assert_eq!(
            check("vite", &["--mode=production", "build"]),
            Some(Profile::Vite)
        );
        for items in [
            &[][..],
            &["dev"],
            &["serve"],
            &["preview"],
            &["optimize"],
            &["build", "--watch"],
            &["build", "-w"],
            &["build", "--help"],
            &["build", "--version"],
            &["build", "--dry"],
            &["--help", "build"],
            &["--version"],
        ] {
            assert_eq!(check("vite", items), None, "vite {items:?}");
        }
    }

    #[test]
    fn classifies_vitest_run_and_rejects_watch_and_other_commands() {
        assert_eq!(check("vitest", &["run"]), Some(Profile::Vitest));
        assert_eq!(
            check("vitest", &["run", "test/a.test.ts"]),
            Some(Profile::Vitest)
        );
        assert_eq!(check("vitest", &["--run"]), Some(Profile::Vitest));
        assert_eq!(
            check("vitest", &["--run", "--reporter", "json"]),
            Some(Profile::Vitest)
        );
        assert_eq!(
            check("vitest", &["--config", "vitest.config.ts", "run"]),
            Some(Profile::Vitest)
        );
        assert_eq!(
            check("vitest", &["--run", "--project", "web"]),
            Some(Profile::Vitest)
        );
        assert_eq!(
            check("vitest", &["--run", "test/a.test.ts"]),
            Some(Profile::Vitest)
        );
        for items in [
            &[][..],
            &["watch"],
            &["dev"],
            &["bench"],
            &["list"],
            &["run", "--watch"],
            &["--run", "-w"],
            &["--run", "--help"],
            &["--run", "--version"],
            &["--run", "--dry"],
            &["--run", "--showConfig"],
        ] {
            assert_eq!(check("vitest", items), None, "vitest {items:?}");
        }
    }

    #[test]
    fn classifies_pnpm_scripts_global_options_and_exec() {
        assert_eq!(check("pnpm", &["typecheck"]), Some(Profile::Tsc));
        assert_eq!(check("pnpm", &["run", "typecheck"]), Some(Profile::Tsc));
        assert_eq!(check("pnpm", &["build"]), Some(Profile::Build));
        assert_eq!(check("pnpm", &["run", "build"]), Some(Profile::Build));
        for name in ["lint", "test"] {
            assert_eq!(
                check("pnpm", &["--filter", name, "build"]),
                Some(Profile::Build)
            );
        }
        assert_eq!(check("pnpm", &["lint"]), Some(Profile::Build));
        assert_eq!(check("pnpm", &["run", "lint"]), Some(Profile::Build));
        assert_eq!(check("pnpm", &["test"]), Some(Profile::Vitest));
        assert_eq!(check("pnpm", &["run", "test"]), Some(Profile::Vitest));
        assert_eq!(
            check("pnpm", &["--filter", "web", "typecheck"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("pnpm", &["--filter=web", "build"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("pnpm", &["-C", "packages/web", "typecheck"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("pnpm", &["-Cpackages/web", "build"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("pnpm", &["--dir", "packages/web", "run", "build"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("pnpm", &["--dir=packages/web", "run", "typecheck"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("pnpm", &["-F", "app", "exec", "tsc", "-b"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("pnpm", &["run", "--filter", "app", "build"]),
            Some(Profile::Build)
        );
        assert_eq!(check("pnpm", &["exec", "tsc", "-b"]), Some(Profile::Tsc));
        assert_eq!(check("pnpm", &["exec", "tsc", "--version"]), None);
        assert_eq!(
            check("pnpm", &["exec", "vite", "build"]),
            Some(Profile::Vite)
        );
        assert_eq!(
            check("pnpm", &["exec", "vitest", "--run"]),
            Some(Profile::Vitest)
        );
        assert_eq!(
            check("pnpm", &["exec", "node", "scripts/build.js"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("pnpm", &["exec", "--", "tsc", "-p", "tsconfig.json"]),
            Some(Profile::Tsc)
        );
        for items in [
            &[][..],
            &["install"],
            &["dev"],
            &["serve"],
            &["--filter"],
            &["--filter", "web"],
            &["--filter", "web", "install"],
            &["exec"],
            &["exec", "unknown"],
            &["exec", "vitest", "-w"],
            &["exec", "tsc", "-w"],
            &["exec", "prettier", "."],
            &["--watch", "build"],
            &["build", "--watch"],
            &["run", "build", "--watch"],
            &["run", "build", "--", "-w"],
            &["typecheck", "-w"],
            &["typecheck", "--help"],
            &["build", "--dry-run"],
            &["lint", "--watch"],
            &["lint", "-w"],
            &["lint", "--help"],
            &["run", "lint", "--version"],
            &["test", "--watch"],
            &["test", "-w"],
            &["test", "--dry-run"],
            &["test", "--", "-w"],
            &["run", "test", "--watch"],
            &["run", "test", "--", "-w"],
            &["run", "test", "--help"],
            &["--watch", "lint"],
            &["--watch", "test"],
            &["--help", "test"],
        ] {
            assert_eq!(check("pnpm", items), None, "pnpm {items:?}");
        }
    }

    #[test]
    fn exposes_classified_pnpm_lint_and_test_scripts_without_false_positives() {
        let script = |items: &[&str]| script_label("pnpm", &args(items));
        for (items, expected) in [
            (&["lint"][..], Some("lint")),
            (&["run", "lint"], Some("lint")),
            (&["test"], Some("test")),
            (&["run", "test"], Some("test")),
            (&["--filter", "web", "lint"], Some("lint")),
            (&["--filter=web", "run", "test"], Some("test")),
            (&["-C", "packages/web", "test"], Some("test")),
            (&["-Cpackages/web", "run", "lint"], Some("lint")),
            (&["--dir", "packages/web", "run", "lint"], Some("lint")),
            (&["run", "--filter", "app", "lint"], Some("lint")),
            (&["-w", "test"], Some("test")),
            (&["--workspace-root", "run", "lint"], Some("lint")),
            (&["lint", "--fix"], Some("lint")),
            (&["test", "--run"], Some("test")),
            (&["exec", "pnpm", "lint"], Some("lint")),
            (&["lint:fix"], Some("lint")),
            (&["run", "test:unit"], Some("test")),
            (&["test:e2e:ci", "--run"], Some("test")),
            (&["exec", "--", "pnpm", "run", "test"], Some("test")),
        ] {
            assert_eq!(script(items), expected, "script_label {items:?}");
        }

        for items in [
            &[][..],
            &["build"],
            &["run", "build"],
            &["typecheck"],
            &["run", "typecheck"],
            &["dev"],
            &["serve"],
            &["install"],
            &["unknown"],
            &["test:watch"],
            &["lint:dev"],
            &["test:"],
            &["check:fix"],
            &["testing"],
            &["--filter"],
            &["--filter", "lint"],
            &["--filter", "test"],
            &["--filter", "lint", "build"],
            &["--dir", "test", "run", "typecheck"],
            &["-C", "lint", "build"],
            &["--config", "test", "build"],
            &["--registry", "lint"],
            &["lint", "--watch"],
            &["lint", "-w"],
            &["run", "lint", "--watch"],
            &["run", "lint", "-w"],
            &["lint", "--help"],
            &["lint", "--version"],
            &["lint", "--dry-run"],
            &["test", "--watch"],
            &["test", "-w"],
            &["run", "test", "--watch"],
            &["run", "test", "-w"],
            &["test", "--", "-w"],
            &["run", "test", "--", "-w"],
            &["test", "--help"],
            &["test", "--showConfig"],
            &["--watch", "lint"],
            &["--watch", "test"],
            &["--help", "lint"],
            &["exec", "tsc", "-b"],
            &["exec", "vite", "build"],
            &["exec", "vitest", "--run"],
            &["exec", "prettier", "lint"],
            &["exec", "pnpm", "lint", "--watch"],
            &["exec", "pnpm", "test", "--help"],
        ] {
            assert_eq!(script(items), None, "script_label {items:?}");
        }
    }

    #[test]
    fn distinguishes_pnpm_workspace_root_and_bounds_exec_recursion() {
        assert_eq!(check("pnpm", &["-w", "build"]), Some(Profile::Build));
        assert_eq!(check("pnpm", &["-w", "typecheck"]), Some(Profile::Tsc));
        assert_eq!(
            check("pnpm", &["--workspace-root", "run", "build"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("pnpm", &["-w", "exec", "vitest", "run"]),
            Some(Profile::Vitest)
        );
        assert_eq!(check("pnpm", &["-w"]), None);
        assert_eq!(
            check("pnpm", &["exec", "pnpm", "exec", "tsc", "-b"]),
            Some(Profile::Tsc)
        );
        let mut argv = args(&["exec", "tsc", "-b"]);
        for _ in 0..MAX_DEPTH {
            let mut next = vec![OsString::from("exec"), OsString::from("pnpm")];
            next.extend(argv);
            argv = next;
        }
        assert_eq!(classify("pnpm", &argv, false), None);
    }

    #[test]
    fn classifies_node_known_entries_and_runtime_flags() {
        assert_eq!(
            check("node", &["node_modules/typescript/bin/tsc", "-b"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("node", &["typescript/lib/tsc.js", "-p", "tsconfig.json"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("node", &["./node_modules/.bin/tsc", "--noEmit"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("node", &["node_modules/vite/bin/vite.js", "build"]),
            Some(Profile::Vite)
        );
        assert_eq!(
            check(
                "node",
                &["node_modules/.bin/vite", "build", "--mode", "production"]
            ),
            Some(Profile::Vite)
        );
        assert_eq!(
            check("node", &["node_modules/vitest/vitest.mjs", "run"]),
            Some(Profile::Vitest)
        );
        assert_eq!(
            check("node", &["./node_modules/.bin/vitest", "--run"]),
            Some(Profile::Vitest)
        );
        assert_eq!(check("node", &["scripts/build.js"]), Some(Profile::Build));
        assert_eq!(check("node", &["scripts/build.mjs"]), Some(Profile::Build));
        assert_eq!(check("node", &["scripts/build.cjs"]), Some(Profile::Build));
        assert_eq!(
            check("node", &["packages/app/scripts/build.js"]),
            Some(Profile::Build)
        );
        assert_eq!(check("node", &["scripts/typecheck.js"]), Some(Profile::Tsc));
        assert_eq!(
            check("node", &["scripts/typecheck.mjs", "--noEmit"]),
            Some(Profile::Tsc)
        );
        assert_eq!(check("node", &["scripts/typecheck.ts"]), Some(Profile::Tsc));
        assert_eq!(
            check(
                "node",
                &[
                    "--max-old-space-size=4096",
                    "node_modules/typescript/bin/tsc",
                    "-b"
                ]
            ),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check(
                "node",
                &[
                    "--max-old-space-size",
                    "4096",
                    "node_modules/vite/bin/vite.js",
                    "build"
                ]
            ),
            Some(Profile::Vite)
        );
        assert_eq!(
            check("node", &["--require", "dotenv/config", "scripts/build.js"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("node", &["-r", "tsx", "scripts/typecheck.mjs"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check("node", &["--import", "tsx", "scripts/typecheck.ts"]),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check(
                "node",
                &["--experimental-strip-types", "scripts/typecheck.ts"]
            ),
            Some(Profile::Tsc)
        );
        assert_eq!(
            check(
                "node",
                &[
                    "--conditions",
                    "development",
                    "node_modules/.bin/vitest",
                    "run"
                ]
            ),
            Some(Profile::Vitest)
        );
        assert_eq!(
            check("node", &["--inspect=9229", "scripts/build.js"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("node", &["--no-warnings", "--", "scripts/build.js"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("node", &["--env-file=.env", "scripts/build.cjs"]),
            Some(Profile::Build)
        );
    }

    #[test]
    fn rejects_node_arbitrary_scripts_eval_watches_and_unsafe_entries() {
        for items in [
            &[][..],
            &["--max-old-space-size=4096"],
            &["-r", "tsx"],
            &["foo.js"],
            &["build.js"],
            &["scripts/deploy.js"],
            &["scripts/build.ts"],
            &["scripts/typecheck.json"],
            &["--version"],
            &["-v"],
            &["--help"],
            &["-e", "require('typescript')"],
            &["--eval", "x"],
            &["-p", "x"],
            &["--print", "x"],
            &["--check", "scripts/build.js"],
            &["-c", "scripts/build.js"],
            &["-i", "scripts/build.js"],
            &["--watch", "scripts/build.js"],
            &["-w", "scripts/build.js"],
            &["--watch-path", "src", "scripts/build.js"],
            &["--test", "scripts/build.js"],
            &["--run", "build"],
            &["scripts/build.js", "--watch"],
            &["scripts/build.js", "-w"],
            &["scripts/build.js", "--help"],
            &["scripts/build.js", "--version"],
            &["scripts/build.js", "--dry-run"],
            &["scripts/build.js", "--showConfig"],
            &["scripts/typecheck.js", "--watch"],
            &["node_modules/vite/bin/vite.js", "dev"],
            &["node_modules/vite/bin/vite.js", "build", "--watch"],
            &["node_modules/vitest/vitest.mjs"],
            &["node_modules/vitest/vitest.mjs", "--run", "--watch"],
            &["node_modules/vitest/vitest.mjs", "watch"],
            &["node_modules/typescript/bin/tsc", "--showConfig"],
            &["node_modules/typescript/bin/tsc", "-b", "--dry"],
            &["node_modules/.bin/tsc", "--help"],
        ] {
            assert_eq!(check("node", items), None, "node {items:?}");
        }
    }

    #[test]
    fn unknown_tools_and_tool_paths_are_handled_by_basename() {
        assert_eq!(check("npx", &["tsc", "-b"]), Some(Profile::Tsc));
        assert_eq!(check("deno", &["task", "build"]), None);
        assert_eq!(check("", &[]), None);
        assert_eq!(
            check("/usr/local/bin/pnpm", &["-w", "build"]),
            Some(Profile::Build)
        );
        assert_eq!(
            check("/project/node_modules/.bin/vite", &["build"]),
            Some(Profile::Vite)
        );
    }

    #[test]
    fn matches_script_families_and_variants_from_one_table() {
        use Profile::{Build, Tsc, Vitest};
        for (script, expected) in [
            ("build", Some(Build)),
            ("build:prod", Some(Build)),
            ("build:web:release", Some(Build)),
            ("test", Some(Vitest)),
            ("test:unit", Some(Vitest)),
            ("typecheck", Some(Tsc)),
            ("typecheck:app", Some(Tsc)),
            ("type-check", Some(Tsc)),
            ("lint", Some(Build)),
            ("lint:fix", Some(Build)),
            ("check", Some(Tsc)),
            ("check:types", None),
            ("build:watch", None),
            ("build:lib:watch", None),
            ("test:watch", None),
            ("lint:dev", None),
            ("build:serve", None),
            ("build:", None),
            ("builder", None),
            ("prebuild", None),
            ("dev", None),
            ("start", None),
            ("", None),
        ] {
            assert_eq!(check("pnpm", &[script]), expected, "pnpm {script}");
            assert_eq!(
                check("pnpm", &["run", script]),
                expected,
                "pnpm run {script}"
            );
            assert_eq!(
                script_profile(OsStr::new(script), &[]),
                expected,
                "script {script}"
            );
        }
        assert_eq!(
            script_profile(OsStr::new("build"), &args(&["--watch"])),
            None
        );
        assert_eq!(script_profile(OsStr::new("test"), &args(&["-w"])), None);
        assert_eq!(script_profile(OsStr::new("lint"), &args(&["--help"])), None);
        assert_eq!(
            script_profile(OsStr::new("build:prod"), &args(&["--mode", "x"])),
            Some(Build)
        );
    }

    #[test]
    fn runs_local_binaries_named_without_exec() {
        assert_eq!(check("pnpm", &["tsc", "--noEmit"]), Some(Profile::Tsc));
        assert_eq!(check("pnpm", &["vitest", "run"]), Some(Profile::Vitest));
        assert_eq!(
            check("pnpm", &["--filter", "web", "vite", "build"]),
            Some(Profile::Vite)
        );
        assert_eq!(check("yarn", &["tsc", "-b"]), Some(Profile::Tsc));
        assert_eq!(check("pnpm", &["vitest"]), None);
        assert_eq!(check("pnpm", &["vite", "dev"]), None);
        assert_eq!(check("pnpm", &["tsc", "--watch"]), None);
        assert_eq!(check("npm", &["tsc", "-b"]), None);
    }

    #[test]
    fn classifies_npm_scripts_tests_and_exec() {
        use Profile::{Build, Tsc, Vite, Vitest};
        for (items, expected) in [
            (&["run", "build"][..], Build),
            (&["run-script", "typecheck"], Tsc),
            (&["run", "lint:ci"], Build),
            (&["run", "test:unit"], Vitest),
            (&["test"], Vitest),
            (&["t"], Vitest),
            (&["tst", "--", "--run"], Vitest),
            (&["--prefix", "web", "run", "build"], Build),
            (&["-w", "web", "run", "build"], Build),
            (&["run", "build", "-w", "web"], Build),
            (&["run", "build", "--workspace=web"], Build),
            (&["run", "build", "--", "--mode", "production"], Build),
            (&["exec", "--", "vite", "build"], Vite),
            (&["exec", "--yes", "--", "tsc", "-b"], Tsc),
            (&["x", "vitest", "run"], Vitest),
            (&["exec", "--package", "typescript", "tsc", "-b"], Tsc),
        ] {
            assert_eq!(check("npm", items), Some(expected), "npm {items:?}");
        }
        for items in [
            &[][..],
            &["install"],
            &["ci"],
            &["build"],
            &["start"],
            &["run"],
            &["run", "dev"],
            &["run", "build:watch"],
            &["run", "build", "--watch"],
            &["run", "build", "--", "-w"],
            &["run", "build", "--help"],
            &["--version"],
            &["-v"],
            &["test", "--", "--watch"],
            &["exec", "-c", "tsc -b"],
            &["exec", "--call", "tsc -b"],
            &["exec", "prettier", "."],
            &["exec"],
            &["--prefix"],
        ] {
            assert_eq!(check("npm", items), None, "npm {items:?}");
        }
    }

    #[test]
    fn classifies_yarn_scripts_workspaces_and_binaries() {
        use Profile::{Build, Tsc, Vitest};
        for (items, expected) in [
            (&["build"][..], Build),
            (&["run", "build"], Build),
            (&["typecheck"], Tsc),
            (&["test:unit"], Vitest),
            (&["--cwd", "web", "lint"], Build),
            (&["workspace", "web", "build"], Build),
            (&["workspace", "web", "run", "test"], Vitest),
            (&["exec", "vitest", "run"], Vitest),
            (&["vitest", "--run"], Vitest),
        ] {
            assert_eq!(check("yarn", items), Some(expected), "yarn {items:?}");
        }
        for items in [
            &[][..],
            &["install"],
            &["add", "build"],
            &["dev"],
            &["workspace", "build"],
            &["build", "--watch"],
            &["build", "-w"],
            &["run", "test", "--help"],
            &["--version"],
        ] {
            assert_eq!(check("yarn", items), None, "yarn {items:?}");
        }
    }

    #[test]
    fn classifies_bun_scripts_builtins_and_entries() {
        use Profile::{Build, Tsc, Vite, Vitest};
        for (items, expected) in [
            (&["run", "build"][..], Build),
            (&["run", "typecheck"], Tsc),
            (&["build", "./src/index.ts", "--outdir", "dist"], Build),
            (&["test"], Vitest),
            (&["test", "--bail"], Vitest),
            (&["lint"], Build),
            (&["--cwd", "web", "run", "test:unit"], Vitest),
            (&["x", "vite", "build"], Vite),
            (&["vitest", "run"], Vitest),
            (&["scripts/build.js"], Build),
            (&["run", "scripts/build.mjs"], Build),
            (&["node_modules/.bin/tsc", "-b"], Tsc),
        ] {
            assert_eq!(check("bun", items), Some(expected), "bun {items:?}");
        }
        for items in [
            &[][..],
            &["install"],
            &["add", "vite"],
            &["dev"],
            &["run", "dev"],
            &["run"],
            &["--watch", "run", "build"],
            &["build", "--watch"],
            &["test", "--watch"],
            &["run", "build", "-w"],
            &["--version"],
            &["x", "prettier", "."],
            &["scripts/deploy.js"],
            &["scripts/build.js", "--watch"],
        ] {
            assert_eq!(check("bun", items), None, "bun {items:?}");
        }
        assert_eq!(
            check("/opt/bun/bin/bun", &["run", "build"]),
            Some(Profile::Build)
        );
    }

    #[test]
    fn preserves_raw_argument_bytes_without_lossy_conversion() {
        let invalid_entry = OsString::from_vec(b"scripts/build.js\xff".to_vec());
        assert_eq!(classify("node", &[invalid_entry], false), None);

        let invalid_tool = OsString::from_vec(vec![0xff]);
        let argv = vec![OsString::from("exec"), invalid_tool];
        assert_eq!(classify("pnpm", &argv, false), None);

        let dir = OsString::from_vec(vec![b'p', 0xff]);
        let argv = vec![OsString::from("--dir"), dir, OsString::from("build")];
        assert_eq!(classify("pnpm", &argv, false), Some(Profile::Build));

        let project = OsString::from_vec(b"tsconfig.\xff".to_vec());
        let argv = vec![OsString::from("-b"), project];
        assert_eq!(classify("tsc", &argv, false), Some(Profile::Tsc));
    }

    #[test]
    fn classifies_package_runners_and_their_labels() {
        for items in [
            &["tsc", "--noEmit"][..],
            &["--yes", "-p", "typescript", "tsc", "-b"],
            &["typescript/bin/tsc"],
            &["tsc@5.9.2", "--noEmit"],
        ] {
            assert_eq!(check("npx", items), Some(Profile::Tsc), "{items:?}");
        }
        assert_eq!(check("bunx", &["vitest", "run"]), Some(Profile::Vitest));
        assert_eq!(
            check("pnpm", &["dlx", "vite", "build"]),
            Some(Profile::Vite)
        );
        for items in [
            &["prettier", "--check", "."][..],
            &["@scope/tool"],
            &["tsc", "--version"],
            &["vite"],
            &["-c", "tsc"],
            &[],
        ] {
            assert_eq!(check("npx", items), None, "{items:?}");
        }
        for tool in ["pnpm", "npm", "yarn", "bun"] {
            assert_eq!(
                script_label(tool, &args(&["run", "lint"])),
                Some("lint"),
                "{tool}"
            );
        }
        assert_eq!(script_label("npx", &args(&["eslint", "."])), Some("lint"));
        assert_eq!(script_label("npm", &args(&["run", "build"])), None);
    }

    #[test]
    fn vitest_without_a_mode_counts_only_when_it_cannot_watch() {
        for (tool, items) in [
            ("vitest", &[][..]),
            ("vitest", &["src/unit.test.ts"]),
            ("npx", &["vitest"]),
            ("pnpm", &["vitest", "--project", "web"]),
            ("node", &["node_modules/vitest/vitest.mjs"]),
        ] {
            let items = args(items);
            assert_eq!(classify(tool, &items, true), Some(Profile::Vitest));
            assert_eq!(classify(tool, &items, false), None);
        }
        for items in [&["--watch"][..], &["watch"], &["--ui"], &["list"]] {
            assert_eq!(classify("vitest", &args(items), true), None, "{items:?}");
        }
    }

    #[test]
    fn eslint_counts_for_projects_and_not_for_named_files() {
        for items in [
            &[][..],
            &["."],
            &["src", "--max-warnings", "0"],
            &["--ext", ".ts", "packages/web"],
            &["src/**/*.ts"],
        ] {
            assert_eq!(check("eslint", items), Some(Profile::Build), "{items:?}");
        }
        for items in [
            &["src/one.ts", "src/two.ts"][..],
            &["--fix", "one.ts"],
            &["--version"],
            &["--print-config", "one.ts"],
            &["--stdin"],
        ] {
            assert_eq!(check("eslint", items), None, "{items:?}");
        }
        assert_eq!(
            check("pnpm", &["exec", "eslint", "."]),
            Some(Profile::Build)
        );
    }

    #[test]
    fn bounded_vitest_needs_named_files_and_one_worker() {
        let is = |tool: &str, items: &[&str]| bounded(tool, &args(items));
        let files = ["a.test.ts", "src/b.spec.tsx", "c.test.js"];
        for prefix in [
            &["run", "--maxWorkers=1"][..],
            &["run", "--maxWorkers", "1"],
            &["--run", "--maxWorkers=1", "--reporter", "dot"],
        ] {
            let call: Vec<_> = prefix.iter().chain(&files).copied().collect();
            assert!(is("vitest", &call), "{call:?}");
            let nested: Vec<_> = ["exec", "vitest"].iter().chain(&call).copied().collect();
            assert!(is("pnpm", &nested), "{nested:?}");
            let separated: Vec<_> = ["exec", "--", "vitest"]
                .iter()
                .chain(&call)
                .copied()
                .collect();
            assert!(is("npm", &separated), "{separated:?}");
        }
        for (tool, call) in [
            ("vitest", &["run", "--maxWorkers=1"][..]),
            ("vitest", &["run", "a.test.ts", "b.test.ts", "c.test.ts"]),
            ("vitest", &["run", "--maxWorkers=2", "a.test.ts"]),
            ("vitest", &["run", "--maxWorkers=100%", "a.test.ts"]),
            (
                "vitest",
                &["run", "--maxWorkers=1", "--maxWorkers=4", "a.test.ts"],
            ),
            ("vitest", &["run", "--maxWorkers=1", "src"]),
            ("vitest", &["run", "--maxWorkers=1", "a.test.ts", "src"]),
            ("vitest", &["run", "--maxWorkers=1", "*.test.ts"]),
            ("vitest", &["related", "--maxWorkers=1", "a.test.ts"]),
            (
                "vitest",
                &["run", "--maxWorkers=1", "--coverage", "a.test.ts"],
            ),
            (
                "vitest",
                &["run", "--maxWorkers=1", "--diff.aAnnotation", "a.test.ts"],
            ),
            (
                "vitest",
                &["run", "--maxWorkers=1", "--silent", "a.test.ts"],
            ),
            ("vitest", &["run", "--maxWorkers=1", "--", "a.test.ts"]),
            (
                "npm",
                &["exec", "vitest", "run", "--maxWorkers=1", "a.test.ts"],
            ),
            (
                "pnpm",
                &[
                    "--filter-prod",
                    "./packages/*",
                    "exec",
                    "vitest",
                    "run",
                    "--maxWorkers=1",
                    "a.test.ts",
                ],
            ),
            ("pnpm", &["test", "--maxWorkers=1", "a.test.ts"]),
            ("tsc", &["--maxWorkers=1", "a.test.ts"]),
        ] {
            assert!(!is(tool, call), "{tool} {call:?}");
        }
    }

    #[test]
    fn classifies_small_named_vitest_runs_and_rejects_broad_or_recursive_forms() {
        let small_cases = |tool: &str, items: &[&str]| small(tool, &args(items));
        for (tool, items) in [
            ("vitest", &["run", "a.test.ts"][..]),
            ("vitest", &["run", "src/a.test.ts", "src/b.spec.tsx"]),
            ("/usr/local/bin/vitest", &["run", "a.spec.js"]),
            ("pnpm", &["exec", "vitest", "run", "a.test.mts"]),
            ("pnpm", &["vitest", "run", "a.test.cts"]),
            ("npx", &["vitest", "run", "a.test.mjs"]),
            ("npm", &["exec", "vitest", "run", "a.test.cjs"]),
            ("yarn", &["vitest", "run", "a.test.jsx"]),
            ("bunx", &["vitest", "run", "a.test.tsx"]),
            (
                "node",
                &["node_modules/vitest/vitest.mjs", "run", "a.test.ts"],
            ),
            ("vitest", &["--run", "a.test.ts"]),
            ("vitest", &["a.test.ts"]),
            ("vitest", &["run", "a.test.ts", "--coverage=false"]),
            (
                "vitest",
                &["--config", "vitest.config.ts", "run", "a.test.ts"],
            ),
            (
                "pnpm",
                &["exec", "--", "vitest", "run", "tests/unit.spec.ts"],
            ),
            ("npx", &["vitest@3", "run", "a.test.ts"]),
        ] {
            assert!(small_cases(tool, items), "{tool} {items:?}");
        }

        for (tool, items) in [
            ("vitest", &["run"][..]),
            ("vitest", &["run", "a.test.ts", "b.test.ts", "c.test.ts"]),
            ("vitest", &["run", "a.ts"]),
            ("vitest", &["run", "a.test.json"]),
            ("vitest", &["run", "--", "a.test.ts"]),
            ("vitest", &["run", "--unclear", "a.test.ts"]),
            (
                "pnpm",
                &["--filter-prod", "app", "exec", "vitest", "run", "a.test.ts"],
            ),
            ("vitest", &["run", "*.test.ts"]),
            ("vitest", &["run", "a?.test.ts"]),
            ("vitest", &["run", "a[1].test.ts"]),
            ("vitest", &["run", "a{b}.test.ts"]),
            ("vitest", &["run", "$HOME/a.test.ts"]),
            ("vitest", &["run", "`a`.test.ts"]),
            ("vitest", &["run", "a.test.ts", "--coverage"]),
            ("vitest", &["run", "a.test.ts", "--coverage=true"]),
            ("vitest", &["run", "a.test.ts", "--coverage.enabled=false"]),
            ("vitest", &["run", "a.test.ts", "--coverage", "false"]),
            ("vitest", &["run", "a.test.ts", "--browser"]),
            ("vitest", &["run", "a.test.ts", "--browser=chromium"]),
            ("vitest", &["run", "a.test.ts", "--browser.headless=false"]),
            ("vitest", &["run", "--project", "web", "a.test.ts"]),
            ("vitest", &["run", "--workspace", "web", "a.test.ts"]),
            ("vitest", &["related", "a.test.ts"]),
            ("vitest", &["watch", "a.test.ts"]),
            ("vitest", &["--ui", "a.test.ts"]),
            ("vitest", &["run", "a.test.ts", "-w"]),
            ("vitest", &["run", "a.test.ts", "--watch"]),
            ("pnpm", &["-r", "exec", "vitest", "run", "a.test.ts"]),
            (
                "pnpm",
                &["--recursive", "exec", "vitest", "run", "a.test.ts"],
            ),
            (
                "pnpm",
                &["--filter", "web", "exec", "vitest", "run", "a.test.ts"],
            ),
            ("pnpm", &["-F", "web", "exec", "vitest", "run", "a.test.ts"]),
            (
                "pnpm",
                &["--workspaces", "exec", "vitest", "run", "a.test.ts"],
            ),
            ("pnpm", &["-ws", "exec", "vitest", "run", "a.test.ts"]),
            ("yarn", &["workspace", "web", "vitest", "run", "a.test.ts"]),
            ("vitest", &["run", "a.test.ts", "--parallel"]),
            ("pnpm", &["test", "--", "a.test.ts"]),
            ("pnpm", &["run", "test", "--", "a.test.ts"]),
            ("npm", &["test", "--", "a.test.ts"]),
            ("yarn", &["test", "a.test.ts"]),
            ("bun", &["test", "a.test.ts"]),
            ("deno", &["vitest", "run", "a.test.ts"]),
        ] {
            assert!(!small_cases(tool, items), "{tool} {items:?}");
        }
    }
}
