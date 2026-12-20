//! Opt-in local setup for shell adapters, the shared skill and the MCP fragment.
//!
//! Every integration is selected explicitly. Writes are atomic, stay below the
//! user's home directory without following symlinks, and never replace files
//! that are foreign or edited after installation.

use crate::brand::SLUG;
use crate::protocol::{Reply, Request};
use clap::Args;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MANIFEST_VERSION: u8 = 1;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const DETECTED_TOOLS: &[&str] = &[
    "bash",
    "zsh",
    "cargo",
    "rustc",
    "docker",
    "docker-compose",
    "pnpm",
    "node",
    "tsc",
    "vite",
    "vitest",
];

/// Command-line options for the setup command.
#[derive(Debug, Clone, Args)]
pub struct Options {
    /// Connect detected clients without enabling instructions or shims.
    #[arg(long,conflicts_with_all=["shell","skill","mcp"])]
    pub auto: bool,
    /// Accept exact R11 registrations during setup.
    #[arg(long,conflicts_with_all=["shell","skill","mcp"])]
    pub adopt: bool,
    /// Never prompt; print a preview unless --yes is explicit.
    #[arg(long)]
    pub non_interactive: bool,
    /// Preview changes without writing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Apply selected integrations without asking for confirmation.
    #[arg(long)]
    pub yes: bool,
    /// Install shell integration for bash or zsh.
    #[arg(long, value_name = "SHELL", value_parser = ["bash", "zsh"])]
    pub shell: Option<String>,
    /// Install the shared skill.
    #[arg(long)]
    pub skill: bool,
    /// Install a standalone MCP JSON fragment pinned to one host.
    #[arg(long)]
    pub mcp: bool,
    /// 32-character hexadecimal host ID for MCP.
    #[arg(long, value_name = "HEX")]
    pub host: Option<String>,
}

/// Run setup interactively on a TTY or noninteractively with explicit flags.
pub fn execute(options: Options, json: bool) -> io::Result<i32> {
    crate::onboard::require_single()?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("missing HOME"))?;
    let env = HostEnv {
        home,
        shell_env: std::env::var("SHELL").ok(),
        path_env: std::env::var_os("PATH").unwrap_or_default(),
        stdin_tty: is_tty(libc::STDIN_FILENO),
        prompt_tty: is_tty(libc::STDERR_FILENO),
        state_dir: None,
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut input = stdin.lock();
    let mut out = stdout.lock();
    let mut prompt = stderr.lock();
    run_with(&options, json, &env, &mut input, &mut out, &mut prompt)
}

/// Remove unchanged owned integrations and preserve edited or foreign files.
pub fn cleanup(dry_run: bool) -> io::Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("missing HOME"))?;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    cleanup_with(&home, dry_run, &mut out)
}

