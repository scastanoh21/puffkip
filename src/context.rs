//! Host-local client context detection.
//!
//! This module identifies the current local client (Herdr Core, the optional
//! Herdr TUI, an Orca managed workspace, Git, or a bare shell) and emits only
//! domain-separated truncated digests in [`Attribution`]. Raw terminal
//! handles, pane identifiers, workspace paths and command output are never
//! stored or exposed. Commands are invoked directly without a shell, with
//! bounded stdout and a bounded runtime; stderr is discarded.

use crate::integration::{Attribution, Source};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const DOMAIN_ROOT: &[u8] = b"puffkip.context.v1";
const DOMAIN_TERMINAL: &[u8] = b"terminal";
const DOMAIN_PARENT: &[u8] = b"parent";
const DOMAIN_WORKSPACE: &[u8] = b"workspace";
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_HANDLE_BYTES: usize = 16;
const MAX_PANE_BYTES: usize = 128;
const HEX: &[u8; 16] = b"0123456789abcdef";

const TERMINAL_IDENTITY_KEYS: [&str; 9] = [
    "address",
    "id",
    "handle",
    "terminal_id",
    "terminalId",
    "terminal",
    "pane",
    "pane_id",
    "paneId",
];
const PARENT_KEYS: [&str; 8] = [
    "parent",
    "parent_id",
    "parentId",
    "parent_handle",
    "parentHandle",
    "parent_terminal",
    "parent_terminal_id",
    "parentTerminalId",
];
const HOST_KEYS: [&str; 6] = [
    "host",
    "hostname",
    "execution_host",
    "executionHost",
    "machine",
    "server",
];
const REMOTE_KEYS: [&str; 3] = ["remote", "isRemote", "is_remote"];
const STALE_KEYS: [&str; 7] = [
    "stale", "expired", "closed", "exited", "deleted", "archived", "inactive",
];
const PROCESS_ENV_KEYS: &[&str] = &[
    "HC_TERMINAL_ID",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "ORCA_CLI_COMMAND",
    "ORCA_DEV_REPO_ROOT",
    "ORCA_TERMINAL_HANDLE",
    "ORCA_WORKTREE_ID",
    "ORCA_WORKTREE_PATH",
    "ORCA_WORKTREE",
    "ORCA_WORKSPACE_ID",
    "ORCA_WORKSPACE",
    "ORCA_SESSION_ID",
    "ORCA_MANAGED",
    "ORCA_CHAT_SCRATCH_DIR",
];
const ORCA_MANAGED_KEYS: &[&str] = &[
    "ORCA_CLI_COMMAND",
    "ORCA_DEV_REPO_ROOT",
    "ORCA_TERMINAL_HANDLE",
    "ORCA_WORKTREE_ID",
    "ORCA_WORKTREE_PATH",
    "ORCA_WORKTREE",
    "ORCA_WORKSPACE_ID",
    "ORCA_WORKSPACE",
    "ORCA_SESSION_ID",
    "ORCA_MANAGED",
    "ORCA_CHAT_SCRATCH_DIR",
];

/// Detect the current host-local client context.
///
/// Detection never fails: when no client can be confirmed it returns a
/// degraded [`Source::Shell`] attribution. No command is invoked through a
/// shell and no process is started for queries beyond this host.
pub fn detect() -> Attribution {
    let env = EnvView::from_process();
    let mut runner = SystemRunner;
    detect_with(&env, &mut runner)
}

/// Detect the launcher (Herdr Core, Herdr TUI or Orca) without the Git
/// workspace probe.
///
/// [`detect`] falls back to two `git rev-parse` processes with a 750 ms
/// bound each. Callers that read Git evidence from files instead use this on
/// their hot path. The Orca CLI is still consulted because it is the only
/// verified Orca signal, but no workspace digest is returned. Without a
/// launcher the result is a degraded [`Source::Shell`]; the caller decides
/// whether its own Git evidence upgrades it.
pub(crate) fn detect_without_workspace() -> Attribution {
    let env = EnvView::from_process();
    let mut runner = SystemRunner;
    detect_launcher(&env, &mut runner)
}

fn finish_digest(hasher: Sha256) -> String {
    let bytes = hasher.finalize();
    let mut out = String::with_capacity(32);
    for &byte in &bytes[..16] {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn digest(domain: &[u8], value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN_ROOT);
    hasher.update([0]);
    hasher.update(domain);
    hasher.update([0]);
    hasher.update(value);
    finish_digest(hasher)
}

fn workspace_digest(common: Option<&[u8]>, worktree: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN_ROOT);
    hasher.update([0]);
    hasher.update(DOMAIN_WORKSPACE);
    hasher.update([0]);
    match common {
        Some(common) => {
            hasher.update(b"common:");
            hasher.update((common.len() as u64).to_be_bytes());
            hasher.update(common);
        }
        None => hasher.update(b"common:none"),
    }
    hasher.update(b"worktree:");
    hasher.update((worktree.len() as u64).to_be_bytes());
    hasher.update(worktree);
    finish_digest(hasher)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    MacOs,
    Linux,
}

impl Platform {
    fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

struct EnvView {
    vars: BTreeMap<String, String>,
    cwd: PathBuf,
    host: String,
    platform: Platform,
}

impl EnvView {
    fn from_process() -> Self {
        let mut vars = BTreeMap::new();
        for key in PROCESS_ENV_KEYS {
            if let Some(value) = std::env::var_os(key).and_then(|value| value.into_string().ok()) {
                vars.insert((*key).to_owned(), value);
            }
        }
        Self {
            vars,
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            host: local_hostname(),
            platform: Platform::current(),
        }
    }

