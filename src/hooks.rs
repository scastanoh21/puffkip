//! Pre-shell hooks that place `puffkip run --agent` before recognized builds.

use crate::{
    adapters, launchers,
    shell::{Site, Word},
};
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

/// Largest accepted hook event, in bytes.
const MAX_INPUT: usize = 1024 * 1024;
const PLACEHOLDER: &str = "__PUFFKIP_EXE__";

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Opencode,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Answer one Claude Code PreToolUse event from standard input.
    #[command(hide = true)]
    Claude,
    /// Answer one Codex PreToolUse event from standard input.
    #[command(hide = true)]
    Codex,
    /// Answer one shell extension event from OpenCode, Pi or Oh My Pi.
    #[command(hide = true, aliases = ["pi", "omp"])]
    Opencode,
    /// Show what the hook would do with a shell command, without running it.
    Explain {
        /// The complete shell command, as one argument.
        command: String,
    },
}

/// Per-site result label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Queue,
    Skip,
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Skip => "skip",
        }
    }
}

/// What the hook decided for one simple command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SiteDecision {
    pub at: usize,
    pub command: String,
    pub decision: Decision,
    pub reason: &'static str,
}

/// The complete hook decision for one shell command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Analysis {
    pub command: Option<String>,
    pub sites: Vec<SiteDecision>,
    pub reason: Option<String>,
}

/// Inputs that do not come from the event itself.
#[derive(Clone, Debug)]
pub(crate) struct Context {
    pub executable: String,
    pub path: Option<OsString>,
    pub disabled: bool,
}

impl Context {
    fn from_env() -> Option<Self> {
        let current = env::current_exe().ok()?;
        let shown = stable_executable(env::var_os("HOME").map(PathBuf::from).as_deref(), current);
        let executable = shown.to_str()?.to_owned();
        Some(Self {
            executable,
            path: env::var_os("PATH"),
            disabled: hook_disabled(),
        })
    }
}

/// Name the link that survives updates, so client permission rules written for
/// the rewritten command keep matching after the next version.
fn stable_executable(home: Option<&Path>, current: PathBuf) -> PathBuf {
    if let Some(home) = home {
        let link = home.join(".local/bin/puffkip");
        if let (Ok(target), Ok(real)) = (link.canonicalize(), current.canonicalize())
            && target == real
        {
            return link;
        }
    }
    crate::onboard::brew_link(&current).unwrap_or(current)
}

pub fn execute(command: Command, json: bool) -> io::Result<i32> {
    match command {
        Command::Explain { command } => {
            explain(&command, json)?;
            Ok(0)
        }
        Command::Claude => protocol(Agent::Claude),
        Command::Codex => protocol(Agent::Codex),
        Command::Opencode => protocol(Agent::Opencode),
    }
}

fn hook_disabled() -> bool {
    env::var_os("PUFFKIP_HOOK").is_some_and(|value| value.to_str() == Some("off"))
}

fn protocol(agent: Agent) -> io::Result<i32> {
    if hook_disabled() {
        return Ok(0);
    }
    let Some(context) = Context::from_env() else {
        return Ok(0);
    };
    let mut input = Vec::new();
    let read = io::stdin()
        .lock()
        .take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut input);
    if read.is_err() {
        return Ok(0);
    }
    let Some(answer) = respond(agent, &input, &context, crate::shell::sites) else {
        return Ok(0);
    };
    let Ok(mut text) = serde_json::to_string(&answer) else {
        return Ok(0);
    };
    text.push('\n');
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
    Ok(0)
}

fn respond(
    agent: Agent,
    input: &[u8],
    context: &Context,
    scan: impl Fn(&str) -> Result<Vec<Site>, &'static str>,
) -> Option<Value> {
    if input.len() > MAX_INPUT {
        return None;
    }
    let event: Value = serde_json::from_slice(input).ok()?;
    let object = event.as_object()?;
    match agent {
        Agent::Claude | Agent::Codex => pre_tool_use(agent, object, context, scan),
        Agent::Opencode => opencode_event(object, context, scan),
    }
}