fn is_tty(fd: i32) -> bool {
    // SAFETY: isatty only inspects the descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

struct HostEnv {
    home: PathBuf,
    shell_env: Option<String>,
    path_env: OsString,
    stdin_tty: bool,
    prompt_tty: bool,
    state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct Detection {
    shell: Option<String>,
    puffkip_on_path: bool,
    tools: Vec<String>,
}

#[derive(Debug, Clone)]
struct Selections {
    shell: Option<String>,
    skill: bool,
    mcp: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Manifest {
    version: u8,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    blocks: BTreeMap<String, String>,
}

fn new_manifest() -> Manifest {
    Manifest {
        version: MANIFEST_VERSION,
        files: BTreeMap::new(),
        blocks: BTreeMap::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeAction {
    Create,
    Update,
    Unchanged,
    AddBlock,
    UpdateBlock,
}

impl ChangeAction {
    fn code(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Unchanged => "unchanged",
            Self::AddBlock => "add_block",
            Self::UpdateBlock => "replace_block",
        }
    }

    fn human(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Unchanged => "unchanged",
            Self::AddBlock => "add block",
            Self::UpdateBlock => "replace block",
        }
    }

    fn changed(self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

struct PlannedFile {
    rel: String,
    display: String,
    content: Vec<u8>,
    mode: u32,
    action: ChangeAction,
    claim: bool,
    detail: &'static str,
}

struct PlannedBlock {
    rel: String,
    display: String,
    block: Vec<u8>,
    new_content: Option<Vec<u8>>,
    mode: u32,
    action: ChangeAction,
    claim: bool,
    detail: &'static str,
}

enum Change {
    File(PlannedFile),
    Block(PlannedBlock),
}

impl Change {
    fn action(&self) -> ChangeAction {
        match self {
            Self::File(file) => file.action,
            Self::Block(block) => block.action,
        }
    }

    fn target(&self) -> &str {
        match self {
            Self::File(file) => &file.display,
            Self::Block(block) => &block.display,
        }
    }

    fn detail(&self) -> &'static str {
        match self {
            Self::File(file) => file.detail,
            Self::Block(block) => block.detail,
        }
    }
}

fn run_with(
    options: &Options,
    json: bool,
    env: &HostEnv,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    prompt_out: &mut dyn Write,
) -> io::Result<i32> {
    let home = validate_home(&env.home)?;
    let detection = detect(env);
    let interactive = !options.non_interactive && env.stdin_tty && env.prompt_tty;

    let install_shell = options.shell.is_some();
    let mut selected_shell = options.shell.clone();
    let mut install_skill = options.skill;
    let mut install_mcp = options.mcp;

    if interactive && !install_shell && !install_skill && !install_mcp {
        if ask_yes_no(prompt_out, input, "Install shell integration? [y/N] ")? {
            let default = detection.shell.clone().unwrap_or_else(|| "bash".to_owned());
            let line = read_prompt(
                prompt_out,
                input,
                &format!("Shell [{default}] (bash or zsh): "),
            )?;
            let choice = match line.trim() {
                "" => default.as_str(),
                other => other,
            };
            if choice != "bash" && choice != "zsh" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected bash or zsh",
                ));
            }
            selected_shell = Some(choice.to_owned());
        }
        install_skill = ask_yes_no(prompt_out, input, "Install shared skill? [y/N] ")?;
        install_mcp = ask_yes_no(prompt_out, input, "Install MCP configuration? [y/N] ")?;
    }

    if options.host.is_some() && !install_mcp {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--host requires --mcp",
        ));
    }
    if let Some(shell) = selected_shell.as_deref()
        && shell != "bash"
        && shell != "zsh"
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported shell {shell:?}; expected bash or zsh"),
        ));
    }

    let selections = Selections {
        shell: selected_shell,
        skill: install_skill,
        mcp: install_mcp,
    };
    let host = if selections.mcp {
        Some(resolve_host(
            options.host.as_deref(),
            env,
            interactive,
            input,
            prompt_out,
        )?)
    } else {
        None
    };

    let selected_any = selections.shell.is_some() || selections.skill || selections.mcp;
    let manifest = if selected_any {
        load_manifest(&home)?.unwrap_or_else(new_manifest)
    } else {
        new_manifest()
    };
    let changes = build_plan(&home, &manifest, &selections, host.as_deref())?;

    let mut applied = false;
    let message;

    if options.dry_run {
        if !json {
            write_preview_human(out, &detection, &changes)?;
            writeln!(out, "Dry run; no changes applied.")?;
        }
        message = "dry run; no changes applied".to_owned();
    } else if interactive {
        if json {
            write_preview_human(prompt_out, &detection, &changes)?;
        } else {
            write_preview_human(out, &detection, &changes)?;
        }
        if changes.is_empty() {
            message = "no integrations selected".to_owned();
            if !json {
                writeln!(out, "No integrations selected; nothing to apply.")?;
            }
        } else {
            let confirmed =
                options.yes || ask_yes_no(prompt_out, input, "Apply these changes? [y/N] ")?;
            if confirmed {
                apply_plan(&home, &changes, manifest)?;
                applied = true;
                message = "changes applied".to_owned();
                if !json {
                    write_applied_human(out, &changes)?;
                }
            } else {
                message = "cancelled; no changes applied".to_owned();
                if !json {
                    writeln!(out, "Cancelled; no changes applied.")?;
                }
            }
        }
    } else if options.yes {
        if changes.is_empty() {
            message = "no integrations selected".to_owned();
            if !json {
                writeln!(out, "No integrations selected; nothing to apply.")?;
            }
        } else {
            apply_plan(&home, &changes, manifest)?;
            applied = true;
            message = "changes applied".to_owned();
            if !json {
                write_applied_human(out, &changes)?;
            }
        }
    } else {
        message = "preview only; rerun with --yes to apply".to_owned();
        if !json {
            write_preview_human(out, &detection, &changes)?;
            writeln!(out, "Preview only; rerun with --yes to apply.")?;
        }
    }

    if json {
        let changes_json: Vec<serde_json::Value> = changes.iter().map(change_json).collect();
        let value = serde_json::json!({
            "dry_run": options.dry_run,
            "applied": applied,
            "interactive": interactive,
            "detected": &detection,
            "host": host,
            "changes": changes_json,
            "message": message,
        });
        write_json(out, &value)?;
    }
    Ok(0)
}

fn read_prompt(
    prompt_out: &mut dyn Write,
    input: &mut dyn BufRead,
    message: &str,
) -> io::Result<String> {
    write!(prompt_out, "{message}")?;
    prompt_out.flush()?;
    let mut line = String::new();
    let read = input.read_line(&mut line)?;
    if read == 0 {
        return Ok(String::new());
    }
    Ok(line)
}

fn ask_yes_no(
    prompt_out: &mut dyn Write,
    input: &mut dyn BufRead,
    message: &str,
) -> io::Result<bool> {
    let line = read_prompt(prompt_out, input, message)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn detect(env: &HostEnv) -> Detection {
    let shell = env.shell_env.as_deref().and_then(|value| {
        let name = Path::new(value).file_name().and_then(|s| s.to_str())?;
        match name {
            "bash" | "zsh" => Some(name.to_owned()),
            _ => None,
        }
    });
    let dirs: Vec<PathBuf> = std::env::split_paths(&env.path_env).collect();
    let puffkip_on_path = find_executable(&dirs, SLUG);
    let mut tools = Vec::new();
    for tool in DETECTED_TOOLS {
        if find_executable(&dirs, tool) {
            tools.push((*tool).to_owned());
        }
    }
    Detection {
        shell,
        puffkip_on_path,
        tools,
    }
}

fn find_executable(dirs: &[PathBuf], name: &str) -> bool {
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return true;
        }
    }
    false
}