    fn var(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }
}

fn local_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: the pointer is valid for writes of `buffer.len()` bytes and
        // `gethostname` writes at most that many bytes.
        let result =
            unsafe { libc::gethostname(buffer.as_mut_ptr().cast::<libc::c_char>(), buffer.len()) };
        if result == 0 {
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            if let Ok(host) = std::str::from_utf8(&buffer[..end])
                && !host.is_empty()
            {
                return host.to_owned();
            }
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_default()
}

fn is_local_terminal_handle(value: &str) -> bool {
    let bytes = value.as_bytes();
    (2..=MAX_HANDLE_BYTES).contains(&bytes.len())
        && bytes[0] == b't'
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn is_numbered_handle(value: &str, prefix: u8) -> bool {
    let bytes = value.as_bytes();
    (2..=MAX_HANDLE_BYTES).contains(&bytes.len())
        && bytes[0] == prefix
        && bytes[1..].iter().all(|byte| byte.is_ascii_digit())
}

fn is_safe_pane_handle(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PANE_BYTES || value == "." || value == ".." {
        return false;
    }
    if let Some((window, pane)) = value.split_once(':') {
        return is_numbered_handle(window, b'w') && is_numbered_handle(pane, b'p');
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.'))
}

fn normalize_host(value: &str) -> String {
    value.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn host_matches(value: &str, local: &str) -> bool {
    let value = normalize_host(value);
    if value.is_empty() {
        return true;
    }
    let local = normalize_host(local);
    local.is_empty() || value == local
}

fn object_host_is_local(object: &Map<String, Value>, local: &str) -> bool {
    for key in REMOTE_KEYS {
        match object.get(key) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => {}
            Some(_) => return false,
        }
    }
    for key in HOST_KEYS {
        match object.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(host)) => {
                if !host_matches(host, local) {
                    return false;
                }
            }
            Some(_) => return false,
        }
    }
    true
}

fn object_not_stale(object: &Map<String, Value>) -> bool {
    for key in STALE_KEYS {
        if let Some(value) = object.get(key) {
            match value {
                Value::Bool(true) => return false,
                Value::String(text) if text.eq_ignore_ascii_case("true") => return false,
                _ => {}
            }
        }
    }
    if object.get("active") == Some(&Value::Bool(false)) {
        return false;
    }
    for status in ["status", "state"]
        .iter()
        .filter_map(|k| object.get(*k)?.as_str())
    {
        let status = status.to_ascii_lowercase();
        if matches!(
            status.as_str(),
            "stale"
                | "exited"
                | "closed"
                | "expired"
                | "deleted"
                | "inactive"
                | "dead"
                | "terminated"
                | "archived"
        ) {
            return false;
        }
    }
    true
}

fn object_chain(root: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    let mut objects = vec![root];
    for container_key in ["result", "data"] {
        if let Some(container) = root.get(container_key).and_then(Value::as_object) {
            objects.push(container);
            for nested_key in ["terminal", "pane", "worktree"] {
                if let Some(nested) = container.get(nested_key).and_then(Value::as_object) {
                    objects.push(nested);
                }
            }
        }
    }
    for nested_key in ["terminal", "pane"] {
        if let Some(nested) = root.get(nested_key).and_then(Value::as_object) {
            objects.push(nested);
        }
    }
    objects
}

fn terminal_identity(object: &Map<String, Value>) -> Result<Option<&str>, ()> {
    let mut found = None;
    for key in TERMINAL_IDENTITY_KEYS {
        match object.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::Object(_)) if matches!(key, "terminal" | "pane") => continue,
            Some(Value::String(value)) if found.is_none() || found == Some(value.as_str()) => {
                found = Some(value.as_str());
            }
            _ => return Err(()),
        }
    }
    Ok(found)
}

fn objects_host_local(objects: &[&Map<String, Value>], local: &str) -> bool {
    objects
        .iter()
        .all(|object| object_host_is_local(object, local))
}

fn objects_not_stale(objects: &[&Map<String, Value>]) -> bool {
    objects.iter().all(|object| object_not_stale(object))
}

fn parent_from_objects(
    objects: &[&Map<String, Value>],
    valid_parent: fn(&str) -> bool,
    host: &str,
) -> Result<Option<String>, ()> {
    let mut found = None;
    for object in objects {
        for key in PARENT_KEYS {
            let parent = match object.get(key) {
                None | Some(Value::Null) => continue,
                Some(Value::String(value)) => value.as_str(),
                Some(Value::Object(nested))
                    if object_not_stale(nested) && object_host_is_local(nested, host) =>
                {
                    terminal_identity(nested)?.ok_or(())?
                }
                _ => return Err(()),
            };
            if parent.is_empty() {
                continue;
            }
            if !valid_parent(parent) || found.is_some_and(|p| p != parent) {
                return Err(());
            }
            found = Some(parent);
        }
    }
    Ok(found.map(str::to_owned))
}

fn parse_terminal_json(
    bytes: &[u8],
    expected: &str,
    host: &str,
    valid_parent: fn(&str) -> bool,
) -> Option<Option<String>> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let root = value.as_object()?;
    let objects = object_chain(root);
    if !objects_host_local(&objects, host) || !objects_not_stale(&objects) {
        return None;
    }
    let mut matched = false;
    for object in &objects {
        if let Some(id) = terminal_identity(object).ok()? {
            if id != expected {
                return None;
            }
            matched = true;
        }
    }
    if !matched {
        return None;
    }
    let parent = parent_from_objects(&objects, valid_parent, host).ok()?;
    (parent.as_deref() != Some(expected)).then_some(parent)
}

fn parse_hc_enrichment(bytes: &[u8], expected: &str, host: &str) -> Option<Option<String>> {
    parse_terminal_json(bytes, expected, host, is_local_terminal_handle)
}

fn parse_herdr_enrichment(bytes: &[u8], expected: &str, host: &str) -> Option<Option<String>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        parse_terminal_json(trimmed.as_bytes(), expected, host, is_safe_pane_handle)
    } else if trimmed == expected {
        Some(None)
    } else {
        None
    }
}

fn has_orca_managed_context(env: &EnvView) -> bool {
    ORCA_MANAGED_KEYS
        .iter()
        .any(|key| env.var(key).is_some_and(|value| !value.is_empty()))
}

fn orca_candidates(env: &EnvView) -> Vec<PathBuf> {
    if !has_orca_managed_context(env) {
        return Vec::new();
    }
    if let Some(raw) = env.var("ORCA_CLI_COMMAND") {
        let path = Path::new(raw);
        return if raw.is_empty() || !path.is_absolute() {
            Vec::new()
        } else {
            vec![path.to_path_buf()]
        };
    }
    if env
        .var("ORCA_DEV_REPO_ROOT")
        .is_some_and(|value| !value.is_empty())
    {
        return vec![PathBuf::from("orca-dev")];
    }
    match env.platform {
        Platform::Linux => vec![PathBuf::from("orca-ide")],
        Platform::MacOs => vec![PathBuf::from("orca")],
    }
}

fn local_host_id_is_valid(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(id)) => id == "local",
        Some(_) => false,
    }
}

fn string_field<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        match object.get(*key) {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) => return Some(value),
            Some(_) => return None,
        }
    }
    None
}

fn optional_common_dir(object: &Map<String, Value>, worktree: &Path) -> Option<Option<PathBuf>> {
    let keys = ["commonDir", "common_dir", "gitCommonDir", "git_common_dir"];
    let mut found: Option<&Value> = None;
    for key in keys {
        if let Some(value) = object.get(key) {
            found = Some(value);
            break;
        }
    }
    match found {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) if text.trim().is_empty() => Some(None),
        Some(Value::String(text)) => {
            let path = Path::new(text);
            let resolved = if path.is_absolute() {
                path.to_path_buf()
            } else {
                worktree.join(path)
            };
            let resolved = std::fs::canonicalize(&resolved).unwrap_or(resolved);
            Some(Some(resolved))
        }
        Some(_) => None,
    }
}