fn pre_tool_use(
    agent: Agent,
    object: &serde_json::Map<String, Value>,
    context: &Context,
    scan: impl Fn(&str) -> Result<Vec<Site>, &'static str>,
) -> Option<Value> {
    if object.get("hook_event_name")?.as_str()? != "PreToolUse" {
        return None;
    }
    if object.get("tool_name")?.as_str()? != "Bash" {
        return None;
    }
    object.get("cwd")?.as_str()?;
    let tool_input = object.get("tool_input")?.as_object()?;
    let command = tool_input.get("command")?.as_str()?;
    let rewritten = decide(command, context, scan).command?;
    match agent {
        Agent::Claude => {
            let mut updated = tool_input.clone();
            updated.insert("command".into(), Value::String(rewritten));
            Some(json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "updatedInput": Value::Object(updated),
                }
            }))
        }
        Agent::Codex => {
            // Codex 0.179 ignores updatedInput unless permissionDecision is "allow".
            // For Codex that value does not skip its own approval checks, which run
            // later on the new command, so the command is still reviewed.
            Some(json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "updatedInput": {"command": rewritten},
                }
            }))
        }
        Agent::Opencode => None,
    }
}

fn opencode_event(
    object: &serde_json::Map<String, Value>,
    context: &Context,
    scan: impl Fn(&str) -> Result<Vec<Site>, &'static str>,
) -> Option<Value> {
    let command = object.get("command")?.as_str()?;
    object.get("cwd")?.as_str()?;
    let rewritten = decide(command, context, scan).command?;
    Some(json!({"command": rewritten}))
}

fn explain(command: &str, json: bool) -> io::Result<()> {
    let analysis = match Context::from_env() {
        Some(context) => decide(command, &context, crate::shell::sites),
        None => Analysis {
            command: None,
            sites: Vec::new(),
            reason: Some("executable unavailable".into()),
        },
    };
    if json {
        let sites: Vec<Value> = analysis
            .sites
            .iter()
            .map(|site| {
                json!({
                    "at": site.at,
                    "command": site.command,
                    "decision": site.decision.as_str(),
                    "reason": site.reason,
                })
            })
            .collect();
        let value = json!({
            "input": command,
            "output": analysis.command.as_deref(),
            "reason": analysis.reason.as_deref(),
            "sites": sites,
        });
        println!("{value}");
    } else {
        let mut lines: Vec<String> = analysis
            .sites
            .iter()
            .map(|site| match site.decision {
                Decision::Queue => format!("queue  {}", site.command),
                Decision::Skip => format!("skip  {}  — {}", site.command, site.reason),
            })
            .collect();
        if let Some(rewritten) = &analysis.command {
            lines.push(format!("command: {rewritten}"));
        } else {
            lines.push(format!(
                "unchanged: {}",
                analysis.reason.as_deref().unwrap_or("no change")
            ));
        }
        println!("{}", lines.join("\n"));
    }
    Ok(())
}

/// Decide what the hook would do with one shell command line.
pub(crate) fn decide(
    command: &str,
    context: &Context,
    scan: impl Fn(&str) -> Result<Vec<Site>, &'static str>,
) -> Analysis {
    if context.disabled {
        return unchanged(Vec::new(), "disabled by PUFFKIP_HOOK=off");
    }
    let sites = match scan(command) {
        Ok(sites) => sites,
        Err(reason) => return unchanged(Vec::new(), reason),
    };
    let resolved: Vec<Option<&[Word]>> =
        sites.iter().map(|site| inner_words(&site.words)).collect();
    let is_puffkip: Vec<bool> = resolved
        .iter()
        .map(|inner| {
            inner
                .and_then(|words| words.first())
                .and_then(program_name)
                .is_some_and(|program| program == "puffkip")
        })
        .collect();
    let prefix = format!("{} run --agent -- ", quote_prefix_path(&context.executable));
    let mut decisions = Vec::with_capacity(sites.len());
    let mut queued = Vec::new();
    // Sites that own a slot while they run.
    let mut holders: Vec<usize> = Vec::new();
    for (index, site) in sites.iter().enumerate() {
        let display = display_site(site);
        let linked = holders
            .iter()
            .any(|&earlier| runs_together(command, earlier, site.at));
        let (decision, reason) = site_decision(command, resolved[index], linked, context);
        if decision == Decision::Queue {
            queued.push(site.at);
        }
        if decision == Decision::Queue || is_puffkip[index] {
            holders.push(site.at);
        }
        decisions.push(SiteDecision {
            at: site.at,
            command: display,
            decision,
            reason,
        });
    }
    if queued.is_empty() {
        let reason = if decisions.is_empty() {
            "no commands found"
        } else {
            let first = decisions[0].reason;
            if decisions.iter().all(|site| site.reason == first) {
                first
            } else {
                "no recognized builds"
            }
        };
        return unchanged(decisions, reason);
    }
    if queued
        .iter()
        .any(|&at| at > command.len() || !command.is_char_boundary(at))
    {
        return unchanged(decisions, "invalid scan offset");
    }
    let mut rewritten = command.to_owned();
    queued.sort_unstable();
    queued.dedup();
    for at in queued.into_iter().rev() {
        rewritten.insert_str(at, &prefix);
    }
    Analysis {
        command: Some(rewritten),
        sites: decisions,
        reason: None,
    }
}