fn resolve_host(
    supplied: Option<&str>,
    env: &HostEnv,
    interactive: bool,
    input: &mut dyn BufRead,
    prompt_out: &mut dyn Write,
) -> io::Result<String> {
    if let Some(value) = supplied {
        return validate_host(value);
    }
    match local_daemon_host(env.state_dir.as_deref()) {
        Ok(host) => Ok(host),
        Err(error) => {
            if !interactive {
                return Err(io::Error::new(
                    error.kind(),
                    format!("MCP needs --host HEX or a running local daemon: {error}"),
                ));
            }
            let line = read_prompt(
                prompt_out,
                input,
                "Local daemon unavailable. Enter host ID (32 hex): ",
            )?;
            validate_host(line.trim())
        }
    }
}

pub(crate) fn validate_host(value: &str) -> io::Result<String> {
    let value = value.trim();
    if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a 32-character hexadecimal host ID",
        ));
    }
    Ok(value.to_ascii_lowercase())
}

pub(crate) fn local_daemon_host(state_dir: Option<&Path>) -> io::Result<String> {
    let dir = match state_dir {
        Some(dir) => dir.to_path_buf(),
        None => crate::runtime::existing_directory()?,
    };
    let response = crate::protocol::exchange(
        &dir.join("socket"),
        &Request::Status,
        crate::protocol::EXCHANGE_TIMEOUT,
    )?;
    if !matches!(response.result, Reply::Status { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local daemon returned an unexpected reply",
        ));
    }
    validate_host(&response.host)
}

fn build_plan(
    home: &Path,
    manifest: &Manifest,
    selections: &Selections,
    host: Option<&str>,
) -> io::Result<Vec<Change>> {
    let mut changes = Vec::new();
    if let Some(shell) = selections.shell.as_deref() {
        let source = crate::adapters::script(shell)?;
        let rel = format!(".config/{SLUG}/adapters.{shell}");
        changes.push(plan_file(
            home,
            manifest,
            rel,
            source.into_bytes(),
            0o600,
            "private shell source",
        )?);
        let rc_rel = if shell == "bash" { ".bashrc" } else { ".zshrc" };
        changes.push(plan_block(
            home,
            manifest,
            rc_rel,
            shell_block(shell).into_bytes(),
            "marked block sourcing the private shell file",
        )?);
    }
    if selections.skill {
        let rel = format!(".agents/skills/{SLUG}/SKILL.md");
        let content = include_str!("../skills/puffkip/SKILL.md")
            .as_bytes()
            .to_vec();
        changes.push(plan_file(
            home,
            manifest,
            rel,
            content,
            0o600,
            "shared agent skill",
        )?);
    }
    if selections.mcp {
        let host = host.ok_or_else(|| io::Error::other("missing MCP host"))?;
        let rel = format!(".config/{SLUG}/mcp.json");
        let fragment = mcp_fragment(host)?.into_bytes();
        changes.push(plan_file(
            home,
            manifest,
            rel,
            fragment,
            0o600,
            "standalone MCP JSON fragment",
        )?);
    }
    Ok(changes)
}

fn shell_block(shell: &str) -> String {
    let begin = format!("# >>> {SLUG} shell integration >>>");
    let end = format!("# <<< {SLUG} shell integration <<<");
    let source = format!("$HOME/.config/{SLUG}/adapters.{shell}");
    format!("{begin}\nif [ -r \"{source}\" ]; then\n  . \"{source}\"\nfi\n{end}\n")
}

fn mcp_fragment(host: &str) -> io::Result<String> {
    let mut server = serde_json::Map::new();
    server.insert(
        "command".to_owned(),
        serde_json::Value::String(SLUG.to_owned()),
    );
    server.insert(
        "args".to_owned(),
        serde_json::json!(["mcp", "--host", host]),
    );
    let mut servers = serde_json::Map::new();
    servers.insert(SLUG.to_owned(), serde_json::Value::Object(server));
    let mut root = serde_json::Map::new();
    root.insert("mcpServers".to_owned(), serde_json::Value::Object(servers));
    let value = serde_json::Value::Object(root);
    let mut text = serde_json::to_string_pretty(&value).map_err(io::Error::other)?;
    text.push('\n');
    Ok(text)
}

fn plan_file(
    home: &Path,
    manifest: &Manifest,
    rel: String,
    content: Vec<u8>,
    mode: u32,
    detail: &'static str,
) -> io::Result<Change> {
    let display = display_rel(&rel);
    let (action, claim) = match read_regular_target(home, &rel)? {
        None => (ChangeAction::Create, true),
        Some((bytes, _)) if bytes == content => {
            let owned = manifest.files.get(&rel) == Some(&digest(&bytes));
            (ChangeAction::Unchanged, owned)
        }
        Some((bytes, _)) => {
            if manifest.files.get(&rel) == Some(&digest(&bytes)) {
                (ChangeAction::Update, true)
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to overwrite foreign or edited file {display}; move it aside first"
                    ),
                ));
            }
        }
    };
    Ok(Change::File(PlannedFile {
        rel,
        display,
        content,
        mode,
        action,
        claim,
        detail,
    }))
}

