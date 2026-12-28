//! Local, advisory process observations. Never persist or export command lines,
//! environments or process identities. Only the opt-in guard can pause admission.
use crate::{
    adapters,
    calibration::Profile,
    identity::{Identity, same_process},
    javascript::{
        self, BUN_VALUE_OPTIONS, NODE_VALUE_OPTIONS, NPM_VALUE_OPTIONS, PNPM_VALUE_OPTIONS,
        RUNNER_VALUE_OPTIONS, YARN_VALUE_OPTIONS, ends_with as path_ends_with,
        is_informational_flag as is_informational_arg, long_flag_bytes as long_flag_is, path_parts,
    },
    shims,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::Path,
};

#[cfg(any(test, target_os = "linux"))]
mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BuildMatch {
    profile: Profile,
    direct_node: bool,
    wrapper: bool,
}

struct Process {
    small: bool,
    script: bool,
    session: Option<String>,
    declared: Option<&'static str>,
    orca: bool,
    id: Identity,
    build: Option<BuildMatch>,
    agent: Option<&'static str>,
    path: &'static str,
    /// Per-tool coverage behind the worst-case `path`.
    tools: ToolCoverage,
    herdr: &'static str,
    rss: Option<u64>,
}

/// Coverage state of each measured shimmed tool on one process `PATH`.
type ToolCoverage = Vec<(&'static str, &'static str)>;

fn base(value: &OsStr) -> &str {
    Path::new(value)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("")
}

fn agent_name(argv: &[OsString]) -> Option<&'static str> {
    let name = base(argv.first()?);
    let agent = match name {
        "node" | "bun" => {
            let script = Path::new(argv.get(1)?);
            if script.ends_with("claude-code/cli.js") {
                return Some("claude");
            }
            if script.ends_with("pi-coding-agent/dist/cli.js") {
                return Some("pi");
            }
            base(script.as_os_str()).trim_end_matches(".js")
        }
        other => other,
    };
    crate::origin::known_agent(agent)
}

/// Coverage of one tool on `path`: `None` when no real copy exists outside
/// the managed directory, so there is nothing to measure.
fn tool_coverage(tool: &str, path: &OsStr, dir: &Path, binary: &Path) -> Option<&'static str> {
    let mut shim = false;
    for (n, entry) in std::env::split_paths(path).enumerate() {
        if n >= 128 || !entry.is_absolute() {
            return Some("unknown");
        }
        let file = entry.join(tool);
        match file.metadata() {
            Ok(m) if m.is_file() && adapters::is_executable(&m) => {}
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Some("unknown"),
        };
        if entry == dir {
            if !file.is_symlink() || !adapters::same_executable(&file, binary) {
                return Some("broken");
            }
            shim = true;
        } else if adapters::same_executable(&file, binary) {
            return Some("broken");
        } else {
            return Some(if shim { "covered" } else { "missing" });
        }
    }
    None
}

/// Measure every managed shim whose real tool is on `path`. Standard tools
/// are always expected. Optional ones count only once their shim is linked,
/// so a host without pnpm or without the extended profile is not penalized.
fn tool_coverages(path: &OsStr, dir: &Path, binary: &Path) -> ToolCoverage {
    let mut tools = Vec::new();
    for &tool in shims::MANAGED {
        if !shims::STANDARD.contains(&tool) && dir.join(tool).symlink_metadata().is_err() {
            continue;
        }
        if let Some(state) = tool_coverage(tool, path, dir, binary) {
            tools.push((tool, state));
        }
    }
    tools
}

/// Worst-case state across the measured tools, or `unknown` without any.
fn worst_coverage(tools: &[(&'static str, &'static str)]) -> &'static str {
    tools
        .iter()
        .map(|(_, state)| *state)
        .max_by_key(|state| path_rank(state))
        .unwrap_or("unknown")
}

#[cfg(test)]
fn coverage(path: &OsStr, dir: &Path, binary: &Path) -> &'static str {
    worst_coverage(&tool_coverages(path, dir, binary))
}

const MAX_CLASSIFY_DEPTH: u8 = 6;

const BUN_RUN_VALUE_OPTIONS: &[&str] = &[
    "--cwd",
    "--filter",
    "--env-file",
    "--elide-lines",
    "--conditions",
    "--preload",
    "--inspect-port",
];

const DENO_GLOBAL_VALUE_OPTIONS: &[&str] = &[
    "--config",
    "-c",
    "--import-map",
    "--lock",
    "--cert",
    "--location",
    "--log-level",
];

const DENO_RUN_VALUE_OPTIONS: &[&str] = &[
    "--config",
    "-c",
    "--import-map",
    "--loader",
    "--lock",
    "--cert",
    "--location",
    "--seed",
    "--v8-flags",
    "--node-modules-dir",
    "--env-file",
    "--ext",
    "--log-level",
    "--inspect-port",
    "--conditions",
    "--permission-set",
];

const DENO_TASK_VALUE_OPTIONS: &[&str] = &[
    "--cwd",
    "--config",
    "-c",
    "--env-file",
    "--filter",
    "--node-modules-dir",
];

const TS_RUNNER_VALUE_OPTIONS: &[&str] = &[
    "--tsconfig",
    "--project",
    "-P",
    "--compiler",
    "--compiler-options",
    "--ignore",
    "--scope",
    "--scope-dir",
    "--env-file",
    "--env-file-if-exists",
    "--conditions",
    "--import",
    "--loader",
    "--require",
    "-r",
    "--max-old-space-size",
    "--input-type",
    "--inspect-port",
    "--debug-port",
    "--title",
    "--disable-warning",
];

const VOLTA_VALUE_OPTIONS: &[&str] = &[
    "--node",
    "--npm",
    "--yarn",
    "--pnpm",
    "--node-version",
    "--toolchain",
];

const MISE_VALUE_OPTIONS: &[&str] = &["-C", "--cd", "--dir", "--env"];

const ASDF_VALUE_OPTIONS: &[&str] = &["--asdf-dir", "--asdf-data-dir", "--asdf-config"];

const FNM_VALUE_OPTIONS: &[&str] = &["--using", "--fnm-dir", "--log-level"];

fn arg_bytes(arg: &OsString) -> &[u8] {
    arg.as_os_str().as_bytes()
}

fn flag_is(value: &[u8], flag: &str) -> bool {
    value == flag.as_bytes()
}

fn is_watch_arg(arg: &OsString) -> bool {
    let value = arg_bytes(arg);
    value == b"-w"
        || value == b"-W"
        || long_flag_is(value, "--watch")
        || value.starts_with(b"--watch-")
        || long_flag_is(value, "--watch-all")
        || long_flag_is(value, "--watchAll")
}

fn is_long_watch_arg(arg: &OsString) -> bool {
    let value = arg_bytes(arg);
    long_flag_is(value, "--watch")
        || value.starts_with(b"--watch-")
        || long_flag_is(value, "--watch-all")
        || long_flag_is(value, "--watchAll")
}

fn is_hot_arg(arg: &OsString) -> bool {
    let value = arg_bytes(arg);
    long_flag_is(value, "--hot") || long_flag_is(value, "--hot-reload")
}

fn is_eval_node_arg(arg: &OsString) -> bool {
    let value = arg_bytes(arg);
    flag_is(value, "-e")
        || long_flag_is(value, "--eval")
        || flag_is(value, "-p")
        || long_flag_is(value, "--print")
        || (value.starts_with(b"-e") || value.starts_with(b"-p")) && !value.starts_with(b"--")
}

fn skip_value_option(args: &[OsString], index: usize, options: &[&str]) -> Option<usize> {
    let value = arg_bytes(&args[index]);
    for option in options {
        let name = option.as_bytes();
        if value == name {
            return Some(if index + 1 < args.len() { 2 } else { 1 });
        }
        let attached = if option.starts_with("--") {
            value.len() > name.len() && value.starts_with(name) && value[name.len()] == b'='
        } else {
            value.len() > name.len() && value.starts_with(name)
        };
        if attached {
            return Some(1);
        }
    }
    None
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn option_value(args: &[OsString], index: usize) -> &[u8] {
    let value = arg_bytes(&args[index]);
    if let Some(position) = value.iter().position(|byte| *byte == b'=') {
        return &value[position + 1..];
    }
    args.get(index + 1).map_or(&[], |arg| arg_bytes(arg))
}

fn is_ts_runtime_option(value: &[u8]) -> bool {
    flag_is(value, "--import")
        || value.starts_with(b"--import=")
        || flag_is(value, "--loader")
        || value.starts_with(b"--loader=")
        || flag_is(value, "--experimental-loader")
        || value.starts_with(b"--experimental-loader=")
        || flag_is(value, "--require")
        || value.starts_with(b"--require=")
        || (value.starts_with(b"-r") && !value.starts_with(b"--"))
}

fn value_enables_ts_runtime(value: &[u8]) -> bool {
    contains_bytes(value, b"tsx")
        || contains_bytes(value, b"ts-node")
        || contains_bytes(value, b"typescript")
}

fn has_watch_or_info(args: &[OsString]) -> bool {
    args.iter()
        .any(|arg| is_watch_arg(arg) || is_informational_arg(arg))
}

#[derive(Clone, Copy)]
enum NodeCli {
    Pnpm,
    Pnpx,
    Npm,
    Npx,
    Yarn,
    Corepack,
    Tsx,
    TsNode,
}

fn node_cli(value: &OsStr) -> Option<NodeCli> {
    let parts = path_parts(value);
    let name = *parts.last()?;
    let cli = match name {
        b"pnpm" | b"pnpm.cjs" | b"pnpm.js" | b"pnpm.mjs" => NodeCli::Pnpm,
        b"pnpx" | b"pnpx.cjs" | b"pnpx.js" | b"pnpx.mjs" => NodeCli::Pnpx,
        b"npm-cli.js" | b"npm-cli.mjs" | b"npm-cli.cjs" => NodeCli::Npm,
        b"npx-cli.js" | b"npx-cli.mjs" | b"npx-cli.cjs" => NodeCli::Npx,
        b"yarn" | b"yarn.js" | b"yarn.cjs" | b"yarn.mjs" => NodeCli::Yarn,
        b"corepack" | b"corepack.js" | b"corepack.cjs" | b"corepack.mjs" => NodeCli::Corepack,
        b"tsx" | b"tsx-esm" => NodeCli::Tsx,
        b"ts-node" | b"ts-node-esm" => NodeCli::TsNode,
        _ if path_ends_with(&parts, &["tsx", "dist", "cli.mjs"])
            || path_ends_with(&parts, &["tsx", "dist", "cli.cjs"]) =>
        {
            NodeCli::Tsx
        }
        _ if path_ends_with(&parts, &["ts-node", "dist", "bin.js"])
            || path_ends_with(&parts, &["ts-node", "dist", "bin.cjs"])
            || path_ends_with(&parts, &["ts-node", "dist", "bin.mjs"]) =>
        {
            NodeCli::TsNode
        }
        _ if path_ends_with(&parts, &["yarn", "lib", "cli.js"]) => NodeCli::Yarn,
        _ => return None,
    };
    Some(cli)
}

fn classify_script(script: &OsStr, tail: &[OsString]) -> Option<Profile> {
    if tail.iter().any(is_watch_arg) {
        return None;
    }
    javascript::script_profile(script, tail)
}

/// Profile of the script named after a `run` style subcommand. `options` are
/// the value-taking options of the runner that may precede the script name.
fn run_script_profile(args: &[OsString], start: usize, options: &[&str]) -> Option<Profile> {
    let mut index = start;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            continue;
        }
        if is_watch_arg(arg) || is_informational_arg(arg) {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, options) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let script = args.get(index)?;
    classify_script(script.as_os_str(), &args[index + 1..])
}