fn site_decision(
    command: &str,
    inner: Option<&[Word]>,
    linked: bool,
    context: &Context,
) -> (Decision, &'static str) {
    let Some(inner) = inner else {
        return (Decision::Skip, "not a recognized build");
    };
    let Some(command_word) = inner.first() else {
        return (Decision::Skip, "not a recognized build");
    };
    let Some(tool) = program_name(command_word) else {
        return (Decision::Skip, "not a recognized build");
    };
    if tool == "puffkip" {
        return (Decision::Skip, "already queued");
    }
    let args: Vec<OsString> = inner[1..]
        .iter()
        .map(|word| OsString::from(&word.text))
        .collect();
    if adapters::profile_once(&tool, &args).is_none() {
        return (Decision::Skip, "not a recognized build");
    }
    if adapters::small(&tool, &args) {
        return (Decision::Skip, "small test run");
    }
    if !resolvable(command, command_word, context) {
        return (Decision::Skip, "not found on PATH");
    }
    if linked {
        return (Decision::Skip, "piped with a queued build");
    }
    (Decision::Queue, "queue")
}

fn unchanged(sites: Vec<SiteDecision>, reason: &str) -> Analysis {
    Analysis {
        command: None,
        sites,
        reason: Some(reason.to_owned()),
    }
}