fn plan_block(
    home: &Path,
    manifest: &Manifest,
    rel: &str,
    block: Vec<u8>,
    detail: &'static str,
) -> io::Result<Change> {
    let display = display_rel(rel);
    match read_regular_target(home, rel)? {
        None => {
            let new_content = block.clone();
            Ok(Change::Block(PlannedBlock {
                rel: rel.to_owned(),
                display,
                block,
                new_content: Some(new_content),
                mode: 0o600,
                action: ChangeAction::AddBlock,
                claim: true,
                detail,
            }))
        }
        Some((bytes, mode)) => {
            let (action, new_content, claim) = match find_block(&bytes)? {
                Some((start, end)) => {
                    let current = &bytes[start..end];
                    if current == block.as_slice() {
                        let owned = manifest.blocks.get(rel) == Some(&digest(current));
                        (ChangeAction::Unchanged, None, owned)
                    } else if manifest.blocks.get(rel) == Some(&digest(current)) {
                        let mut next =
                            Vec::with_capacity(bytes.len() - current.len() + block.len());
                        next.extend_from_slice(&bytes[..start]);
                        next.extend_from_slice(&block);
                        next.extend_from_slice(&bytes[end..]);
                        (ChangeAction::UpdateBlock, Some(next), true)
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("refusing to replace edited {SLUG} block in {display}"),
                        ));
                    }
                }
                None => {
                    let separator = !bytes.is_empty() && !bytes.ends_with(b"\n");
                    let mut next =
                        Vec::with_capacity(bytes.len() + usize::from(separator) + block.len());
                    next.extend_from_slice(&bytes);
                    if separator {
                        next.push(b'\n');
                    }
                    next.extend_from_slice(&block);
                    (ChangeAction::AddBlock, Some(next), true)
                }
            };
            Ok(Change::Block(PlannedBlock {
                rel: rel.to_owned(),
                display,
                block,
                new_content,
                mode,
                action,
                claim,
                detail,
            }))
        }
    }
}

fn apply_plan(home: &Path, changes: &[Change], mut manifest: Manifest) -> io::Result<()> {
    for change in changes {
        match change {
            Change::File(file) => {
                if file.action.changed() {
                    atomic_write(home, &file.rel, &file.content, file.mode)?;
                }
                if file.claim {
                    manifest
                        .files
                        .insert(file.rel.clone(), digest(&file.content));
                }
            }
            Change::Block(block) => {
                if let Some(next) = &block.new_content {
                    atomic_write(home, &block.rel, next, block.mode)?;
                }
                if block.claim {
                    manifest
                        .blocks
                        .insert(block.rel.clone(), digest(&block.block));
                }
            }
        }
    }
    if manifest.files.is_empty() && manifest.blocks.is_empty() {
        Ok(())
    } else {
        save_manifest(home, &manifest)
    }
}

fn load_manifest(home: &Path) -> io::Result<Option<Manifest>> {
    let Some((bytes, _)) = read_regular_target(home, &manifest_rel())? else {
        return Ok(None);
    };
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid setup manifest: {error}"),
        )
    })?;
    if manifest.version != MANIFEST_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported setup manifest version",
        ));
    }
    let allowed = [
        format!(".config/{SLUG}/adapters.bash"),
        format!(".config/{SLUG}/adapters.zsh"),
        format!(".config/{SLUG}/mcp.json"),
        format!(".agents/skills/{SLUG}/SKILL.md"),
    ];
    if manifest.files.keys().any(|name| !allowed.contains(name))
        || manifest
            .blocks
            .keys()
            .any(|name| !matches!(name.as_str(), ".bashrc" | ".zshrc"))
    {
        return Err(io::Error::other("unexpected integration manifest target"));
    }
    Ok(Some(manifest))
}

fn save_manifest(home: &Path, manifest: &Manifest) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
    bytes.push(b'\n');
    atomic_write(home, &manifest_rel(), &bytes, 0o600)
}

fn manifest_rel() -> String {
    format!(".config/{SLUG}/setup-state.json")
}

fn display_rel(rel: &str) -> String {
    format!("~/{rel}")
}

fn validate_home(home: &Path) -> io::Result<PathBuf> {
    if !home.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HOME must be an absolute path",
        ));
    }
    let meta = fs::symlink_metadata(home)?;
    if !meta.is_dir() || meta.uid() != euid() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HOME must be a user-owned directory",
        ));
    }
    Ok(home.to_path_buf())
}

fn checked_components(rel: &str) -> io::Result<Vec<String>> {
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a plain relative path",
        ));
    }
    let mut components = Vec::new();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid relative path")
                })?;
                components.push(text.to_owned());
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path must be a plain relative path",
                ));
            }
        }
    }
    if components.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a plain relative path",
        ));
    }
    Ok(components)
}

fn resolve_no_symlink(home: &Path, rel: &str) -> io::Result<PathBuf> {
    let components = checked_components(rel)?;
    let mut current = home.to_path_buf();
    let mut missing = false;
    for (index, component) in components.iter().enumerate() {
        current.push(component);
        if index + 1 < components.len() && !missing {
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != euid() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("refusing unsafe directory component in ~/{rel}"),
                        ));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => missing = true,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(current)
}

fn ensure_parent_dirs(home: &Path, rel: &str) -> io::Result<PathBuf> {
    let components = checked_components(rel)?;
    let mut current = home.to_path_buf();
    for component in &components[..components.len() - 1] {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != euid() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("refusing unsafe directory component in ~/{rel}"),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                let meta = fs::symlink_metadata(&current)?;
                if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != euid() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("refusing unsafe directory after creation in ~/{rel}"),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(home.join(Path::new(rel)))
}

fn unsafe_target(rel: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("refusing non-regular, symlink or foreign file ~/{rel}"),
    )
}