fn ts_script_profile(entry: &OsStr, rest: &[OsString]) -> Option<Profile> {
    if has_watch_or_info(rest) {
        return None;
    }
    let parts = path_parts(entry);
    if (path_ends_with(&parts, &["scripts", "build.ts"])
        || path_ends_with(&parts, &["scripts", "build.mts"])
        || path_ends_with(&parts, &["scripts", "build.cts"]))
        && !rest.iter().any(is_hot_arg)
    {
        return Some(Profile::Build);
    }
    None
}

struct ParsedNode<'a> {
    entry: Option<(&'a OsString, &'a [OsString])>,
    run: Option<(&'a OsStr, &'a [OsString])>,
    ts_runtime: bool,
}

fn parse_node_args(args: &[OsString]) -> Option<ParsedNode<'_>> {
    let mut index = 0;
    let mut ts_runtime = false;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            return Some(ParsedNode {
                entry: args.get(index).map(|entry| (entry, &args[index + 1..])),
                run: None,
                ts_runtime,
            });
        }
        if value == b"-" || !value.starts_with(b"-") {
            return Some(ParsedNode {
                entry: Some((arg, &args[index + 1..])),
                run: None,
                ts_runtime,
            });
        }
        if is_watch_arg(arg)
            || value.starts_with(b"--watch-")
            || is_informational_arg(arg)
            || flag_is(value, "-c")
            || flag_is(value, "--check")
            || flag_is(value, "-i")
            || flag_is(value, "--interactive")
            || flag_is(value, "--v8-options")
            || is_eval_node_arg(arg)
            || value == b"--test"
            || value.starts_with(b"--test-")
        {
            return None;
        }
        if value == b"--run" {
            let script = args.get(index + 1)?;
            return Some(ParsedNode {
                entry: None,
                run: Some((script.as_os_str(), &args[index + 2..])),
                ts_runtime,
            });
        }
        if let Some(rest) = value.strip_prefix(b"--run=") {
            if rest.is_empty() {
                return None;
            }
            return Some(ParsedNode {
                entry: None,
                run: Some((OsStr::from_bytes(rest), &args[index + 1..])),
                ts_runtime,
            });
        }
        if let Some(step) = skip_value_option(args, index, NODE_VALUE_OPTIONS) {
            if is_ts_runtime_option(value) && value_enables_ts_runtime(option_value(args, index)) {
                ts_runtime = true;
            }
            index += step;
            continue;
        }
        if flag_is(value, "--experimental-strip-types")
            || value.starts_with(b"--experimental-strip-types=")
            || flag_is(value, "--experimental-transform-types")
            || value.starts_with(b"--experimental-transform-types=")
        {
            ts_runtime = true;
        }
        index += 1;
    }
    None
}

fn classify_node(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    if args.iter().any(is_watch_arg) {
        return None;
    }
    if let Some(profile) = adapters::profile("node", args) {
        return Some(BuildMatch {
            profile,
            direct_node,
            wrapper: false,
        });
    }
    let parsed = parse_node_args(args)?;
    if let Some((script, rest)) = parsed.run {
        return Some(BuildMatch {
            profile: classify_script(script, rest)?,
            direct_node,
            wrapper: false,
        });
    }
    let (entry, rest) = parsed.entry?;
    if matches!(base(entry), "tsc" | "tsc.js" | "tsc.cjs" | "tsc.mjs") {
        return Some(BuildMatch {
            profile: adapters::profile("tsc", rest)?,
            direct_node,
            wrapper: false,
        });
    }
    if let Some(cli) = node_cli(entry.as_os_str()) {
        let mut matched = match cli {
            NodeCli::Pnpm => classify_pnpm(rest, direct_node, false, depth + 1)?,
            NodeCli::Pnpx => classify_package_runner(rest, direct_node, depth + 1)?,
            NodeCli::Npm => classify_npm(rest, direct_node, depth + 1)?,
            NodeCli::Npx => classify_package_runner(rest, direct_node, depth + 1)?,
            NodeCli::Yarn => classify_yarn(rest, direct_node, depth + 1)?,
            NodeCli::Corepack => classify_corepack(rest, direct_node, depth + 1)?,
            NodeCli::Tsx => classify_tsx(rest, direct_node, depth + 1)?,
            NodeCli::TsNode => classify_ts_node(rest, direct_node, depth + 1)?,
        };
        matched.direct_node = direct_node;
        return Some(matched);
    }
    if parsed.ts_runtime
        && let Some(profile) = ts_script_profile(entry.as_os_str(), rest)
    {
        return Some(BuildMatch {
            profile,
            direct_node,
            wrapper: false,
        });
    }
    None
}

fn classify_pnpm(
    args: &[OsString],
    direct_node: bool,
    wrapper: bool,
    depth: u8,
) -> Option<BuildMatch> {
    if args.iter().any(is_long_watch_arg) {
        return None;
    }
    if let Some(profile) = adapters::profile("pnpm", args) {
        return Some(BuildMatch {
            profile,
            direct_node,
            wrapper,
        });
    }
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" || value == b"-" {
            return None;
        }
        if is_long_watch_arg(arg) || is_informational_arg(arg) {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, PNPM_VALUE_OPTIONS) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        if value == b"dlx" {
            let mut matched = classify_package_runner(&args[index + 1..], direct_node, depth + 1)?;
            matched.direct_node = direct_node;
            matched.wrapper = true;
            return Some(matched);
        }
        if value == b"exec" {
            let mut rest = &args[index + 1..];
            while rest.first().is_some_and(|arg| arg_bytes(arg) == b"--") {
                rest = &rest[1..];
            }
            if rest
                .first()
                .is_some_and(|arg| arg_bytes(arg).starts_with(b"-"))
            {
                return None;
            }
            let mut matched = classify_invocation(rest, depth + 1)?;
            matched.direct_node |= direct_node;
            return Some(matched);
        }
        return None;
    }
    None
}

fn classify_package_runner(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if is_watch_arg(arg) || is_informational_arg(arg) {
            return None;
        }
        if flag_is(value, "-c")
            || flag_is(value, "--call")
            || value.starts_with(b"--call=")
            || flag_is(value, "--shell-mode")
            || value.starts_with(b"--shell-mode=")
        {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, RUNNER_VALUE_OPTIONS) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let mut matched = classify_invocation(args.get(index..)?, depth + 1)?;
    matched.direct_node |= direct_node;
    matched.wrapper = true;
    Some(matched)
}

fn classify_npm(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if is_long_watch_arg(arg) || is_informational_arg(arg) {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, NPM_VALUE_OPTIONS) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let command = args.get(index)?;
    let value = arg_bytes(command);
    if value == b"run" || value == b"run-script" {
        return Some(BuildMatch {
            profile: run_script_profile(args, index + 1, NPM_VALUE_OPTIONS)?,
            direct_node,
            wrapper: true,
        });
    }
    if value == b"exec" || value == b"x" {
        let mut matched = classify_package_runner(&args[index + 1..], direct_node, depth + 1)?;
        matched.direct_node |= direct_node;
        matched.wrapper = true;
        return Some(matched);
    }
    if value == b"test" || value == b"t" || value == b"tst" {
        let profile = classify_script(command.as_os_str(), &args[index + 1..])?;
        return Some(BuildMatch {
            profile,
            direct_node,
            wrapper: true,
        });
    }
    None
}

fn classify_yarn(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if is_long_watch_arg(arg) || is_informational_arg(arg) {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, YARN_VALUE_OPTIONS) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let command = args.get(index)?;
    let value = arg_bytes(command);
    if value == b"run" {
        return Some(BuildMatch {
            profile: run_script_profile(args, index + 1, YARN_VALUE_OPTIONS)?,
            direct_node,
            wrapper: true,
        });
    }
    if value == b"exec" || value == b"dlx" {
        let mut matched = classify_package_runner(&args[index + 1..], direct_node, depth + 1)?;
        matched.direct_node |= direct_node;
        matched.wrapper = true;
        return Some(matched);
    }
    if value == b"node" {
        let mut matched = classify_node(&args[index + 1..], direct_node, depth + 1)?;
        matched.wrapper = true;
        return Some(matched);
    }
    if let Some(mut matched) = classify_invocation(&args[index..], depth + 1) {
        matched.direct_node |= direct_node;
        matched.wrapper = true;
        return Some(matched);
    }
    let profile = classify_script(command.as_os_str(), &args[index + 1..])?;
    Some(BuildMatch {
        profile,
        direct_node,
        wrapper: true,
    })
}

fn classify_js_entry(
    args: &[OsString],
    direct_node: bool,
    wrapper: bool,
    ts_capable: bool,
    depth: u8,
) -> Option<BuildMatch> {
    let (entry, rest) = args.split_first()?;
    if let Some(mut matched) = classify_invocation(args, depth + 1) {
        matched.direct_node |= direct_node;
        matched.wrapper |= wrapper;
        return Some(matched);
    }
    if let Some(profile) = adapters::profile("node", args) {
        return Some(BuildMatch {
            profile,
            direct_node,
            wrapper,
        });
    }
    if ts_capable && let Some(profile) = ts_script_profile(entry.as_os_str(), rest) {
        return Some(BuildMatch {
            profile,
            direct_node,
            wrapper,
        });
    }
    let profile = classify_script(entry.as_os_str(), rest)?;
    Some(BuildMatch {
        profile,
        direct_node,
        wrapper,
    })
}

fn classify_bun(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if is_watch_arg(arg) || is_hot_arg(arg) || is_informational_arg(arg) {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, BUN_VALUE_OPTIONS) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let command = args.get(index)?;
    let value = arg_bytes(command);
    if value == b"run" {
        let mut entry_index = index + 1;
        while entry_index < args.len() {
            let arg = &args[entry_index];
            let entry_value = arg_bytes(arg);
            if entry_value == b"--" {
                entry_index += 1;
                continue;
            }
            if is_watch_arg(arg) || is_hot_arg(arg) || is_informational_arg(arg) {
                return None;
            }
            if let Some(step) = skip_value_option(args, entry_index, BUN_RUN_VALUE_OPTIONS) {
                entry_index += step;
                continue;
            }
            if entry_value.starts_with(b"-") {
                entry_index += 1;
                continue;
            }
            break;
        }
        let mut matched =
            classify_js_entry(args.get(entry_index..)?, direct_node, true, true, depth + 1)?;
        matched.direct_node |= direct_node;
        matched.wrapper = true;
        return Some(matched);
    }
    if value == b"x" {
        let mut matched = classify_package_runner(&args[index + 1..], direct_node, depth + 1)?;
        matched.direct_node |= direct_node;
        matched.wrapper = true;
        return Some(matched);
    }
    if value == b"node" {
        let mut matched = classify_node(&args[index + 1..], direct_node, depth + 1)?;
        matched.wrapper = true;
        return Some(matched);
    }
    if value == b"build" {
        if args[index + 1..]
            .iter()
            .any(|arg| is_watch_arg(arg) || is_hot_arg(arg) || is_informational_arg(arg))
        {
            return None;
        }
        return Some(BuildMatch {
            profile: Profile::Build,
            direct_node,
            wrapper: true,
        });
    }
    if value == b"test" {
        if args[index + 1..]
            .iter()
            .any(|arg| is_watch_arg(arg) || is_hot_arg(arg) || is_informational_arg(arg))
        {
            return None;
        }
        return Some(BuildMatch {
            profile: Profile::Vitest,
            direct_node,
            wrapper: true,
        });
    }
    let mut matched = classify_js_entry(args.get(index..)?, direct_node, true, true, depth + 1)?;
    matched.direct_node |= direct_node;
    matched.wrapper = true;
    Some(matched)
}