fn display_site(site: &Site) -> String {
    site.assignments
        .iter()
        .chain(site.words.iter())
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn inner_words(words: &[Word]) -> Option<&[Word]> {
    let argv: Vec<OsString> = words
        .iter()
        .map(|word| OsString::from(&word.text))
        .collect();
    let inner = launchers::inner(&argv);
    let start = words.len().checked_sub(inner.len())?;
    words.get(start..)
}

fn program_name(word: &Word) -> Option<String> {
    Path::new(&word.text)
        .file_name()?
        .to_str()
        .map(str::to_owned)
}

fn resolvable(command: &str, word: &Word, context: &Context) -> bool {
    if !word.literal {
        return word.text.contains('/');
    }
    if word.text.contains('/') {
        return true;
    }
    if command.contains("PATH=") {
        return true;
    }
    on_path(&word.text, context.path.as_deref())
}

fn on_path(tool: &str, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    env::split_paths(path).any(|directory| {
        let candidate = directory.join(tool);
        fs::metadata(&candidate)
            .is_ok_and(|metadata| metadata.is_file() && adapters::is_executable(&metadata))
    })
}

fn quote_prefix_path(path: &str) -> String {
    if !path.is_empty()
        && path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-'))
    {
        return path.to_owned();
    }
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('\'');
    for ch in path.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn double_quote_for_sh(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for ch in text.chars() {
        match ch {
            '\\' | '"' | '$' | '`' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// Whether two sites feed each other through a pipe or process substitution.
///
/// Such commands run at the same time and block on each other's data. If each
/// waited for its own slot, the one holding the slot could never finish. A
/// command substitution is different: the shell completes it first.
fn runs_together(command: &str, start: usize, end: usize) -> bool {
    let Some(slice) = command.as_bytes().get(start..end) else {
        return false;
    };
    let mut index = 0;
    let mut quote = 0u8;
    // One entry per open parenthesis: true for `<(` and `>(`.
    let mut open: Vec<bool> = Vec::new();
    let mut piped = false;
    while index < slice.len() {
        let byte = slice[index];
        let next = slice.get(index + 1).copied();
        let previous = index.checked_sub(1).map(|at| slice[at]);
        if quote != 0 {
            if byte == b'\\' && quote == b'"' {
                index += 1;
            } else if byte == quote {
                quote = 0;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\\' => index += 1,
            b'\'' | b'"' => quote = byte,
            b'$' | b'<' | b'>' if next == Some(b'(') => {
                open.push(byte != b'$');
                index += 1;
            }
            b'(' if !open.is_empty() => open.push(false),
            b')' => {
                open.pop();
            }
            _ if !open.is_empty() => {}
            // `2>&1`, `&>file` and `>|file` are redirections.
            b'&' if matches!(previous, Some(b'<' | b'>')) || next == Some(b'>') => {}
            b'|' if previous == Some(b'>') => {}
            b'|' if next == Some(b'&') => {
                piped = true;
                index += 1;
            }
            b'|' if next != Some(b'|') => piped = true,
            b';' | b'\n' | b'&' | b'|' => return false,
            _ => {}
        }
        index += 1;
    }
    piped || open.contains(&true)
}

pub(crate) fn pi_extension(client: &str, exe: &str) -> String {
    include_str!("../integrations/pi-extension.js")
        .replace("__CLIENT__", client)
        .replace(PLACEHOLDER, &Value::String(exe.to_owned()).to_string())
}

/// The text of the managed OpenCode plugin for this executable.
pub(crate) fn opencode_plugin(exe: &str) -> String {
    let encoded = Value::String(exe.to_owned()).to_string();
    include_str!("../integrations/opencode-plugin.js").replace(PLACEHOLDER, &encoded)
}

/// The shell command that Claude Code or Codex runs for each event.
pub(crate) fn installed_command(agent: Agent, exe: &str) -> String {
    let hook = match agent {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Opencode => "opencode",
    };
    // Exit code 2 means "block" in Claude, so a stale or missing binary must
    // still exit successfully after its stderr is discarded.
    format!(
        "{} hook {hook} 2>/dev/null || true",
        double_quote_for_sh(exe)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{Site, Word};
    use std::os::unix::fs::PermissionsExt;

    fn literal(text: &str) -> Word {
        Word {
            text: text.into(),
            literal: true,
        }
    }

    fn raw(text: &str) -> Word {
        Word {
            text: text.into(),
            literal: false,
        }
    }

    fn literal_words(items: &[&str]) -> Vec<Word> {
        items.iter().map(|item| literal(item)).collect()
    }

    fn site(at: usize, words: Vec<Word>) -> Site {
        Site {
            at,
            assignments: Vec::new(),
            words,
        }
    }

    #[test]
    fn rewrites_name_the_link_that_survives_updates() {
        let dir = tempfile::tempdir().expect("synthetic home");
        let home = dir.path().canonicalize().expect("real home");
        let real = home.join(".local/opt/puffkip/puffkip-9.9.9-abc");
        let link = home.join(".local/bin/puffkip");
        for path in [&real, &link] {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        }
        std::fs::write(&real, "").expect("binary");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        assert_eq!(stable_executable(Some(&home), real.clone()), link);
        assert_eq!(stable_executable(Some(&home), link.clone()), link);
        // A copy the link does not name keeps its own path.
        let other = home.join("other");
        std::fs::write(&other, "").expect("other binary");
        assert_eq!(stable_executable(Some(&home), other.clone()), other);
        assert_eq!(stable_executable(None, real.clone()), real);
    }

    fn context(exe: &str) -> Context {
        Context {
            executable: exe.into(),
            path: Some(OsString::from("/nonexistent")),
            disabled: false,
        }
    }

    fn fake_executable(directory: &Path, name: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("synthetic executable");
        let mut permissions = fs::metadata(&path)
            .expect("synthetic metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("synthetic permissions");
        path
    }

    fn scan_with(sites: Vec<Site>) -> impl Fn(&str) -> Result<Vec<Site>, &'static str> {
        move |_| Ok(sites.clone())
    }

    #[test]
    fn queues_recognized_builds_and_inserts_before_the_command_word() {
        let command = "cd a && /opt/tools/cargo build --release";
        let at = command.find("/opt/tools/cargo").expect("command offset");
        let sites = vec![site(
            at,
            literal_words(&["/opt/tools/cargo", "build", "--release"]),
        )];
        let analysis = decide(command, &context("/opt/bin/puffkip"), scan_with(sites));
        assert_eq!(
            analysis.command.as_deref(),
            Some("cd a && /opt/bin/puffkip run --agent -- /opt/tools/cargo build --release")
        );
        assert_eq!(analysis.sites.len(), 1);
        assert_eq!(analysis.sites[0].decision, Decision::Queue);
        assert_eq!(analysis.sites[0].reason, "queue");
        assert_eq!(analysis.reason, None);
    }

    #[test]
    fn inserts_every_prefix_at_its_own_offset() {
        let command = "/opt/tools/cargo build && /opt/tools/pnpm test";
        let first = command.find("/opt/tools/cargo").expect("first");
        let second = command.find("/opt/tools/pnpm").expect("second");
        let sites = vec![
            site(first, literal_words(&["/opt/tools/cargo", "build"])),
            site(second, literal_words(&["/opt/tools/pnpm", "test"])),
        ];
        let analysis = decide(command, &context("/opt/bin/puffkip"), scan_with(sites));
        assert_eq!(
            analysis.command.as_deref(),
            Some(
                "/opt/bin/puffkip run --agent -- /opt/tools/cargo build && /opt/bin/puffkip run --agent -- /opt/tools/pnpm test"
            )
        );
        assert_eq!(analysis.sites.len(), 2);
    }

    #[test]
    fn skips_puffkip_and_handles_other_sites_normally() {
        let command = "puffkip run -- /opt/tools/pnpm test && /opt/tools/cargo build";
        let second = command.find("/opt/tools/cargo").expect("second");
        let sites = vec![
            site(
                0,
                literal_words(&["puffkip", "run", "--", "/opt/tools/pnpm", "test"]),
            ),
            site(second, literal_words(&["/opt/tools/cargo", "build"])),
        ];
        let analysis = decide(command, &context("/opt/bin/puffkip"), scan_with(sites));
        assert_eq!(
            analysis.command.as_deref(),
            Some(
                "puffkip run -- /opt/tools/pnpm test && /opt/bin/puffkip run --agent -- /opt/tools/cargo build"
            )
        );
        assert_eq!(analysis.sites[0].decision, Decision::Skip);
        assert_eq!(analysis.sites[0].reason, "already queued");
        assert_eq!(analysis.sites[1].decision, Decision::Queue);
    }

    #[test]
    fn builds_that_feed_each_other_share_one_reservation() {
        let (cargo, pnpm) = ("/opt/tools/cargo build", "/opt/tools/pnpm test");
        let run = "/opt/bin/puffkip run --agent -- ";
        // Joined by a pipe or process substitution: only the first one waits.
        for (command, expected) in [
            (
                format!("{cargo} 2>&1 | {pnpm}"),
                format!("{run}{cargo} 2>&1 | {pnpm}"),
            ),
            (
                format!("{cargo} |& tee 'a;b' | {pnpm}"),
                format!("{run}{cargo} |& tee 'a;b' | {pnpm}"),
            ),
            (
                format!("{pnpm} <({cargo})"),
                format!("{run}{pnpm} <({cargo})"),
            ),
            // The shell finishes a command substitution before the outer build.
            (
                format!("{pnpm} \"$({cargo})\""),
                format!("{run}{pnpm} \"$({run}{cargo})\""),
            ),
            (
                format!("puffkip run -- echo $({cargo})"),
                format!("puffkip run -- echo $({run}{cargo})"),
            ),
            // Separate commands each take their turn.
            (
                format!("{cargo} | tail -5; {pnpm}"),
                format!("{run}{cargo} | tail -5; {run}{pnpm}"),
            ),
            (
                format!("{cargo} || {pnpm}"),
                format!("{run}{cargo} || {run}{pnpm}"),
            ),
        ] {
            let analysis = decide(&command, &context("/opt/bin/puffkip"), crate::shell::sites);
            assert_eq!(analysis.command, Some(expected), "{command}");
        }
        let piped = format!("puffkip run -- {cargo} | {pnpm}");
        let analysis = decide(&piped, &context("/opt/bin/puffkip"), crate::shell::sites);
        assert_eq!(analysis.command, None);
        assert_eq!(
            analysis.sites.last().unwrap().reason,
            "piped with a queued build"
        );
    }

    #[test]
    fn looks_through_wrappers_and_skips_wrapped_puffkip() {
        let command = "/usr/bin/timeout 60 /opt/tools/pnpm exec tsc -b";
        let at = command.find("/usr/bin/timeout").expect("offset");
        let sites = vec![site(
            at,
            literal_words(&[
                "/usr/bin/timeout",
                "60",
                "/opt/tools/pnpm",
                "exec",
                "tsc",
                "-b",
            ]),
        )];
        let analysis = decide(command, &context("/opt/bin/puffkip"), scan_with(sites));
        assert_eq!(
            analysis.command.as_deref(),
            Some("/opt/bin/puffkip run --agent -- /usr/bin/timeout 60 /opt/tools/pnpm exec tsc -b")
        );

        let wrapped = "/usr/bin/env FOO=1 puffkip run -- /opt/tools/cargo build";
        let wrapped_sites = vec![site(
            0,
            literal_words(&[
                "/usr/bin/env",
                "FOO=1",
                "puffkip",
                "run",
                "--",
                "/opt/tools/cargo",
                "build",
            ]),
        )];
        let analysis = decide(
            wrapped,
            &context("/opt/bin/puffkip"),
            scan_with(wrapped_sites),
        );
        assert_eq!(analysis.command, None);
        assert_eq!(analysis.sites[0].reason, "already queued");
    }

    #[test]
    fn skips_unrecognized_commands_and_small_runs() {
        let command = "/opt/tools/cargo fmt";
        let analysis = decide(
            command,
            &context("/opt/bin/puffkip"),
            scan_with(vec![site(0, literal_words(&["/opt/tools/cargo", "fmt"]))]),
        );
        assert_eq!(analysis.command, None);
        assert_eq!(analysis.sites[0].reason, "not a recognized build");
        assert_eq!(analysis.reason.as_deref(), Some("not a recognized build"));

        let command = "/opt/tools/vitest run src/a.test.ts";
        let args = [OsString::from("run"), OsString::from("src/a.test.ts")];
        let analysis = decide(
            command,
            &context("/opt/bin/puffkip"),
            scan_with(vec![site(
                0,
                literal_words(&["/opt/tools/vitest", "run", "src/a.test.ts"]),
            )]),
        );
        if adapters::small("vitest", &args) {
            assert_eq!(analysis.command, None);
            assert_eq!(analysis.sites[0].reason, "small test run");
        } else {
            assert_eq!(
                analysis.command.as_deref(),
                Some("/opt/bin/puffkip run --agent -- /opt/tools/vitest run src/a.test.ts")
            );
        }
    }

    #[test]
    fn requires_bare_command_names_on_path_or_after_path_assignment() {
        let dir = tempfile::tempdir().expect("temporary directory");
        fake_executable(dir.path(), "cargo");
        let path = Some(dir.path().as_os_str().to_os_string());

        let command = "cargo build";
        let sites = vec![site(0, literal_words(&["cargo", "build"]))];
        let found = Context {
            executable: "/opt/bin/puffkip".into(),
            path: path.clone(),
            disabled: false,
        };
        let analysis = decide(command, &found, scan_with(sites.clone()));
        assert_eq!(
            analysis.command.as_deref(),
            Some("/opt/bin/puffkip run --agent -- cargo build")
        );

        let missing = Context {
            executable: "/opt/bin/puffkip".into(),
            path: Some(dir.path().join("missing").into_os_string()),
            disabled: false,
        };
        let analysis = decide(command, &missing, scan_with(sites.clone()));
        assert_eq!(analysis.command, None);
        assert_eq!(analysis.sites[0].reason, "not found on PATH");

        let assigned = "PATH=/x:$PATH; cargo build";
        let at = assigned.find("cargo build").expect("offset");
        let analysis = decide(
            assigned,
            &missing,
            scan_with(vec![site(at, literal_words(&["cargo", "build"]))]),
        );
        assert_eq!(
            analysis.command.as_deref(),
            Some("PATH=/x:$PATH; /opt/bin/puffkip run --agent -- cargo build")
        );
    }

    #[test]
    fn requires_a_slash_for_non_literal_command_words() {
        let command = "\"$ROOT\"/node_modules/.bin/vitest run";
        let sites = vec![site(
            0,
            vec![raw("\"$ROOT\"/node_modules/.bin/vitest"), literal("run")],
        )];
        let analysis = decide(command, &context("/opt/bin/puffkip"), scan_with(sites));
        assert_eq!(
            analysis.command.as_deref(),
            Some("/opt/bin/puffkip run --agent -- \"$ROOT\"/node_modules/.bin/vitest run")
        );

        let command = "$TOOL build";
        let sites = vec![site(0, vec![raw("$TOOL"), literal("build")])];
        let analysis = decide(command, &context("/opt/bin/puffkip"), scan_with(sites));
        assert_eq!(analysis.command, None);

        let command = "cargo build";
        let sites = vec![site(0, vec![raw("cargo"), literal("build")])];
        let analysis = decide(command, &context("/opt/bin/puffkip"), scan_with(sites));
        assert_eq!(analysis.command, None);
        assert_eq!(analysis.sites[0].reason, "not found on PATH");
    }

    #[test]
    fn scan_errors_disabled_hooks_and_invalid_offsets_leave_the_command_alone() {
        let failed = decide("cargo build", &context("/opt/bin/puffkip"), |_| {
            Err("not implemented")
        });
        assert_eq!(failed.command, None);
        assert_eq!(failed.reason.as_deref(), Some("not implemented"));

        let disabled = Context {
            executable: "/opt/bin/puffkip".into(),
            path: None,
            disabled: true,
        };
        let off = decide(
            "/opt/tools/cargo build",
            &disabled,
            scan_with(vec![site(0, literal_words(&["/opt/tools/cargo", "build"]))]),
        );
        assert_eq!(off.command, None);
        assert_eq!(off.reason.as_deref(), Some("disabled by PUFFKIP_HOOK=off"));

        let command = "/opt/tools/cargo build";
        let invalid = decide(
            command,
            &context("/opt/bin/puffkip"),
            scan_with(vec![site(
                command.len() + 4,
                literal_words(&["/opt/tools/cargo", "build"]),
            )]),
        );
        assert_eq!(invalid.command, None);
        assert_eq!(invalid.reason.as_deref(), Some("invalid scan offset"));
    }

    #[test]
    fn quotes_the_executable_only_when_needed() {
        let command = "/opt/tools/cargo build";
        let words = literal_words(&["/opt/tools/cargo", "build"]);
        let spaces = decide(
            command,
            &context("/tmp/my tools/puffkip"),
            scan_with(vec![site(0, words.clone())]),
        );
        assert_eq!(
            spaces.command.as_deref(),
            Some("'/tmp/my tools/puffkip' run --agent -- /opt/tools/cargo build")
        );
        let quote = decide(
            command,
            &context("/tmp/it's/puffkip"),
            scan_with(vec![site(0, words)]),
        );
        assert_eq!(
            quote.command.as_deref(),
            Some("'/tmp/it'\\''s/puffkip' run --agent -- /opt/tools/cargo build")
        );
    }

    fn protocol_context() -> Context {
        context("/opt/bin/puffkip")
    }

    fn protocol_sites() -> Vec<Site> {
        vec![site(0, literal_words(&["/opt/tools/cargo", "build"]))]
    }

    #[test]
    fn claude_preserves_the_complete_tool_input_without_permission_decision() {
        let event = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": "/tmp/project",
            "tool_input": {
                "command": "/opt/tools/cargo build",
                "description": "build",
                "timeout": 123,
                "env": {"A": "1"},
            }
        });
        let answer = respond(
            Agent::Claude,
            event.to_string().as_bytes(),
            &protocol_context(),
            scan_with(protocol_sites()),
        )
        .expect("claude answer");
        let output = answer
            .get("hookSpecificOutput")
            .and_then(Value::as_object)
            .expect("hook output");
        let mut keys: Vec<&str> = output.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["hookEventName", "updatedInput"]);
        assert!(!answer.to_string().contains("permissionDecision"));
        assert_eq!(output["hookEventName"], "PreToolUse");
        assert_eq!(
            output["updatedInput"],
            json!({
                "command": "/opt/bin/puffkip run --agent -- /opt/tools/cargo build",
                "description": "build",
                "timeout": 123,
                "env": {"A": "1"},
            })
        );
    }

    #[test]
    fn codex_adds_allow_and_only_the_rewritten_command() {
        let event = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": "",
            "tool_input": {
                "command": "/opt/tools/cargo build",
                "description": "build",
            }
        });
        let answer = respond(
            Agent::Codex,
            event.to_string().as_bytes(),
            &protocol_context(),
            scan_with(protocol_sites()),
        )
        .expect("codex answer");
        assert_eq!(
            answer,
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "updatedInput": {
                        "command": "/opt/bin/puffkip run --agent -- /opt/tools/cargo build"
                    }
                }
            })
        );
    }

    #[test]
    fn opencode_answers_only_the_changed_command() {
        let event = json!({"command": "/opt/tools/cargo build", "cwd": "/tmp/project"});
        let answer = respond(
            Agent::Opencode,
            event.to_string().as_bytes(),
            &protocol_context(),
            scan_with(protocol_sites()),
        )
        .expect("opencode answer");
        assert_eq!(
            answer,
            json!({"command": "/opt/bin/puffkip run --agent -- /opt/tools/cargo build"})
        );
    }

    #[test]
    fn protocols_ignore_bad_events_other_tools_and_unchanged_commands() {
        for input in [
            b"".as_slice(),
            b"{",
            b"[]",
            b"null",
            b"{\"hook_event_name\":\"PostToolUse\",\"tool_name\":\"Bash\",\"cwd\":\"\",\"tool_input\":{\"command\":\"/opt/tools/cargo build\"}}",
            b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Edit\",\"cwd\":\"\",\"tool_input\":{\"command\":\"/opt/tools/cargo build\"}}",
            b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"/opt/tools/cargo build\"}}",
            b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Bash\",\"cwd\":\"\",\"tool_input\":{}}",
            b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Bash\",\"cwd\":\"\",\"tool_input\":{\"command\":5}}",
        ] {
            let analysis = respond(
                Agent::Claude,
                input,
                &protocol_context(),
                scan_with(protocol_sites()),
            );
            assert!(analysis.is_none(), "{:?}", String::from_utf8_lossy(input));
        }
        // A scanner that reports no queued site keeps the command unchanged.
        let unchanged_scan = |_: &str| -> Result<Vec<Site>, &'static str> { Ok(Vec::new()) };
        let event = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": "",
            "tool_input": {"command": "/opt/tools/cargo fmt"}
        });
        assert!(
            respond(
                Agent::Claude,
                event.to_string().as_bytes(),
                &protocol_context(),
                unchanged_scan
            )
            .is_none()
        );

        let opencode = json!({"command": "/opt/tools/cargo build"});
        assert!(
            respond(
                Agent::Opencode,
                opencode.to_string().as_bytes(),
                &protocol_context(),
                scan_with(protocol_sites())
            )
            .is_none()
        );
        let oversized = vec![b' '; MAX_INPUT + 1];
        assert!(
            respond(
                Agent::Opencode,
                &oversized,
                &protocol_context(),
                scan_with(protocol_sites())
            )
            .is_none()
        );
        let few_sites = scan_with(vec![site(0, literal_words(&["/opt/tools/cargo", "build"]))]);
        assert!(
            respond(
                Agent::Claude,
                b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Bash\",\"cwd\":\"\",\"tool_input\":{\"command\":\"/opt/tools/cargo build\"}}",
                &protocol_context(),
                |_| Err("not implemented")
            )
            .is_none()
        );
        let good = b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Bash\",\"cwd\":\"\",\"tool_input\":{\"command\":\"/opt/tools/cargo build\"}}";
        assert!(respond(Agent::Claude, good, &protocol_context(), few_sites).is_some());
    }

    #[test]
    fn installed_commands_are_quoted_for_the_shell() {
        assert_eq!(
            installed_command(Agent::Claude, "/opt/puffkip"),
            "\"/opt/puffkip\" hook claude 2>/dev/null || true"
        );
        assert_eq!(
            installed_command(Agent::Codex, "/opt/my tools/$puffkip"),
            "\"/opt/my tools/\\$puffkip\" hook codex 2>/dev/null || true"
        );
        assert_eq!(
            installed_command(Agent::Opencode, "/opt/`puffkip`"),
            "\"/opt/\\`puffkip\\`\" hook opencode 2>/dev/null || true"
        );
    }

    #[test]
    fn opencode_plugin_embeds_the_json_encoded_executable() {
        let plugin = opencode_plugin("/opt/my tools/puffkip");
        assert!(plugin.starts_with("// Managed by Puffkip"));
        assert!(plugin.contains("puffkip integrations disable opencode --hooks"));
        assert!(!plugin.contains(PLACEHOLDER));
        assert!(plugin.contains("\"/opt/my tools/puffkip\""));
        assert!(plugin.contains("export default"));
        assert!(plugin.contains("ctx.shell.hook(\"create.before\""));
        let quoted = opencode_plugin("/tmp/a\"b/puffkip");
        assert!(quoted.contains("\"/tmp/a\\\"b/puffkip\""));
    }
}