fn parse_orca_worktree(bytes: &[u8], env: &EnvView) -> Option<String> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let root = value.as_object()?;
    let result = root.get("result").and_then(Value::as_object)?;
    let worktree = result.get("worktree").and_then(Value::as_object)?;
    if !object_host_is_local(root, &env.host)
        || !object_host_is_local(result, &env.host)
        || !object_host_is_local(worktree, &env.host)
        || !object_not_stale(root)
        || !object_not_stale(result)
        || !object_not_stale(worktree)
    {
        return None;
    }
    match worktree.get("id") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) if !id.is_empty() => {}
        Some(_) => return None,
    }
    if !local_host_id_is_valid(worktree.get("hostId")) {
        return None;
    }
    match worktree.get("identity") {
        None | Some(Value::Null) => {}
        Some(Value::Object(identity)) => {
            if !local_host_id_is_valid(identity.get("executionHostId")) {
                return None;
            }
        }
        Some(_) => return None,
    }
    let path_text = string_field(worktree, &["path", "worktreePath", "worktree_path", "root"])?;
    if path_text.is_empty() || path_text.contains('\0') {
        return None;
    }
    let path = Path::new(path_text);
    if !path.is_absolute() {
        return None;
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    if !canonical.is_dir() {
        return None;
    }
    let cwd = std::fs::canonicalize(&env.cwd).ok()?;
    if !cwd.starts_with(&canonical) {
        return None;
    }
    let common = optional_common_dir(worktree, &canonical)?;
    let common_bytes = common.as_ref().map(|value| value.as_os_str().as_bytes());
    Some(workspace_digest(
        common_bytes,
        canonical.as_os_str().as_bytes(),
    ))
}

fn git_path(env: &EnvView, runner: &mut dyn CommandRunner, args: &[&str]) -> Option<PathBuf> {
    let CommandResult::Success(bytes) = runner.run(Path::new("git"), args, &env.cwd) else {
        return None;
    };
    let text = std::str::from_utf8(&bytes).ok()?;
    let line = text.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.contains(['\r', '\n', '\0']) {
        return None;
    }
    Some(PathBuf::from(line))
}

fn resolve_git_path(path: &Path, cwd: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    std::fs::canonicalize(&joined).unwrap_or(joined)
}

fn detect_git_workspace(env: &EnvView, runner: &mut dyn CommandRunner) -> Option<String> {
    let common = git_path(env, runner, &["rev-parse", "--git-common-dir"])?;
    let worktree = git_path(env, runner, &["rev-parse", "--show-toplevel"])?;
    let common = resolve_git_path(&common, &env.cwd);
    let worktree = resolve_git_path(&worktree, &env.cwd);
    Some(workspace_digest(
        Some(common.as_os_str().as_bytes()),
        worktree.as_os_str().as_bytes(),
    ))
}

fn detect_with(env: &EnvView, runner: &mut dyn CommandRunner) -> Attribution {
    detect_probing(env, runner, true)
}

fn detect_launcher(env: &EnvView, runner: &mut dyn CommandRunner) -> Attribution {
    let mut attribution = detect_probing(env, runner, false);
    attribution.workspace = None;
    attribution
}

fn detect_probing(env: &EnvView, runner: &mut dyn CommandRunner, git: bool) -> Attribution {
    let mut attribution = Attribution {
        origin: None,
        source: Source::Shell,
        terminal: None,
        parent: None,
        workspace: None,
        degraded: false,
    };
    let mut identified = false;
    let mut degraded = false;

    if let Some(handle) = env
        .var("HC_TERMINAL_ID")
        .filter(|value| is_local_terminal_handle(value))
    {
        attribution.source = Source::HerdrCore;
        attribution.terminal = Some(digest(DOMAIN_TERMINAL, handle.as_bytes()));
        identified = true;
        match runner.run(Path::new("hc"), &["get", "--json", handle], &env.cwd) {
            CommandResult::Success(bytes) => match parse_hc_enrichment(&bytes, handle, &env.host) {
                Some(parent) => {
                    attribution.parent =
                        parent.map(|value| digest(DOMAIN_PARENT, value.as_bytes()));
                }
                None => degraded = true,
            },
            _ => degraded = true,
        }
    }

    if !identified {
        let tui_pane = if env.var("HERDR_ENV") == Some("1") {
            env.var("HERDR_PANE_ID")
                .filter(|value| is_safe_pane_handle(value))
        } else {
            None
        };
        if let Some(pane) = tui_pane {
            attribution.source = Source::HerdrTui;
            attribution.terminal = Some(digest(DOMAIN_TERMINAL, pane.as_bytes()));
            identified = true;
            match runner.run(
                Path::new("herdr"),
                &["pane", "current", "--current"],
                &env.cwd,
            ) {
                CommandResult::Success(bytes) => {
                    match parse_herdr_enrichment(&bytes, pane, &env.host) {
                        Some(parent) => {
                            attribution.parent =
                                parent.map(|value| digest(DOMAIN_PARENT, value.as_bytes()));
                        }
                        None => degraded = true,
                    }
                }
                _ => degraded = true,
            }
        }
    }

    if attribution.workspace.is_none() {
        for candidate in orca_candidates(env) {
            match runner.run(&candidate, &["worktree", "current", "--json"], &env.cwd) {
                CommandResult::Missing => continue,
                CommandResult::Success(bytes) => {
                    if let Some(workspace) = parse_orca_worktree(&bytes, env) {
                        attribution.workspace = Some(workspace);
                        attribution.source = if identified {
                            attribution.source
                        } else {
                            Source::Orca
                        };
                        identified = true;
                    }
                    break;
                }
                _ => break,
            }
        }
    }

    if git
        && attribution.workspace.is_none()
        && let Some(workspace) = detect_git_workspace(env, runner)
    {
        attribution.workspace = Some(workspace);
        attribution.source = if identified {
            attribution.source
        } else {
            Source::Git
        };
        identified = true;
    }

    if !identified {
        attribution.source = Source::Shell;
        degraded = true;
    }
    attribution.degraded = degraded;
    attribution
}

trait CommandRunner {
    fn run(&mut self, program: &Path, args: &[&str], cwd: &Path) -> CommandResult;
}

#[derive(Debug, PartialEq, Eq)]
enum CommandResult {
    Success(Vec<u8>),
    Failure,
    Missing,
    TimedOut,
    TooLarge,
}

struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&mut self, program: &Path, args: &[&str], cwd: &Path) -> CommandResult {
        run_bounded(program, args, cwd)
    }
}