fn classify_deno(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if is_informational_arg(arg) {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, DENO_GLOBAL_VALUE_OPTIONS) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let command = args.get(index)?;
    let value = arg_bytes(command);
    if value == b"run" {
        let mut entry_index = index + 1;
        while entry_index < args.len() {
            let arg = &args[entry_index];
            let entry_value = arg_bytes(arg);
            if entry_value == b"--" {
                entry_index += 1;
                break;
            }
            if is_watch_arg(arg) || is_informational_arg(arg) {
                return None;
            }
            if let Some(step) = skip_value_option(args, entry_index, DENO_RUN_VALUE_OPTIONS) {
                entry_index += step;
                continue;
            }
            if entry_value.starts_with(b"-") {
                entry_index += 1;
                continue;
            }
            break;
        }
        let mut matched =
            classify_js_entry(args.get(entry_index..)?, direct_node, true, true, depth + 1)?;
        matched.direct_node |= direct_node;
        matched.wrapper = true;
        return Some(matched);
    }
    if value == b"task" {
        return Some(BuildMatch {
            profile: run_script_profile(args, index + 1, DENO_TASK_VALUE_OPTIONS)?,
            direct_node,
            wrapper: true,
        });
    }
    if value == b"test" {
        if args[index + 1..]
            .iter()
            .any(|arg| is_watch_arg(arg) || is_informational_arg(arg))
        {
            return None;
        }
        return Some(BuildMatch {
            profile: Profile::Vitest,
            direct_node,
            wrapper: true,
        });
    }
    if value == b"compile" || value == b"bundle" {
        if args[index + 1..]
            .iter()
            .any(|arg| is_watch_arg(arg) || is_hot_arg(arg) || is_informational_arg(arg))
        {
            return None;
        }
        return Some(BuildMatch {
            profile: Profile::Build,
            direct_node,
            wrapper: true,
        });
    }
    None
}

fn classify_ts_runner(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if value == b"watch"
            || is_watch_arg(arg)
            || is_hot_arg(arg)
            || is_informational_arg(arg)
            || is_eval_node_arg(arg)
            || flag_is(value, "--test")
            || value.starts_with(b"--test-")
            || flag_is(value, "--check")
            || flag_is(value, "-c")
            || flag_is(value, "-i")
            || flag_is(value, "--interactive")
        {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, TS_RUNNER_VALUE_OPTIONS) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let mut matched = classify_js_entry(args.get(index..)?, direct_node, true, true, depth + 1)?;
    matched.direct_node |= direct_node;
    matched.wrapper = true;
    Some(matched)
}

fn classify_tsx(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    classify_ts_runner(args, direct_node, depth)
}

fn classify_ts_node(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    classify_ts_runner(args, direct_node, depth)
}

fn classify_corepack(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if is_informational_arg(arg) {
            return None;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let command = args.get(index)?;
    let name = arg_bytes(command);
    let base_name = name.split(|byte| *byte == b'@').next().unwrap_or(name);
    let mut matched = match base_name {
        b"pnpm" => classify_pnpm(&args[index + 1..], direct_node, true, depth + 1)?,
        b"pnpx" => classify_package_runner(&args[index + 1..], direct_node, depth + 1)?,
        b"npm" => classify_npm(&args[index + 1..], direct_node, depth + 1)?,
        b"npx" => classify_package_runner(&args[index + 1..], direct_node, depth + 1)?,
        b"yarn" => classify_yarn(&args[index + 1..], direct_node, depth + 1)?,
        _ => return None,
    };
    matched.direct_node |= direct_node;
    matched.wrapper = true;
    Some(matched)
}

fn classify_wrapped(
    args: &[OsString],
    direct_node: bool,
    depth: u8,
    value_options: &[&str],
) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if is_watch_arg(arg) || is_informational_arg(arg) {
            return None;
        }
        if let Some(step) = skip_value_option(args, index, value_options) {
            index += step;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    let mut matched = classify_invocation(args.get(index..)?, depth + 1)?;
    matched.direct_node |= direct_node;
    matched.wrapper = true;
    Some(matched)
}

fn classify_env(args: &[OsString], depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = arg_bytes(arg);
        if value == b"--" {
            index += 1;
            break;
        }
        if value == b"-i"
            || value == b"--ignore-environment"
            || value == b"-0"
            || value == b"--null"
            || value == b"-v"
            || value == b"--debug"
        {
            index += 1;
            continue;
        }
        if value == b"-u" || value == b"--unset" || value == b"-C" || value == b"--chdir" {
            index += 2;
            continue;
        }
        if value.starts_with(b"--unset=")
            || value.starts_with(b"--chdir=")
            || (value.starts_with(b"-u") && value.len() > 2)
            || (value.starts_with(b"-C") && value.len() > 2)
        {
            index += 1;
            continue;
        }
        if value == b"-S"
            || value.starts_with(b"-S")
            || value == b"--split-string"
            || value.starts_with(b"--split-string=")
        {
            return None;
        }
        if value.contains(&b'=') {
            index += 1;
            continue;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        break;
    }
    classify_invocation(args.get(index..)?, depth + 1)
}

fn classify_volta(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let value = arg_bytes(&args[index]);
        if value == b"--" {
            break;
        }
        if value == b"run" {
            return classify_wrapped(&args[index + 1..], direct_node, depth, VOLTA_VALUE_OPTIONS);
        }
        if is_informational_arg(&args[index]) {
            return None;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        return None;
    }
    None
}

fn classify_mise(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let value = arg_bytes(&args[index]);
        if value == b"exec" || value == b"x" {
            return classify_wrapped(&args[index + 1..], direct_node, depth, MISE_VALUE_OPTIONS);
        }
        if is_informational_arg(&args[index]) {
            return None;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        return None;
    }
    None
}

fn classify_asdf(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let value = arg_bytes(&args[index]);
        if value == b"exec" {
            return classify_wrapped(&args[index + 1..], direct_node, depth, ASDF_VALUE_OPTIONS);
        }
        if is_informational_arg(&args[index]) {
            return None;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        return None;
    }
    None
}

fn classify_fnm(args: &[OsString], direct_node: bool, depth: u8) -> Option<BuildMatch> {
    let mut index = 0;
    while index < args.len() {
        let value = arg_bytes(&args[index]);
        if value == b"exec" {
            return classify_wrapped(&args[index + 1..], direct_node, depth, FNM_VALUE_OPTIONS);
        }
        if is_informational_arg(&args[index]) {
            return None;
        }
        if value.starts_with(b"-") {
            index += 1;
            continue;
        }
        return None;
    }
    None
}

fn classify_invocation(argv: &[OsString], depth: u8) -> Option<BuildMatch> {
    if depth >= MAX_CLASSIFY_DEPTH {
        return None;
    }
    let (tool, args) = argv.split_first()?;
    let name = base(tool);
    match name {
        "node" | "nodejs" => classify_node(args, true, depth),
        "pnpm" => classify_pnpm(args, false, false, depth),
        "npx" | "pnpx" | "bunx" => classify_package_runner(args, false, depth),
        "npm" => classify_npm(args, false, depth),
        "yarn" => classify_yarn(args, false, depth),
        "bun" => classify_bun(args, false, depth),
        "deno" => classify_deno(args, false, depth),
        "tsx" | "tsx-esm" => classify_tsx(args, false, depth),
        "ts-node" | "ts-node-esm" => classify_ts_node(args, false, depth),
        "corepack" => classify_corepack(args, false, depth),
        "env" => classify_env(args, depth),
        "volta" => classify_volta(args, false, depth),
        "mise" | "rtx" => classify_mise(args, false, depth),
        "asdf" => classify_asdf(args, false, depth),
        "fnm" => classify_fnm(args, false, depth),
        "nodemon" | "tsc-watch" | "ts-node-dev" | "chokidar" | "onchange" | "watch" => None,
        _ => {
            if matches!(name, "tsc" | "vite" | "vitest") && args.iter().any(is_watch_arg) {
                return None;
            }
            adapters::profile(name, args).map(|profile| BuildMatch {
                profile,
                direct_node: false,
                wrapper: false,
            })
        }
    }
}

fn build_profile(argv: &[OsString]) -> Option<BuildMatch> {
    classify_invocation(argv, 0)
}
// Reuse submission-time attribution. Only the short salted label survives the scan.
fn observed_session(data: &[u8], salt: &[u8; 32], agent: &str) -> Option<String> {
    let (owner, session) = crate::origin::identify(salt, |key| {
        let mut values = data
            .split(|b| *b == 0)
            .filter_map(|pair| pair.strip_prefix(key.as_bytes())?.strip_prefix(b"="));
        let v = values.next()?;
        if values.next().is_some() {
            return Some(String::new());
        }
        Some(std::str::from_utf8(v).unwrap_or_default().to_owned())
    });
    if owner.value.as_deref().is_some_and(|name| name != agent) {
        return None;
    }
    Some(format!("S-{}", session.value?.get(..12)?))
}

// A Node process running the package manager has already lost argv[0]
// of the original shell command. Restore only known launcher spellings.
fn small_invocation(argv: &[OsString]) -> bool {
    let Some((tool, args)) = argv.split_first() else {
        return false;
    };
    if adapters::small(base(tool), args) {
        return true;
    }
    if !matches!(base(tool), "node" | "nodejs") {
        return false;
    }
    let Some((entry, rest)) = parse_node_args(args).and_then(|p| p.entry) else {
        return false;
    };
    let launcher = match node_cli(entry) {
        Some(NodeCli::Pnpm) => "pnpm",
        Some(NodeCli::Npm) => "npm",
        Some(NodeCli::Npx) => "npx",
        Some(NodeCli::Yarn) => "yarn",
        _ => return false,
    };
    adapters::small(launcher, rest)
}

fn process(id: Identity, argv: &[OsString], rss: Option<u64>, environ: Option<&[u8]>) -> Process {
    let agent = agent_name(argv);
    let build = build_profile(argv);
    let mut path = "unknown";
    let mut tools = ToolCoverage::new();
    let mut herdr = "unknown";
    let mut orca = false;
    let mut declared = None;
    let mut conflict = false;
    if (agent.is_some() || build.is_some())
        && let Some(data) = environ
    {
        herdr = "no";
        for pair in data.split(|b| *b == 0) {
            if build.is_some()
                && let Some(raw) = pair
                    .strip_prefix(b"PUFFKIP_LAUNCHED_AGENT=")
                    .or_else(|| pair.strip_prefix(b"PUFFKIP_AGENT="))
            {
                let name = std::str::from_utf8(raw)
                    .ok()
                    .and_then(crate::origin::known_agent);
                conflict |= name.is_none() || declared.is_some() && declared != name;
                declared = name;
            }
            if let Some(value) = pair.strip_prefix(b"ORCA_") {
                orca |= [
                    b"STRUCTURED_SESSION=".as_slice(),
                    b"AGENT_SESSION_ID=",
                    b"TERMINAL_HANDLE=",
                ]
                .iter()
                .any(|k| {
                    value
                        .strip_prefix(*k)
                        .is_some_and(|v| !matches!(v, b"" | b"0" | b"false"))
                });
            }
            if pair.starts_with(b"HC_TERMINAL_ID=") && pair.len() > 15 {
                herdr = "yes";
            }
            if let Some(raw) = pair.strip_prefix(b"PATH=")
                && let Some(dir) = crate::shims::managed_directory()
                && let Ok(binary) = std::env::current_exe()
            {
                tools = tool_coverages(OsStr::from_bytes(raw), &dir, &binary);
                path = worst_coverage(&tools);
            }
        }
    }
    let small = build.is_some_and(|b| b.profile == Profile::Vitest) && small_invocation(argv);
    let script = argv.first().is_some_and(|arg| {
        matches!(
            base(arg),
            "bash" | "sh" | "zsh" | "fish" | "dash" | "python" | "python3"
        )
    }) && argv
        .get(1)
        .is_some_and(|arg| !arg.as_bytes().starts_with(b"-") && !arg.is_empty());
    Process {
        small,
        script,
        session: None,
        declared: if conflict { None } else { declared },
        orca,
        id,
        agent,
        path,
        tools,
        herdr,
        rss,
        build,
    }
}

// A managed shim is a parent of the gated group. Its argv resembles a real
// build while it waits for a permit and again while it supervises the job.
// Keep it as an ancestry node, never use argv[0] alone to suppress a build.
fn identify_wrapper(mut row: Process, image: &Path) -> Process {
    if row.build.is_some()
        && let Ok(binary) = std::env::current_exe()
        && adapters::same_executable(image, &binary)
    {
        row.build = None;
    }
    row
}

fn unknown() -> Vec<String> {
    vec![
        "process_scan=unknown".into(),
        "external_builds=unknown".into(),
    ]
}

/// Compare active launch identities on both sides of the scan. A launcher
/// may exit or bind while the client reads process metadata.
pub fn report(mut roots: impl FnMut() -> Option<Vec<Identity>>) -> Vec<String> {
    if std::env::var_os("PUFFKIP_NO_PROCESS_SCAN").is_some() {
        return unknown();
    }
    let Some(mut managed) = roots() else {
        return unknown();
    };
    #[cfg(target_os = "linux")]
    let scan = linux::scan(Path::new("/proc"), crate::database::salt().ok().as_ref());
    #[cfg(target_os = "macos")]
    let scan = macos::scan(crate::database::salt().ok().as_ref());
    let Ok((rows, partial)) = scan else {
        return unknown();
    };
    let Some(after) = roots() else {
        return unknown();
    };
    managed.extend(after);
    summarize(rows, &managed, partial)
}

fn summarize(rows: Vec<Process>, managed: &[Identity], partial: bool) -> Vec<String> {
    analyze(rows, managed, partial).0
}
pub(crate) struct Scan(Vec<Process>, bool);
struct AgentCoverage {
    path: &'static str,
    herdr: &'static str,
    processes: u32,
}

pub(crate) fn scan() -> Option<Scan> {
    #[cfg(target_os = "linux")]
    let (rows, partial) = linux::scan(Path::new("/proc"), None).ok()?;
    #[cfg(target_os = "macos")]
    let (rows, partial) = macos::scan(None).ok()?;
    Some(Scan(rows, partial))
}
#[cfg_attr(test, derive(Clone))]
pub(crate) struct Outside {
    pub small: bool,
    pub id: Identity,
    pub agent: &'static str,
    pub profile: String,
    pub rss: Option<u64>,
}
impl Scan {
    pub(crate) fn outside(self, managed: &[Identity]) -> (Vec<Outside>, bool) {
        let covered = self.0.iter().any(|r| r.id.pid == std::process::id());
        let (_, builds) = analyze(self.0, managed, self.1);
        (builds, covered)
    }
}
#[derive(Default)]
struct CoverageCounts {
    covered: usize,
    missing: usize,
    broken: usize,
    unknown: usize,
}

impl CoverageCounts {
    fn add(&mut self, path: &str) {
        match path {
            "covered" => self.covered += 1,
            "missing" => self.missing += 1,
            "broken" => self.broken += 1,
            _ => self.unknown += 1,
        }
    }

    fn has_gap(&self) -> bool {
        self.missing + self.broken + self.unknown > 0
    }

    fn mixed(&self) -> bool {
        self.covered > 0 && self.has_gap()
    }

    fn evidence(&self) -> &'static str {
        if !self.has_gap() {
            "covered"
        } else if self.covered > 0 {
            "mixed"
        } else if self.missing + self.broken > 0 {
            "gap"
        } else {
            "unknown"
        }
    }
}