fn read_regular_target(home: &Path, rel: &str) -> io::Result<Option<(Vec<u8>, u32)>> {
    let path = resolve_no_symlink(home, rel)?;
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != euid() {
                return Err(unsafe_target(rel));
            }
        }
    }
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != euid() {
        return Err(unsafe_target(rel));
    }
    let mode = meta.permissions().mode() & 0o777;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some((bytes, mode)))
}

fn atomic_write(home: &Path, rel: &str, bytes: &[u8], mode: u32) -> io::Result<()> {
    let target = ensure_parent_dirs(home, rel)?;
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != euid() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("refusing to replace unsafe file ~/{rel}"),
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("target has no parent directory"))?;
    let mut created = None;
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{SLUG}.setup.{}.{counter}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let Some((temp_path, mut file)) = created else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not reserve a temporary setup file",
        ));
    };
    let write_result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| file.set_permissions(fs::Permissions::from_mode(mode)));
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp_path, &target) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in hash {
        write!(&mut out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

fn find_block(data: &[u8]) -> io::Result<Option<(usize, usize)>> {
    let begin = format!("# >>> {SLUG} shell integration >>>");
    let end = format!("# <<< {SLUG} shell integration <<<");
    let mut offset = 0usize;
    let mut open = None;
    let mut found = None;
    while offset < data.len() {
        let line_end = match data[offset..].iter().position(|&byte| byte == b'\n') {
            Some(index) => offset + index + 1,
            None => data.len(),
        };
        let mut content_end = line_end;
        if content_end > offset && data[content_end - 1] == b'\n' {
            content_end -= 1;
        }
        if content_end > offset && data[content_end - 1] == b'\r' {
            content_end -= 1;
        }
        let line = &data[offset..content_end];
        if line == begin.as_bytes() {
            if open.is_some() || found.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("malformed or duplicate {SLUG} marked block"),
                ));
            }
            open = Some(offset);
        } else if line == end.as_bytes() {
            match open.take() {
                Some(start) => {
                    if found.is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("duplicate {SLUG} marked block"),
                        ));
                    }
                    found = Some((start, line_end));
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unmatched end marker for {SLUG} shell integration"),
                    ));
                }
            }
        }
        offset = line_end;
    }
    if open.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unterminated {SLUG} shell integration block"),
        ));
    }
    Ok(found)
}