fn run_bounded(program: &Path, args: &[&str], cwd: &Path) -> CommandResult {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => CommandResult::Missing,
                _ => CommandResult::Failure,
            };
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return CommandResult::Failure;
    };
    let (sender, receiver) = mpsc::channel::<io::Result<Vec<u8>>>();
    let reader = std::thread::Builder::new()
        .name(String::from("puffkip-context"))
        .spawn(move || {
            let mut limited = stdout.take(MAX_OUTPUT_BYTES as u64 + 1);
            let mut buffer = Vec::new();
            let result = limited.read_to_end(&mut buffer).map(|_| buffer);
            let _ = sender.send(result);
        });
    if reader.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return CommandResult::Failure;
    }
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let mut output: Option<io::Result<Vec<u8>>> = None;
    loop {
        if output.is_none() {
            match receiver.try_recv() {
                Ok(result) => {
                    if matches!(&result, Ok(bytes) if bytes.len() > MAX_OUTPUT_BYTES) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return CommandResult::TooLarge;
                    }
                    output = Some(result);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    output = Some(Err(io::Error::other("context reader stopped")));
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let result = match output {
                    Some(result) => result,
                    None => receiver
                        .recv_timeout(Duration::from_millis(100))
                        .unwrap_or_else(|_| Err(io::Error::other("context output missing"))),
                };
                return match result {
                    Ok(bytes) if bytes.len() > MAX_OUTPUT_BYTES => CommandResult::TooLarge,
                    Ok(bytes) if status.success() => CommandResult::Success(bytes),
                    _ => CommandResult::Failure,
                };
            }
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return CommandResult::Failure;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return CommandResult::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::rc::Rc;
    use tempfile::tempdir;

    type CallLog = Rc<RefCell<Vec<(String, Vec<String>)>>>;
    type FakeHandler = Box<dyn FnMut(&Path, &[&str]) -> CommandResult>;

    struct FakeRunner {
        handler: FakeHandler,
        calls: CallLog,
    }

    impl CommandRunner for FakeRunner {
        fn run(&mut self, program: &Path, args: &[&str], cwd: &Path) -> CommandResult {
            let _ = cwd;
            self.calls.borrow_mut().push((
                program.to_string_lossy().into_owned(),
                args.iter().map(|arg| arg.to_string()).collect(),
            ));
            (self.handler)(program, args)
        }
    }

    fn fake<F>(handler: F) -> (FakeRunner, CallLog)
    where
        F: FnMut(&Path, &[&str]) -> CommandResult + 'static,
    {
        let calls = Rc::new(RefCell::new(Vec::new()));
        (
            FakeRunner {
                handler: Box::new(handler),
                calls: Rc::clone(&calls),
            },
            calls,
        )
    }

    fn base_env(vars: &[(&str, &str)]) -> EnvView {
        EnvView {
            vars: vars
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            cwd: PathBuf::from("/synthetic/worktree"),
            host: String::from("synthetic-host"),
            platform: Platform::Linux,
        }
    }

    fn success(text: &str) -> CommandResult {
        CommandResult::Success(text.as_bytes().to_vec())
    }

    fn args_eq(args: &[&str], expected: &[&str]) -> bool {
        args == expected
    }

    fn was_called(calls: &CallLog, program: &str, args: &[&str]) -> bool {
        calls
            .borrow()
            .iter()
            .any(|(recorded_program, recorded_args)| {
                recorded_program.as_str() == program
                    && recorded_args.len() == args.len()
                    && recorded_args
                        .iter()
                        .zip(args)
                        .all(|(left, right)| left.as_str() == *right)
            })
    }

    fn assert_no_shell(calls: &CallLog) {
        for (program, _) in calls.borrow().iter() {
            assert!(!matches!(
                program.as_str(),
                "sh" | "/bin/sh" | "bash" | "/bin/bash" | "zsh" | "/bin/zsh"
            ));
        }
    }

    fn assert_redacted(attribution: &Attribution, secrets: &[&str]) {
        let json = serde_json::to_string(attribution).expect("serialize attribution");
        let debug = format!("{attribution:?}");
        for secret in secrets {
            if secret.is_empty() {
                continue;
            }
            assert!(!json.contains(secret), "JSON leaked a raw value");
            assert!(!debug.contains(secret), "Debug leaked a raw value");
        }
    }

    fn git_calls(calls: &CallLog) -> usize {
        calls
            .borrow()
            .iter()
            .filter(|(program, _)| program == "git")
            .count()
    }

    #[test]
    fn launcher_detection_never_spawns_git() {
        fn runner(program: &Path, args: &[&str]) -> CommandResult {
            if program == Path::new("hc") && args_eq(args, &["get", "--json", "t12"]) {
                success(r#"{"id":"t12","parent":"t10","host":"synthetic-host"}"#)
            } else if program == Path::new("git") {
                success("/synthetic/worktree\n")
            } else {
                CommandResult::Missing
            }
        }

        // A bare shell inside a repository: no launcher and no subprocess.
        let (mut shell_runner, calls) = fake(runner);
        let shell = detect_launcher(&base_env(&[]), &mut shell_runner);
        assert_eq!(shell.source, Source::Shell);
        assert!(shell.degraded);
        assert_eq!(shell.workspace, None);
        assert!(calls.borrow().is_empty());

        // Herdr Core keeps its verified terminal and parent without Git.
        let env = base_env(&[("HC_TERMINAL_ID", "t12")]);
        let (mut core_runner, calls) = fake(runner);
        let core = detect_launcher(&env, &mut core_runner);
        assert_eq!(core.source, Source::HerdrCore);
        assert_eq!(core.terminal, Some(digest(DOMAIN_TERMINAL, b"t12")));
        assert_eq!(core.parent, Some(digest(DOMAIN_PARENT, b"t10")));
        assert!(!core.degraded);
        assert_eq!(core.workspace, None);
        assert!(was_called(&calls, "hc", &["get", "--json", "t12"]));
        assert_eq!(git_calls(&calls), 0);
        assert_no_shell(&calls);

        // The full detector still probes Git twice in the same context.
        let (mut full_runner, calls) = fake(runner);
        let full = detect_with(&env, &mut full_runner);
        assert_eq!(
            (full.source, full.terminal, full.parent, full.degraded),
            (core.source, core.terminal, core.parent, core.degraded)
        );
        assert!(full.workspace.is_some());
        assert_eq!(git_calls(&calls), 2);
    }

    #[test]
    fn launcher_detection_still_verifies_orca_without_returning_a_workspace() {
        let temp = tempdir().expect("tempdir");
        let worktree = fs::canonicalize(temp.path()).expect("canonical worktree");
        let mut env = base_env(&[("ORCA_TERMINAL_HANDLE", "managed")]);
        env.cwd = worktree.clone();
        let body = serde_json::json!({
            "result": {
                "worktree": {
                    "id": "w1",
                    "path": worktree.to_str().expect("utf8"),
                    "host": "synthetic-host",
                    "hostId": "local"
                }
            }
        })
        .to_string();
        let orca = move |program: &Path, args: &[&str]| {
            if program == Path::new("orca-ide") && args_eq(args, &["worktree", "current", "--json"])
            {
                success(&body)
            } else {
                CommandResult::Missing
            }
        };
        let (mut runner, calls) = fake(orca.clone());
        let launcher = detect_launcher(&env, &mut runner);
        assert_eq!(launcher.source, Source::Orca);
        assert!(!launcher.degraded);
        assert_eq!(launcher.workspace, None);
        assert_eq!(git_calls(&calls), 0);
        assert!(was_called(
            &calls,
            "orca-ide",
            &["worktree", "current", "--json"]
        ));
        let (mut full_runner, _) = fake(orca);
        let full = detect_with(&env, &mut full_runner);
        assert_eq!(full.source, Source::Orca);
        assert!(full.workspace.is_some());
    }

    #[test]
    fn missing_tools_fall_back_to_shell() {
        let env = base_env(&[]);
        let (mut runner, calls) = fake(|_, _| CommandResult::Missing);
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::Shell);
        assert_eq!(attribution.terminal, None);
        assert_eq!(attribution.parent, None);
        assert_eq!(attribution.workspace, None);
        assert!(attribution.degraded);
        assert!(was_called(
            &calls,
            "git",
            &["rev-parse", "--git-common-dir"]
        ));
        assert!(
            calls
                .borrow()
                .iter()
                .all(|(program, _)| program != "hc" && program != "herdr")
        );
        assert_no_shell(&calls);
    }

    #[test]
    fn core_address_live_and_conflicting_handles() {
        let parse = |text: &str| parse_hc_enrichment(text.as_bytes(), "t12", "synthetic-host");
        assert_eq!(
            parse(r#"{"address":"t12","state":"live","parent":null}"#),
            Some(None)
        );
        for value in [
            r#"{"address":"t12","parent":"t10"}"#,
            r#"{"address":"t12","parent":{"address":"t10","state":"live"}}"#,
        ] {
            assert_eq!(parse(value), Some(Some("t10".into())));
        }
        for value in [
            r#"{"address":"t12","state":"dead"}"#,
            r#"{"address":"t12","id":"t13"}"#,
            r#"{"address":"t13","result":{"id":"t12"}}"#,
            r#"{"address":"t12","parent":{"address":"t10","handle":"t11"}}"#,
            r#"{"address":"t12","parent":"t10","parent_id":"t11"}"#,
            r#"{"address":"t12","parent":"t12"}"#,
        ] {
            assert_eq!(parse(value), None, "{value}");
        }
    }

    #[test]
    fn core_enriches_matching_identity_and_redacts_parent() {
        let env = base_env(&[("HC_TERMINAL_ID", "t12")]);
        let (mut runner, calls) = fake(|program, args| {
            if program == Path::new("hc") && args_eq(args, &["get", "--json", "t12"]) {
                success(r#"{"id":"t12","parent":"t10","host":"synthetic-host"}"#)
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::HerdrCore);
        assert_eq!(
            attribution.terminal.as_deref(),
            Some(digest(DOMAIN_TERMINAL, b"t12").as_str())
        );
        assert_eq!(
            attribution.parent.as_deref(),
            Some(digest(DOMAIN_PARENT, b"t10").as_str())
        );
        assert_eq!(attribution.workspace, None);
        assert!(!attribution.degraded);
        assert!(was_called(&calls, "hc", &["get", "--json", "t12"]));
        assert!(!was_called(
            &calls,
            "herdr",
            &["pane", "current", "--current"]
        ));
        let terminal = attribution.terminal.as_deref().unwrap_or_default();
        assert_eq!(terminal.len(), 32);
        assert!(
            terminal
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_redacted(&attribution, &["t12", "t10", "synthetic-host"]);
        assert_no_shell(&calls);
    }

    #[test]
    fn stale_or_mismatched_terminal_response_is_not_enriched() {
        let cases: [(&str, &str); 5] = [
            ("mismatched id", r#"{"id":"t99","parent":"t10"}"#),
            (
                "remote host",
                r#"{"id":"t12","parent":"t10","execution_host":"other-host"}"#,
            ),
            (
                "stale marker",
                r#"{"id":"t12","parent":"t10","stale":true}"#,
            ),
            ("unsafe parent", r#"{"id":"t12","parent":"../t10"}"#),
            ("malformed json", "not json"),
        ];
        for (name, body) in cases {
            let env = base_env(&[("HC_TERMINAL_ID", "t12")]);
            let (mut runner, _) = fake(move |program, args| {
                if program == Path::new("hc") && args_eq(args, &["get", "--json", "t12"]) {
                    success(body)
                } else {
                    CommandResult::Missing
                }
            });
            let attribution = detect_with(&env, &mut runner);
            assert_eq!(attribution.source, Source::HerdrCore, "{name}");
            assert_eq!(
                attribution.terminal.as_deref(),
                Some(digest(DOMAIN_TERMINAL, b"t12").as_str()),
                "{name}"
            );
            assert_eq!(attribution.parent, None, "{name}");
            assert!(attribution.degraded, "{name}");
            assert_redacted(&attribution, &["t12", "t10", "other-host"]);
        }

        let env = base_env(&[("HC_TERMINAL_ID", "t12")]);
        for result in [
            CommandResult::Failure,
            CommandResult::Missing,
            CommandResult::TimedOut,
            CommandResult::TooLarge,
        ] {
            let (mut runner, _) = fake(move |_, _| match &result {
                CommandResult::Success(bytes) => CommandResult::Success(bytes.to_vec()),
                CommandResult::Failure => CommandResult::Failure,
                CommandResult::Missing => CommandResult::Missing,
                CommandResult::TimedOut => CommandResult::TimedOut,
                CommandResult::TooLarge => CommandResult::TooLarge,
            });
            let attribution = detect_with(&env, &mut runner);
            assert_eq!(attribution.source, Source::HerdrCore);
            assert_eq!(attribution.parent, None);
            assert!(attribution.degraded);
        }
    }

    #[test]
    fn hex_terminal_parent_requires_matching_host() {
        assert!(is_local_terminal_handle("t12a"));
        assert_eq!(
            parse_hc_enrichment(
                br#"{"address":"t12a","parent":"tcf","host":"test"}"#,
                "t12a",
                "test"
            ),
            Some(Some("tcf".into()))
        );
        for bad in [
            r#"{"address":"t12a","parent":"tcf","host":"foreign"}"#,
            r#"{"address":"t12a","parent":"t1x"}"#,
            r#"{"address":"t12a","parent":"t12a"}"#,
        ] {
            assert!(parse_hc_enrichment(bad.as_bytes(), "t12a", "test").is_none());
        }
    }

    #[test]
    fn unsafe_terminal_handles_are_ignored() {
        for handle in [
            "",
            "t",
            "t12;id",
            "../t12",
            "host:t12",
            "T12",
            "t1x",
            "t1A",
            "tffffffffffffffff",
            "t12345678901234567",
        ] {
            let env = base_env(&[("HC_TERMINAL_ID", handle)]);
            let (mut runner, calls) = fake(|_, _| CommandResult::Missing);
            let attribution = detect_with(&env, &mut runner);
            assert_eq!(attribution.source, Source::Shell, "handle {handle:?}");
            assert_eq!(attribution.terminal, None, "handle {handle:?}");
            assert_eq!(attribution.parent, None, "handle {handle:?}");
            assert_eq!(attribution.workspace, None, "handle {handle:?}");
            assert!(
                calls.borrow().iter().all(|(program, _)| program != "hc"),
                "handle {handle:?}"
            );
            if handle.len() >= 4 {
                assert_redacted(&attribution, &[handle]);
            }
        }
    }

    #[test]
    fn parent_digest_survives_git_workspace_enrichment() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("repo.git")).expect("common dir");
        fs::create_dir_all(root.join("wt")).expect("worktree");
        let common = fs::canonicalize(root.join("repo.git")).expect("canonical common");
        let worktree = fs::canonicalize(root.join("wt")).expect("canonical worktree");
        let worktree_text = worktree.to_str().expect("utf8 worktree").to_owned();
        let mut env = base_env(&[("HC_TERMINAL_ID", "t12")]);
        env.cwd = root.to_path_buf();
        let worktree_for_runner = worktree_text.clone();
        let (mut runner, _) = fake(move |program, args| {
            if program == Path::new("hc") && args_eq(args, &["get", "--json", "t12"]) {
                success(r#"{"result":{"terminal":{"id":"t12","parent":"t10"}}}"#)
            } else if program == Path::new("git")
                && args_eq(args, &["rev-parse", "--git-common-dir"])
            {
                success("repo.git\n")
            } else if program == Path::new("git")
                && args_eq(args, &["rev-parse", "--show-toplevel"])
            {
                success(&format!("{worktree_for_runner}\n"))
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::HerdrCore);
        assert_eq!(
            attribution.terminal.as_deref(),
            Some(digest(DOMAIN_TERMINAL, b"t12").as_str())
        );
        assert_eq!(
            attribution.parent.as_deref(),
            Some(digest(DOMAIN_PARENT, b"t10").as_str())
        );
        assert_eq!(
            attribution.workspace,
            Some(workspace_digest(
                Some(common.as_os_str().as_bytes()),
                worktree.as_os_str().as_bytes()
            ))
        );
        assert!(!attribution.degraded);
        assert_redacted(
            &attribution,
            &["t12", "t10", worktree_text.as_str(), "repo.git"],
        );
    }

    #[test]
    fn herdr_tui_requires_env_and_confirmed_pane() {
        let env = base_env(&[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "w1:p1")]);
        let (mut runner, calls) = fake(|program, args| {
            if program == Path::new("herdr") && args_eq(args, &["pane", "current", "--current"]) {
                success("w1:p1\n")
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::HerdrTui);
        assert_eq!(
            attribution.terminal.as_deref(),
            Some(digest(DOMAIN_TERMINAL, b"w1:p1").as_str())
        );
        assert_eq!(attribution.parent, None);
        assert!(!attribution.degraded);
        assert!(was_called(
            &calls,
            "herdr",
            &["pane", "current", "--current"]
        ));
        assert!(calls.borrow().iter().all(|(program, _)| program != "hc"));
        assert_redacted(&attribution, &["w1:p1"]);

        for vars in [
            &[("HERDR_PANE_ID", "w1:p1")][..],
            &[("HERDR_ENV", "0"), ("HERDR_PANE_ID", "w1:p1")][..],
            &[("HERDR_ENV", "1")][..],
            &[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "../w1:p1")][..],
            &[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "w1:p1:extra")][..],
            &[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "w1:")][..],
            &[("HERDR_ENV", "1"), ("HERDR_PANE_ID", ":p1")][..],
            &[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "w1:p1x")][..],
        ] {
            let env = base_env(vars);
            let (mut runner, calls) = fake(|_, _| CommandResult::Missing);
            let attribution = detect_with(&env, &mut runner);
            assert_eq!(attribution.source, Source::Shell);
            assert_eq!(attribution.terminal, None);
            assert!(calls.borrow().iter().all(|(program, _)| program != "herdr"));
        }

        let stale_env = base_env(&[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "w1:p1")]);
        let (mut stale_runner, _) = fake(|program, args| {
            if program == Path::new("herdr") && args_eq(args, &["pane", "current", "--current"]) {
                success("w1:p2\n")
            } else {
                CommandResult::Missing
            }
        });
        let stale = detect_with(&stale_env, &mut stale_runner);
        assert_eq!(stale.source, Source::HerdrTui);
        assert_eq!(stale.parent, None);
        assert!(stale.degraded);

        let json_env = base_env(&[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "w1:p1")]);
        let (mut json_runner, _) = fake(|program, args| {
            if program == Path::new("herdr") && args_eq(args, &["pane", "current", "--current"]) {
                success(r#"{"pane_id":"w1:p1","parent":"w1:p0"}"#)
            } else {
                CommandResult::Missing
            }
        });
        let nested = detect_with(&json_env, &mut json_runner);
        assert_eq!(nested.source, Source::HerdrTui);
        assert_eq!(
            nested.parent.as_deref(),
            Some(digest(DOMAIN_PARENT, b"w1:p0").as_str())
        );
        assert!(!nested.degraded);
    }

    #[test]
    fn core_takes_precedence_over_tui() {
        let env = base_env(&[
            ("HC_TERMINAL_ID", "t12"),
            ("HERDR_ENV", "1"),
            ("HERDR_PANE_ID", "pane-7"),
        ]);
        let (mut runner, calls) = fake(|program, args| {
            if program == Path::new("hc") && args_eq(args, &["get", "--json", "t12"]) {
                success(r#"{"id":"t12"}"#)
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::HerdrCore);
        assert_eq!(
            attribution.terminal.as_deref(),
            Some(digest(DOMAIN_TERMINAL, b"t12").as_str())
        );
        assert!(!was_called(
            &calls,
            "herdr",
            &["pane", "current", "--current"]
        ));
    }

    #[test]
    fn orca_worktree_accepts_local_result_and_rejects_remote_or_stale() {
        let temp = tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonical root");
        let worktree_dir = root.join("wt");
        let cwd_dir = worktree_dir.join("sub");
        fs::create_dir_all(&cwd_dir).expect("worktree cwd");
        let worktree = fs::canonicalize(&worktree_dir).expect("canonical worktree");
        let cwd = fs::canonicalize(&cwd_dir).expect("canonical cwd");
        let worktree_text = worktree.to_str().expect("utf8").to_owned();
        let missing = worktree.join("missing");
        let missing_text = missing.to_str().expect("utf8").to_owned();
        let mut env = base_env(&[("ORCA_TERMINAL_HANDLE", "managed")]);
        env.cwd = cwd.clone();

        let body = serde_json::json!({
            "result": {
                "worktree": {
                    "id": "w1",
                    "path": worktree_text.clone(),
                    "host": "synthetic-host",
                    "hostId": "local",
                    "identity": {"executionHostId": "local"}
                }
            }
        })
        .to_string();
        let (mut runner, calls) = fake(move |program, args| {
            if program == Path::new("orca-ide") && args_eq(args, &["worktree", "current", "--json"])
            {
                success(&body)
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::Orca);
        assert_eq!(
            attribution.workspace,
            Some(workspace_digest(None, worktree.as_os_str().as_bytes()))
        );
        assert_eq!(attribution.terminal, None);
        assert!(!attribution.degraded);
        assert!(was_called(
            &calls,
            "orca-ide",
            &["worktree", "current", "--json"]
        ));
        assert_redacted(&attribution, &[worktree_text.as_str()]);

        let rejected = [
            serde_json::json!({
                "result": {"worktree": {"path": worktree_text.clone(), "host": "remote-host", "hostId": "local", "identity": {"executionHostId": "local"}}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": missing_text.clone(), "hostId": "local", "identity": {"executionHostId": "local"}}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": worktree_text.clone(), "hostId": "local", "identity": {"executionHostId": "local"}, "stale": true}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": "relative/worktree", "hostId": "local", "identity": {"executionHostId": "local"}}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": worktree_text.clone(), "hostId": "local", "identity": {"executionHostId": "local"}, "remote": true}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": worktree_text.clone(), "hostId": "local", "identity": {"executionHostId": "local"}, "active": false}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": worktree_text.clone(), "hostId": "remote-host", "identity": {"executionHostId": "local"}}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": worktree_text.clone(), "hostId": "local", "identity": {"executionHostId": "remote-host"}}}
            }),
            serde_json::json!({
                "result": {"worktree": {"path": worktree_text.clone(), "hostId": "local", "identity": "local"}}
            }),
            serde_json::json!({"result": {}}),
        ];
        for value in rejected {
            let body = value.to_string();
            let (mut runner, _) = fake(move |program, args| {
                if program == Path::new("orca-ide")
                    && args_eq(args, &["worktree", "current", "--json"])
                {
                    success(&body)
                } else {
                    CommandResult::Missing
                }
            });
            let attribution = detect_with(&env, &mut runner);
            assert_eq!(attribution.source, Source::Shell);
            assert_eq!(attribution.workspace, None);
            assert!(attribution.degraded);
        }

        let outside_body = serde_json::json!({
            "result": {
                "worktree": {
                    "path": worktree_text,
                    "hostId": "local",
                    "identity": {"executionHostId": "local"}
                }
            }
        })
        .to_string();
        let mut outside_env = base_env(&[("ORCA_TERMINAL_HANDLE", "managed")]);
        outside_env.cwd = root;
        let (mut outside_runner, _) = fake(move |program, args| {
            if program == Path::new("orca-ide") && args_eq(args, &["worktree", "current", "--json"])
            {
                success(&outside_body)
            } else {
                CommandResult::Missing
            }
        });
        let outside = detect_with(&outside_env, &mut outside_runner);
        assert_eq!(outside.source, Source::Shell);
        assert_eq!(outside.workspace, None);
        assert!(outside.degraded);
    }

    #[test]
    fn orca_override_requires_absolute_executable_path() {
        let temp = tempdir().expect("tempdir");
        let worktree = fs::canonicalize(temp.path()).expect("canonical");
        let worktree_text = worktree.to_str().expect("utf8").to_owned();
        let override_path = worktree.join("custom-orca");
        let override_text = override_path.to_str().expect("utf8").to_owned();
        let body = serde_json::json!({
            "result": {"worktree": {
                "path": worktree_text.clone(),
                "host": "synthetic-host",
                "hostId": "local",
                "identity": {"executionHostId": "local"}
            }}
        })
        .to_string();
        let mut env = base_env(&[("ORCA_CLI_COMMAND", override_text.as_str())]);
        env.cwd = worktree.clone();
        env.platform = Platform::MacOs;
        let body_used = body.clone();
        let override_for_runner = override_text.clone();
        let (mut runner, calls) = fake(move |program, args| {
            if program == Path::new(&override_for_runner)
                && args_eq(args, &["worktree", "current", "--json"])
            {
                success(&body_used)
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::Orca);
        assert_eq!(
            attribution.workspace,
            Some(workspace_digest(None, worktree.as_os_str().as_bytes()))
        );
        assert!(was_called(
            &calls,
            override_text.as_str(),
            &["worktree", "current", "--json"]
        ));
        assert!(
            calls
                .borrow()
                .iter()
                .all(|(program, _)| !program.contains("Orca.app")
                    && program != "orca-ide"
                    && program != "/usr/bin/orca")
        );

        let relative_env = base_env(&[("ORCA_CLI_COMMAND", "relative/orca")]);
        let (mut relative_runner, relative_calls) = fake(move |program, args| {
            if args_eq(args, &["worktree", "current", "--json"]) {
                success(&body)
            } else if program == Path::new("git") {
                CommandResult::Missing
            } else {
                CommandResult::Failure
            }
        });
        let attribution = detect_with(&relative_env, &mut relative_runner);
        assert_eq!(attribution.source, Source::Shell);
        assert_eq!(attribution.workspace, None);
        assert!(
            relative_calls
                .borrow()
                .iter()
                .all(|(program, _)| program != "relative/orca")
        );
    }

    #[test]
    fn orca_resolution_uses_platform_strategy() {
        let temp = tempdir().expect("tempdir");
        let worktree = fs::canonicalize(temp.path()).expect("canonical");
        let worktree_text = worktree.to_str().expect("utf8").to_owned();
        let body = serde_json::json!({
            "result": {"worktree": {
                "path": worktree_text.clone(),
                "hostId": "local",
                "identity": {"executionHostId": "local"}
            }}
        })
        .to_string();

        let mac_base = base_env(&[("ORCA_TERMINAL_HANDLE", "managed")]);
        let mac_env = EnvView {
            vars: mac_base.vars,
            cwd: worktree.clone(),
            host: String::from("synthetic-host"),
            platform: Platform::MacOs,
        };
        let mac_candidates = orca_candidates(&mac_env);
        assert_eq!(mac_candidates, vec![PathBuf::from("orca")]);
        assert!(
            mac_candidates
                .iter()
                .all(|candidate| !candidate.to_string_lossy().contains("Orca.app"))
        );

        let mut linux_env = base_env(&[("ORCA_TERMINAL_HANDLE", "managed")]);
        linux_env.cwd = worktree.clone();
        let linux_candidates = orca_candidates(&linux_env);
        assert_eq!(linux_candidates, vec![PathBuf::from("orca-ide")]);
        assert!(linux_candidates.iter().all(|candidate| {
            candidate.as_path() != Path::new("orca")
                && candidate.as_path() != Path::new("/usr/bin/orca")
                && !candidate.to_string_lossy().contains("Orca.app")
        }));

        let mut unmanaged_env = base_env(&[]);
        unmanaged_env.cwd = worktree.clone();
        assert!(orca_candidates(&unmanaged_env).is_empty());
        let (mut unmanaged_runner, unmanaged_calls) = fake(|_, _| CommandResult::Missing);
        let unmanaged = detect_with(&unmanaged_env, &mut unmanaged_runner);
        assert_eq!(unmanaged.source, Source::Shell);
        assert!(unmanaged_calls.borrow().iter().all(|(_, args)| {
            !(args.len() == 3
                && args[0] == "worktree"
                && args[1] == "current"
                && args[2] == "--json")
        }));

        let mut dev_env = base_env(&[
            ("ORCA_DEV_REPO_ROOT", "/synthetic/orca-repo"),
            ("ORCA_TERMINAL_HANDLE", "managed"),
        ]);
        dev_env.cwd = worktree.clone();
        dev_env.platform = Platform::MacOs;
        assert_eq!(orca_candidates(&dev_env), vec![PathBuf::from("orca-dev")]);

        let mut override_env = base_env(&[("ORCA_CLI_COMMAND", "/opt/custom/orca")]);
        override_env.cwd = worktree.clone();
        assert_eq!(
            orca_candidates(&override_env),
            vec![PathBuf::from("/opt/custom/orca")]
        );
        override_env.vars.insert(
            String::from("ORCA_CLI_COMMAND"),
            String::from("relative/orca"),
        );
        assert!(orca_candidates(&override_env).is_empty());

        let mac_body = body.clone();
        let (mut mac_runner, mac_calls) = fake(move |program, args| {
            if program == Path::new("orca") && args_eq(args, &["worktree", "current", "--json"]) {
                success(&mac_body)
            } else {
                CommandResult::Missing
            }
        });
        let mac_attribution = detect_with(&mac_env, &mut mac_runner);
        assert_eq!(mac_attribution.source, Source::Orca);
        assert!(was_called(
            &mac_calls,
            "orca",
            &["worktree", "current", "--json"]
        ));

        let linux_body = body.clone();
        let (mut linux_runner, linux_calls) = fake(move |program, args| {
            if program == Path::new("orca-ide") && args_eq(args, &["worktree", "current", "--json"])
            {
                success(&linux_body)
            } else {
                CommandResult::Missing
            }
        });
        let linux_attribution = detect_with(&linux_env, &mut linux_runner);
        assert_eq!(linux_attribution.source, Source::Orca);
        assert!(was_called(
            &linux_calls,
            "orca-ide",
            &["worktree", "current", "--json"]
        ));

        let dev_body = body;
        let (mut dev_runner, dev_calls) = fake(move |program, args| {
            if program == Path::new("orca-dev") && args_eq(args, &["worktree", "current", "--json"])
            {
                success(&dev_body)
            } else {
                CommandResult::Missing
            }
        });
        let dev_attribution = detect_with(&dev_env, &mut dev_runner);
        assert_eq!(dev_attribution.source, Source::Orca);
        assert!(was_called(
            &dev_calls,
            "orca-dev",
            &["worktree", "current", "--json"]
        ));
    }

    #[test]
    fn git_fallback_hashes_common_dir_and_worktree() {
        let temp = tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonical root");
        let common_dir = root.join("repo.git");
        let worktree_dir = root.join("wt");
        fs::create_dir_all(&common_dir).expect("common");
        fs::create_dir_all(&worktree_dir).expect("worktree");
        let common = fs::canonicalize(&common_dir).expect("canonical common");
        let worktree = fs::canonicalize(&worktree_dir).expect("canonical worktree");
        let worktree_text = worktree.to_str().expect("utf8").to_owned();
        let env = EnvView {
            vars: BTreeMap::new(),
            cwd: root.clone(),
            host: String::from("synthetic-host"),
            platform: Platform::Linux,
        };
        let worktree_for_runner = worktree_text.clone();
        let (mut runner, calls) = fake(move |program, args| {
            if program == Path::new("git") && args_eq(args, &["rev-parse", "--git-common-dir"]) {
                success("repo.git\n")
            } else if program == Path::new("git")
                && args_eq(args, &["rev-parse", "--show-toplevel"])
            {
                success(&format!("{worktree_for_runner}\n"))
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::Git);
        assert_eq!(attribution.terminal, None);
        assert_eq!(attribution.parent, None);
        assert_eq!(
            attribution.workspace,
            Some(workspace_digest(
                Some(common.as_os_str().as_bytes()),
                worktree.as_os_str().as_bytes()
            ))
        );
        assert!(!attribution.degraded);
        assert!(was_called(
            &calls,
            "git",
            &["rev-parse", "--git-common-dir"]
        ));
        assert!(was_called(&calls, "git", &["rev-parse", "--show-toplevel"]));
        assert_redacted(&attribution, &[worktree_text.as_str(), "repo.git"]);
        assert_no_shell(&calls);

        let other = workspace_digest(
            Some(common.as_os_str().as_bytes()),
            b"/synthetic/other-worktree",
        );
        assert_ne!(attribution.workspace.as_deref(), Some(other.as_str()));
    }

    #[test]
    fn git_failure_without_clients_is_degraded_shell() {
        let temp = tempdir().expect("tempdir");
        let env = EnvView {
            vars: BTreeMap::new(),
            cwd: temp.path().to_path_buf(),
            host: String::from("synthetic-host"),
            platform: Platform::Linux,
        };
        let (mut runner, _) = fake(|program, args| {
            if program == Path::new("git") && args_eq(args, &["rev-parse", "--git-common-dir"]) {
                CommandResult::Failure
            } else {
                CommandResult::Missing
            }
        });
        let attribution = detect_with(&env, &mut runner);
        assert_eq!(attribution.source, Source::Shell);
        assert_eq!(attribution.workspace, None);
        assert!(attribution.degraded);
    }

    #[test]
    fn digests_are_domain_separated_and_truncated() {
        let terminal = digest(DOMAIN_TERMINAL, b"same");
        let parent = digest(DOMAIN_PARENT, b"same");
        let workspace = workspace_digest(None, b"same");
        assert_ne!(terminal, parent);
        assert_ne!(terminal, workspace);
        assert_ne!(parent, workspace);
        for value in [&terminal, &parent, &workspace] {
            assert_eq!(value.len(), 32);
            assert!(
                value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            );
        }
    }
}