fn safe_herdr(herdr: &'static str) -> &'static str {
    match herdr {
        "yes" | "no" => herdr,
        _ => "unknown",
    }
}

fn path_rank(path: &str) -> u8 {
    match path {
        "broken" => 5,
        "missing" => 4,
        "unknown" => 3,
        "partial" => 2,
        "covered" => 1,
        _ => 3,
    }
}

fn worse_path(current: &'static str, next: &'static str) -> &'static str {
    if path_rank(next) > path_rank(current) {
        next
    } else {
        current
    }
}

fn combine_herdr(current: &'static str, next: &'static str) -> &'static str {
    if current == "yes" || next == "yes" {
        "yes"
    } else if current == "no" || next == "no" {
        "no"
    } else {
        "unknown"
    }
}

fn is_path_gap(path: &str) -> bool {
    path != "covered"
}

fn path_gap_action(agent: &str, path: &str) -> String {
    match path {
        "broken" => format!(
            "Repair managed shims with puffkip shims enable standard --yes, then start new {agent} sessions with puffkip agent -- {agent} or puffkip herdr run -- {agent}."
        ),
        "missing" => format!(
            "Check puffkip shims path. Enable standard shims only for a new setup with puffkip shims enable standard --yes, then start new {agent} sessions with puffkip agent -- {agent} or puffkip herdr run -- {agent} and verify with puffkip herdr check -- {agent} that each installed tool resolves to its shim."
        ),
        _ => format!(
            "Verify shim coverage for a new {agent} child with puffkip herdr check -- {agent}, then start sessions with puffkip agent -- {agent} or puffkip herdr run -- {agent} after enabling standard shims."
        ),
    }
}

const DIRECT_NODE_ACTION: [&str; 2] = [
    "Direct Node build observed outside Standard shims.",
    "Use puffkip shims enable extended --yes to add the node shim, or wrap the build with puffkip run -- node ...; verify command -v node and command -v pnpm in the child shell.",
];

const WRAPPER_ACTION: &str = "JS runtime wrapper build observed outside Standard shims. Launch new agents with puffkip agent or puffkip herdr run and enable standard shims, or wrap the build explicitly with puffkip run.";
const ESCAPE_ACTION: &str = "The agent started with the shims first, but this build did not go through them. Look for a command, profile or project instruction that puts another directory such as an nvm version ahead, and prepend the directory from puffkip shims path there too, or wrap the build with puffkip run.";
const UNATTRIBUTED_ACTION: &str = "External build has no observed agent ancestor. Start agent sessions with puffkip agent or puffkip herdr run so children inherit verified PATH coverage, or wrap the build with puffkip run.";
const SCAN_ACTION: &str = "Process scan is incomplete; some builds may be outside observed coverage. Rerun puffkip doctor, let existing work finish, and wrap new builds with puffkip run.";

fn direct_node_action() -> String {
    format!("{} {}", DIRECT_NODE_ACTION[0], DIRECT_NODE_ACTION[1])
}

fn coverage_context_action(agent: &str, herdr: &str, counts: &CoverageCounts) -> String {
    let first = if counts.broken > 0 {
        "Repair managed shims with puffkip shims enable standard --yes"
    } else if counts.missing > 0 {
        "Check puffkip shims path. Enable standard shims only for a new setup with puffkip shims enable standard --yes"
    } else {
        "Verify shim coverage in a new child shell with puffkip herdr check"
    };
    let launch = match herdr {
        "yes" => format!(
            "start new {agent} sessions in Herdr with puffkip herdr run -- {agent} or puffkip agent -- {agent}"
        ),
        "no" => format!(
            "start new {agent} sessions with puffkip agent -- {agent} or wrap builds with puffkip run; missing Herdr evidence does not identify the launcher"
        ),
        _ => format!(
            "start new {agent} sessions with puffkip agent -- {agent} and confirm whether the session runs in Herdr before using Herdr-specific commands"
        ),
    };
    let mut action = format!("{first}, then {launch}.");
    if counts.mixed() {
        action = format!(
            "Mixed coverage evidence: some {agent} processes are covered and others have path gaps. {action}"
        );
    }
    action
}

fn agent_remediation(
    agent: &str,
    path: &str,
    direct: bool,
    wrapper: bool,
    escaped: bool,
) -> String {
    let mut action = if is_path_gap(path) {
        path_gap_action(agent, path)
    } else if escaped {
        ESCAPE_ACTION.to_owned()
    } else {
        format!(
            "No path gap observed for {agent}; keep starting new sessions with puffkip agent -- {agent} or puffkip herdr run -- {agent}."
        )
    };
    if direct {
        action.push(' ');
        action.push_str(DIRECT_NODE_ACTION[0]);
        action.push(' ');
        action.push_str(DIRECT_NODE_ACTION[1]);
    }
    if wrapper {
        action.push_str(" Launch JS runtime wrappers through puffkip agent or puffkip herdr run so child tools use verified shims.");
    }
    action
}