fn cleanup_with(home: &Path, dry_run: bool, out: &mut dyn Write) -> io::Result<()> {
    let home = validate_home(home)?;
    let Some(manifest) = load_manifest(&home)? else {
        writeln!(out, "No tracked {SLUG} integrations found.")?;
        return Ok(());
    };
    let mut remaining = manifest;
    let files = std::mem::take(&mut remaining.files);
    for (rel, expected_hash) in files {
        checked_components(&rel)?;
        match read_regular_target(&home, &rel) {
            Ok(None) => {}
            Ok(Some((bytes, _))) => {
                if digest(&bytes) == expected_hash {
                    if dry_run {
                        writeln!(out, "would remove ~/{rel}")?;
                    } else {
                        let path = resolve_no_symlink(&home, &rel)?;
                        fs::remove_file(&path)?;
                        writeln!(out, "removed ~/{rel}")?;
                    }
                } else {
                    writeln!(out, "preserved edited ~/{rel}")?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                writeln!(out, "preserved foreign or unsafe ~/{rel}")?;
            }
            Err(error) => return Err(error),
        }
    }
    let blocks = std::mem::take(&mut remaining.blocks);
    for (rel, expected_hash) in blocks {
        checked_components(&rel)?;
        match read_regular_target(&home, &rel) {
            Ok(None) => {}
            Ok(Some((bytes, mode))) => match find_block(&bytes) {
                Ok(Some((start, end))) => {
                    if digest(&bytes[start..end]) == expected_hash {
                        let mut next = Vec::with_capacity(bytes.len() - (end - start));
                        next.extend_from_slice(&bytes[..start]);
                        next.extend_from_slice(&bytes[end..]);
                        if dry_run {
                            writeln!(out, "would remove {SLUG} block from ~/{rel}")?;
                        } else {
                            atomic_write(&home, &rel, &next, mode)?;
                            writeln!(out, "removed {SLUG} block from ~/{rel}")?;
                        }
                    } else {
                        writeln!(out, "preserved edited {SLUG} block in ~/{rel}")?;
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    writeln!(out, "preserved edited {SLUG} markers in ~/{rel}")?;
                }
            },
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                writeln!(out, "preserved foreign or unsafe ~/{rel}")?;
            }
            Err(error) => return Err(error),
        }
    }
    if !dry_run {
        if remaining.files.is_empty() && remaining.blocks.is_empty() {
            let rel = manifest_rel();
            let path = resolve_no_symlink(&home, &rel)?;
            match fs::symlink_metadata(&path) {
                Ok(meta)
                    if meta.is_file() && !meta.file_type().is_symlink() && meta.uid() == euid() =>
                {
                    fs::remove_file(&path)?;
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        } else {
            save_manifest(&home, &remaining)?;
        }
    }
    Ok(())
}

fn write_preview_human(
    out: &mut dyn Write,
    detection: &Detection,
    changes: &[Change],
) -> io::Result<()> {
    writeln!(out, "{SLUG} setup preview")?;
    writeln!(
        out,
        "Detected shell: {}",
        detection.shell.as_deref().unwrap_or("not detected")
    )?;
    writeln!(
        out,
        "{SLUG} on PATH: {}",
        if detection.puffkip_on_path {
            "yes"
        } else {
            "no"
        }
    )?;
    let tools = if detection.tools.is_empty() {
        "none".to_owned()
    } else {
        detection.tools.join(", ")
    };
    writeln!(out, "Tools on PATH: {tools}")?;
    writeln!(out, "Changes:")?;
    if changes.is_empty() {
        writeln!(out, "  (none)")?;
    } else {
        for change in changes {
            writeln!(
                out,
                "  {:<13} {} - {}",
                change.action().human(),
                change.target(),
                change.detail()
            )?;
        }
    }
    if !changes.is_empty() && !detection.puffkip_on_path {
        writeln!(
            out,
            "Warning: {SLUG} is not on PATH; shell adapters and MCP expect `{SLUG}` on PATH."
        )?;
    }
    Ok(())
}

fn write_applied_human(out: &mut dyn Write, changes: &[Change]) -> io::Result<()> {
    let changed = changes
        .iter()
        .filter(|change| change.action().changed())
        .count();
    if changed == 0 {
        writeln!(out, "{SLUG} setup: already up to date; no files changed.")?;
        return Ok(());
    }
    writeln!(out, "{SLUG} setup: {changed} change(s) applied")?;
    for change in changes {
        if change.action().changed() {
            writeln!(out, "  {:<13} {}", change.action().human(), change.target())?;
        }
    }
    Ok(())
}

fn change_json(change: &Change) -> serde_json::Value {
    match change {
        Change::File(file) => serde_json::json!({
            "kind": "file",
            "target": file.display,
            "action": file.action.code(),
            "detail": file.detail,
        }),
        Change::Block(block) => serde_json::json!({
            "kind": "block",
            "target": block.display,
            "action": block.action.code(),
            "detail": block.detail,
        }),
    }
}

fn write_json(out: &mut dyn Write, value: &serde_json::Value) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    out.write_all(&bytes)?;
    out.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Response;
    use std::io::Cursor;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const HOST: &str = "0123456789abcdef0123456789abcdef";

    fn options() -> Options {
        Options {
            auto: false,
            adopt: false,
            non_interactive: true,
            dry_run: false,
            yes: false,
            shell: None,
            skill: false,
            mcp: false,
            host: None,
        }
    }

    fn env_at(home: &Path) -> HostEnv {
        HostEnv {
            home: home.to_path_buf(),
            shell_env: Some("/bin/zsh".to_owned()),
            path_env: OsString::from("/usr/bin:/bin"),
            stdin_tty: false,
            prompt_tty: false,
            state_dir: None,
        }
    }

    fn run(
        options: &Options,
        json: bool,
        env: &HostEnv,
        input_text: &str,
    ) -> io::Result<(i32, String, String)> {
        let mut input = Cursor::new(input_text.as_bytes().to_vec());
        let mut out = Vec::new();
        let mut prompt = Vec::new();
        let code = run_with(options, json, env, &mut input, &mut out, &mut prompt)?;
        Ok((
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(prompt).unwrap(),
        ))
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn parses_flags_and_shell_values() {
        #[derive(clap::Parser, Debug)]
        struct Cli {
            #[command(flatten)]
            options: Options,
        }
        use clap::Parser as _;
        let cli = Cli::try_parse_from([
            SLUG,
            "--non-interactive",
            "--dry-run",
            "--yes",
            "--shell",
            "zsh",
            "--skill",
            "--mcp",
            "--host",
            HOST,
        ])
        .unwrap();
        assert!(cli.options.non_interactive);
        assert!(cli.options.dry_run);
        assert!(cli.options.yes);
        assert_eq!(cli.options.shell.as_deref(), Some("zsh"));
        assert!(cli.options.skill);
        assert!(cli.options.mcp);
        assert_eq!(cli.options.host.as_deref(), Some(HOST));
        assert!(
            Cli::try_parse_from([SLUG, "--shell", "fish"])
                .unwrap_err()
                .to_string()
                .contains("bash")
        );
    }

    #[test]
    fn noninteractive_preview_does_not_write_without_yes() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".zshrc"), "export KEEP=1\n").unwrap();
        let env = env_at(home.path());
        let mut opts = options();
        opts.shell = Some("zsh".to_owned());
        opts.skill = true;
        opts.mcp = true;
        opts.host = Some(HOST.to_owned());

        let (code, out, prompt) = run(&opts, false, &env, "").unwrap();
        assert_eq!(code, 0);
        assert!(prompt.is_empty());
        assert!(out.contains("setup preview"));
        assert!(out.contains("Preview only; rerun with --yes to apply."));
        assert!(out.contains("Detected shell: zsh"));
        assert!(out.contains("create"));
        assert!(!home.path().join(".config").exists());
        assert!(!home.path().join(".agents").exists());
        assert_eq!(
            fs::read_to_string(home.path().join(".zshrc")).unwrap(),
            "export KEEP=1\n"
        );

        let (code, out, _) = run(&opts, true, &env, "").unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["applied"], false);
        assert_eq!(value["changes"].as_array().unwrap().len(), 4);
        assert!(!home.path().join(".config").exists());
    }

    #[test]
    fn applies_selected_integrations_and_cleanup_preserves_rc_siblings() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".zshrc"), "export KEEP=1\n").unwrap();
        let env = env_at(home.path());
        let mut opts = options();
        opts.yes = true;
        opts.shell = Some("zsh".to_owned());
        opts.skill = true;
        opts.mcp = true;
        opts.host = Some(HOST.to_owned());

        let (code, out, _) = run(&opts, false, &env, "").unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("applied"));
        assert_eq!(mode_of(&home.path().join(".config")), 0o700);

        let adapters = home.path().join(".config/puffkip/adapters.zsh");
        let skill = home.path().join(".agents/skills/puffkip/SKILL.md");
        let mcp = home.path().join(".config/puffkip/mcp.json");
        let manifest = home.path().join(".config/puffkip/setup-state.json");
        assert_eq!(mode_of(&adapters), 0o600);
        assert_eq!(mode_of(&skill), 0o600);
        assert_eq!(mode_of(&mcp), 0o600);
        assert_eq!(mode_of(&manifest), 0o600);
        assert!(fs::symlink_metadata(&adapters).unwrap().is_file());
        assert_eq!(
            fs::read_to_string(&adapters).unwrap(),
            crate::adapters::script("zsh").unwrap()
        );
        assert_eq!(
            fs::read_to_string(&skill).unwrap(),
            include_str!("../skills/puffkip/SKILL.md")
        );
        let fragment: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        assert_eq!(
            fragment["mcpServers"][SLUG]["command"],
            serde_json::Value::String(SLUG.to_owned())
        );
        assert_eq!(
            fragment["mcpServers"][SLUG]["args"],
            serde_json::json!(["mcp", "--host", HOST])
        );
        let rc = fs::read_to_string(home.path().join(".zshrc")).unwrap();
        assert!(rc.starts_with("export KEEP=1\n"));
        assert!(rc.contains(&format!("# >>> {SLUG} shell integration >>>")));
        assert!(rc.contains("adapters.zsh"));
        assert!(rc.contains(&format!("# <<< {SLUG} shell integration <<<")));

        let before = rc.clone();
        let (code, out, _) = run(&opts, true, &env, "").unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["applied"], true);
        assert!(
            value["changes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|change| change["action"] == "unchanged")
        );
        assert_eq!(
            fs::read_to_string(home.path().join(".zshrc")).unwrap(),
            before
        );

        let mut cleanup_out = Vec::new();
        cleanup_with(home.path(), true, &mut cleanup_out).unwrap();
        assert!(adapters.exists());
        assert!(manifest.exists());
        let cleanup_text = String::from_utf8(cleanup_out).unwrap();
        assert!(cleanup_text.contains("would remove"));

        let mut cleanup_out = Vec::new();
        cleanup_with(home.path(), false, &mut cleanup_out).unwrap();
        assert!(!adapters.exists());
        assert!(!skill.exists());
        assert!(!mcp.exists());
        assert!(!manifest.exists());
        assert_eq!(
            fs::read_to_string(home.path().join(".zshrc")).unwrap(),
            "export KEEP=1\n"
        );
        let mut cleanup_out = Vec::new();
        cleanup_with(home.path(), false, &mut cleanup_out).unwrap();
        assert!(
            String::from_utf8(cleanup_out)
                .unwrap()
                .contains("No tracked")
        );
    }

    #[test]
    fn refuses_foreign_files_and_symlink_targets() {
        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());

        let skill = home.path().join(".agents/skills/puffkip/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        fs::write(&skill, "foreign skill\n").unwrap();
        let mut opts = options();
        opts.yes = true;
        opts.skill = true;
        assert!(run(&opts, false, &env, "").is_err());
        assert_eq!(fs::read_to_string(&skill).unwrap(), "foreign skill\n");

        let outside = tempfile::tempdir().unwrap();
        let outside_rc = outside.path().join("rc");
        fs::write(&outside_rc, "foreign rc\n").unwrap();
        fs::write(home.path().join(".bashrc"), "export SAFE=1\n").unwrap();
        fs::remove_file(home.path().join(".bashrc")).unwrap();
        symlink(&outside_rc, home.path().join(".bashrc")).unwrap();
        let mut opts = options();
        opts.yes = true;
        opts.shell = Some("bash".to_owned());
        assert!(run(&opts, false, &env, "").is_err());
        assert_eq!(fs::read_to_string(&outside_rc).unwrap(), "foreign rc\n");
        fs::remove_file(home.path().join(".bashrc")).unwrap();

        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());
        let outside_dir = tempfile::tempdir().unwrap();
        symlink(outside_dir.path(), home.path().join(".agents")).unwrap();
        let mut opts = options();
        opts.yes = true;
        opts.skill = true;
        assert!(run(&opts, false, &env, "").is_err());
        assert!(!outside_dir.path().join("skills").exists());
        fs::remove_file(home.path().join(".agents")).unwrap();

        fs::create_dir_all(home.path().join(".config/puffkip")).unwrap();
        fs::write(home.path().join(".config/puffkip/mcp.json"), "{}\n").unwrap();
        let mut opts = options();
        opts.yes = true;
        opts.mcp = true;
        opts.host = Some(HOST.to_owned());
        assert!(run(&opts, false, &env, "").is_err());
        assert_eq!(
            fs::read_to_string(home.path().join(".config/puffkip/mcp.json")).unwrap(),
            "{}\n"
        );
    }

    #[test]
    fn cleanup_preserves_edited_files_and_blocks() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".zshrc"), "export KEEP=1\n").unwrap();
        let env = env_at(home.path());
        let mut opts = options();
        opts.yes = true;
        opts.shell = Some("zsh".to_owned());
        opts.skill = true;
        run(&opts, false, &env, "").unwrap();

        let skill = home.path().join(".agents/skills/puffkip/SKILL.md");
        let adapters = home.path().join(".config/puffkip/adapters.zsh");
        let rc_path = home.path().join(".zshrc");
        fs::write(&skill, "user edited skill\n").unwrap();
        let rc = fs::read_to_string(&rc_path).unwrap();
        let edited = rc.replace(
            &format!("# >>> {SLUG} shell integration >>>"),
            &format!("# >>> {SLUG} shell integration >>>\n# local edit"),
        );
        fs::write(&rc_path, &edited).unwrap();

        let mut out = Vec::new();
        cleanup_with(home.path(), false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("preserved edited"));
        assert!(!adapters.exists());
        assert_eq!(fs::read_to_string(&skill).unwrap(), "user edited skill\n");
        assert_eq!(fs::read_to_string(&rc_path).unwrap(), edited);
        assert!(
            !home
                .path()
                .join(".config/puffkip/setup-state.json")
                .exists()
        );
    }

    #[test]
    fn interactive_requires_confirmation_and_never_prompts_without_tty() {
        let home = tempfile::tempdir().unwrap();
        let mut env = env_at(home.path());
        env.stdin_tty = true;
        env.prompt_tty = true;
        let mut opts = options();
        opts.non_interactive = false;
        opts.skill = true;

        let (code, out, prompt) = run(&opts, false, &env, "n\n").unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("setup preview"));
        assert!(prompt.contains("Apply these changes?"));
        assert!(!home.path().join(".agents/skills/puffkip/SKILL.md").exists());

        let (code, out, prompt) = run(&opts, false, &env, "yes\n").unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("change(s) applied"));
        assert!(prompt.contains("Apply these changes?"));
        assert!(home.path().join(".agents/skills/puffkip/SKILL.md").exists());

        let home2 = tempfile::tempdir().unwrap();
        let env2 = env_at(home2.path());
        let (code, out, prompt) = run(&opts, false, &env2, "y\n").unwrap();
        assert_eq!(code, 0);
        assert!(prompt.is_empty());
        assert!(out.contains("Preview only"));
        assert!(
            !home2
                .path()
                .join(".agents/skills/puffkip/SKILL.md")
                .exists()
        );
    }

    #[test]
    fn interactive_selection_prompts_only_when_no_flags_are_given() {
        let home = tempfile::tempdir().unwrap();
        let mut env = env_at(home.path());
        env.stdin_tty = true;
        env.prompt_tty = true;
        let mut opts = options();
        opts.non_interactive = false;

        let (code, out, prompt) = run(&opts, false, &env, "y\nzsh\ny\nn\ny\n").unwrap();
        assert_eq!(code, 0);
        assert!(prompt.contains("Install shell integration?"));
        assert!(prompt.contains("Shell [zsh]"));
        assert!(prompt.contains("Install shared skill?"));
        assert!(prompt.contains("Install MCP configuration?"));
        assert!(prompt.contains("Apply these changes?"));
        assert!(out.contains("change(s) applied"));
        assert!(home.path().join(".config/puffkip/adapters.zsh").exists());
        assert!(home.path().join(".agents/skills/puffkip/SKILL.md").exists());
        assert!(!home.path().join(".config/puffkip/mcp.json").exists());
    }

    #[test]
    fn rejects_invalid_host_and_host_without_mcp() {
        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());
        let mut opts = options();
        opts.yes = true;
        opts.mcp = true;
        opts.host = Some("abc".to_owned());
        assert!(run(&opts, false, &env, "").is_err());

        let mut opts = options();
        opts.yes = true;
        opts.host = Some(HOST.to_owned());
        let error = run(&opts, false, &env, "").unwrap_err();
        assert!(error.to_string().contains("--host requires --mcp"));

        assert_eq!(
            validate_host("ABCDEF0123456789abcdef0123456789").unwrap(),
            "abcdef0123456789abcdef0123456789"
        );
    }

    #[test]
    fn resolves_mcp_host_from_authenticated_local_daemon_status() {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let response_host = HOST.to_owned();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request: Request = crate::ipc::receive(&mut stream).unwrap();
            assert!(matches!(request, Request::Status));
            crate::ipc::send(
                &mut stream,
                &Response {
                    host: response_host,
                    result: Reply::Status {
                        draining: false,
                        jobs: vec![],
                        total: 0,
                    },
                },
            )
            .unwrap();
        });

        let home = tempfile::tempdir().unwrap();
        let mut env = env_at(home.path());
        env.state_dir = Some(state.path().to_path_buf());
        let mut opts = options();
        opts.yes = true;
        opts.mcp = true;

        let (code, out, _) = run(&opts, true, &env, "").unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["applied"], true);
        assert_eq!(value["host"], HOST);
        let fragment: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".config/puffkip/mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            fragment["mcpServers"][SLUG]["args"],
            serde_json::json!(["mcp", "--host", HOST])
        );
        server.join().unwrap();
    }

    #[test]
    fn detection_reports_shell_path_and_tools_without_running_them() {
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let cargo = bin.path().join("cargo");
        fs::write(&cargo, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = env_at(home.path());
        env.path_env = bin.path().as_os_str().to_owned();
        let opts = options();
        let (code, out, _) = run(&opts, false, &env, "").unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("Detected shell: zsh"));
        assert!(out.contains("puffkip on PATH: no"));
        assert!(out.contains("cargo"));
        assert!(!home.path().join(".config").exists());
    }
}