fn analyze(
    rows: Vec<Process>,
    managed: &[Identity],
    mut partial: bool,
) -> (Vec<String>, Vec<Outside>) {
    let rows: BTreeMap<_, _> = rows.into_iter().map(|p| (p.id.pid, p)).collect();
    let mut agents = Vec::new();
    let mut builds = BTreeMap::new();
    let mut small = BTreeMap::new();
    let mut scripted = BTreeSet::new();
    let mut changed_path = BTreeSet::new();
    let mut uncertain = 0usize;
    let mut lost = BTreeSet::new();
    let mut tree_gaps: BTreeMap<(u32, &'static str), (bool, bool)> = BTreeMap::new();
    // Build trees outside the queue under an agent that did start covered,
    // and whether the build's own PATH had lost the shims.
    let mut escaped: BTreeMap<&'static str, BTreeMap<u32, bool>> = BTreeMap::new();
    // Covered and measured tool slots per agent context, and per-tool states
    // across every observed agent process.
    let mut tool_ratios: BTreeMap<(&'static str, &'static str), (usize, usize)> = BTreeMap::new();
    let mut tool_counts: BTreeMap<&'static str, CoverageCounts> = BTreeMap::new();
    'row: for p in rows.values() {
        if p.agent.is_none() && p.build.is_none() {
            continue;
        }
        let mut current = p;
        let mut top = p;
        let mut via_script = false;
        let mut owner = "unknown";
        let mut agent_pid = None;
        for depth in 0..64 {
            if managed.iter().any(|r| {
                same_process(r, &current.id)
                    || (r.group > 1
                        && r.group == current.id.group
                        && r.boot == current.id.boot
                        && current.id.started >= r.started
                        && !rows.contains_key(&r.pid))
            }) {
                continue 'row;
            }
            via_script |= current.script && agent_pid.is_none();
            if current.build.is_some() {
                top = current;
            }
            if let Some(name) = current.agent
                && owner == "unknown"
            {
                owner = name;
                agent_pid = Some(current.id.pid);
            }
            if current.id.parent <= 1 {
                break;
            }
            let Some(parent) = rows.get(&current.id.parent) else {
                if !managed.is_empty() {
                    partial = true;
                    uncertain += usize::from(p.build.is_some());
                    continue 'row;
                }
                break;
            };
            if parent.id.started > current.id.started
                || parent.id.boot != current.id.boot
                || depth == 63
            {
                partial = true;
                uncertain += usize::from(p.build.is_some());
                continue 'row;
            }
            current = parent;
        }
        if let Some(agent) = p.agent {
            agents.push((p.id.pid, agent, p.path, safe_herdr(p.herdr)));
            let ratio = tool_ratios.entry((agent, safe_herdr(p.herdr))).or_default();
            for (tool, state) in &p.tools {
                ratio.1 += 1;
                ratio.0 += usize::from(*state == "covered");
                tool_counts.entry(*tool).or_default().add(state);
            }
        }
        if let Some(profile) = p.build {
            // Only the outermost recognized command can qualify a tree. A
            // small child of a suite or a filtered workspace cannot hide it.
            if top.small && p.small {
                small.entry(top.id.pid).or_insert(if owner == "unknown" {
                    top.declared.unwrap_or(owner)
                } else {
                    owner
                });
                continue;
            }
            if via_script {
                scripted.insert(top.id.pid);
            }
            if let Some(agent) = agent_pid.and_then(|pid| rows.get(&pid))
                && p.tools.iter().any(|(tool, state)| {
                    matches!(*state, "missing" | "broken")
                        && agent.tools.contains(&(*tool, "covered"))
                })
            {
                changed_path.insert(top.id.pid);
            }
            if let Some(pid) = agent_pid
                && matches!(p.path, "missing" | "broken")
            {
                lost.insert(pid);
            }
            if let Some(agent) = agent_pid.and_then(|pid| rows.get(&pid))
                && agent.path == "covered"
            {
                *escaped
                    .entry(owner)
                    .or_default()
                    .entry(top.id.pid)
                    .or_default() |= matches!(p.path, "missing" | "broken");
            }
            // Prefer a verified ancestry chain. A known launcher label can
            // fill a gap, but never override an observed ancestor.
            if owner == "unknown" {
                owner = top.declared.unwrap_or("unknown");
            }
            // Sum RSS only for matched processes in the same build tree.
            let (_, _, rss) = builds.entry(top.id.pid).or_insert((
                top.build.unwrap_or(profile).profile,
                owner,
                Some(0u64),
            ));
            *rss = rss.and_then(|total| total.checked_add(p.rss?));
            let gap = tree_gaps
                .entry((top.id.pid, owner))
                .or_insert((false, false));
            gap.0 |= profile.direct_node;
            gap.1 |= profile.wrapper;
        }
    }
    // Node entries and runtime wrappers already have a more precise gap.
    for (agent, trees) in &mut escaped {
        trees.retain(|pid, _| tree_gaps.get(&(*pid, *agent)) == Some(&(false, false)));
    }
    escaped.retain(|_, trees| !trees.is_empty());
    small.retain(|pid, _| !builds.contains_key(pid));
    partial |= builds.len() > 64 || agents.len() > 64;
    let count = if partial && builds.is_empty() {
        "unknown".to_owned()
    } else {
        builds.len().to_string()
    };
    let mut summaries: BTreeMap<&'static str, AgentCoverage> = BTreeMap::new();
    for (_, agent, path, herdr) in &agents {
        let agent = *agent;
        let path = *path;
        let herdr = *herdr;
        summaries
            .entry(agent)
            .and_modify(|coverage| {
                coverage.path = worse_path(coverage.path, path);
                coverage.herdr = combine_herdr(coverage.herdr, herdr);
                coverage.processes = coverage.processes.saturating_add(1);
            })
            .or_insert(AgentCoverage {
                path,
                herdr,
                processes: 1,
            });
    }
    let mut grouped: BTreeMap<(&'static str, &'static str), CoverageCounts> = BTreeMap::new();
    for (pid, agent, path, herdr) in &agents {
        grouped.entry((*agent, *herdr)).or_default().add(
            if lost.contains(pid) && *path == "covered" {
                "broken"
            } else {
                path
            },
        );
    }
    let mut context_agents: BTreeSet<&'static str> = BTreeSet::new();
    for (agent, _) in grouped.keys() {
        context_agents.insert(*agent);
    }
    let mut contexts = Vec::new();
    for agent in &context_agents {
        for herdr in ["yes", "no", "unknown"] {
            if grouped.contains_key(&(*agent, herdr)) {
                contexts.push((*agent, herdr));
            }
        }
    }
    let mut direct_gaps: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut wrapper_gaps: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (key, (direct, wrapper)) in &tree_gaps {
        let owner = key.1;
        if *direct {
            *direct_gaps.entry(owner).or_default() += 1;
        }
        if *wrapper {
            *wrapper_gaps.entry(owner).or_default() += 1;
        }
    }
    let unattributed = builds.values().filter(|build| build.1 == "unknown").count();
    let direct_total: usize = direct_gaps.values().sum();
    let wrapper_total: usize = wrapper_gaps.values().sum();
    let mut out = vec![
        format!(
            "process_scan={}",
            if partial { "partial" } else { "complete" }
        ),
        format!("external_builds={count}"),
        format!("uncertain_candidates={uncertain}"),
    ];
    out.extend(builds.values().take(64).map(|(profile, agent, rss)| {
        format!(
            "external={} rss_bytes={} agent={}",
            format!("{profile:?}").to_lowercase(),
            rss.map_or("unknown".to_owned(), |v| v.to_string()),
            agent
        )
    }));
    for (pid, agent, path, herdr) in agents.iter().take(64) {
        let mut marker = if rows[pid].orca { " orca=yes" } else { "" }.to_owned();
        if let Some(code) = &rows[pid].session {
            marker.push_str(&format!(" session={code}"));
        }
        if lost.contains(pid) && *path == "covered" {
            out.push(format!("warning=child_path_lost agent={agent}"));
            out.push(format!(
                "agent={agent} path=broken herdr={herdr} launch_path=covered{marker}"
            ));
        } else {
            out.push(format!("agent={agent} path={path} herdr={herdr}{marker}"));
        }
    }
    // Additive ratio lines: the path above stays the worst case per process,
    // these show how many measured tool slots are actually covered.
    for &tool in shims::MANAGED {
        if let Some(counts) = tool_counts.get(tool) {
            out.push(format!(
                "coverage_tool tool={tool} covered={} missing={} broken={} unknown={}",
                counts.covered, counts.missing, counts.broken, counts.unknown
            ));
        }
    }
    out.push(format!("policy_small_vitest={}", small.len()));
    if !scripted.is_empty() {
        out.push(format!("external_script_trees={} action=Wrap the heavy command inside the script with puffkip run.",scripted.len()));
    }
    if !changed_path.is_empty() {
        out.push(format!("external_path_changes={} action=Check shim order after runtime selection in child PATH.",changed_path.len()));
    }
    let outside = builds
        .iter()
        .take(64)
        .filter_map(|(pid, (profile, agent, rss))| {
            Some(Outside {
                small: false,
                id: rows.get(pid)?.id.clone(),
                agent,
                profile: format!("{profile:?}").to_lowercase(),
                rss: *rss,
            })
        })
        .chain(small.iter().map(|(pid, agent)| Outside {
            small: true,
            id: rows[pid].id.clone(),
            agent,
            profile: "vitest".into(),
            rss: None,
        }))
        .take(64)
        .collect();
    if !builds.is_empty() {
        out.push("external_action=Check child PATH and start new agents with puffkip agent or puffkip herdr run. Let existing work finish.".into());
    }
    let mut gap_lines = 0usize;
    for (agent, coverage) in &summaries {
        let has_path_gap = is_path_gap(coverage.path);
        let direct = direct_gaps.get(agent).copied().unwrap_or(0);
        let wrapper = wrapper_gaps.get(agent).copied().unwrap_or(0);
        let mut names = Vec::new();
        if has_path_gap {
            names.push("agent_path");
        }
        if direct > 0 {
            names.push("direct_node");
        }
        if wrapper > 0 {
            names.push("runtime_wrapper");
        }
        let escapes = escaped.get(agent);
        if escapes.is_some() {
            names.push("covered_agent");
        }
        let gaps = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(",")
        };
        out.push(format!(
            "agent_action={agent} path={} herdr={} processes={} gaps={} action={}",
            coverage.path,
            coverage.herdr,
            coverage.processes,
            gaps,
            agent_remediation(
                agent,
                coverage.path,
                direct > 0,
                wrapper > 0,
                escapes.is_some()
            )
        ));
        if has_path_gap {
            gap_lines += 1;
            out.push(format!(
                "coverage_gap=agent_path agent={agent} path={} herdr={} action={}",
                coverage.path,
                coverage.herdr,
                path_gap_action(agent, coverage.path)
            ));
        }
        if let Some(trees) = escapes {
            gap_lines += 1;
            let reordered = trees.values().filter(|lost| **lost).count();
            out.push(format!(
                "coverage_gap=covered_agent agent={agent} trees={} path_changed={reordered} action={ESCAPE_ACTION}",
                trees.len()
            ));
        }
        if direct > 0 {
            gap_lines += 1;
            out.push(format!(
                "coverage_gap=direct_node agent={agent} trees={direct} action={}",
                direct_node_action()
            ));
        }
        if wrapper > 0 {
            gap_lines += 1;
            out.push(format!(
                "coverage_gap=runtime_wrapper agent={agent} trees={wrapper} action={WRAPPER_ACTION}"
            ));
        }
    }
    for (agent, direct) in &direct_gaps {
        if summaries.contains_key(agent) {
            continue;
        }
        gap_lines += 1;
        out.push(format!(
            "coverage_gap=direct_node agent={agent} trees={direct} action={}",
            direct_node_action()
        ));
    }
    for (agent, wrapper) in &wrapper_gaps {
        if summaries.contains_key(agent) {
            continue;
        }
        gap_lines += 1;
        out.push(format!(
            "coverage_gap=runtime_wrapper agent={agent} trees={wrapper} action={WRAPPER_ACTION}"
        ));
    }
    if unattributed > 0 {
        gap_lines += 1;
        out.push(format!(
            "coverage_gap=unattributed_build processes={unattributed} action={UNATTRIBUTED_ACTION}"
        ));
    }
    if partial {
        gap_lines += 1;
        out.push(format!(
            "coverage_gap=process_scan status=partial action={SCAN_ACTION}"
        ));
    }
    if gap_lines == 0 {
        out.push("coverage_gap=none".into());
    }
    for &(agent, herdr) in &contexts {
        if let Some(counts) = grouped.get(&(agent, herdr)) {
            out.push(format!(
                "coverage_count agent={agent} herdr={herdr} covered={} missing={} broken={} unknown={}",
                counts.covered, counts.missing, counts.broken, counts.unknown
            ));
        }
    }
    for &(agent, herdr) in &contexts {
        if let Some((covered, total)) = tool_ratios.get(&(agent, herdr))
            && *total > 0
        {
            out.push(format!(
                "coverage_ratio agent={agent} herdr={herdr} tools_covered={covered} tools_total={total}"
            ));
        }
    }
    for &(agent, herdr) in &contexts {
        if let Some(counts) = grouped.get(&(agent, herdr))
            && counts.has_gap()
        {
            out.push(format!(
                "coverage_action agent={agent} herdr={herdr} evidence={} action={}",
                counts.evidence(),
                coverage_context_action(agent, herdr, counts)
            ));
        }
    }
    let covered = summaries
        .values()
        .filter(|coverage| coverage.path == "covered")
        .count();
    let missing = summaries
        .values()
        .filter(|coverage| coverage.path == "missing")
        .count();
    let broken = summaries
        .values()
        .filter(|coverage| coverage.path == "broken")
        .count();
    let unknown = summaries.len().saturating_sub(covered + missing + broken);
    out.push(format!(
        "coverage_summary=agents={} covered={covered} missing={missing} broken={broken} unknown={unknown} direct_node={direct_total} runtime_wrapper={wrapper_total} unattributed={unattributed} gap_lines={gap_lines}",
        summaries.len()
    ));
    let (tools_covered, tools_total) = tool_ratios
        .values()
        .fold((0, 0), |sum, ratio| (sum.0 + ratio.0, sum.1 + ratio.1));
    if tools_total > 0 {
        out.push(format!(
            "coverage_tools=covered={tools_covered} total={tools_total} processes={}",
            agents.len()
        ));
    }
    (out, outside)
}

/// Only redacted counts and fixed guidance are exposed to agents.
pub fn advice(lines: &[String]) -> serde_json::Value {
    let count = lines
        .iter()
        .find_map(|s| s.strip_prefix("external_builds=")?.parse::<u64>().ok());
    let action = match count {
        Some(0) => "No external build observed",
        Some(_) => {
            "Let current work finish. Check child PATH and use puffkip agent or puffkip herdr run for new agents."
        }
        None => "Coverage unknown. Check puffkip doctor before launching heavy work.",
    };
    serde_json::json!({"external_builds":count,"action":action})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_image_distinguishes_shim_from_tool_with_same_argv() {
        // Inspect only this test process. No process enumeration or service.
        let pid = std::process::id();
        #[cfg(target_os = "macos")]
        let image = macos::executable(pid as i32).unwrap();
        #[cfg(target_os = "linux")]
        let image = std::path::PathBuf::from(format!("/proc/{pid}/exe"));
        let id = crate::identity::inspect(pid).unwrap().unwrap();
        for args in [vec!["pnpm", "exec", "tsc", "-b"], vec!["pnpm", "typecheck"]] {
            let argv = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            let row = || process(id.clone(), &argv, Some(1048576), None);
            assert!(identify_wrapper(row(), &image).build.is_none());
            assert!(
                identify_wrapper(row(), Path::new("/bin/sh"))
                    .build
                    .is_some()
            );
        }
    }

    #[test]
    fn coverage_uses_effective_order_and_verified_target() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("shims");
        std::fs::create_dir(&d).unwrap();
        let binary = std::env::current_exe().unwrap();
        std::os::unix::fs::symlink(&binary, d.join("pnpm")).unwrap();
        std::os::unix::fs::symlink("/bin/sh", t.path().join("pnpm")).unwrap();
        let check =
            |paths: [&Path; 2]| coverage(&std::env::join_paths(paths).unwrap(), &d, &binary);
        assert_eq!(check([&d, t.path()]), "covered");
        assert_eq!(check([t.path(), &d]), "missing");
        assert_eq!(check([Path::new("."), &d]), "unknown");
        std::fs::remove_file(d.join("pnpm")).unwrap();
        std::os::unix::fs::symlink("/bin/sh", d.join("pnpm")).unwrap();
        assert_eq!(check([&d, t.path()]), "broken");
    }
    #[test]
    fn coverage_measures_each_installed_tool_without_requiring_pnpm() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("shims");
        let early = t.path().join("early");
        let late = t.path().join("late");
        for dir in [&d, &early, &late] {
            std::fs::create_dir(dir).unwrap();
        }
        let binary = std::env::current_exe().unwrap();
        for tool in ["cargo", "docker", "go"] {
            std::os::unix::fs::symlink(&binary, d.join(tool)).unwrap();
        }
        std::os::unix::fs::symlink("/bin/sh", early.join("docker")).unwrap();
        for tool in ["cargo", "go", "yarn"] {
            std::os::unix::fs::symlink("/bin/sh", late.join(tool)).unwrap();
        }
        // A Rust and Go host: no pnpm anywhere, yet coverage is measurable.
        let path = std::env::join_paths([&d, &late]).unwrap();
        let tools = tool_coverages(&path, &d, &binary);
        assert_eq!(tools, vec![("cargo", "covered"), ("go", "covered")]);
        assert_eq!(worst_coverage(&tools), "covered");

        // docker is reached before the shims: mixed, worst case missing.
        let path = std::env::join_paths([&early, &d, &late]).unwrap();
        let tools = tool_coverages(&path, &d, &binary);
        assert_eq!(
            tools,
            vec![
                ("cargo", "covered"),
                ("docker", "missing"),
                ("go", "covered")
            ]
        );
        assert_eq!(worst_coverage(&tools), "missing");

        // Optional tools without a linked shim are not counted as gaps, and a
        // standard tool is expected even before its shim exists.
        std::fs::remove_file(d.join("go")).unwrap();
        std::fs::remove_file(d.join("cargo")).unwrap();
        let path = std::env::join_paths([&d, &late]).unwrap();
        assert_eq!(
            tool_coverages(&path, &d, &binary),
            vec![("cargo", "missing")]
        );

        // Nothing measurable is unknown, never silently covered.
        let empty = std::env::join_paths([&d]).unwrap();
        assert!(tool_coverages(&empty, &d, &binary).is_empty());
        assert_eq!(coverage(&empty, &d, &binary), "unknown");
    }

    #[test]
    fn reports_tool_ratios_beside_the_worst_case_path() {
        let mut full = synthetic_row(30, 1, 1, Some("omp"), "covered", "yes", None);
        full.tools = vec![("cargo", "covered"), ("docker", "covered")];
        let mut mixed = synthetic_row(31, 1, 1, Some("omp"), "missing", "yes", None);
        mixed.tools = vec![
            ("pnpm", "missing"),
            ("cargo", "covered"),
            ("docker", "broken"),
        ];
        let bare = synthetic_row(32, 1, 1, Some("claude"), "unknown", "no", None);
        let lines = summarize(vec![full, mixed, bare], &[], false);
        // Existing keys keep their worst-case meaning.
        assert!(lines.contains(&"agent=omp path=covered herdr=yes".to_owned()));
        assert!(lines.contains(&"agent=omp path=missing herdr=yes".to_owned()));
        assert!(lines.contains(
            &"coverage_count agent=omp herdr=yes covered=1 missing=1 broken=0 unknown=0".to_owned()
        ));
        assert!(lines.iter().any(|line| {
            line.starts_with("agent_action=omp path=missing herdr=yes processes=2 ")
        }));
        // Additive ratio and per-tool lines expose the mixed state.
        assert!(lines.contains(
            &"coverage_ratio agent=omp herdr=yes tools_covered=3 tools_total=5".to_owned()
        ));
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("coverage_ratio agent=claude"))
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("coverage_tool "))
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "coverage_tool tool=pnpm covered=0 missing=1 broken=0 unknown=0",
                "coverage_tool tool=cargo covered=2 missing=0 broken=0 unknown=0",
                "coverage_tool tool=docker covered=1 missing=0 broken=1 unknown=0",
            ]
        );
        assert!(lines.contains(&"coverage_tools=covered=3 total=5 processes=3".to_owned()));
    }

    #[test]
    fn recognizes_every_catalog_agent_including_omp() {
        for agent in crate::origin::AGENTS {
            assert_eq!(agent_name(&os_args(&[agent])), Some(agent));
            let path = format!("/opt/tools/{agent}");
            assert_eq!(agent_name(&os_args(&[path.as_str()])), Some(agent));
        }
        assert_eq!(
            agent_name(&os_args(&["bun", "/opt/omp/omp.js"])),
            Some("omp")
        );
        assert_eq!(agent_name(&os_args(&["aider"])), None);
        assert_eq!(agent_name(&os_args(&["node", "server.js"])), None);
    }

    #[test]
    fn classifies_go_cargo_aliases_and_docker_variants_as_external_builds() {
        use Profile::{Build, Cargo, Docker, Tsc, Vitest};
        for (items, profile) in [
            (&["go", "build", "./..."][..], Build),
            (&["go", "test", "./..."], Build),
            (&["cargo", "t"], Cargo),
            (&["cargo", "nextest", "run"], Cargo),
            (&["docker", "image", "build", "."], Docker),
            (&["docker", "buildx", "bake"], Docker),
            (&["pnpm", "build:prod"], Build),
            (&["pnpm", "vitest", "run"], Vitest),
            (&["npm", "run", "typecheck:app"], Tsc),
            (&["deno", "task", "test:unit"], Vitest),
        ] {
            assert_eq!(
                classified(items).map(|matched| matched.0),
                Some(profile),
                "{items:?}"
            );
        }
        for items in [
            &["go", "run", "."][..],
            &["go", "version"],
            &["npm", "run", "build:watch"],
            &["docker", "image", "ls"],
        ] {
            assert_eq!(classified(items), None, "{items:?}");
        }
    }

    #[test]
    fn managed_roots_wrapper_and_reused_parent_do_not_inflate_external_count() {
        let row = |pid, parent, started| Process {
            small: false,
            script: false,
            session: None,
            declared: None,
            orca: false,
            id: Identity {
                pid,
                parent,
                started,
                boot: "example".into(),
                group: pid,
            },
            rss: Some(50),
            agent: None,
            build: Some(BuildMatch {
                profile: Profile::Tsc,
                direct_node: false,
                wrapper: false,
            }),
            path: "unknown",
            tools: Vec::new(),
            herdr: "unknown",
        };
        let mut wrapper = row(2, 1, 1);
        wrapper.build = None;
        let mut rows = vec![
            wrapper,
            row(3, 2, 2),
            row(4, 3, 3),
            row(5, 1, 3),
            row(6, 1, 3),
        ];
        let managed = [rows[1].id.clone(), rows[3].id.clone(), rows[4].id.clone()];
        let mut reused = row(7, 1, 8);
        reused.build = None;
        rows.extend([reused, row(8, 7, 5), row(9, 1, 1), row(10, 9, 2)]);
        let lines = summarize(rows, &managed, false);
        assert!(lines.iter().any(|s| s == "uncertain_candidates=1"));
        assert!(lines.iter().any(|s| s == "external_builds=1"));
        assert!(lines.iter().any(|s| s.contains("rss_bytes=100 ")));
    }

    #[test]
    fn old_daemon_and_incomplete_scan_are_not_zero() {
        assert_eq!(report(|| None), unknown());
        assert!(summarize(vec![], &[], true).contains(&"external_builds=unknown".to_owned()));
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn classified(items: &[&str]) -> Option<(Profile, bool, bool)> {
        build_profile(&os_args(items))
            .map(|matched| (matched.profile, matched.direct_node, matched.wrapper))
    }

    #[test]
    fn classifies_explicit_node_pnpm_and_js_runtime_wrappers() {
        use Profile::{Build, Tsc, Vite, Vitest};
        let cases: &[(&[&str], Profile, bool, bool)] = &[
            (
                &[
                    "node",
                    "--require",
                    "./hook.js",
                    "/opt/pnpm/bin/pnpm.cjs",
                    "--filter",
                    "web",
                    "build",
                ],
                Build,
                true,
                false,
            ),
            (
                &["node", "/opt/pnpm/bin/pnpm.cjs", "exec", "tsc", "-b"],
                Tsc,
                true,
                false,
            ),
            (
                &["node", "/opt/npm/bin/npm-cli.js", "run", "typecheck"],
                Tsc,
                true,
                true,
            ),
            (
                &[
                    "node",
                    "/opt/npm/bin/npx-cli.js",
                    "--yes",
                    "--package",
                    "typescript",
                    "tsc",
                    "-b",
                ],
                Tsc,
                true,
                true,
            ),
            (
                &["node", "/opt/yarn/bin/yarn.js", "vitest", "run"],
                Vitest,
                true,
                true,
            ),
            (
                &["node", "/opt/corepack/dist/corepack.js", "pnpm", "build"],
                Build,
                true,
                true,
            ),
            (
                &["node", "/opt/tsx/dist/cli.mjs", "scripts/build.ts"],
                Build,
                true,
                true,
            ),
            (&["node", "--run", "build"], Build, true, false),
            (&["node", "--run=typecheck"], Tsc, true, false),
            (
                &["node", "--experimental-strip-types", "scripts/build.ts"],
                Build,
                true,
                false,
            ),
            (
                &["node", "--import", "tsx", "scripts/build.ts"],
                Build,
                true,
                false,
            ),
            (
                &["npx", "--yes", "--package=typescript", "tsc", "-b"],
                Tsc,
                false,
                true,
            ),
            (&["npm", "exec", "--", "vite", "build"], Vite, false, true),
            (&["npm", "run", "test"], Vitest, false, true),
            (&["yarn", "build"], Build, false, true),
            (&["yarn", "dlx", "vitest", "--run"], Vitest, false, true),
            (&["pnpm", "dlx", "tsc", "-b"], Tsc, false, false),
            (
                &["pnpm", "exec", "tsx", "scripts/build.ts"],
                Build,
                false,
                true,
            ),
            (
                &["pnpm", "exec", "--", "ts-node", "scripts/build.ts"],
                Build,
                false,
                true,
            ),
            (
                &["pnpm", "exec", "node", "--run", "build"],
                Build,
                true,
                false,
            ),
            (&["corepack", "pnpm", "typecheck"], Tsc, false, true),
            (&["bun", "run", "build"], Build, false, true),
            (&["bun", "scripts/build.ts"], Build, false, true),
            (&["deno", "task", "test"], Vitest, false, true),
            (
                &["deno", "run", "-A", "scripts/build.js"],
                Build,
                false,
                true,
            ),
            (&["tsx", "scripts/build.ts"], Build, false, true),
            (&["ts-node", "-T", "scripts/typecheck.ts"], Tsc, false, true),
            (
                &[
                    "/usr/bin/env",
                    "-i",
                    "PATH=/bin",
                    "node",
                    "scripts/build.js",
                ],
                Build,
                true,
                false,
            ),
            (
                &["volta", "run", "--node", "22", "node", "scripts/build.js"],
                Build,
                true,
                true,
            ),
            (&["pnpm", "build"], Build, false, false),
            (&["pnpm", "-w", "build"], Build, false, false),
            (&["tsc", "-b"], Tsc, false, false),
        ];
        for (items, profile, direct_node, wrapper) in cases {
            assert_eq!(
                classified(items),
                Some((*profile, *direct_node, *wrapper)),
                "{items:?}"
            );
        }
    }

    #[test]
    fn rejects_js_watchers_and_non_build_wrapper_commands() {
        for items in [
            &["node", "--watch", "scripts/build.js"][..],
            &["node", "--run", "build", "--watch"],
            &["node", "--watch", "/opt/pnpm/bin/pnpm.cjs", "build"],
            &["node", "scripts/build.js", "--watchAll"],
            &["node", "scripts/build.js", "--watch-path", "src"],
            &["npx", "vite", "build", "--watch"],
            &["npx", "--watch", "tsc"],
            &["npm", "run", "build", "--watch"],
            &["npm", "run", "--watch", "build"],
            &["npm", "run", "build", "--watchAll"],
            &["pnpm", "build", "--watch"],
            &["pnpm", "--watchAll", "build"],
            &["pnpm", "dlx", "vitest", "--run", "--watch"],
            &["yarn", "build", "--watch"],
            &["yarn", "build", "--watch-all"],
            &["yarn", "tsc", "-b", "--watch"],
            &["tsc", "-b", "--watchAll"],
            &["bun", "--watch", "build"],
            &["bun", "run", "build", "--watch"],
            &["bun", "build", "--watch"],
            &["deno", "run", "--watch", "scripts/build.js"],
            &["deno", "task", "build", "--watch"],
            &["tsx", "watch", "scripts/build.ts"],
            &["tsx", "--watch", "scripts/build.ts"],
            &["ts-node", "--watch", "scripts/build.ts"],
            &["nodemon", "scripts/build.js"],
            &["ts-node-dev", "scripts/build.ts"],
            &["vitest", "--run", "--watch"],
            &["node", "--test", "scripts/build.js"],
            &["node", "-e", "require('typescript')"],
            &["node", "--version"],
            &["npx", "tsc", "--version"],
            &["npm", "install"],
            &["pnpm", "install"],
            &["bun", "--version"],
            &["bun", "install"],
            &["deno", "eval", "x"],
            &["tsx", "-e", "x"],
            &["tsx", "--help"],
            &["node", "--run", "dev"],
            &["tsx", "scripts/deploy.ts"],
        ] {
            assert_eq!(classified(items), None, "{items:?}");
        }
    }

    fn synthetic_row(
        pid: u32,
        parent: u32,
        started: u64,
        agent: Option<&'static str>,
        path: &'static str,
        herdr: &'static str,
        build: Option<BuildMatch>,
    ) -> Process {
        Process {
            small: false,
            script: false,
            session: None,
            declared: None,
            orca: false,
            id: Identity {
                pid,
                parent,
                started,
                boot: "example".into(),
                group: pid,
            },
            build,
            agent,
            path,
            tools: Vec::new(),
            herdr,
            rss: Some(128),
        }
    }

    fn tool_build(profile: Profile) -> BuildMatch {
        BuildMatch {
            profile,
            direct_node: false,
            wrapper: false,
        }
    }

    fn node_build(profile: Profile) -> BuildMatch {
        BuildMatch {
            profile,
            direct_node: true,
            wrapper: false,
        }
    }

    fn wrapper_build(profile: Profile) -> BuildMatch {
        BuildMatch {
            profile,
            direct_node: false,
            wrapper: true,
        }
    }

    #[test]
    fn doctor_reports_per_agent_actions_and_privacy_safe_gap_summary() {
        let rows = vec![
            synthetic_row(10, 1, 1, Some("claude"), "covered", "yes", None),
            synthetic_row(
                11,
                10,
                2,
                None,
                "covered",
                "unknown",
                Some(node_build(Profile::Build)),
            ),
            synthetic_row(12, 1, 1, Some("codex"), "missing", "no", None),
            synthetic_row(
                13,
                12,
                2,
                None,
                "missing",
                "unknown",
                Some(wrapper_build(Profile::Vitest)),
            ),
            synthetic_row(14, 1, 1, Some("agy"), "broken", "unknown", None),
            synthetic_row(
                15,
                1,
                1,
                None,
                "unknown",
                "unknown",
                Some(tool_build(Profile::Tsc)),
            ),
        ];
        let lines = summarize(rows, &[], false);
        assert!(lines.contains(&"external_builds=3".to_owned()));
        assert!(lines.contains(&"agent=claude path=covered herdr=yes".to_owned()));
        assert!(lines.contains(&"agent=codex path=missing herdr=no".to_owned()));
        assert!(lines.contains(&"agent=agy path=broken herdr=unknown".to_owned()));
        assert!(lines.iter().any(|line| {
            line.starts_with(
                "agent_action=agy path=broken herdr=unknown processes=1 gaps=agent_path action=",
            ) && line.contains("Repair managed shims")
        }));
        assert!(lines.iter().any(|line| {
            line.starts_with(
                "agent_action=claude path=covered herdr=yes processes=1 gaps=direct_node action=",
            ) && line.contains("No path gap observed for claude")
                && line.contains("extended --yes")
        }));
        assert!(lines.iter().any(|line| {
            line.starts_with("agent_action=codex path=missing herdr=no processes=1 gaps=agent_path,runtime_wrapper action=")
                && line.contains("Enable standard shims")
                && line.contains("Launch JS runtime wrappers")
        }));
        let direct = lines
            .iter()
            .find(|line| line.starts_with("coverage_gap=direct_node agent=claude trees=1"))
            .expect("direct node gap");
        assert!(direct.contains("Standard shims"));
        assert!(direct.contains("puffkip shims enable extended --yes"));
        assert!(direct.contains("puffkip run -- node ..."));
        assert!(direct.contains("command -v node and command -v pnpm"));
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("coverage_gap=agent_path agent=agy path=broken"))
        );
        assert!(
            lines.iter().any(|line| {
                line.starts_with("coverage_gap=agent_path agent=codex path=missing")
            })
        );
        assert!(lines.iter().any(|line| {
            line.starts_with("coverage_gap=runtime_wrapper agent=codex trees=1")
                && line.contains("wrap the build explicitly with puffkip run")
        }));
        assert!(lines.iter().any(|line| {
            line.starts_with("coverage_gap=unattributed_build processes=1")
                && line.contains("puffkip agent or puffkip herdr run")
        }));
        assert!(lines.contains(
            &"coverage_summary=agents=3 covered=1 missing=1 broken=1 unknown=0 direct_node=1 runtime_wrapper=1 unattributed=1 gap_lines=5".to_owned()
        ));
        for line in lines.iter().filter(|line| {
            line.starts_with("agent_action=")
                || line.starts_with("coverage_gap=")
                || line.starts_with("coverage_summary=")
                || line.starts_with("coverage_count ")
                || line.starts_with("coverage_action ")
        }) {
            assert!(!line.contains('/'), "raw path leaked: {line}");
            assert!(!line.contains("secret"), "argv leaked: {line}");
        }
    }

    #[test]
    fn external_root_uses_only_unambiguous_catalog_fallback() {
        let id = Identity {
            pid: 73,
            parent: 1,
            started: 1,
            boot: "test".into(),
            group: 73,
        };
        for (env, expected) in [
            ("PUFFKIP_LAUNCHED_AGENT=claude", "claude"),
            (
                "PUFFKIP_AGENT=codex\0PUFFKIP_LAUNCHED_AGENT=claude",
                "unknown",
            ),
            ("PUFFKIP_AGENT=private-label", "unknown"),
        ] {
            let build = process(
                id.clone(),
                &["vitest".into(), "run".into()],
                Some(1024),
                Some(env.as_bytes()),
            );
            let (lines, outside) = analyze(vec![build], &[], false);
            assert_eq!(outside.len(), 1);
            assert_eq!(outside[0].agent, expected);
            assert!(!lines.join(" ").contains("private-label"));
        }
    }

    #[test]
    fn observed_labels_are_salted_and_conflicts_are_unknown() {
        let data = b"CODEX_THREAD_ID=private-session\0";
        let code = observed_session(data, &[1; 32], "codex").unwrap();
        assert_eq!(code.len(), 14);
        assert!(code.starts_with("S-") && !code.contains("private"));
        assert_ne!(observed_session(data, &[2; 32], "codex"), Some(code));
        assert_eq!(observed_session(data, &[1; 32], "claude"), None);
        assert_eq!(
            observed_session(b"CODEX_THREAD_ID=a\0CODEX_THREAD_ID=b", &[1; 32], "codex"),
            None
        );
    }

    #[test]
    fn orca_context_is_explicit_and_never_echoes_the_handle() {
        let id = Identity {
            pid: 77,
            parent: 1,
            started: 3,
            boot: "example".into(),
            group: 77,
        };
        let agent = process(
            id,
            &["codex".into()],
            None,
            Some(b"ORCA_TERMINAL_HANDLE=private-example\0"),
        );
        let lines = summarize(vec![agent], &[], false);
        assert!(
            lines
                .iter()
                .any(|s| s.starts_with("agent=codex ") && s.contains("orca=yes"))
        );
        assert!(lines.iter().all(|s| !s.contains("private-example")));
    }

    #[test]
    fn coverage_counts_group_mixed_evidence_by_agent_and_herdr_context() {
        let rows = vec![
            synthetic_row(20, 1, 1, Some("claude"), "covered", "yes", None),
            synthetic_row(21, 1, 1, Some("claude"), "missing", "yes", None),
            synthetic_row(22, 1, 1, Some("claude"), "missing", "yes", None),
            synthetic_row(23, 1, 1, Some("claude"), "covered", "no", None),
            synthetic_row(24, 1, 1, Some("claude"), "broken", "unknown", None),
            synthetic_row(25, 1, 1, Some("codex"), "unknown", "no", None),
            synthetic_row(26, 1, 1, Some("opencode"), "covered", "yes", None),
            synthetic_row(27, 1, 1, Some("pi"), "covered", "other", None),
        ];
        let lines = summarize(rows, &[], false);
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("coverage_count "))
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "coverage_count agent=claude herdr=yes covered=1 missing=2 broken=0 unknown=0",
                "coverage_count agent=claude herdr=no covered=1 missing=0 broken=0 unknown=0",
                "coverage_count agent=claude herdr=unknown covered=0 missing=0 broken=1 unknown=0",
                "coverage_count agent=codex herdr=no covered=0 missing=0 broken=0 unknown=1",
                "coverage_count agent=opencode herdr=yes covered=1 missing=0 broken=0 unknown=0",
                "coverage_count agent=pi herdr=unknown covered=1 missing=0 broken=0 unknown=0",
            ]
        );
        for line in lines
            .iter()
            .filter(|line| line.starts_with("coverage_count "))
        {
            for token in line.split_whitespace().skip(1) {
                let (key, value) = token.split_once('=').unwrap();
                assert!(matches!(
                    key,
                    "agent" | "herdr" | "covered" | "missing" | "broken" | "unknown"
                ));
                if key == "agent" {
                    assert!(crate::origin::known_agent(value).is_some());
                }
                if key == "herdr" {
                    assert!(matches!(value, "yes" | "no" | "unknown"));
                }
            }
        }
        let mixed = lines
            .iter()
            .find(|line| line.starts_with("coverage_action agent=claude herdr=yes "))
            .expect("mixed context guidance");
        assert!(mixed.contains("evidence=mixed "));
        assert!(mixed.contains("Mixed coverage evidence"));
        assert!(mixed.contains("puffkip shims enable standard --yes"));
        assert!(mixed.contains("puffkip herdr run -- claude"));
        let non_herdr = lines
            .iter()
            .find(|line| line.starts_with("coverage_action agent=codex herdr=no "))
            .expect("non-Herdr context guidance");
        assert!(non_herdr.contains("evidence=unknown "));
        assert!(non_herdr.contains("puffkip agent -- codex"));
        assert!(non_herdr.contains("does not identify the launcher"));
        assert!(!non_herdr.contains("puffkip herdr run"));
        assert!(!non_herdr.to_lowercase().contains("orca"));
        let unknown = lines
            .iter()
            .find(|line| line.starts_with("coverage_action agent=claude herdr=unknown "))
            .expect("unknown-Herdr context guidance");
        assert!(unknown.contains("evidence=gap "));
        assert!(unknown.contains("Repair managed shims"));
        assert!(!unknown.contains("puffkip herdr run"));
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("coverage_action agent=claude herdr=no "))
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("coverage_action agent=opencode herdr=yes "))
        );
        assert!(lines.iter().any(|line| {
            line.starts_with(
                "agent_action=claude path=broken herdr=yes processes=5 gaps=agent_path action=",
            )
        }));
        assert!(lines.iter().all(|line| !line.contains("herdr=other")));
        assert_eq!(safe_herdr("yes"), "yes");
        assert_eq!(safe_herdr("no"), "no");
        assert_eq!(safe_herdr("other"), "unknown");
    }

    #[test]
    fn clean_agent_path_and_managed_wrapper_descendants_are_not_external_gaps() {
        let clean = vec![
            synthetic_row(10, 1, 1, Some("claude"), "covered", "yes", None),
            synthetic_row(
                11,
                10,
                2,
                None,
                "covered",
                "unknown",
                Some(tool_build(Profile::Tsc)),
            ),
        ];
        // A covered agent whose build still ran outside the queue is a gap.
        let lines = summarize(clean, &[], false);
        assert!(lines.contains(&"external_builds=1".to_owned()));
        assert!(lines.iter().any(|line| {
            line.starts_with(
                "coverage_gap=covered_agent agent=claude trees=1 path_changed=0 action=",
            )
        }));
        assert!(lines.iter().any(|line| {
            line.starts_with(
                "agent_action=claude path=covered herdr=yes processes=1 gaps=covered_agent action=The agent started",
            )
        }));
        assert!(lines.contains(
            &"coverage_summary=agents=1 covered=1 missing=0 broken=0 unknown=0 direct_node=0 runtime_wrapper=0 unattributed=0 gap_lines=1".to_owned()
        ));
        // Without a build, the same agent has no gap.
        let idle = vec![synthetic_row(
            10,
            1,
            1,
            Some("claude"),
            "covered",
            "yes",
            None,
        )];
        assert!(summarize(idle, &[], false).contains(&"coverage_gap=none".to_owned()));
        // A build whose own PATH lost the shims says so.
        let moved = vec![
            synthetic_row(10, 1, 1, Some("codex"), "covered", "no", None),
            synthetic_row(
                11,
                10,
                2,
                None,
                "missing",
                "unknown",
                Some(tool_build(Profile::Tsc)),
            ),
        ];
        assert!(summarize(moved, &[], false).iter().any(|line| {
            line.starts_with("coverage_gap=covered_agent agent=codex trees=1 path_changed=1 ")
        }));

        let managed_root = Identity {
            pid: 2,
            parent: 1,
            started: 1,
            boot: "example".into(),
            group: 2,
        };
        let reused_root = Identity {
            pid: 4,
            parent: 1,
            started: 5,
            boot: "example".into(),
            group: 4,
        };
        let mut reused_child = synthetic_row(
            5,
            1,
            6,
            None,
            "missing",
            "unknown",
            Some(node_build(Profile::Tsc)),
        );
        reused_child.id.group = 4;
        let rows = vec![
            synthetic_row(2, 1, 1, Some("opencode"), "covered", "yes", None),
            synthetic_row(
                3,
                2,
                2,
                None,
                "covered",
                "unknown",
                Some(node_build(Profile::Build)),
            ),
            reused_child,
            synthetic_row(
                7,
                1,
                7,
                None,
                "covered",
                "unknown",
                Some(node_build(Profile::Build)),
            ),
        ];
        let managed = [managed_root, reused_root];
        let lines = summarize(rows, &managed, false);
        assert!(lines.contains(&"external_builds=1".to_owned()));
        assert!(!lines.iter().any(|line| line.contains("agent=opencode")));
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("agent_action=opencode"))
        );
        assert!(
            lines
                .iter()
                .any(|line| { line.starts_with("coverage_gap=direct_node agent=unknown trees=1") })
        );
        assert!(lines.iter().any(|line| {
            line.starts_with("coverage_gap=unattributed_build processes=1 action=")
        }));
    }

    #[test]
    fn partial_scan_adds_an_explicit_coverage_gap() {
        let lines = summarize(vec![], &[], true);
        assert!(lines.contains(&"external_builds=unknown".to_owned()));
        assert!(lines.iter().any(|line| {
            line.starts_with("coverage_gap=process_scan status=partial")
                && line.contains("Rerun puffkip doctor")
        }));
        assert!(lines.contains(
            &"coverage_summary=agents=0 covered=0 missing=0 broken=0 unknown=0 direct_node=0 runtime_wrapper=0 unattributed=0 gap_lines=1".to_owned()
        ));
    }

    fn observed(pid: u32, parent: u32, argv: &[&str]) -> Process {
        let id = synthetic_row(pid, parent, pid as u64, None, "unknown", "no", None).id;
        process(
            id,
            &argv.iter().map(OsString::from).collect::<Vec<_>>(),
            Some(123),
            None,
        )
    }

    #[test]
    fn small_vitest_is_separate_and_never_masks_a_heavy_build() {
        let small = || observed(3, 1, &["pnpm", "exec", "vitest", "run", "one.test.ts"]);
        let child = || {
            observed(
                4,
                3,
                &[
                    "node",
                    "node_modules/vitest/vitest.mjs",
                    "run",
                    "one.test.ts",
                ],
            )
        };
        let corepack = observed(
            3,
            1,
            &[
                "node",
                "corepack/dist/pnpm.js",
                "exec",
                "vitest",
                "run",
                "one.test.ts",
            ],
        );
        assert!(corepack.small);
        let (lines, builds) = analyze(vec![small(), child()], &[], false);
        assert_eq!(builds.len(), 1);
        assert!(builds[0].small);
        assert!(lines.contains(&"external_builds=0".into()));
        assert!(lines.contains(&"policy_small_vitest=1".into()));
        assert!(
            analyze(vec![small(), child()], &[small().id], false)
                .1
                .is_empty()
        );
        for rows in [
            vec![small(), observed(4, 3, &["tsc", "--noEmit"])],
            vec![observed(3, 1, &["vitest", "run"]), child()],
            vec![observed(
                3,
                1,
                &["vitest", "run", "--coverage", "one.test.ts"],
            )],
            vec![observed(
                3,
                1,
                &["vitest", "run", "a.test.ts", "b.test.ts", "c.test.ts"],
            )],
        ] {
            let builds = analyze(rows, &[], false).1;
            assert_eq!(builds.len(), 1);
            assert!(!builds[0].small);
        }
    }

    #[test]
    fn reports_script_and_changed_tool_order_without_paths() {
        let mut agent = synthetic_row(2, 1, 2, Some("codex"), "covered", "no", None);
        agent.tools.push(("pnpm", "covered"));
        let script = observed(3, 2, &["bash", "private-script.sh"]);
        let mut child = observed(4, 3, &["pnpm", "typecheck"]);
        child.tools.push(("pnpm", "missing"));
        let lines = analyze(vec![agent, script, child], &[], false).0.join(" ");
        assert!(lines.contains("external_script_trees=1"));
        assert!(lines.contains("external_path_changes=1"));
        assert!(!lines.contains("private-script"));
    }
}
